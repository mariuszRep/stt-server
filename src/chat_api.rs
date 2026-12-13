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
fn as_openai(mut error: ApiError) -> ApiError {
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

/// Makes `id` the loaded language model, loading it unless it already is. The previous language
/// model is freed first, so two never share memory. Called with the inference slot held, so
/// nothing is generating.
async fn bind_language_model(app: &App, id: &str) -> ApiResult<Arc<LoadedLlama>> {
    if let Some(loaded) = ready_language_model(app, id)? {
        return Ok(loaded);
    }
    let _loading = app.language_loading.lock().await;
    if let Some(loaded) = ready_language_model(app, id)? {
        return Ok(loaded);
    }
    load_language_model(app, id).await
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

async fn load_language_model(app: &App, id: &str) -> ApiResult<Arc<LoadedLlama>> {
    let path = require_installed_verified(app, id)?.path;
    let preference = backend_preference(app)?;
    *app.language.lock().map_err(internal)? = None;
    let engine = tokio::task::spawn_blocking(move || {
        let mut engine = LlamaEngine::default();
        engine.load(&path, &preference).map(|_| engine)
    })
    .await
    .map_err(internal)?
    .map_err(|error| {
        ApiError::new(StatusCode::CONFLICT, "model_load_failed", error)
            .with_details(json!({"model": id}))
    })?;
    let loaded = engine
        .loaded()
        .ok_or_else(|| internal("model did not load"))?;
    *app.language.lock().map_err(internal)? = Some(LoadedLanguage {
        id: id.to_owned(),
        engine,
    });
    Ok(loaded)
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
    language_model(&app, &request.model)?;
    // Loaded before the request takes its place in the queue, so speech is not held up meanwhile.
    let loaded = bind_language_model(&app, &request.model).await?;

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

/// `POST /models/manage/{id}/load`: loads a model now, so the request that needs it does not wait for it. The application decides when (a
/// workflow that starts loads the models its steps use) and lets it go with `POST /models/manage/{id}/unload`. A language model and a speech
/// model stay loaded side by side; loading another language model replaces the one that was loaded, as a chat request naming it would.
/// Like a request, it waits its turn in the inference queue, so it never interrupts one that runs. Loading is using the model: a user's token
/// is enough.
pub async fn load_model(
    State(app): State<Arc<App>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let language = language_model(&app, &id).is_ok();
    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    let started = Instant::now();
    // A language model loads beside the inference queue, so speech keeps running meanwhile; a
    // speech model shares its engine with transcription and still waits for its turn.
    let kind = if language {
        bind_language_model(&app, &id).await?;
        "llm"
    } else {
        let (_permit, _) = app
            .inference
            .acquire(Priority::Normal, limits.queue_max_waiting, wait_timeout)
            .await
            .map_err(queue_api_error)?;
        crate::api::bind_or_swap_model(&app, &id, wait_timeout).await?;
        "speech"
    };
    Ok(axum::Json(json!({
        "model": id,
        "kind": kind,
        "loaded": true,
        "load_ms": started.elapsed().as_millis() as u64,
    })))
}

/// `POST /models/manage/{id}/unload`: frees the model's memory if it is the loaded language or speech model (the speech model's saved default
/// is kept: the next request that needs it loads it again). Unloading a model that is not loaded changes nothing. It waits for a request that
/// runs to finish first.
pub async fn unload_one(
    State(app): State<Arc<App>>,
    axum::extract::Path(id): axum::extract::Path<String>,
    headers: HeaderMap,
) -> ApiResult<axum::Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    let mut unloaded = false;
    // A language model is dropped at once: a request still running on it keeps its own handle and
    // the memory is freed when it ends. The speech model waits for a running request first.
    {
        let _loading = app.language_loading.lock().await;
        let mut language = app.language.lock().map_err(internal)?;
        if language.as_ref().is_some_and(|loaded| loaded.id == id) {
            *language = None;
            unloaded = true;
        }
    }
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
        let mut speech = app.loaded.lock().map_err(internal)?;
        if speech.as_ref().is_some_and(|loaded| loaded.id == id) {
            *speech = None;
            unloaded = true;
        }
    }
    Ok(axum::Json(
        json!({"model": id, "unloaded": unloaded, "loaded": false}),
    ))
}
