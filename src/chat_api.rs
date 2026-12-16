//! `POST /v1/chat/completions`: the route that runs an installed language model.
//!
//! The request is checked in full by `chat.rs` before it joins the inference queue, the model is
//! loaded by the first request that names it (and stays until a request names another language
//! model), and the generation runs in `llama_chat.rs` on a blocking thread that holds the
//! inference slot. Between steps that thread hands the slot to a waiting live dictation turn
//! (`InferenceQueue::yield_to_interactive`), so dictation always goes first on the graphics chip
//! and a generation waits.

use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};

use crate::api::{queue_api_error, require_installed_verified};
use crate::app::{App, LoadedLanguage};
use crate::auth::{authorize, AccessLevel};
use crate::catalog::{catalog_model, ModelRole};
use crate::chat::{sse_event, ChatRequest, Completion, Usage, SSE_DONE};
use crate::engine::Engine;
use crate::errors::{internal, ApiError, ApiResult, OpenAiFields};
use crate::llama_chat::{ChatError, ChatHooks, ChatOutput, ChatRun, Flow};
use crate::llama_engine::{LlamaEngine, LoadedLlama};
use crate::queue::{InferencePermit, Priority};
use crate::residency::{
    self, wait_for_load, Join, KeepAlive, LoadTicket, Role, UseGuard, CANCELLED,
};
use crate::store::{backend_preference, installed_file};

/// Chunks the generation may run ahead of a slow client.
const STREAM_BUFFER: usize = 64;

fn openai_error(error: &ChatError) -> ApiError {
    match error {
        ChatError::Request(message) => ApiError::openai(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_request",
            None,
            message.clone(),
        ),
        ChatError::ContextExceeded {
            prompt_tokens,
            requested,
            window,
        } => ApiError::openai(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "context_length_exceeded",
            Some("messages"),
            format!(
                "This model's maximum context length is {window} tokens. The prompt has \
                 {prompt_tokens} tokens and {requested} more were requested."
            ),
        ),
        ChatError::Failed(message) => ApiError::openai(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "inference_failed",
            None,
            message.clone(),
        ),
        ChatError::Cancelled => ApiError::openai(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "cancelled",
            None,
            "the generation was cancelled",
        ),
    }
}

/// Gives an error from the shared model checks the fields OpenAI clients read.
pub(crate) fn as_openai(mut error: ApiError) -> ApiError {
    if error.openai.is_none() {
        error.openai = Some(OpenAiFields {
            error_type: if error.status.is_server_error() {
                "server_error"
            } else {
                "invalid_request_error"
            },
            param: None,
        });
    }
    error
}

/// The installed language model `request.model` names, or the OpenAI error for why it is not one.
fn language_model(app: &App, id: &str) -> ApiResult<()> {
    match catalog_model(app, id) {
        Ok(model) if model.role == ModelRole::Language => {
            require_installed_verified(app, id).map(drop)
        }
        Ok(_) => Err(not_a_language_model(id)),
        Err(_) => match installed_file(app, id)? {
            Some(file) if file.custom_role() == ModelRole::Language => {
                require_installed_verified(app, id).map(drop)
            }
            Some(_) => Err(not_a_language_model(id)),
            None => Err(ApiError::openai(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "model_not_found",
                Some("model"),
                format!("The model '{id}' does not exist"),
            )),
        },
    }
}

fn not_a_language_model(id: &str) -> ApiError {
    ApiError::openai(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        "model_not_language",
        Some("model"),
        format!("The model '{id}' is not a language model; chat completions need one"),
    )
}

/// Makes `id` the loaded language model, loading it unless it already is, and returns its handle.
/// A load of `id` already running (a load call's, another request's) is joined, not repeated. The
/// previous language model is freed first, so two never share memory; models of other roles stay
/// unless memory is short (`residency::make_room`). `None` only when `retry_cancelled` is false and
/// an unload cancelled the load; a request retries instead.
pub(crate) async fn bind_language_model(
    app: &App,
    id: &str,
    retry_cancelled: bool,
) -> ApiResult<Option<Arc<LoadedLlama>>> {
    loop {
        if let Some(loaded) = ready_language_model(app, id)? {
            return Ok(Some(loaded));
        }
        match app.residency.begin_load(id, Role::Language) {
            Join::Follower(outcome) => match wait_for_load(outcome).await {
                Ok(()) => {}
                Err(reason) if reason == CANCELLED => {
                    if !retry_cancelled {
                        return Ok(None);
                    }
                }
                Err(reason) => return Err(load_failed(id, reason)),
            },
            Join::Leader(ticket) => match lead_language_load(app, id, &ticket).await {
                Ok(Some(loaded)) => {
                    ticket.finish(Ok(()));
                    return Ok(Some(loaded));
                }
                Ok(None) => {
                    ticket.finish(Err(CANCELLED.to_owned()));
                    if !retry_cancelled {
                        return Ok(None);
                    }
                }
                Err(error) => {
                    ticket.finish(Err(error.message.clone()));
                    return Err(error);
                }
            },
        }
    }
}

pub(crate) fn load_failed(id: &str, reason: String) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, "model_load_failed", reason)
        .with_details(json!({"model": id}))
}

fn ready_language_model(app: &App, id: &str) -> ApiResult<Option<Arc<LoadedLlama>>> {
    Ok(app
        .language
        .lock()
        .map_err(internal)?
        .as_ref()
        .filter(|language| language.id == id)
        .and_then(|language| language.engine.loaded()))
}

/// One language-model load at a time; `None` when an unload cancelled it.
async fn lead_language_load(
    app: &App,
    id: &str,
    ticket: &LoadTicket,
) -> ApiResult<Option<Arc<LoadedLlama>>> {
    let _loading = app.language_loading.lock().await;
    if let Some(loaded) = ready_language_model(app, id)? {
        return Ok(Some(loaded));
    }
    let path = require_installed_verified(app, id)?.path;
    let preference = backend_preference(app)?;
    residency::make_room(app, id, Role::Language)?;
    let previous = app
        .language
        .lock()
        .map_err(internal)?
        .take()
        .map(|loaded| loaded.id);
    if let Some(previous) = previous {
        app.residency.forget(&previous);
    }
    let engine = tokio::task::spawn_blocking(move || {
        if !is_gguf(&path) {
            return Err("the model file is not a GGUF file".to_owned());
        }
        let mut engine = LlamaEngine::default();
        engine.load(&path, &preference).map(|_| engine)
    })
    .await
    .map_err(internal)?
    .map_err(|error| load_failed(id, error))?;
    if ticket.cancelled() {
        // Unloaded while it loaded: the engine is dropped here.
        return Ok(None);
    }
    let loaded = engine
        .loaded()
        .ok_or_else(|| internal("model did not load"))?;
    *app.language.lock().map_err(internal)? = Some(LoadedLanguage {
        id: id.to_owned(),
        engine,
    });
    residency::touch(app, id, Role::Language, None);
    Ok(Some(loaded))
}

/// A file that does not start with the GGUF magic is refused before llama.cpp opens it.
pub(crate) fn is_gguf(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut magic))
        .is_ok()
        && &magic == b"GGUF"
}

/// Sets a flag when dropped: a request whose client went away stops its generation.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Where a streamed answer goes while it is generated.
struct Stream {
    /// Answered once, when the prompt is ready (`Ok`) or the request failed before that (`Err`),
    /// so an early failure is an HTTP error rather than a broken stream.
    started: Option<oneshot::Sender<ApiResult<()>>>,
    events: mpsc::Sender<String>,
    completion: Arc<Completion>,
}

/// The generation thread's side of a request.
struct Hooks {
    app: Arc<App>,
    runtime: Handle,
    permit: Option<InferencePermit>,
    cancel: Arc<AtomicBool>,
    stream: Option<Stream>,
}

impl ChatHooks for Hooks {
    fn streaming(&self) -> bool {
        self.stream.is_some()
    }

    fn started(&mut self) {
        let Some(stream) = self.stream.as_mut() else {
            return;
        };
        if let Some(started) = stream.started.take() {
            let _ = started.send(Ok(()));
        }
        let first = stream
            .completion
            .chunk(&json!({"role": "assistant", "content": ""}), None);
        let _ = stream.events.blocking_send(sse_event(&first));
    }

    fn delta(&mut self, delta: &Value) -> Flow {
        let Some(stream) = self.stream.as_ref() else {
            return Flow::Continue;
        };
        let chunk = stream.completion.chunk(delta, None);
        match stream.events.blocking_send(sse_event(&chunk)) {
            Ok(()) => Flow::Continue,
            // The client closed the connection.
            Err(_) => Flow::Stop,
        }
    }

    fn before_decode(&mut self) -> Flow {
        if self.cancel.load(Ordering::Acquire) {
            return Flow::Stop;
        }
        let Some(permit) = self.permit.take() else {
            return Flow::Stop;
        };
        match self
            .runtime
            .block_on(self.app.inference.yield_to_interactive(permit))
        {
            Ok(permit) => {
                self.permit = Some(permit);
                Flow::Continue
            }
            Err(_) => Flow::Stop,
        }
    }
}

impl Hooks {
    /// Ends a streamed answer: the finish chunk, the usage chunk and `[DONE]`, or the error. A
    /// request that failed before its first token has no stream yet and gets an HTTP error.
    fn finish(&mut self, outcome: &Result<ChatOutput, ChatError>, diagnostics: &Value) {
        let Some(mut stream) = self.stream.take() else {
            return;
        };
        let send = |text: String| {
            let _ = stream.events.blocking_send(text);
        };
        match outcome {
            Ok(output) => {
                let usage = Usage {
                    prompt_tokens: output.prompt_tokens,
                    completion_tokens: output.completion_tokens,
                };
                let last = stream
                    .completion
                    .chunk(&json!({}), Some(output.finish_reason));
                send(sse_event(&last));
                send(sse_event(
                    &stream.completion.usage_chunk(usage, diagnostics.clone()),
                ));
                send(SSE_DONE.to_owned());
            }
            // The client is gone.
            Err(ChatError::Cancelled) => {}
            Err(error) => {
                let error = openai_error(error);
                match stream.started.take() {
                    Some(started) => {
                        let _ = started.send(Err(error));
                    }
                    None => {
                        send(sse_event(&error.body()));
                        send(SSE_DONE.to_owned());
                    }
                }
            }
        }
    }
}

fn diagnostics(
    model: &str,
    backend: &crate::engine::BackendDiagnostic,
    queue_wait_ms: u64,
    inference: Duration,
) -> Value {
    json!({
        "model": model,
        "backend": backend.observed_backend,
        "fallback_reason": backend.fallback_reason,
        "queue_wait_ms": queue_wait_ms,
        "inference_ms": inference.as_millis() as u64,
    })
}

pub async fn chat_completions(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    chat(app, headers, body).await.map_err(as_openai)
}

async fn chat(app: Arc<App>, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    authorize(&headers, &app, AccessLevel::User)?;
    let body: Value = serde_json::from_slice(&body).map_err(|error| {
        ApiError::openai(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_json",
            None,
            format!("the request body is not valid JSON: {error}"),
        )
    })?;
    let request = ChatRequest::parse(&body)?;
    let keep_alive = keep_alive_field(&body)?;
    language_model(&app, &request.model)?;
    // Loaded before the request takes its place in the queue, so speech is not held up meanwhile.
    let loaded = bind_language_model(&app, &request.model, true)
        .await?
        .ok_or_else(|| internal("the model was unloaded while it was loading"))?;
    // Held until the generation ends: the model is not let go meanwhile, and its keep-alive
    // counts from the end (`keep_alive: 0` unloads it then).
    let in_use = UseGuard::new(&app, &request.model, Role::Language, keep_alive);

    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    let (permit, queue_wait_ms) = app
        .inference
        .acquire(Priority::Normal, limits.queue_max_waiting, wait_timeout)
        .await
        .map_err(queue_api_error)?;

    let cancel = Arc::new(AtomicBool::new(false));
    let completion = Arc::new(Completion::new(&request.model));
    let (events_tx, events_rx) = mpsc::channel(STREAM_BUFFER);
    let (started_tx, started_rx) = oneshot::channel();
    let stream = request.stream.then(|| Stream {
        started: Some(started_tx),
        events: events_tx,
        completion: completion.clone(),
    });
    let mut hooks = Hooks {
        app: app.clone(),
        runtime: Handle::current(),
        permit: Some(permit),
        cancel: cancel.clone(),
        stream,
    };
    let is_stream = request.stream;
    let model = request.model.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let _in_use = in_use;
        let began = Instant::now();
        let run = ChatRun {
            body: &request.engine_body,
            max_tokens: request.max_tokens,
            stop: &request.stop,
        };
        let outcome = loaded.chat(&run, &mut hooks);
        let diagnostics = diagnostics(&model, &loaded.diagnostic, queue_wait_ms, began.elapsed());
        hooks.finish(&outcome, &diagnostics);
        (outcome, diagnostics)
    });

    if is_stream {
        match started_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(internal("the generation ended before it started")),
        }
        let events = futures_util::stream::unfold(events_rx, |mut events| async move {
            events
                .recv()
                .await
                .map(|text| (Ok::<_, Infallible>(Bytes::from(text)), events))
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(events))
            .map_err(internal);
    }

    let _stop_when_dropped = CancelOnDrop(cancel);
    let joined = match limits.inference_timeout_ms {
        Some(timeout_ms) => tokio::time::timeout(Duration::from_millis(timeout_ms), worker)
            .await
            .map_err(|_| {
                ApiError::openai(
                    StatusCode::GATEWAY_TIMEOUT,
                    "server_error",
                    "inference_timeout",
                    None,
                    format!("Inference exceeded the {timeout_ms}ms limit"),
                )
            })?,
        None => worker.await,
    };
    let (outcome, diagnostics) = joined.map_err(internal)?;
    let output = outcome.map_err(|error| openai_error(&error))?;
    let usage = Usage {
        prompt_tokens: output.prompt_tokens,
        completion_tokens: output.completion_tokens,
    };
    let answer = completion.response(&output.message, output.finish_reason, usage, diagnostics);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(answer.to_string()))
        .map_err(internal)
}

/// The `keep_alive` of a JSON body, as Ollama reads it; 400 `invalid_keep_alive` when unusable.
pub(crate) fn keep_alive_field(body: &Value) -> ApiResult<Option<KeepAlive>> {
    KeepAlive::parse(body.get("keep_alive").unwrap_or(&Value::Null)).map_err(|reason| {
        ApiError::openai(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_keep_alive",
            Some("keep_alive"),
            reason,
        )
    })
}

/// `POST /models/manage/{id}/load`: warms a model up so the request that needs it does not wait for it. The application decides when (a
/// workflow that starts loads the models its steps use) and for how long, with an optional JSON body `{"keep_alive": ...}` (Ollama's values:
/// `"5m"`, `"30m"`, a number of seconds, `"forever"` or `-1`; `0` unloads now). It answers at once: 200 `state: "loaded"` when the model is
/// already loaded (its keep-alive is renewed), else 202 `state: "loading"` while it loads in the background; a request for it meanwhile waits
/// for that load. A language or embedding model loads beside the inference queue, so dictation keeps running; a speech model shares the engine with
/// transcription and takes its turn. One model per role stays loaded; when memory is short the least recently used model that is not the
/// dictation model is let go. Loading is using the model: a user's token is enough.
pub async fn load_model(
    State(app): State<Arc<App>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<(StatusCode, axum::Json<Value>)> {
    authorize(&headers, &app, AccessLevel::User)?;
    let keep_alive = if body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        let body: Value = serde_json::from_slice(&body).map_err(|error| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                format!("the request body is not valid JSON: {error}"),
            )
        })?;
        keep_alive_field(&body)?
    };
    let role = if language_model(&app, &id).is_ok() {
        Role::Language
    } else if crate::embeddings_api::embedding_model(&app, &id).is_ok() {
        Role::Embeddings
    } else {
        // Checked now, so a model that cannot load is refused here rather than in the background.
        crate::api::require_dictation_model(&app, &id)?;
        require_installed_verified(&app, &id)?;
        Role::Speech
    };
    if keep_alive.is_some_and(KeepAlive::unloads_now) {
        let unloaded = unload(&app, &id).await?;
        return Ok((
            StatusCode::OK,
            axum::Json(json!({
                "model": id, "kind": role.as_str(), "state": "unloaded", "loaded": false,
                "unloaded": unloaded,
            })),
        ));
    }
    let loaded = match role {
        Role::Language => ready_language_model(&app, &id)?.is_some(),
        Role::Embeddings => crate::embeddings_api::ready_embedding_model(&app, &id)?.is_some(),
        Role::Speech => app
            .loaded
            .lock()
            .map_err(internal)?
            .as_ref()
            .is_some_and(|loaded| loaded.id == id),
    };
    if loaded {
        residency::touch(&app, &id, role, keep_alive);
        let mut view = residency::snapshot(&app)
            .remove(&id)
            .unwrap_or_else(|| json!({"model": id, "state": "loaded", "loaded": true}));
        view["kind"] = json!(role.as_str());
        return Ok((StatusCode::OK, axum::Json(view)));
    }
    let background = app.clone();
    let model = id.clone();
    match role {
        Role::Language => {
            tokio::spawn(async move {
                match bind_language_model(&background, &model, false).await {
                    Ok(Some(_)) => residency::touch(&background, &model, role, keep_alive),
                    Ok(None) => {}
                    Err(error) => eprintln!("loading {model} failed: {}", error.message),
                }
            });
        }
        Role::Embeddings => {
            tokio::spawn(async move {
                match crate::embeddings_api::bind_embedding_model(&background, &model, false).await
                {
                    Ok(Some(_)) => residency::touch(&background, &model, role, keep_alive),
                    Ok(None) => {}
                    Err(error) => eprintln!("loading {model} failed: {}", error.message),
                }
            });
        }
        Role::Speech => {
            if let Join::Leader(ticket) = app.residency.begin_load(&id, Role::Speech) {
                tokio::spawn(async move {
                    let outcome = warm_speech(&background, &model, &ticket, keep_alive).await;
                    if let Err(error) = &outcome {
                        eprintln!("loading {model} failed: {error}");
                    }
                    ticket.finish(outcome);
                });
            }
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        axum::Json(json!({
            "model": id,
            "kind": role.as_str(),
            "state": "loading",
            "loaded": false,
            "keep_alive": keep_alive.map(KeepAlive::to_json),
        })),
    ))
}

/// The background half of a speech model's load call: waits its turn in the inference queue (the
/// speech engine is shared with transcription), then swaps the model in.
async fn warm_speech(
    app: &App,
    id: &str,
    ticket: &LoadTicket,
    keep_alive: Option<KeepAlive>,
) -> Result<(), String> {
    let (_permit, _) = app
        .inference
        .acquire(Priority::Normal, None, None)
        .await
        .map_err(|error| queue_api_error(error).message)?;
    if ticket.cancelled() {
        return Err(CANCELLED.to_owned());
    }
    crate::api::bind_or_swap_model(app, id, None)
        .await
        .map_err(|error| error.message)?;
    if ticket.cancelled() {
        let _ = residency::drop_speech(app, id);
        return Err(CANCELLED.to_owned());
    }
    residency::touch(app, id, Role::Speech, keep_alive);
    Ok(())
}

/// Frees `id` if it is loaded, and cancels a load of it in flight. True if either happened.
async fn unload(app: &App, id: &str) -> ApiResult<bool> {
    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    // A load in flight drops its model the moment it ends.
    let mut unloaded = app.residency.cancel_load(id);
    // A language model is dropped at once: a request still running on it keeps its own handle and
    // the memory is freed when it ends.
    unloaded |= residency::drop_language(app, id)?;
    unloaded |= residency::drop_embedding(app, id)?;
    // The speech model waits for a running request first.
    let speech_loaded = app
        .loaded
        .lock()
        .map_err(internal)?
        .as_ref()
        .is_some_and(|loaded| loaded.id == id);
    if speech_loaded {
        let (_permit, _) = app
            .inference
            .acquire(Priority::Normal, None, wait_timeout)
            .await
            .map_err(queue_api_error)?;
        unloaded |= residency::drop_speech(app, id)?;
    }
    Ok(unloaded)
}

/// `POST /models/manage/{id}/unload`: frees the model's memory if it is the loaded language, embedding or speech model, and cancels a load of it still
/// running (the speech model's saved default is kept: the next request that needs it loads it again). Unloading a model that is not loaded
/// changes nothing. It waits for a request that runs on the speech model to finish first.
pub async fn unload_one(
    State(app): State<Arc<App>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let unloaded = unload(&app, &id).await?;
    Ok(axum::Json(
        json!({"model": id, "unloaded": unloaded, "loaded": false}),
    ))
}

/// `GET /models/manage/loaded`: the models loaded or loading now, with their role, whether they are
/// pinned, their keep-alive and when they expire (Ollama's `/api/ps`).
pub async fn loaded_models(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let mut models: Vec<Value> = residency::snapshot(&app).into_values().collect();
    models.sort_by(|a, b| a["kind"].as_str().cmp(&b["kind"].as_str()));
    Ok(axum::Json(json!({
        "object": "list",
        "data": models,
        "default_keep_alive": residency::default_keep_alive(&app).to_json(),
    })))
}
