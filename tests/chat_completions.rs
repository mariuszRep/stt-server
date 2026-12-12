//! `POST /v1/chat/completions` against a real language model, through the real router. Skipped
//! unless `STT_TEST_LLM_GGUF` names a GGUF chat model that answers questions and whose template
//! takes tools (written against Qwen3 4B Instruct; a text-cleanup fine-tune such as Ollama's
//! `s1-mini` loads but only echoes its input, so the answer checks fail). `STT_TEST_LLM_BACKEND`
//! (for example `cpu`) sets the stored backend preference. The model file is only read. The tests share one graphics chip, so they run one at a time.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use tower::ServiceExt;

use stt_server::api::router;
use stt_server::app::{open_app_at, App};
use stt_server::queue::Priority;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// A server in a temporary data directory with the test model installed under `ids`.
struct Harness {
    app: Option<Arc<App>>,
    router: Option<Router>,
    token: String,
    dir: PathBuf,
    _turn: MutexGuard<'static, ()>,
}

/// The model to test with, or `None` (and a note) when no test model is set.
fn test_model() -> Option<PathBuf> {
    let Some(path) = std::env::var_os("STT_TEST_LLM_GGUF").map(PathBuf::from) else {
        eprintln!("skipped: STT_TEST_LLM_GGUF is not set");
        return None;
    };
    assert!(path.is_file(), "STT_TEST_LLM_GGUF is not a file: {path:?}");
    Some(path)
}

impl Harness {
    fn start(model: &std::path::Path, ids: &[&str]) -> Self {
        let turn = ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("stt-chat-{}-{}", std::process::id(), ids[0]));
        let mut app = open_app_at(dir.clone()).unwrap();
        let language = app
            .catalog
            .iter()
            .find(|entry| entry.slug == "qwen3-0.6b")
            .expect("the language model of the catalog")
            .clone();
        {
            let app = Arc::get_mut(&mut app).expect("the app is not shared yet");
            for id in ids {
                let mut entry = language.clone();
                entry.slug = (*id).to_owned();
                app.catalog.push(entry);
            }
        }
        {
            let db = app.db.lock().unwrap();
            for id in ids {
                db.execute(
                    "INSERT INTO installed(id,path,sha256,source) VALUES(?1,?2,'x','catalog_download')",
                    rusqlite::params![id, model.to_string_lossy().as_ref()],
                )
                .unwrap();
            }
            if let Ok(backend) = std::env::var("STT_TEST_LLM_BACKEND") {
                db.execute(
                    "INSERT INTO settings(key,value) VALUES('preferred_backend',?1)",
                    rusqlite::params![backend],
                )
                .unwrap();
            }
        }
        Self {
            token: app.token.clone(),
            router: Some(router(app.clone())),
            app: Some(app),
            dir,
            _turn: turn,
        }
    }

    fn app(&self) -> &Arc<App> {
        self.app.as_ref().unwrap()
    }

    fn request(&self, body: &Value) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {}", self.token))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn post(&self, body: Value) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .unwrap()
            .oneshot(self.request(&body))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.router.take();
        self.app.take();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// What a streamed answer sent: its events in order, `[DONE]` last.
fn events_of(text: &str) -> Vec<String> {
    text.split("\n\n")
        .filter_map(|event| event.strip_prefix("data: "))
        .map(str::to_owned)
        .collect()
}

async fn post_stream(harness: &Harness, mut body: Value) -> Vec<String> {
    body["stream"] = json!(true);
    let response = harness
        .router
        .clone()
        .unwrap()
        .oneshot(harness.request(&body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    events_of(std::str::from_utf8(&bytes).unwrap())
}

fn question() -> Value {
    json!({
        "model": "qwen3-test",
        "messages": [{"role": "user", "content": "What is the capital of France? Answer in one word."}],
        "temperature": 0,
        "max_tokens": 48,
        "chat_template_kwargs": {"enable_thinking": false},
    })
}

fn weather_tool() -> Value {
    json!([{"type": "function", "function": {
        "name": "get_weather",
        "description": "Get the current weather in a city",
        "parameters": {
            "type": "object",
            "properties": {"city": {"type": "string"}},
            "required": ["city"],
        },
    }}])
}

#[tokio::test]
async fn a_plain_answer_has_content_usage_and_is_repeatable() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);

    let (status, answer) = harness.post(question()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["object"], "chat.completion");
    assert_eq!(answer["model"], "qwen3-test");
    let message = &answer["choices"][0]["message"];
    assert_eq!(message["role"], "assistant");
    let text = message["content"].as_str().unwrap();
    assert!(text.contains("Paris"), "answer: {text:?}");
    assert!(["stop", "length"].contains(&answer["choices"][0]["finish_reason"].as_str().unwrap()));
    let usage = &answer["usage"];
    assert!(usage["prompt_tokens"].as_u64().unwrap() > 0);
    assert!(usage["completion_tokens"].as_u64().unwrap() > 0);
    assert_eq!(
        usage["total_tokens"].as_u64().unwrap(),
        usage["prompt_tokens"].as_u64().unwrap() + usage["completion_tokens"].as_u64().unwrap()
    );
    eprintln!(
        "plain answer {text:?} on {} ({})",
        answer["x_diagnostics"]["backend"], answer["usage"]
    );

    // The same request with the same seed gives the same answer.
    let mut sampled = question();
    sampled["temperature"] = json!(0.8);
    sampled["seed"] = json!(7);
    let (_, first) = harness.post(sampled.clone()).await;
    let (_, second) = harness.post(sampled).await;
    assert_eq!(
        first["choices"][0]["message"]["content"],
        second["choices"][0]["message"]["content"]
    );
}

#[tokio::test]
async fn a_streamed_answer_ends_in_done_and_matches_the_plain_one() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);
    let (_, plain) = harness.post(question()).await;

    let events = post_stream(&harness, question()).await;
    assert_eq!(events.last().unwrap(), "[DONE]");
    let chunks: Vec<Value> = events[..events.len() - 1]
        .iter()
        .map(|event| serde_json::from_str(event).unwrap())
        .collect();
    assert!(chunks
        .iter()
        .all(|chunk| chunk["object"] == "chat.completion.chunk"));
    assert_eq!(chunks[0]["choices"][0]["delta"]["role"], "assistant");

    let streamed: String = chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(
        streamed,
        plain["choices"][0]["message"]["content"].as_str().unwrap()
    );

    let finish: Vec<&Value> = chunks
        .iter()
        .filter(|chunk| !chunk["choices"][0]["finish_reason"].is_null())
        .collect();
    assert_eq!(finish.len(), 1);
    assert_eq!(
        finish[0]["choices"][0]["finish_reason"],
        plain["choices"][0]["finish_reason"]
    );
    let usage_chunk = chunks.last().unwrap();
    assert_eq!(usage_chunk["choices"], json!([]));
    assert_eq!(usage_chunk["usage"], plain["usage"]);
}

#[tokio::test]
async fn a_tool_call_comes_back_as_tool_calls_plain_and_streamed() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);
    let mut request = question();
    request["messages"] =
        json!([{"role": "user", "content": "What is the weather in Paris right now?"}]);
    request["tools"] = weather_tool();
    request["tool_choice"] = json!("required");
    request["max_tokens"] = json!(200);

    let (status, answer) = harness.post(request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let choice = &answer["choices"][0];
    assert_eq!(choice["finish_reason"], "tool_calls");
    assert!(choice["message"]["content"].is_null());
    let call = &choice["message"]["tool_calls"][0];
    assert_eq!(call["type"], "function");
    assert!(call["id"].as_str().unwrap().starts_with("call_"));
    assert_eq!(call["function"]["name"], "get_weather");
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert!(arguments["city"].is_string(), "arguments: {arguments}");
    eprintln!("tool call {}({arguments})", call["function"]["name"]);

    // Streamed, the pieces add up to the same call.
    let events = post_stream(&harness, request).await;
    let mut name = String::new();
    let mut arguments_text = String::new();
    let mut finish = Value::Null;
    for event in &events[..events.len() - 1] {
        let chunk: Value = serde_json::from_str(event).unwrap();
        let choice = &chunk["choices"][0];
        if !choice["finish_reason"].is_null() {
            finish = choice["finish_reason"].clone();
        }
        for call in choice["delta"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
        {
            assert_eq!(call["index"], 0);
            name += call["function"]["name"].as_str().unwrap_or_default();
            arguments_text += call["function"]["arguments"].as_str().unwrap_or_default();
        }
    }
    assert_eq!(finish, "tool_calls");
    assert_eq!(name, "get_weather");
    assert_eq!(
        serde_json::from_str::<Value>(&arguments_text).unwrap(),
        arguments
    );
}

/// The checks of the one schema these tests use, by hand (no schema validator is a dependency):
/// an object with exactly `name` (string of at most 24 characters) and `age` (integer, 0 to 120).
fn matches_person_schema(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 2
        && object
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.chars().count() <= 24)
        && object
            .get("age")
            .and_then(Value::as_u64)
            .is_some_and(|age| age <= 120)
}

#[tokio::test]
async fn json_schema_output_parses_and_matches_the_schema() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);
    let mut request = question();
    request["messages"] = json!([{"role": "user", "content": "Invent a person. Reply as JSON."}]);
    request["max_tokens"] = json!(160);
    request["temperature"] = json!(0.3);
    request["response_format"] = json!({"type": "json_schema", "json_schema": {
        "name": "person",
        "strict": true,
        "schema": {
            "type": "object",
            "properties": {
                "name": {"type": "string", "maxLength": 24},
                "age": {"type": "integer", "minimum": 0, "maximum": 120},
            },
            "required": ["name", "age"],
            "additionalProperties": false,
        },
    }});

    for seed in [1, 2, 3] {
        request["seed"] = json!(seed);
        let (status, answer) = harness.post(request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(
            answer["choices"][0]["finish_reason"], "stop",
            "seed {seed}: {answer}"
        );
        let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
        let value: Value =
            serde_json::from_str(text).unwrap_or_else(|error| panic!("{text:?}: {error}"));
        assert!(matches_person_schema(&value), "{text}");
    }

    // Without a hint to answer in JSON the model would rather think, the only other start the
    // grammar allows; with thinking off it must not spend the answer's tokens there.
    request["messages"] = json!([{"role": "user", "content": "Invent a person."}]);
    for seed in [1, 2, 3] {
        request["seed"] = json!(seed);
        let (_, answer) = harness.post(request.clone()).await;
        let message = &answer["choices"][0]["message"];
        let text = message["content"].as_str().unwrap_or_default();
        let value: Value = serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("seed {seed}: {error}: {answer}"));
        assert!(matches_person_schema(&value), "{text}");
    }

    request["response_format"] = json!({"type": "json_object"});
    request["messages"] = json!([{"role": "user", "content": "Reply with the JSON object {\"ok\": true} and nothing else."}]);
    request["temperature"] = json!(0);
    let (_, answer) = harness.post(request).await;
    assert_eq!(answer["choices"][0]["finish_reason"], "stop", "{answer}");
    let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(
        serde_json::from_str::<Value>(text).unwrap().is_object(),
        "{text}"
    );
}

#[tokio::test]
async fn stop_strings_and_token_limits_end_the_answer() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);
    let mut request = question();
    request["messages"] =
        json!([{"role": "user", "content": "Count from 1 to 20, separated by commas."}]);
    request["max_tokens"] = json!(100);
    request["stop"] = json!(["5"]);

    let (_, answer) = harness.post(request.clone()).await;
    let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert_eq!(answer["choices"][0]["finish_reason"], "stop");
    assert!(!text.contains('5') && text.contains('4'), "{text:?}");

    let events = post_stream(&harness, request.clone()).await;
    let streamed: String = events[..events.len() - 1]
        .iter()
        .filter_map(|event| {
            serde_json::from_str::<Value>(event).ok()?["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(streamed, text);

    request.as_object_mut().unwrap().remove("stop");
    request["max_tokens"] = json!(5);
    let (_, answer) = harness.post(request.clone()).await;
    assert_eq!(answer["choices"][0]["finish_reason"], "length");
    assert_eq!(answer["usage"]["completion_tokens"], 5);

    request["max_tokens"] = json!(1_000_000);
    let (status, error) = harness.post(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "context_length_exceeded");
}

/// A server that lists a language model without any model file behind it, for the checks that
/// end before the model would load.
fn without_model() -> Harness {
    Harness::start(std::path::Path::new("not-a-model.gguf"), &["qwen3-test"])
}

#[tokio::test]
async fn an_unsupported_option_is_refused_before_the_model_loads() {
    let harness = without_model();
    for (field, value) in [
        ("logprobs", json!(true)),
        ("n", json!(2)),
        ("logit_bias", json!({"50256": -100})),
        ("top_k", json!(5)),
    ] {
        let mut request = question();
        request[field] = value;
        let (status, error) = harness.post(request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(error["error"]["type"], "invalid_request_error");
        assert_eq!(error["error"]["code"], "unsupported_parameter");
        assert_eq!(error["error"]["param"], field);
    }
    let mut request = question();
    request["messages"] = json!([{"role": "user", "content": [
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
    ]}]);
    let (status, error) = harness.post(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "unsupported_content_type");
    assert!(
        harness.app().language.lock().unwrap().is_none(),
        "nothing was loaded"
    );
}

#[tokio::test]
async fn the_model_named_must_be_an_installed_language_model() {
    let harness = without_model();
    let mut request = question();
    request["model"] = json!("no-such-model");
    let (status, error) = harness.post(request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error["error"]["code"], "model_not_found");
    assert_eq!(error["error"]["param"], "model");

    let speech = harness.app().catalog[0].slug.clone();
    {
        let db = harness.app().db.lock().unwrap();
        db.execute(
            "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
            rusqlite::params![speech],
        )
        .unwrap();
    }
    let mut request = question();
    request["model"] = json!(speech);
    let (status, error) = harness.post(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["error"]["code"], "model_not_language");

    let response = harness
        .router
        .clone()
        .unwrap()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", format!("Bearer {}", harness.token))
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_model_list_says_which_models_are_language_models() {
    let harness = without_model();
    let speech = harness.app().catalog[0].slug.clone();
    {
        let db = harness.app().db.lock().unwrap();
        db.execute(
            "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
            rusqlite::params![speech],
        )
        .unwrap();
    }
    let response = harness
        .router
        .clone()
        .unwrap()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header("authorization", format!("Bearer {}", harness.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: Value = serde_json::from_slice(&bytes).unwrap();
    let find = |id: &str| {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed"))
            .clone()
    };
    let language = find("qwen3-test");
    assert_eq!(language["type"], "language");
    assert_eq!(language["roles"], json!(["language"]));
    assert_eq!(language["kind"], "llm");
    let dictation = find(&speech);
    assert_eq!(dictation["type"], "speech");
    assert_eq!(dictation["roles"], json!(["dictation"]));
}

#[tokio::test]
async fn a_language_model_loads_on_first_use_and_stays_until_another_is_asked_for() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-a", "qwen3-b"]);
    let loaded = |harness: &Harness| {
        harness
            .app()
            .language
            .lock()
            .unwrap()
            .as_ref()
            .map(|language| (language.id.clone(), language.engine.loaded().unwrap()))
    };
    assert!(loaded(&harness).is_none());

    let mut request = question();
    request["max_tokens"] = json!(4);
    request["model"] = json!("qwen3-a");
    harness.post(request.clone()).await;
    let (id, first) = loaded(&harness).unwrap();
    assert_eq!(id, "qwen3-a");

    harness.post(request.clone()).await;
    let (_, again) = loaded(&harness).unwrap();
    assert!(
        Arc::ptr_eq(&first, &again),
        "the same model is not loaded twice"
    );
    let watch = Arc::downgrade(&first);
    drop((first, again));

    request["model"] = json!("qwen3-b");
    harness.post(request).await;
    assert_eq!(loaded(&harness).unwrap().0, "qwen3-b");
    assert!(watch.upgrade().is_none(), "the replaced model was freed");
}

/// Every file below `folder` with its size and modification time.
fn listing(folder: &std::path::Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(listing(&path));
        } else {
            let info = path.metadata().unwrap();
            files.push((path, info.len(), info.modified().unwrap()));
        }
    }
    files.sort();
    files
}

/// Set `STT_TEST_OLLAMA_MODELS` to an Ollama models folder; every model in it is asked a question.
#[tokio::test]
async fn ollamas_own_models_answer_where_they_are() {
    let Some(folder) = std::env::var_os("STT_TEST_OLLAMA_MODELS").map(PathBuf::from) else {
        eprintln!("skipped: STT_TEST_OLLAMA_MODELS is not set");
        return;
    };
    let before = listing(&folder);
    let harness = without_model();
    let started = std::time::Instant::now();
    let synced = stt_server::ollama::sync(harness.app(), Some(&folder)).unwrap();
    eprintln!("checked in {:?}: {synced:?}", started.elapsed());
    assert!(!synced.registered.is_empty());

    for model in &synced.registered {
        let id = model["id"].as_str().unwrap();
        let mut request = question();
        request["model"] = json!(id);
        let started = std::time::Instant::now();
        let (status, answer) = harness.post(request).await;
        let text = answer["choices"][0]["message"]["content"].clone();
        eprintln!("{id}: {text} in {:?}", started.elapsed());
        assert_eq!(status, StatusCode::OK, "{id}: {answer}");
        assert!(!text.as_str().unwrap().trim().is_empty(), "{id}");
        // Fine-tunes for text clean-up echo the question, so only chat models must know it.
        if !id.starts_with("s1-mini") {
            assert!(text.as_str().unwrap().contains("Paris"), "{id}: {text}");
        }
    }

    let id = synced.registered[0]["id"].as_str().unwrap();
    for (method, path, expected) in [
        ("GET", format!("/v1/models/{id}"), StatusCode::OK),
        // Not a speech model, and not this server's to delete.
        (
            "POST",
            format!("/models/manage/{id}/default"),
            StatusCode::BAD_REQUEST,
        ),
        (
            "DELETE",
            format!("/models/manage/{id}"),
            StatusCode::CONFLICT,
        ),
    ] {
        let response = harness
            .router
            .clone()
            .unwrap()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(&path)
                    .header("authorization", format!("Bearer {}", harness.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{method} {path}");
    }
    assert_eq!(before, listing(&folder), "Ollama's folder is unchanged");
}

/// Waits for the next event of a streamed answer, up to `wait`.
async fn next_event<S>(events: &mut S, wait: Duration) -> Option<Vec<u8>>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin,
{
    tokio::time::timeout(wait, events.next())
        .await
        .ok()
        .flatten()
        .map(|bytes| bytes.unwrap().to_vec())
}

#[tokio::test]
async fn a_live_dictation_turn_goes_first_and_the_generation_waits() {
    let Some(model) = test_model() else { return };
    let harness = Harness::start(&model, &["qwen3-test"]);
    let mut request = question();
    request["messages"] =
        json!([{"role": "user", "content": "Count from 1 to 300, separated by commas."}]);
    request["max_tokens"] = json!(400);
    request["stream"] = json!(true);
    let response = harness
        .router
        .clone()
        .unwrap()
        .oneshot(harness.request(&request))
        .await
        .unwrap();
    let mut events = response.into_body().into_data_stream();

    // The generation is under way once its first words arrive.
    let mut chunks = 0;
    while chunks < 3 {
        next_event(&mut events, Duration::from_secs(60))
            .await
            .expect("the answer starts");
        chunks += 1;
    }

    // A dictation turn arrives: it gets the slot before the generation can take another step.
    let app = harness.app().clone();
    let dictation = tokio::spawn(async move {
        let (permit, _) = app
            .inference
            .acquire(Priority::Interactive, None, None)
            .await
            .unwrap();
        permit
    });
    let permit = tokio::time::timeout(Duration::from_secs(10), dictation)
        .await
        .expect("the dictation turn is served while the generation runs")
        .unwrap();

    // While the dictation holds the slot the generation produces nothing (what was already
    // buffered may still arrive, so wait for it to drain first).
    let mut drained = Vec::new();
    while let Some(bytes) = next_event(&mut events, Duration::from_millis(300)).await {
        drained.extend(bytes);
    }
    assert!(
        !String::from_utf8_lossy(&drained).contains("[DONE]"),
        "the generation finished before the dictation turn could interrupt it"
    );
    assert!(
        next_event(&mut events, Duration::from_millis(500))
            .await
            .is_none(),
        "the generation went on while a dictation turn held the slot"
    );

    // The turn ends and the generation picks up where it stopped, to the end.
    drop(permit);
    let mut rest = Vec::new();
    while let Some(bytes) = next_event(&mut events, Duration::from_secs(60)).await {
        rest.extend(bytes);
    }
    let rest = String::from_utf8(rest).unwrap();
    assert!(
        rest.trim_end().ends_with("data: [DONE]"),
        "the answer finished: {rest:?}"
    );
}
