//! `POST /v1/embeddings`: text embeddings from an installed embedding model, in OpenAI's shape.
//!
//! The request is checked in full before anything loads. The model is loaded by the first request
//! (or load call) that names it, beside the inference queue, so dictation is never held up by the
//! load; it is the one model of the embeddings role and follows the smart-loading rules
//! (`keep_alive`, idle unload, let go first when memory is short, never pinned). The vectors are
//! computed on a blocking thread that holds the inference slot and hands it to a waiting live
//! dictation turn between passes. Every vector is normalised to unit length; `dimensions` cuts a
//! Matryoshka model's vectors to that length and normalises them again.
//!
//! The server adds no task prefix: a model such as nomic-embed-text expects the client to start
//! each input with its task (`search_query: `, `search_document: `).

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::runtime::Handle;

use crate::api::{model_role, queue_api_error, require_installed_verified};
use crate::app::{App, LoadedEmbedding};
use crate::auth::{authorize, AccessLevel};
use crate::catalog::{catalog_model, ModelRole};
use crate::chat_api::{as_openai, is_gguf, keep_alive_field, load_failed};
use crate::errors::{internal, ApiError, ApiResult};
use crate::llama_engine::{load_embedder, normalized, EmbedError, LoadedEmbedder};
use crate::queue::Priority;
use crate::residency::{self, wait_for_load, Join, LoadTicket, Role, UseGuard, CANCELLED};
use crate::store::backend_preference;

/// The most inputs one request takes (OpenAI's limit).
pub const MAX_INPUTS: usize = 2048;

/// How the vectors come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingFormat {
    /// A JSON array of numbers.
    Float,
    /// Base64 of the little-endian `f32` bytes.
    Base64,
}

/// A checked `/v1/embeddings` request.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddingRequest {
    pub model: String,
    pub inputs: Vec<String>,
    pub encoding_format: EncodingFormat,
    pub dimensions: Option<usize>,
}

fn invalid(code: &'static str, param: &str, message: impl Into<String>) -> ApiError {
    ApiError::openai(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        code,
        Some(param),
        message,
    )
}

impl EmbeddingRequest {
    /// Checks a request body. Token arrays are refused: their ids belong to OpenAI's tokenizer,
    /// not to the local model's.
    pub fn parse(body: &Value) -> ApiResult<Self> {
        if !body.is_object() {
            return Err(invalid(
                "invalid_request",
                "body",
                "the request body must be a JSON object",
            ));
        }
        let model = match &body["model"] {
            Value::String(model) if !model.is_empty() => model.clone(),
            Value::Null => {
                return Err(invalid(
                    "missing_required_parameter",
                    "model",
                    "you must provide a model",
                ))
            }
            _ => return Err(invalid("invalid_type", "model", "model must be a string")),
        };
        let token_arrays = || {
            invalid(
                "unsupported_input",
                "input",
                "token arrays are not supported: their ids belong to another tokenizer; send the \
                 text instead",
            )
        };
        let inputs = match &body["input"] {
            Value::String(text) => vec![text.clone()],
            Value::Array(items) if items.is_empty() => {
                return Err(invalid(
                    "invalid_value",
                    "input",
                    "input must not be an empty list",
                ))
            }
            Value::Array(items) => {
                let mut inputs = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(text) => inputs.push(text.clone()),
                        Value::Number(_) | Value::Array(_) => return Err(token_arrays()),
                        _ => {
                            return Err(invalid(
                                "invalid_type",
                                "input",
                                "input must be a string or a list of strings",
                            ))
                        }
                    }
                }
                inputs
            }
            Value::Null => {
                return Err(invalid(
                    "missing_required_parameter",
                    "input",
                    "you must provide an input",
                ))
            }
            _ => {
                return Err(invalid(
                    "invalid_type",
                    "input",
                    "input must be a string or a list of strings",
                ))
            }
        };
        if inputs.len() > MAX_INPUTS {
            return Err(invalid(
                "invalid_value",
                "input",
                format!("input takes at most {MAX_INPUTS} items"),
            ));
        }
        if let Some(index) = inputs.iter().position(|text| text.is_empty()) {
            return Err(invalid(
                "invalid_value",
                "input",
                format!("input {index} is empty"),
            ));
        }
        let encoding_format = match &body["encoding_format"] {
            Value::Null => EncodingFormat::Float,
            Value::String(format) if format == "float" => EncodingFormat::Float,
            Value::String(format) if format == "base64" => EncodingFormat::Base64,
            _ => {
                return Err(invalid(
                    "invalid_value",
                    "encoding_format",
                    "encoding_format must be \"float\" or \"base64\"",
                ))
            }
        };
        let dimensions = match &body["dimensions"] {
            Value::Null => None,
            value => match value.as_u64() {
                Some(n) if n > 0 => Some(n as usize),
                _ => {
                    return Err(invalid(
                        "invalid_value",
                        "dimensions",
                        "dimensions must be a positive whole number",
                    ))
                }
            },
        };
        Ok(Self {
            model,
            inputs,
            encoding_format,
            dimensions,
        })
    }
}

/// Checks `dimensions` against the model: its own length is always accepted; a shorter one only
/// on a Matryoshka model (`matryoshka`: the lengths it was trained at). `native`: the model's length, once it is loaded.
pub fn check_dimensions(
    dimensions: Option<usize>,
    matryoshka: Option<&[u32]>,
    native: Option<usize>,
) -> ApiResult<()> {
    let Some(asked) = dimensions else {
        return Ok(());
    };
    let longest =
        native.or_else(|| matryoshka.and_then(|lengths| lengths.first().map(|n| *n as usize)));
    if let Some(longest) = longest {
        if asked > longest {
            return Err(invalid(
                "invalid_value",
                "dimensions",
                format!(
                    "this model makes vectors of {longest} dimensions; dimensions cannot be more"
                ),
            ));
        }
        if matryoshka.is_none() && asked != longest {
            return Err(invalid(
                "unsupported_parameter",
                "dimensions",
                format!(
                    "this model cannot shorten its vectors: it was not trained Matryoshka-style \
                     (its vectors have {longest} dimensions)"
                ),
            ));
        }
    }
    // Not loaded yet and not Matryoshka: checked again once the length is known.
    Ok(())
}

/// `vector` cut to `dimensions` (when shorter) and normalised again.
pub fn shape(vector: &[f32], dimensions: Option<usize>) -> Vec<f32> {
    match dimensions {
        Some(n) if n < vector.len() => normalized(&vector[..n]),
        _ => vector.to_vec(),
    }
}

/// Base64 of the little-endian `f32` bytes, as OpenAI's `encoding_format: "base64"` sends them.
pub fn encode_base64(vector: &[f32]) -> String {
    let bytes: Vec<u8> = vector.iter().flat_map(|x| x.to_le_bytes()).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The response body: OpenAI's list of embeddings, in input order, with the tokens read.
pub fn response_body(
    model: &str,
    vectors: &[Vec<f32>],
    prompt_tokens: usize,
    format: EncodingFormat,
    dimensions: Option<usize>,
) -> Value {
    let data: Vec<Value> = vectors
        .iter()
        .enumerate()
        .map(|(index, vector)| {
            let vector = shape(vector, dimensions);
            let embedding = match format {
                EncodingFormat::Float => json!(vector),
                EncodingFormat::Base64 => json!(encode_base64(&vector)),
            };
            json!({"object": "embedding", "index": index, "embedding": embedding})
        })
        .collect();
    json!({
        "object": "list",
        "data": data,
        "model": model,
        "usage": {"prompt_tokens": prompt_tokens, "total_tokens": prompt_tokens},
    })
}

fn not_an_embedding_model(id: &str) -> ApiError {
    invalid(
        "model_not_embedding",
        "model",
        format!("The model '{id}' is not an embedding model; /v1/embeddings needs one"),
    )
}

/// The installed embedding model `id` names, or the OpenAI error for why it is not one.
pub(crate) fn embedding_model(app: &App, id: &str) -> ApiResult<()> {
    match model_role(app, id)? {
        Some(ModelRole::Embeddings) => require_installed_verified(app, id).map(drop),
        Some(_) => Err(not_an_embedding_model(id)),
        None => Err(ApiError::openai(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "model_not_found",
            Some("model"),
            format!("The model '{id}' does not exist"),
        )),
    }
}

/// The lengths a catalog model was trained at, when it is a Matryoshka model.
fn matryoshka_of(app: &App, id: &str) -> Option<Vec<u32>> {
    catalog_model(app, id)
        .ok()
        .and_then(|model| model.matryoshka_dimensions.clone())
}

pub(crate) fn ready_embedding_model(app: &App, id: &str) -> ApiResult<Option<Arc<LoadedEmbedder>>> {
    Ok(app
        .embedding
        .lock()
        .map_err(internal)?
        .as_ref()
        .filter(|loaded| loaded.id == id)
        .map(|loaded| loaded.embedder.clone()))
}

/// Makes `id` the loaded embedding model, loading it unless it already is; the same shape as
/// `chat_api::bind_language_model`. `None` only when `retry_cancelled` is false and an unload
/// cancelled the load.
pub(crate) async fn bind_embedding_model(
    app: &App,
    id: &str,
    retry_cancelled: bool,
) -> ApiResult<Option<Arc<LoadedEmbedder>>> {
    loop {
        if let Some(loaded) = ready_embedding_model(app, id)? {
            return Ok(Some(loaded));
        }
        match app.residency.begin_load(id, Role::Embeddings) {
            Join::Follower(outcome) => match wait_for_load(outcome).await {
                Ok(()) => {}
                Err(reason) if reason == CANCELLED => {
                    if !retry_cancelled {
                        return Ok(None);
                    }
                }
                Err(reason) => return Err(load_failed(id, reason)),
            },
            Join::Leader(ticket) => match lead_embedding_load(app, id, &ticket).await {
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

async fn lead_embedding_load(
    app: &App,
    id: &str,
    ticket: &LoadTicket,
) -> ApiResult<Option<Arc<LoadedEmbedder>>> {
    let _loading = app.embedding_loading.lock().await;
    if let Some(loaded) = ready_embedding_model(app, id)? {
        return Ok(Some(loaded));
    }
    let path = require_installed_verified(app, id)?.path;
    let preference = backend_preference(app)?;
    residency::make_room(app, id, Role::Embeddings)?;
    let previous = app
        .embedding
        .lock()
        .map_err(internal)?
        .take()
        .map(|loaded| loaded.id);
    if let Some(previous) = previous {
        app.residency.forget(&previous);
    }
    let embedder = tokio::task::spawn_blocking(move || {
        if !is_gguf(&path) {
            return Err("the model file is not a GGUF file".to_owned());
        }
        load_embedder(&path, &preference)
    })
    .await
    .map_err(internal)?
    .map_err(|error| load_failed(id, error))?;
    if ticket.cancelled() {
        return Ok(None);
    }
    let embedder = Arc::new(embedder);
    *app.embedding.lock().map_err(internal)? = Some(LoadedEmbedding {
        id: id.to_owned(),
        embedder: embedder.clone(),
    });
    residency::touch(app, id, Role::Embeddings, None);
    Ok(Some(embedder))
}

fn embed_error(error: EmbedError) -> ApiError {
    match error {
        EmbedError::TooLong {
            index,
            tokens,
            window,
        } => ApiError::openai(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "context_length_exceeded",
            Some("input"),
            format!(
                "This model's maximum context length is {window} tokens; input {index} has \
                 {tokens} tokens."
            ),
        ),
        EmbedError::Empty { index } => invalid(
            "invalid_value",
            "input",
            format!("input {index} has no tokens"),
        ),
        EmbedError::Stopped => ApiError::openai(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "cancelled",
            None,
            "the request was stopped",
        ),
        EmbedError::Failed(message) => ApiError::openai(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "inference_failed",
            None,
            message,
        ),
    }
}

pub async fn embeddings(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    embed(app, headers, body).await.map_err(as_openai)
}

async fn embed(app: Arc<App>, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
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
    let request = EmbeddingRequest::parse(&body)?;
    let keep_alive = keep_alive_field(&body)?;
    embedding_model(&app, &request.model)?;
    let matryoshka = matryoshka_of(&app, &request.model);
    check_dimensions(request.dimensions, matryoshka.as_deref(), None)?;
    // Loaded before the request takes its place in the queue, so speech is not held up meanwhile.
    let embedder = bind_embedding_model(&app, &request.model, true)
        .await?
        .ok_or_else(|| internal("the model was unloaded while it was loading"))?;
    check_dimensions(
        request.dimensions,
        matryoshka.as_deref(),
        Some(embedder.dimensions()),
    )?;
    let in_use = UseGuard::new(&app, &request.model, Role::Embeddings, keep_alive);

    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    let (permit, _queue_wait_ms) = app
        .inference
        .acquire(Priority::Normal, limits.queue_max_waiting, wait_timeout)
        .await
        .map_err(queue_api_error)?;
    let runtime = Handle::current();
    let worker_app = app.clone();
    let inputs = request.inputs.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let _in_use = in_use;
        let mut permit = Some(permit);
        embedder.embed(&inputs, || {
            // A live dictation turn waiting gets the graphics chip before the next pass.
            let Some(held) = permit.take() else {
                return false;
            };
            match runtime.block_on(worker_app.inference.yield_to_interactive(held)) {
                Ok(held) => {
                    permit = Some(held);
                    true
                }
                Err(_) => false,
            }
        })
    });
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
    let embedded = joined.map_err(internal)?.map_err(embed_error)?;
    let answer = response_body(
        &request.model,
        &embedded.vectors,
        embedded.prompt_tokens,
        request.encoding_format,
        request.dimensions,
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(answer.to_string()))
        .map_err(internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: Value) -> ApiResult<EmbeddingRequest> {
        EmbeddingRequest::parse(&body)
    }

    fn code(result: ApiResult<EmbeddingRequest>) -> (&'static str, Option<String>) {
        let error = result.unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        (error.code, error.openai.and_then(|fields| fields.param))
    }

    #[test]
    fn a_string_and_a_list_of_strings_are_both_inputs() {
        let one = parse(json!({"model": "m", "input": "hello"})).unwrap();
        assert_eq!(one.inputs, vec!["hello".to_owned()]);
        assert_eq!(one.encoding_format, EncodingFormat::Float);
        assert_eq!(one.dimensions, None);
        let many = parse(json!({
            "model": "m", "input": ["a", "b", "c"], "encoding_format": "base64",
            "dimensions": 256, "user": "ignored", "keep_alive": "5m",
        }))
        .unwrap();
        assert_eq!(many.inputs, vec!["a", "b", "c"]);
        assert_eq!(many.encoding_format, EncodingFormat::Base64);
        assert_eq!(many.dimensions, Some(256));
    }

    #[test]
    fn bad_requests_are_refused_with_the_field_named() {
        let param = |p: &str| Some(p.to_owned());
        assert_eq!(
            code(parse(json!({"input": "x"}))),
            ("missing_required_parameter", param("model"))
        );
        assert_eq!(
            code(parse(json!({"model": "m"}))),
            ("missing_required_parameter", param("input"))
        );
        assert_eq!(
            code(parse(json!({"model": "m", "input": []}))),
            ("invalid_value", param("input"))
        );
        assert_eq!(
            code(parse(json!({"model": "m", "input": ""}))),
            ("invalid_value", param("input"))
        );
        assert_eq!(
            code(parse(json!({"model": "m", "input": [1, 2, 3]}))),
            ("unsupported_input", param("input"))
        );
        assert_eq!(
            code(parse(json!({"model": "m", "input": [[1, 2], [3]]}))),
            ("unsupported_input", param("input"))
        );
        assert_eq!(
            code(parse(json!({"model": "m", "input": ["a", {"x": 1}]}))),
            ("invalid_type", param("input"))
        );
        assert_eq!(
            code(parse(
                json!({"model": "m", "input": "a", "encoding_format": "int8"})
            )),
            ("invalid_value", param("encoding_format"))
        );
        for bad in [json!(0), json!(-3), json!(1.5), json!("256")] {
            assert_eq!(
                code(parse(
                    json!({"model": "m", "input": "a", "dimensions": bad})
                )),
                ("invalid_value", param("dimensions"))
            );
        }
        let too_many: Vec<String> = (0..=MAX_INPUTS).map(|i| i.to_string()).collect();
        assert_eq!(
            code(parse(json!({"model": "m", "input": too_many}))),
            ("invalid_value", param("input"))
        );
    }

    #[test]
    fn the_response_has_openais_shape_in_input_order() {
        let vectors = vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![0.6, 0.8]];
        let body = response_body("nomic", &vectors, 12, EncodingFormat::Float, None);
        assert_eq!(body["object"], "list");
        assert_eq!(body["model"], "nomic");
        assert_eq!(
            body["usage"],
            json!({"prompt_tokens": 12, "total_tokens": 12})
        );
        let data = body["data"].as_array().unwrap();
        assert_eq!(data.len(), 3);
        for (index, entry) in data.iter().enumerate() {
            assert_eq!(entry["object"], "embedding");
            assert_eq!(entry["index"], index);
            let got: Vec<f32> = serde_json::from_value(entry["embedding"].clone()).unwrap();
            assert_eq!(got, vectors[index]);
        }
    }

    #[test]
    fn base64_is_the_little_endian_f32_bytes() {
        let vectors = vec![vec![0.6f32, -0.8]];
        let body = response_body("m", &vectors, 1, EncodingFormat::Base64, None);
        let text = body["data"][0]["embedding"].as_str().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(text)
            .unwrap();
        let back: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        assert_eq!(back, vectors[0]);
    }

    #[test]
    fn dimensions_cut_and_renormalise_a_matryoshka_vector() {
        let vector = normalized(&[3.0, 4.0, 12.0]);
        let short = shape(&vector, Some(2));
        assert_eq!(short.len(), 2);
        assert!((short[0] - 0.6).abs() < 1e-6 && (short[1] - 0.8).abs() < 1e-6);
        assert_eq!(shape(&vector, Some(3)), vector);
        assert_eq!(shape(&vector, None), vector);
        let body = response_body("m", &[vector], 1, EncodingFormat::Float, Some(2));
        assert_eq!(body["data"][0]["embedding"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn dimensions_are_checked_against_the_model() {
        let nomic: &[u32] = &[768, 512, 256, 128, 64];
        assert!(check_dimensions(None, None, Some(384)).is_ok());
        assert!(check_dimensions(Some(256), Some(nomic), None).is_ok());
        assert!(check_dimensions(Some(100), Some(nomic), Some(768)).is_ok());
        let too_long = check_dimensions(Some(1024), Some(nomic), None).unwrap_err();
        assert_eq!(too_long.code, "invalid_value");
        // Not Matryoshka: only its own length.
        assert!(check_dimensions(Some(384), None, Some(384)).is_ok());
        let refused = check_dimensions(Some(128), None, Some(384)).unwrap_err();
        assert_eq!(refused.code, "unsupported_parameter");
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);
        // Not loaded and not Matryoshka: left for the check after the load.
        assert!(check_dimensions(Some(128), None, None).is_ok());
    }
}
