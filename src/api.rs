use std::error::Error;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    extract::{ConnectInfo, DefaultBodyLimit, Multipart, Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{json, Value};
use tower_http::cors::{AllowOrigin, CorsLayer};
use transcribe_cpp::CancelToken;
use uuid::Uuid;

use crate::app::App;
use crate::audio::decode_wav;
use crate::auth::{authorize, authorized, AccessLevel};
use crate::capabilities::{catalog_mismatch, EffectiveCaps};
use crate::catalog::{
    add_catalog_text, capability_matrix, catalog_model, language_capabilities, model_view,
    ModelRole,
};
use crate::download::install_model;
use crate::dropin::run_refresh;
use crate::engine::{load_engine, BackendDiagnostic, CancelWhenDropped, LoadedModel};
use crate::errors::{classify_run_result, internal, ApiError, ApiResult, RunOutcome};
use crate::format::{format_response, DiagnosticsExtra, Formatted, LanguageEvidence};
use crate::import::import_model;
use crate::operations::{cancel_operation, operation};
use crate::registry;
use crate::run_plan::{plan as build_plan, Endpoint, ParsedRequest};
use crate::store::{
    all_installed, backend_preference, installed_file, is_valid_cors_origin, selected_id,
    SOURCE_OLLAMA,
};
use crate::verify::verify_model;

pub async fn get_config(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let limits = crate::store::runtime_limits(&app)?;
    let user_models_dir =
        crate::store::models_dir(&app)?.map(|path| path.to_string_lossy().into_owned());
    let (stored_bind_host, stored_bind_port) = crate::store::bind_settings(&app)?;
    let stored_network_mode = crate::store::network_mode_setting(&app)?;
    Ok(Json(json!({
        "bind": format!("{}:{}", app.bind_host, app.bind_port),
        "bind_host": stored_bind_host,
        "bind_port": stored_bind_port,
        "network_mode": stored_network_mode.map(|mode| mode.as_str()),
        "preferred_backend":backend_preference(&app)?,
        "max_audio_bytes":40 * 1024 * 1024,
        "streaming":true,
        "cors_allowed_origins":app.cors_origins,
        "queue_max_waiting": limits.queue_max_waiting,
        "queue_wait_timeout_ms": limits.queue_wait_timeout_ms,
        "inference_timeout_ms": limits.inference_timeout_ms,
        "keep_alive": crate::residency::default_keep_alive(&app).to_json(),
        "user_models_dir": user_models_dir,
    })))
}

/// Deserializes a present JSON field (including an explicit `null`) as
/// `Some(inner)`, leaving an absent field as the outer `None` from
/// `#[serde(default)]`. This is what lets `ConfigPatch`'s optional-limit
/// fields distinguish "not sent" (leave unchanged) from `null` (clear).
fn deserialize_some<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    preferred_backend: Option<String>,
    cors_allowed_origins: Option<Vec<String>>,
    /// `None` (field absent): leave unchanged. `Some(None)` (`null`): clear
    /// to unbounded/no-timeout. `Some(Some(n))`: set to `n`.
    #[serde(default, deserialize_with = "deserialize_some")]
    queue_max_waiting: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    queue_wait_timeout_ms: Option<Option<i64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    inference_timeout_ms: Option<Option<i64>>,
    /// The default keep-alive (`"5m"`, `300`, `"forever"`, `-1`, `0`); `null` restores five
    /// minutes. Applied live.
    #[serde(default, deserialize_with = "deserialize_some")]
    keep_alive: Option<Value>,
    /// The models folder (see "Drop-in models and refresh"): `ollama`, `default` or an absolute,
    /// existing directory, else 400 `invalid_user_models_dir`.
    user_models_dir: Option<String>,
    /// Stored bind host/port (phase 1a). Takes effect on the next server
    /// start; a running process keeps its current bind.
    bind_host: Option<String>,
    bind_port: Option<i64>,
    /// "Network modes": `local` | `lan` | `tailscale`. Takes effect on the
    /// next server start; ignored by a process already running with an
    /// explicit `--host`/stored `bind_host` override (see `crate::network`).
    network_mode: Option<String>,
}

pub async fn patch_config(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(patch): Json<ConfigPatch>,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let mut response = serde_json::Map::new();
    let mut restart_required = false;
    if let Some(backend) = &patch.preferred_backend {
        if !matches!(backend.as_str(), "auto" | "cpu" | "vulkan") {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_backend",
                "preferred_backend must be auto, cpu, or vulkan",
            ));
        }
    }
    if let Some(origins) = &patch.cors_allowed_origins {
        if origins.is_empty() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_cors_origins",
                "cors_allowed_origins must contain at least one entry",
            ));
        }
        for origin in origins {
            if !is_valid_cors_origin(origin) {
                return Err(ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_cors_origins",
                    format!("'{origin}' is not '*' or an http(s)://host[:port] origin"),
                ));
            }
        }
    }
    // Validate the three optional limits up front so a bad value in one
    // field rejects the whole patch before anything is written.
    let queue_max_waiting = match patch.queue_max_waiting {
        Some(inner) => Some(
            crate::store::validate_positive_limit(inner).map_err(|message| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_queue_max_waiting",
                    message,
                )
            })?,
        ),
        None => None,
    };
    let queue_wait_timeout_ms = match patch.queue_wait_timeout_ms {
        Some(inner) => Some(
            crate::store::validate_positive_limit(inner).map_err(|message| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_queue_wait_timeout_ms",
                    message,
                )
            })?,
        ),
        None => None,
    };
    let inference_timeout_ms = match patch.inference_timeout_ms {
        Some(inner) => Some(
            crate::store::validate_positive_limit(inner).map_err(|message| {
                ApiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_inference_timeout_ms",
                    message,
                )
            })?,
        ),
        None => None,
    };
    let keep_alive = match &patch.keep_alive {
        Some(value) => Some(crate::residency::KeepAlive::parse(value).map_err(|reason| {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_keep_alive", reason)
        })?),
        None => None,
    };
    let models_dir = patch
        .user_models_dir
        .as_deref()
        .map(crate::store::resolve_models_dir)
        .transpose()
        .map_err(|reason| {
            ApiError::new(StatusCode::BAD_REQUEST, "invalid_user_models_dir", reason)
        })?;
    if let Some(host) = &patch.bind_host {
        if !crate::store::validate_bind_host(host) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_bind_host",
                "bind_host must be a valid IPv4 or IPv6 address",
            ));
        }
    }
    if let Some(port) = patch.bind_port {
        if !crate::store::validate_bind_port(port) {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_bind_port",
                "bind_port must be an integer from 1 to 65535",
            ));
        }
    }
    if let Some(mode) = &patch.network_mode {
        if crate::network::NetworkMode::parse(mode).is_none() {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_network_mode",
                "network_mode must be 'local', 'lan', or 'tailscale'",
            ));
        }
    }
    {
        let db = app.db.lock().map_err(internal)?;
        if let Some(backend) = &patch.preferred_backend {
            db.execute(
                "INSERT INTO settings(key,value) VALUES('preferred_backend',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![backend],
            )
            .map_err(internal)?;
            response.insert("preferred_backend".to_owned(), json!(backend));
            response.insert("reload_required".to_owned(), json!(true));
        }
        if let Some(origins) = &patch.cors_allowed_origins {
            let serialized = serde_json::to_string(origins).map_err(internal)?;
            db.execute(
                "INSERT INTO settings(key,value) VALUES('cors_allowed_origins',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![serialized],
            )
            .map_err(internal)?;
            response.insert("cors_allowed_origins".to_owned(), json!(origins));
            restart_required = true;
        }
        if let Some(dir) = &models_dir {
            let stored = dir.as_ref().map(|dir| dir.to_string_lossy().into_owned());
            match &stored {
                Some(dir) => db.execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![crate::store::SETTING_USER_MODELS_DIR, dir],
                ),
                None => db.execute(
                    "DELETE FROM settings WHERE key=?1",
                    params![crate::store::SETTING_USER_MODELS_DIR],
                ),
            }
            .map_err(internal)?;
            let shown = stored.or_else(|| {
                Some(
                    crate::app::default_user_models_dir(&app.data_dir)
                        .to_string_lossy()
                        .into_owned(),
                )
            });
            response.insert("user_models_dir".to_owned(), json!(shown));
        }
        if let Some(host) = &patch.bind_host {
            db.execute(
                "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![crate::store::SETTING_BIND_HOST, host],
            )
            .map_err(internal)?;
            response.insert("bind_host".to_owned(), json!(host));
            restart_required = true;
        }
        if let Some(port) = patch.bind_port {
            db.execute(
                "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![crate::store::SETTING_BIND_PORT, port.to_string()],
            )
            .map_err(internal)?;
            response.insert("bind_port".to_owned(), json!(port));
            restart_required = true;
        }
        if let Some(mode) = &patch.network_mode {
            db.execute(
                "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![crate::store::SETTING_NETWORK_MODE, mode],
            )
            .map_err(internal)?;
            response.insert("network_mode".to_owned(), json!(mode));
            restart_required = true;
        }
        for (key, value, response_key) in [
            (
                crate::store::SETTING_QUEUE_MAX_WAITING,
                queue_max_waiting,
                "queue_max_waiting",
            ),
            (
                crate::store::SETTING_QUEUE_WAIT_TIMEOUT_MS,
                queue_wait_timeout_ms,
                "queue_wait_timeout_ms",
            ),
            (
                crate::store::SETTING_INFERENCE_TIMEOUT_MS,
                inference_timeout_ms,
                "inference_timeout_ms",
            ),
        ] {
            let Some(value) = value else { continue };
            match value {
                Some(number) => {
                    db.execute(
                        "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        params![key, number.to_string()],
                    )
                    .map_err(internal)?;
                }
                None => {
                    db.execute("DELETE FROM settings WHERE key=?1", params![key])
                        .map_err(internal)?;
                }
            }
            response.insert(response_key.to_owned(), json!(value));
        }
        if let Some(keep_alive) = keep_alive {
            match keep_alive {
                Some(keep_alive) => db.execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![crate::store::SETTING_KEEP_ALIVE_MS, keep_alive.as_ms().to_string()],
                ),
                None => db.execute(
                    "DELETE FROM settings WHERE key=?1",
                    params![crate::store::SETTING_KEEP_ALIVE_MS],
                ),
            }
            .map_err(internal)?;
        }
    }
    if let Some(keep_alive) = keep_alive {
        app.limits.write().map_err(internal)?.keep_alive_ms = keep_alive.map(|k| k.as_ms());
        response.insert(
            "keep_alive".to_owned(),
            crate::residency::default_keep_alive(&app).to_json(),
        );
    }
    // Applied live (no restart needed): the queue and inference timeout read
    // `app.limits` at request time.
    if patch.queue_max_waiting.is_some()
        || patch.queue_wait_timeout_ms.is_some()
        || patch.inference_timeout_ms.is_some()
    {
        let mut limits = app.limits.write().map_err(internal)?;
        if let Some(value) = queue_max_waiting {
            limits.queue_max_waiting = value.map(|v| v as usize);
        }
        if let Some(value) = queue_wait_timeout_ms {
            limits.queue_wait_timeout_ms = value;
        }
        if let Some(value) = inference_timeout_ms {
            limits.inference_timeout_ms = value;
        }
    }
    if models_dir.is_some() {
        // The newest choice wins over the one `--models-dir` made at the start. Ollama's models are
        // listed before this answers; a folder of loose files still needs a refresh.
        *app.models_dir.write().map_err(internal)? = None;
        let sync_app = app.clone();
        tokio::task::spawn_blocking(move || crate::ollama::sync_models_dir(&sync_app))
            .await
            .map_err(internal)?
            .map_err(internal)?;
    }
    response.insert("restart_required".to_owned(), json!(restart_required));
    Ok(Json(Value::Object(response)))
}

/// Build the CORS layer from the persisted `cors_allowed_origins` setting
/// (default `["*"]`). Applied at router construction time; a change via
/// `PATCH /v1/local/config` takes effect on the next server start.
fn cors_layer(origins: &[String]) -> CorsLayer {
    let allow_origin = if origins.iter().any(|origin| origin == "*") {
        AllowOrigin::any()
    } else {
        let parsed: Vec<axum::http::HeaderValue> = origins
            .iter()
            .filter_map(|origin| origin.parse().ok())
            .collect();
        AllowOrigin::list(parsed)
    };
    CorsLayer::new()
        .allow_origin(allow_origin)
        .allow_methods(tower_http::cors::Any)
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
        ])
}

/// The value `service.rs`/`server.rs` compare against so `start`/`status`
/// never mistake an unrelated program answering "200 OK" on the configured
/// port for this server (independent review L2): a `service` field identity
/// check, not just a successful status code.
pub const SERVICE_ID: &str = "stt-server";

/// Bumped whenever a client must change to keep working against this
/// server -- a breaking request/response shape change, a route removed, a
/// new required field, etc. Never bumped for additive, backward-compatible
/// changes (a new optional field, a new route). Clients read this from
/// `/health` (unauthenticated, so it's checkable before a token is even
/// available) and refuse or warn when it's lower than the level they
/// require; see `docs/client-contract.md` section 1.4.
pub const API_LEVEL: u32 = 1;

pub async fn health(State(app): State<Arc<App>>) -> Json<Value> {
    let network = app
        .network_state
        .read()
        .map(|state| state.to_json())
        .unwrap_or_else(|_| json!({"mode": app.network_mode.as_str(), "effective": "local"}));
    // `default_model`/`loaded_model` (the "openai-model-per-request" goal:
    // "the existing selected model becomes the default model ... /health and
    // /readiness report default_model and loaded_model"): best-effort, never
    // failing `/health` itself if the DB or lock is unavailable.
    let default_model = selected_id(&app).ok().flatten();
    let loaded_model = app
        .loaded
        .lock()
        .ok()
        .and_then(|loaded| loaded.as_ref().map(|active| active.id.clone()));
    Json(json!({
        "status": "ok",
        "service": SERVICE_ID,
        "version": env!("CARGO_PKG_VERSION"),
        "api_level": API_LEVEL,
        "network": network,
        "default_model": default_model,
        "loaded_model": loaded_model,
    }))
}

pub async fn readiness(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    authorize(&headers, &app, AccessLevel::User)?;
    let default_model = selected_id(&app)?;
    {
        let loaded = app.loaded.lock().map_err(internal)?;
        if let Some(active) = loaded.as_ref() {
            return Ok((
                StatusCode::OK,
                Json(json!({
                    "status":"ready",
                    "model":active.id,
                    "backend":active.diagnostic,
                    "default_model": default_model,
                    "loaded_model": active.id,
                })),
            ));
        }
    }
    // No model loaded yet -- either the previously selected model is still
    // loading in the background (see `app::open_app_at_full`/
    // `engine::spawn_tracked_load`), or nothing is selected at all. Health
    // (`/health`) is always `ok` regardless of which of these applies; only
    // readiness distinguishes them, so a client's health card can show
    // "starting up (loading <model>, 42s)" instead of a bare "not ready".
    let loading = app.loading.lock().map_err(internal)?;
    if let Some(status) = loading.as_ref() {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status":"not_ready",
                "reason":"loading model",
                "model": status.model_id,
                "elapsed_ms": status.elapsed_ms(),
                "default_model": default_model,
                "loaded_model": Value::Null,
            })),
        ));
    }
    Ok((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "status":"not_ready",
            "reason":"No selected model loaded",
            "default_model": default_model,
            "loaded_model": Value::Null,
        })),
    ))
}

/// `GET /v1/local/system`: OS/CPU/memory/GPU/process/server info for the
/// client's hardware/health card. See `crate::sysinfo` for field semantics
/// and what's omitted when unobtainable.
pub async fn system_info(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let snapshot = tokio::task::spawn_blocking(crate::sysinfo::probe)
        .await
        .map_err(internal)?;
    let server = crate::sysinfo::ServerSection {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        api_level: API_LEVEL,
        host: app.bind_host.clone(),
        port: app.bind_port,
        data_dir: app.data_dir.display().to_string(),
    };
    let mut body = crate::sysinfo::to_json(&snapshot, &server);
    body["catalog"] = app.catalog_info.to_json();
    Ok(Json(body))
}

pub async fn recommendations(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let mut models: Vec<_> = app
        .catalog
        .iter()
        .filter(|model| model.recommended)
        .collect();
    models.sort_by_key(|model| model.recommended_rank.unwrap_or(u32::MAX));
    let data = models
        .into_iter()
        .map(|model| {
            let installed = installed_file(&app, &model.slug)?;
            Ok(model_view(
                model,
                installed.and_then(|file| file.quant).as_deref(),
            ))
        })
        .collect::<ApiResult<Vec<_>>>()?;
    Ok(Json(json!({"object":"list", "data":data})))
}

/// The effective capability view (plus `catalog_mismatch`) for the currently
/// loaded model, if `id` names it; `None` otherwise (unloaded, or a different
/// model is loaded), letting the caller fall back to the catalog view.
fn effective_view_if_loaded(app: &App, id: &str) -> ApiResult<Option<Value>> {
    let loaded = app.loaded.lock().map_err(internal)?;
    Ok(loaded
        .as_ref()
        .filter(|active| active.id == id)
        .map(|active| {
            let mut view = active.caps.to_json();
            let model = app.catalog.iter().find(|model| model.slug == id);
            if let Some(model) = model {
                view["catalog_mismatch"] = json!(catalog_mismatch(model, &active.caps));
            }
            view
        }))
}

/// A quantization/precision token (`Q5_K_M`, `Q4_0`, `F16`, `F32`, `Q8_0`,
/// ...) is kept upper-case rather than title-cased when deriving a friendly
/// name from a filename: a leading `Q<digit>` (optionally followed by more
/// `_`-joined alphanumeric groups) or a bare `F16`/`F32`.
fn is_quant_token(word: &str) -> bool {
    let upper = word.to_ascii_uppercase();
    let mut chars = upper.chars();
    match chars.next() {
        Some('Q') => matches!(chars.next(), Some(c) if c.is_ascii_digit()),
        Some('F') => upper == "F16" || upper == "F32",
        _ => false,
    }
}

/// Derive a friendly display name for a drop-in (custom) model from its
/// underlying `.gguf` file name: strip the extension, split on `-`, `_` and
/// spaces, title-case each word, but keep known quantization tokens (e.g.
/// `Q5_K_M`, `Q4_0`, `F16`, `F32`, `Q8_0`) upper-case instead of
/// title-casing them.
pub fn friendly_model_name(filename: &str) -> String {
    let stem = filename.strip_suffix(".gguf").unwrap_or(filename);
    // Split on `-` and whitespace first, *not* `_`: a quant token like `Q5_K_M` is itself
    // `_`-joined, and splitting on `_` unconditionally would break it into `Q5`/`K`/`M` before
    // `is_quant_token` (which matches on the whole token) ever gets a chance to see it. Each
    // `-`/whitespace-delimited chunk is checked whole first; only a non-quant chunk is split
    // further on `_` into individual words.
    stem.split(|c: char| c == '-' || c.is_whitespace())
        .filter(|chunk| !chunk.is_empty())
        .flat_map(|chunk| {
            if is_quant_token(chunk) {
                vec![chunk.to_ascii_uppercase()]
            } else {
                chunk
                    .split('_')
                    .filter(|word| !word.is_empty())
                    .map(|word| {
                        let mut chars = word.chars();
                        match chars.next() {
                            Some(first) => {
                                first.to_uppercase().collect::<String>()
                                    + &chars.as_str().to_ascii_lowercase()
                            }
                            None => String::new(),
                        }
                    })
                    .collect::<Vec<_>>()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `name` field for an installed custom (drop-in) model: the user-set
/// `custom_name` if present, otherwise a friendly name derived from the
/// underlying file name (falling back to the model `id` if no file name is
/// on record).
fn custom_model_name(installed: &crate::store::InstalledFile) -> String {
    installed.custom_name.clone().unwrap_or_else(|| {
        installed
            .filename
            .as_deref()
            .map(friendly_model_name)
            .unwrap_or_else(|| installed.id.clone())
    })
}

/// Build the `/models/manage` view for an installed custom model (a
/// drop-in file whose header, not the catalog, is the source of its
/// metadata). See "Integration rules": `source`, `custom: true`, an
/// `evidence: "gguf_header"` capability view, `installable: false`, and
/// `recommended_rank: null`.
fn custom_model_view(installed: &crate::store::InstalledFile) -> Value {
    if installed.custom_role() == ModelRole::Language {
        return ollama_model_view(installed);
    }
    let claims = installed.custom_claims.clone().unwrap_or(Value::Null);
    let languages = installed.custom_languages.clone().unwrap_or_default();
    let multi_language = languages.len() > 1;
    let mut effective_capabilities = json!({
        "prompt": {"status": "unknown"},
        "temperature": {"status": "unknown"},
        "language_hint": {"status": if multi_language { "unknown" } else { "unsupported" }},
        "language_detect": {"status": "unknown"},
        "translation": {"status": "unknown"},
        "timestamp_granularity": {"status": "unknown"},
        "streaming": {"status": if claims["streaming"] == true { "unknown" } else { "unsupported" }},
        "response_formats": {"json": "supported", "text": "unsupported", "verbose_json": "unsupported", "srt": "unknown", "vtt": "unknown"},
    });
    crate::capabilities::add_unverified_engine_controls(&mut effective_capabilities);
    let mut view = json!({
        "id": installed.id,
        "name": custom_model_name(installed),
        "architecture": installed.custom_arch,
        "languages": languages,
        "source": installed.source,
        "custom": true,
        "evidence": "gguf_header",
        "model_capabilities": claims,
        "effective_capabilities": effective_capabilities,
        "downloaded": true,
        "installed_quant": installed.quant,
        "installable": false,
        "recommended_rank": Value::Null,
        "needs_verification": installed.needs_verification,
        "file_path": installed.path.to_string_lossy(),
    });
    registry::label_row(&mut view, ModelRole::Dictation, &installed.id);
    view
}

/// The `/models/manage` row of a language model in Ollama's folder. One this server cannot run has
/// an `unsupported_reason` and is in no list of callable models.
fn ollama_model_view(installed: &crate::store::InstalledFile) -> Value {
    let mut view = json!({
        "id": installed.id,
        "name": custom_model_name(installed),
        "architecture": installed.custom_arch,
        "languages": [],
        "source": installed.source,
        "custom": true,
        "evidence": "gguf_header",
        "effective_capabilities": language_capabilities(),
        "context_length": installed.context_length(),
        "unsupported_reason": installed.unsupported_reason(),
        "downloaded": true,
        "installed_quant": installed.quant,
        "default_quant": installed.quant,
        "files": [{
            "filename": installed.filename,
            "quant": installed.quant,
            "size_bytes": installed.size_bytes,
            "sha256": installed.sha256,
        }],
        "installable": false,
        "recommended_rank": Value::Null,
        "needs_verification": installed.needs_verification,
        "file_path": installed.path.to_string_lossy(),
    });
    registry::label_row(&mut view, ModelRole::Language, &installed.id);
    view
}

/// Custom (non-catalog) installed models: rows with `custom_arch` set, i.e.
/// registered by `/models/manage/refresh` from a GGUF header probe rather
/// than a catalog match.
fn installed_custom_models(app: &App) -> ApiResult<Vec<crate::store::InstalledFile>> {
    Ok(all_installed(app)?
        .into_iter()
        .filter(|row| row.is_custom())
        .collect())
}

/// Every `/models/manage` row: the catalog's models with their installed state, then the
/// registered custom (drop-in) models. Shared by `GET /models/manage` and `GET /v1/registry`.
fn manage_rows(app: &App) -> ApiResult<Vec<Value>> {
    let default_id = selected_id(app)?;
    let mut data = app
        .catalog
        .iter()
        .map(|model| {
            let installed = installed_file(app, &model.slug)?;
            let mut view = model_view(
                model,
                installed
                    .as_ref()
                    .and_then(|file| file.quant.clone())
                    .as_deref(),
            );
            if let Some(installed) = &installed {
                view["source"] = json!(installed.source);
                view["needs_verification"] = json!(installed.needs_verification);
            }
            if let Some(effective) = effective_view_if_loaded(app, &model.slug)? {
                view["effective_capabilities"] = effective;
            }
            view["default"] = json!(default_id.as_deref() == Some(model.slug.as_str()));
            Ok(view)
        })
        .collect::<ApiResult<Vec<_>>>()?;
    for custom in installed_custom_models(app)? {
        let is_default = default_id.as_deref() == Some(custom.id.as_str());
        let mut view = custom_model_view(&custom);
        view["default"] = json!(is_default);
        data.push(view);
    }
    Ok(data)
}

pub async fn local_models(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let mut body = json!({"object":"list", "data": manage_rows(&app)?});
    app.catalog_info.stamp(&mut body);
    Ok(Json(body))
}

/// `GET /v1/registry`: every model this server serves, in the shared model-registry shape
/// (`ModelEntry` and `ModelState`, see `crate::registry`): the speech models of `/models/manage`
/// and the two compiled into the server.
pub async fn registry_models(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let rows = manage_rows(&app)?;
    let resident = crate::residency::snapshot(&app);
    Ok(Json(registry::document(
        &rows,
        &resident,
        &app.catalog_info,
    )))
}

/// The capability view for a callable (downloaded+verified) model, for the
/// OpenAI-shaped list: the live `EffectiveCaps` view if this process has ever
/// loaded it (`App::live_caps`, refreshed every time it loads), falling back
/// to the catalog's static best answer otherwise. Custom (drop-in) models
/// have no catalog entry, so they fall back to their own unknown-by-default
/// view (`custom_model_view`'s `effective_capabilities`) when never loaded.
fn callable_capabilities(app: &App, id: &str, catalog_fallback: Option<Value>) -> ApiResult<Value> {
    if let Some(cached) = app.live_caps.lock().map_err(internal)?.get(id) {
        return Ok(cached.to_json());
    }
    Ok(catalog_fallback.unwrap_or_else(|| {
        let mut unknown = json!({
            "prompt": {"status": "unknown"},
            "temperature": {"status": "unknown"},
            "language_hint": {"status": "unknown"},
            "language_detect": {"status": "unknown"},
            "translation": {"status": "unknown"},
            "timestamp_granularity": {"status": "unknown"},
            "streaming": {"status": "unsupported"},
            "response_formats": {"json": "supported", "text": "unsupported", "verbose_json": "unsupported", "srt": "unknown", "vtt": "unknown"},
        });
        crate::capabilities::add_unverified_engine_controls(&mut unknown);
        unknown
    }))
}

/// One `GET /v1/models`/`GET /v1/models/{id}` entry for a callable
/// (downloaded, verified) model: OpenAI's `{id, object, owned_by}` shape plus
/// this server's extension fields `default`, `capabilities`, `languages`, and
/// `language_detect`. See `docs/client-contract.md`.
///
/// `languages` and `language_detect` are derived from the same `capabilities`
/// view above (so they agree with it): the live `EffectiveCaps` for this
/// model if this process has ever loaded it (`language_hint.languages` --
/// `ControlCapability::to_json` flattens its `extra` map into the control's
/// own object -- and `language_detect.status == "supported"`), falling back
/// to the catalog's static claim, or, for a custom/drop-in model with no
/// catalog entry, its own GGUF-header-derived languages and `lang_detect`
/// claim.
fn openai_model_entry(app: &App, id: &str, default_id: Option<&str>) -> ApiResult<Value> {
    let catalog_model = catalog_model(app, id).ok();
    let custom = match catalog_model {
        Some(_) => None,
        None => installed_file(app, id)?,
    };
    let role = catalog_model.map_or_else(
        || {
            custom
                .as_ref()
                .map_or(ModelRole::Dictation, |file| file.custom_role())
        },
        |model| model.role,
    );
    let catalog_fallback = catalog_model
        .map(capability_matrix)
        .or_else(|| (role == ModelRole::Language).then(language_capabilities));
    let capabilities = callable_capabilities(app, id, catalog_fallback)?;

    let name = if let Some(model) = catalog_model {
        model.name.clone()
    } else {
        let installed = installed_file(app, id)?;
        installed
            .as_ref()
            .map(custom_model_name)
            .unwrap_or_else(|| id.to_string())
    };

    let languages_from_capabilities = capabilities["language_hint"]["languages"]
        .as_array()
        .cloned();
    let language_detect_from_capabilities = match &capabilities["language_detect"]["status"] {
        Value::String(status) if status != "unknown" => Some(status == "supported"),
        _ => None,
    };

    let (languages, language_detect) = if let (Some(languages), Some(language_detect)) = (
        languages_from_capabilities,
        language_detect_from_capabilities,
    ) {
        (json!(languages), json!(language_detect))
    } else if let Some(model) = catalog_model {
        (
            json!(model.languages),
            json!(model.capabilities.lang_detect),
        )
    } else {
        let installed = installed_file(app, id)?;
        let languages = installed
            .as_ref()
            .and_then(|file| file.custom_languages.clone())
            .unwrap_or_default();
        let language_detect = installed
            .as_ref()
            .and_then(|file| file.custom_claims.as_ref())
            .and_then(|claims| claims.get("lang_detect"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        (json!(languages), json!(language_detect))
    };

    let mut entry = json!({
        "id": id,
        "object": "model",
        "owned_by": "local",
        "name": name,
        "default": Some(id) == default_id,
        "capabilities": capabilities,
        "languages": languages,
        "language_detect": language_detect,
    });
    if let Some(model) = catalog_model {
        add_catalog_text(&mut entry, model);
    }
    if let Some(length) = custom.as_ref().and_then(|file| file.context_length()) {
        entry["context_length"] = json!(length);
    }
    registry::label_row(&mut entry, role, id);
    Ok(entry)
}

/// Every callable model id: downloaded and verified catalog models plus
/// registered custom (drop-in) models. A `needs_verification` model is never
/// callable and never listed here (matches the 409 a request for it gets).
fn callable_model_ids(app: &App) -> ApiResult<Vec<String>> {
    let mut ids = Vec::new();
    for model in &app.catalog {
        if let Some(installed) = installed_file(app, &model.slug)? {
            if !installed.needs_verification {
                ids.push(model.slug.clone());
            }
        }
    }
    for custom in installed_custom_models(app)? {
        if !custom.needs_verification && custom.unsupported_reason().is_none() {
            ids.push(custom.id);
        }
    }
    Ok(ids)
}

pub async fn openai_models(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let default_id = selected_id(&app)?;
    let data = callable_model_ids(&app)?
        .into_iter()
        .map(|id| openai_model_entry(&app, &id, default_id.as_deref()))
        .collect::<ApiResult<Vec<_>>>()?;
    Ok(Json(json!({"object":"list", "data":data})))
}

/// `GET /v1/models/{id}`: one callable model, 404 `model_not_installed` if
/// `id` is unknown, not downloaded, or still `needs_verification`.
pub async fn openai_model_by_id(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    if !callable_model_ids(&app)?
        .iter()
        .any(|candidate| candidate == &id)
    {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "model_not_installed",
            "This model is not installed",
        ));
    }
    let default_id = selected_id(&app)?;
    Ok(Json(openai_model_entry(&app, &id, default_id.as_deref())?))
}

/// The role of a catalog model or an installed custom one; `None` when `id` is neither.
pub(crate) fn model_role(app: &App, id: &str) -> ApiResult<Option<ModelRole>> {
    Ok(match catalog_model(app, id) {
        Ok(model) => Some(model.role),
        Err(_) => installed_file(app, id)?.map(|file| file.custom_role()),
    })
}

/// A language model serves chat completions only and an embedding model embeddings only: the
/// dictation routes refuse both.
pub(crate) fn require_dictation_model(app: &App, id: &str) -> ApiResult<()> {
    let message = match model_role(app, id)? {
        Some(ModelRole::Language) => {
            "This is a language model; it serves /v1/chat/completions, not speech-to-text"
        }
        Some(ModelRole::Embeddings) => {
            "This is an embedding model; it serves /v1/embeddings, not speech-to-text"
        }
        _ => return Ok(()),
    };
    Err(ApiError::new(
        StatusCode::BAD_REQUEST,
        "model_not_speech",
        message,
    ))
}

/// True when `id` is either a known catalog model, or an installed custom
/// (drop-in) model registered by refresh. Used where an endpoint must accept
/// any installed model regardless of source (select/load/remove).
fn known_or_installed(app: &App, id: &str) -> ApiResult<()> {
    if catalog_model(app, id).is_ok() {
        return Ok(());
    }
    if installed_file(app, id)?.is_some() {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        "model_not_found",
        "Unknown model ID",
    ))
}

pub async fn selected_model(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let Some(id) = selected_id(&app)? else {
        return Ok(Json(json!({"model":null, "effective_capabilities":null})));
    };
    let model = catalog_model(&app, &id)?;
    let diagnostic = {
        let loaded = app.loaded.lock().map_err(internal)?;
        loaded
            .as_ref()
            .filter(|active| active.id == id)
            .map(|active| active.diagnostic.clone())
    };
    let effective_capabilities = match effective_view_if_loaded(&app, &id)? {
        Some(effective) => effective,
        None => capability_matrix(model),
    };
    Ok(Json(json!({
        "model":id,
        "effective_capabilities":effective_capabilities,
        "backend":diagnostic
    })))
}

/// How long `deselect_model` waits for an in-flight transcription to finish
/// before giving up with `model_in_use`.
const DESELECT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn deselect_model(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let _selection = app.selection.lock().await;
    let _inference = wait_for_idle_inference(&app).await?;
    {
        let db = app.db.lock().map_err(internal)?;
        db.execute("DELETE FROM settings WHERE key='selected_model'", [])
            .map_err(internal)?;
    }
    *app.loaded.lock().map_err(internal)? = None;
    Ok(Json(json!({"model":null,"loaded":false})))
}

/// `POST /models/manage/unload`: free the loaded model's memory but keep the
/// saved default, unlike `DELETE /models/manage/default`. The next request
/// that needs the model loads it again on demand (section 4.3 of the client
/// contract), so a client that wants the memory back for a while can unload
/// without forgetting which model is the default.
pub async fn unload_model(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let _selection = app.selection.lock().await;
    let _inference = wait_for_idle_inference(&app).await?;
    *app.loaded.lock().map_err(internal)? = None;
    Ok(Json(json!({"unloaded":true,"loaded":false})))
}

/// Take the inference permit so nothing is running while the loaded model is
/// dropped, giving up with `model_in_use` after `DESELECT_WAIT_TIMEOUT`.
async fn wait_for_idle_inference(app: &App) -> ApiResult<crate::queue::InferencePermit> {
    tokio::time::timeout(DESELECT_WAIT_TIMEOUT, app.inference.acquire_unbounded())
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::CONFLICT,
                "model_in_use",
                "Inference did not finish before the unload timeout",
            )
        })?
        .map_err(queue_api_error)
}

pub async fn select_model(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    // The selection lock only serializes concurrent selections; it is never
    // held across the (possibly slow) model load, and the inference permit
    // is never taken here at all. The old model, still referenced by
    // `app.loaded`, keeps serving in-flight and newly queued transcriptions
    // while the new one loads in a blocking thread. Only the brief swap of
    // `app.loaded` below is exclusive, so dictation is never blocked for the
    // duration of a model load. Note: while both are resident (between the
    // new model finishing its load and the swap), memory usage is briefly
    // the sum of both models -- acceptable per README.
    let _selection = app.selection.lock().await;
    // A background load already in progress (currently only the startup
    // reload kicked off by `open_app_at_full` -- see `engine::
    // spawn_tracked_load`) is rejected outright rather than queued: the
    // simplest sane behaviour, and consistent with "a request uses the model
    // it entered the queue with" -- there is no in-progress request here to
    // preserve, just an unfinished load with no cancellation support. The
    // client is expected to poll `/readiness` and retry once it clears.
    if let Some(status) = app.loading.lock().map_err(internal)?.as_ref() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "model_loading",
            "Another model is still loading; retry once it finishes",
        )
        .with_details(json!({"model": status.model_id, "elapsed_ms": status.elapsed_ms()})));
    }
    known_or_installed(&app, &id)?;
    require_dictation_model(&app, &id)?;
    let installed = installed_file(&app, &id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "model_not_installed",
            "Install the model first",
        )
    })?;
    if installed.needs_verification {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "needs_verification",
            "This model needs verification before selecting; run verify, or refresh for a drop-in model",
        ));
    }
    let path = installed.path.clone();
    let preference = backend_preference(&app)?;
    let loader_id = id.clone();
    // Load off the async runtime, then swap the whole `LoadedModel` in one
    // lock (the same shape as `engine::load_and_swap`, tested generically
    // there with a fake loader). The old model is never locked out and keeps
    // serving until this swap.
    let (model, diagnostic) = tokio::task::spawn_blocking(move || load_engine(&path, &preference))
        .await
        .map_err(internal)?
        .map_err(|error| ApiError::new(StatusCode::CONFLICT, "model_load_failed", error))?;
    {
        let db = app.db.lock().map_err(internal)?;
        db.execute(
            "INSERT INTO settings(key,value) VALUES('selected_model',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![id],
        )
        .map_err(internal)?;
    }
    app.live_caps
        .lock()
        .map_err(internal)?
        .insert(loader_id.clone(), crate::engine::caps_for(&model));
    *app.loaded.lock().map_err(internal)? =
        Some(LoadedModel::new(loader_id, model, diagnostic.clone()));
    Ok(Json(json!({"model":id,"backend":diagnostic})))
}

pub async fn remove_model(
    State(app): State<Arc<App>>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let _selection = app.selection.lock().await;
    known_or_installed(&app, &id)?;
    {
        let db = app.db.lock().map_err(internal)?;
        let active: i64 = db
            .query_row(
                "SELECT count(*) FROM operations WHERE model_id=?1 AND state IN ('queued','running')",
                params![id],
                |row| row.get(0),
            )
            .map_err(internal)?;
        if active > 0 {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "operation_conflict",
                "Model has an active operation",
            ));
        }
    }
    let language_loaded = app
        .language
        .lock()
        .map_err(internal)?
        .as_ref()
        .is_some_and(|language| language.id == id);
    if language_loaded || selected_id(&app)?.as_deref() == Some(id.as_str()) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "model_in_use",
            "The selected model cannot be removed",
        ));
    }
    let installed = installed_file(&app, &id)?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "model_not_installed",
            "Model is not installed",
        )
    })?;
    if installed.source == SOURCE_OLLAMA {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "model_owned_by_ollama",
            "This model belongs to Ollama; remove it there with `ollama rm`",
        ));
    }
    // A `user_folder` (drop-in) model is unregistered only; its file lives
    // outside the managed store by design and is never touched.
    if installed.is_in_place() {
        let db = app.db.lock().map_err(internal)?;
        db.execute("DELETE FROM installed WHERE id=?1", params![id])
            .map_err(internal)?;
        return Ok(Json(
            json!({"model":id,"removed":true,"file_deleted":false}),
        ));
    }
    let path = installed.path.clone();
    // A downloaded or imported file lives in the shared models folder (or, before 0.3.9, the
    // data folder); the server wrote it and may remove it. Never one in Ollama's folder.
    let canonical = std::fs::canonicalize(&path).map_err(internal)?;
    let in_other_programs_folder = crate::ollama::find()
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .is_some_and(|dir| canonical.starts_with(dir))
        || canonical
            .parent()
            .is_some_and(crate::store::managed_by_another_program);
    if in_other_programs_folder {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "unowned_model_path",
            "Refusing to remove a file outside the model store",
        ));
    }
    let stage = app
        .data_dir
        .join("staging")
        .join(format!("{}.deleting", Uuid::new_v4()));
    tokio::fs::rename(&path, &stage).await.map_err(internal)?;
    let removed = {
        let db = app.db.lock().map_err(internal)?;
        db.execute("DELETE FROM installed WHERE id=?1", params![id])
    };
    if let Err(error) = removed {
        let _ = tokio::fs::rename(&stage, &path).await;
        return Err(internal(error));
    }
    tokio::fs::remove_file(&stage).await.map_err(internal)?;
    Ok(Json(json!({"model":id,"removed":true,"file_deleted":true})))
}

/// The multipart fields both `/v1/audio/transcriptions` and
/// `/v1/audio/translations` accept, already validated for shape (duplicates,
/// unknown fields) but not yet planned against a model's capabilities.
struct TranscriptionFields {
    file: Vec<u8>,
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    boost: Vec<String>,
    boost_weight: Option<f32>,
    temperature: Option<f32>,
    response_format: Option<String>,
    timestamp_granularities: Vec<String>,
    target_language: Option<String>,
    priority: crate::queue::Priority,
    keep_alive: Option<crate::residency::KeepAlive>,
}

fn invalid_multipart(error: impl std::fmt::Display) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_multipart",
        error.to_string(),
    )
}

fn duplicate_field(name: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "duplicate_field", name.to_string())
}

/// Parse and validate the shared multipart shape. Field-order rule: unknown
/// fields are rejected as they're seen (422 `unsupported_capability`) before
/// any capability-aware planning happens; a duplicate of a non-repeatable
/// field is rejected immediately as 400 `duplicate_field`.
/// `timestamp_granularities` / `timestamp_granularities[]` and `boost` /
/// `boost[]` (one word each; an extension) are the repeatable fields. `target_language` (an extension to OpenAI) is accepted
/// on translations only; on transcriptions it is an unknown field.
/// `priority` (another extension) is accepted on both.
async fn parse_transcription_multipart(
    mut multipart: Multipart,
    endpoint: Endpoint,
) -> ApiResult<TranscriptionFields> {
    let mut file: Option<Vec<u8>> = None;
    let mut model: Option<String> = None;
    let mut language: Option<String> = None;
    let mut prompt: Option<String> = None;
    let mut boost: Vec<String> = Vec::new();
    let mut boost_weight_raw: Option<String> = None;
    let mut temperature_raw: Option<String> = None;
    let mut response_format: Option<String> = None;
    let mut timestamp_granularities: Vec<String> = Vec::new();
    let mut target_language: Option<String> = None;
    let mut priority_raw: Option<String> = None;
    let mut keep_alive: Option<crate::residency::KeepAlive> = None;

    while let Some(field) = multipart.next_field().await.map_err(invalid_multipart)? {
        let name = field.name().unwrap_or("").to_owned();
        match name.as_str() {
            "file" => {
                if file.is_some() {
                    return Err(duplicate_field("file"));
                }
                file = Some(field.bytes().await.map_err(invalid_multipart)?.to_vec());
            }
            "model" => {
                if model.is_some() {
                    return Err(duplicate_field("model"));
                }
                model = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "language" => {
                if language.is_some() {
                    return Err(duplicate_field("language"));
                }
                language = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "prompt" => {
                if prompt.is_some() {
                    return Err(duplicate_field("prompt"));
                }
                prompt = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "boost" | "boost[]" => {
                boost.push(field.text().await.map_err(invalid_multipart)?);
            }
            "boost_weight" => {
                if boost_weight_raw.is_some() {
                    return Err(duplicate_field("boost_weight"));
                }
                boost_weight_raw = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "temperature" => {
                if temperature_raw.is_some() {
                    return Err(duplicate_field("temperature"));
                }
                temperature_raw = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "response_format" => {
                if response_format.is_some() {
                    return Err(duplicate_field("response_format"));
                }
                response_format = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "timestamp_granularities" | "timestamp_granularities[]" => {
                timestamp_granularities.push(field.text().await.map_err(invalid_multipart)?);
            }
            "target_language" if endpoint == Endpoint::Translations => {
                if target_language.is_some() {
                    return Err(duplicate_field("target_language"));
                }
                target_language = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "priority" => {
                if priority_raw.is_some() {
                    return Err(duplicate_field("priority"));
                }
                priority_raw = Some(field.text().await.map_err(invalid_multipart)?);
            }
            "keep_alive" => {
                if keep_alive.is_some() {
                    return Err(duplicate_field("keep_alive"));
                }
                let raw = field.text().await.map_err(invalid_multipart)?;
                keep_alive = Some(crate::residency::KeepAlive::parse_text(&raw).map_err(
                    |reason| ApiError::new(StatusCode::BAD_REQUEST, "invalid_keep_alive", reason),
                )?);
            }
            other => {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "unsupported_capability",
                    format!("Field {other} is not supported"),
                ));
            }
        }
    }

    let file = file.ok_or_else(|| {
        ApiError::new(StatusCode::BAD_REQUEST, "missing_file", "file is required")
    })?;
    // A request with no `model` field at all is treated as `model=default`:
    // OpenAI-compatible clients generally send it, but this server's own SDK
    // client often omits it, and `default` already means "whichever model is
    // currently selected" everywhere else `model` is accepted.
    let model = model.unwrap_or_else(|| "default".to_owned());
    let temperature = match temperature_raw {
        Some(raw) => Some(raw.parse::<f32>().map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_temperature",
                "temperature must be a number",
            )
        })?),
        None => None,
    };
    let boost_weight = match boost_weight_raw {
        Some(raw) => Some(raw.trim().parse::<f32>().map_err(|_| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_boost",
                "boost_weight must be a number",
            )
        })?),
        None => None,
    };
    let priority = match priority_raw.as_deref() {
        None => crate::queue::Priority::default(),
        Some(raw) => crate::queue::Priority::parse(raw).ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_priority",
                "priority must be \"normal\" or \"interactive\"",
            )
        })?,
    };

    Ok(TranscriptionFields {
        file,
        model,
        language,
        prompt,
        boost,
        boost_weight,
        temperature,
        response_format,
        timestamp_granularities,
        target_language,
        priority,
        keep_alive,
    })
}

fn formatted_into_response(formatted: Formatted) -> Response {
    match formatted {
        Formatted::Json(value) => Json(value).into_response(),
        Formatted::PlainText(text) => (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            text,
        )
            .into_response(),
    }
}

/// Resolve `id` to an installed, verified model, or the specific errors a
/// per-request model choice can hit (see the "openai-model-per-request"
/// goal): 404 `model_not_installed` for an unknown or not-downloaded id, 409
/// `needs_verification` for one that is downloaded but not yet verified.
/// Never triggers a download or any other side effect.
pub(crate) fn require_installed_verified(
    app: &App,
    id: &str,
) -> ApiResult<crate::store::InstalledFile> {
    match installed_file(app, id)? {
        Some(file) if file.unsupported_reason().is_some() => Err(ApiError::new(
            StatusCode::CONFLICT,
            "model_unsupported",
            format!(
                "This model cannot run here: {}",
                file.unsupported_reason().unwrap_or_default()
            ),
        )),
        Some(file) if !file.needs_verification => Ok(file),
        Some(_) => Err(ApiError::new(
            StatusCode::CONFLICT,
            "needs_verification",
            "This model needs verification before it can serve requests; run verify, or refresh for a drop-in model",
        )),
        None => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "model_not_installed",
            "This model is not installed",
        )),
    }
}

/// Resolve the `model` multipart field to the model id this request must run
/// against: `"default"` (or, per convention, an omitted field -- see
/// `parse_transcription_multipart`) resolves to the default model, anything
/// else names that model directly. When `"default"` has nothing configured
/// yet, preserves the original distinction between "the default is still
/// loading at startup" (503 `model_loading`) and "nothing is default at all"
/// (503 `server_not_ready`) -- this is about the *startup* reload, not a
/// per-request swap, so it is checked once, up front, without touching the
/// queue.
pub(crate) fn resolve_requested_model(app: &App, requested: &str) -> ApiResult<String> {
    if requested != "default" {
        return Ok(requested.to_owned());
    }
    if let Some(id) = selected_id(app)? {
        return Ok(id);
    }
    if let Ok(loading) = app.loading.lock() {
        if let Some(status) = loading.as_ref() {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "model_loading",
                "The selected model is still loading",
            )
            .with_details(json!({"model": status.model_id, "elapsed_ms": status.elapsed_ms()})));
        }
    }
    let mut error = ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "server_not_ready",
        "No model loaded",
    );
    if let Ok(Some(operation_id)) = crate::operations::active_operation_id(app) {
        error = error.with_details(json!({"operation_id": operation_id}));
    }
    Err(error)
}

/// The API error for a caller that could not get a turn in the inference queue.
pub(crate) fn queue_api_error(error: crate::queue::QueueError) -> ApiError {
    match error {
        crate::queue::QueueError::Full => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "queue_full",
            "Too many transcriptions are already waiting",
        ),
        crate::queue::QueueError::Timeout => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "queue_timeout",
            "Timed out waiting for a turn in the inference queue",
        ),
        crate::queue::QueueError::StreamActive => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "engine_busy",
            "A live stream is using the requested model",
        )
        .with_details(json!({"reason": "stream_active"})),
    }
}

/// How often `bind_or_swap_model` polls while waiting out a background load
/// for the same model it needs (see the loop's comment below).
const MODEL_SWAP_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Called once this request holds the sole inference permit: make `target`
/// the loaded model, swapping it in if some other model (or nothing) is
/// loaded, then return a clone of the handle, id, backend diagnostic and
/// effective capabilities to run against. Never runs two loads at once and
/// never swaps mid-request -- the permit this request holds is the same one
/// a running inference holds, so nothing else can be mid-run while this
/// function is loading or swapping.
///
/// If a background load already in progress (currently only the startup
/// reload -- see `engine::spawn_tracked_load`) targets this exact model, this
/// waits for it instead of loading a second copy, bounded by
/// `wait_timeout` (the same `queue_wait_timeout_ms` setting the queue itself
/// honours) -- only once that is exceeded does this give up with 503
/// `model_loading`. A load this function starts itself is a plain blocking
/// call with no such wait: it either finishes or fails outright.
pub(crate) async fn bind_or_swap_model(
    app: &App,
    target: &str,
    wait_timeout: Option<Duration>,
) -> ApiResult<(
    transcribe_cpp::Model,
    String,
    BackendDiagnostic,
    EffectiveCaps,
)> {
    require_dictation_model(app, target)?;
    let mut waited = Duration::ZERO;
    loop {
        {
            let active = app.loaded.lock().map_err(internal)?;
            if let Some(loaded) = active.as_ref() {
                if loaded.id == target {
                    crate::residency::touch(app, target, crate::residency::Role::Speech, None);
                    return Ok((
                        loaded.model.clone(),
                        loaded.id.clone(),
                        loaded.diagnostic.clone(),
                        loaded.caps.clone(),
                    ));
                }
            }
        }
        let loading_same_target = app
            .loading
            .lock()
            .map_err(internal)?
            .as_ref()
            .map(|status| status.model_id == target)
            .unwrap_or(false);
        if loading_same_target {
            if let Some(timeout) = wait_timeout {
                if waited >= timeout {
                    return Err(ApiError::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "model_loading",
                        "The requested model is still loading",
                    )
                    .with_details(json!({"model": target})));
                }
            }
            tokio::time::sleep(MODEL_SWAP_POLL_INTERVAL).await;
            waited += MODEL_SWAP_POLL_INTERVAL;
            continue;
        }
        // Nothing is already loading this exact model: load it ourselves.
        // Re-check installed/verified here too -- cheap, and closes the race
        // where a model was removed or started verification between the
        // pre-queue check and this request's turn.
        let installed = require_installed_verified(app, target)?;
        let path = installed.path.clone();
        let preference = backend_preference(app)?;
        // Lets go of the least recently used model that is not pinned when memory is short, or
        // refuses with the reason.
        crate::residency::make_room(app, target, crate::residency::Role::Speech)?;
        let target_owned = target.to_owned();
        let load_result = tokio::task::spawn_blocking(move || load_engine(&path, &preference))
            .await
            .map_err(internal)?;
        match load_result {
            Ok((model, diagnostic)) => {
                let caps = crate::engine::caps_for(&model);
                app.live_caps
                    .lock()
                    .map_err(internal)?
                    .insert(target_owned.clone(), caps);
                *app.loaded.lock().map_err(internal)? =
                    Some(LoadedModel::new(target_owned, model, diagnostic));
                // Loop back around to read it out of `app.loaded` uniformly.
            }
            Err(error) => {
                // The previous model, if any, was never touched -- only this
                // request fails.
                return Err(
                    ApiError::new(StatusCode::CONFLICT, "model_load_failed", error)
                        .with_details(json!({"model": target})),
                );
            }
        }
    }
}

/// The shared pipeline behind `/v1/audio/transcriptions` and
/// `/v1/audio/translations`: parse -> decode -> resolve the requested model
/// -> queue -> bind/swap the loaded model -> plan -> run -> format. See
/// `parity-design.md` "Handler" and the "openai-model-per-request" goal.
async fn transcribe_or_translate(
    app: Arc<App>,
    headers: HeaderMap,
    multipart: Multipart,
    endpoint: Endpoint,
) -> ApiResult<Response> {
    authorize(&headers, &app, AccessLevel::User)?;
    let fields = parse_transcription_multipart(multipart, endpoint).await?;

    // Decode/validate happens before joining the queue; only the actual
    // inference run below waits for a turn.
    let pcm = decode_wav(&fields.file)?;
    let samples = pcm.len();
    let audio_ms = (pcm.len() as u64 * 1000) / 16_000;

    // Resolve which model this request wants (never a download, never a
    // load yet) and confirm it is callable before this request ever joins
    // the queue.
    let target = resolve_requested_model(&app, &fields.model)?;
    require_installed_verified(&app, &target)?;

    // Read live: a value set (or cleared) via `PATCH /v1/local/config`, or a
    // CLI override supplied at process start, applies to this request
    // without a restart. Defaults are unbounded/no-timeout.
    let limits = *app.limits.read().map_err(internal)?;
    let wait_timeout = limits.queue_wait_timeout_ms.map(Duration::from_millis);
    let (permit, queue_wait_ms) = app
        .inference
        .acquire_for_model(
            &target,
            fields.priority,
            limits.queue_max_waiting,
            wait_timeout,
        )
        .await
        .map_err(queue_api_error)?;

    // Now that this request holds the sole inference permit, make sure the
    // model it asked for is the one loaded -- swapping if needed. This is
    // the only place a swap happens: never before a request has its turn,
    // never while another request is mid-run (the permit rules that out).
    let (model, active_id, backend, caps) = bind_or_swap_model(&app, &target, wait_timeout).await?;
    // The model stays while this request runs; its keep-alive counts from the end. The dictation
    // model is pinned and ignores it.
    let _in_use = crate::residency::UseGuard::new(
        &app,
        &active_id,
        crate::residency::Role::Speech,
        fields.keep_alive,
    );

    let parsed = ParsedRequest {
        language: fields.language,
        prompt: fields.prompt,
        boost: fields.boost,
        boost_weight: fields.boost_weight,
        temperature: fields.temperature,
        response_format: fields.response_format,
        timestamp_granularities: fields.timestamp_granularities,
        target_language: fields.target_language,
    };
    let tokenizer_model = model.clone();
    let tokenize = move |text: &str| -> Option<usize> {
        tokenizer_model
            .tokenize(text)
            .ok()
            .map(|tokens| tokens.len())
    };
    let plan = build_plan(&parsed, &caps, endpoint, Some(&tokenize))?;

    let cancellation = CancelToken::new();
    let _cancel_on_disconnect = CancelWhenDropped(cancellation.clone());
    let run_options = plan.to_run_options();
    // Bug 1: only a *defaulted* verbose_json segment-timestamp choice may be
    // silently downgraded when the engine rejects it — never an explicit
    // `timestamp_granularities` request. Decided once, up front, from the
    // plan alone (the pure `should_retry_without_timestamps`); actually
    // exercised below only if the run comes back `Unsupported`.
    let retry_eligible = crate::run_plan::should_retry_without_timestamps(
        plan.response_format,
        plan.timestamps,
        plan.timestamps_explicit,
        "engine_unsupported",
    );
    let inference_started = Instant::now();
    let worker = tokio::task::spawn_blocking(
        move || -> transcribe_cpp::Result<(transcribe_cpp::Transcript, bool)> {
            let _permit = permit;
            let mut session = model.session()?;
            session.set_cancel_token(&cancellation);
            match session.run(&pcm, &run_options) {
                Err(transcribe_cpp::Error::Unsupported(message)) if retry_eligible => {
                    // Retry once, in the same queue slot (no re-queue): same
                    // model, same session/permit hold, `TimestampKind::None`
                    // in place of the rejected default.
                    let mut retry_options = run_options.clone();
                    retry_options.timestamps = transcribe_cpp::TimestampKind::None;
                    let mut retry_session = match model.session() {
                        Ok(s) => s,
                        Err(_) => return Err(transcribe_cpp::Error::Unsupported(message)),
                    };
                    retry_session.set_cancel_token(&cancellation);
                    match retry_session.run(&pcm, &retry_options) {
                        Ok(transcript) => Ok((transcript, true)),
                        Err(_) => Err(transcribe_cpp::Error::Unsupported(message)),
                    }
                }
                Ok(transcript) => Ok((transcript, false)),
                Err(other) => Err(other),
            }
        },
    );
    let run_result: transcribe_cpp::Result<(transcribe_cpp::Transcript, bool)> =
        match limits.inference_timeout_ms {
            Some(timeout_ms) => tokio::time::timeout(Duration::from_millis(timeout_ms), worker)
                .await
                .map_err(|_| {
                    ApiError::new(
                        StatusCode::GATEWAY_TIMEOUT,
                        "inference_timeout",
                        format!("Inference exceeded the {timeout_ms}ms limit"),
                    )
                })?
                .map_err(internal)?,
            None => worker.await.map_err(internal)?,
        };
    let inference_ms = inference_started.elapsed().as_millis() as u64;

    let mut timestamps_unavailable = false;
    let run_result: transcribe_cpp::Result<transcribe_cpp::Transcript> = match run_result {
        Ok((transcript, retried)) => {
            timestamps_unavailable = retried;
            Ok(transcript)
        }
        Err(error) => Err(error),
    };

    let (transcript, truncated) = match classify_run_result(run_result) {
        RunOutcome::Success(transcript) => (transcript, false),
        RunOutcome::Truncated(transcript) => (transcript, true),
        RunOutcome::Failed(error) => return Err(error),
    };

    if timestamps_unavailable {
        // Bug 1: the engine has now demonstrably rejected this loaded
        // model's own advertised timestamp granularity. Update the cached
        // effective caps under the same brief lock that guards `App::loaded`
        // so later requests against this same loaded model stop being told
        // `timestamp_granularity` is supported.
        if let Ok(mut active) = app.loaded.lock() {
            if let Some(loaded) = active.as_mut() {
                if loaded.id == active_id {
                    loaded.caps.mark_timestamp_granularity_rejected();
                }
            }
        }
    }

    let language_evidence = LanguageEvidence::resolve(
        plan.language_evidence_hint.as_deref(),
        transcript.language.is_some(),
    );
    let extra = DiagnosticsExtra {
        queue_wait_ms,
        inference_ms,
        audio_ms,
        model: active_id,
        backend: backend.observed_backend,
        fallback_reason: backend.fallback_reason,
        mel_ms: transcript.timings.mel_ms,
        encode_ms: transcript.timings.encode_ms,
        decode_ms: transcript.timings.decode_ms,
        truncated,
        prompt_applied: plan.initial_prompt.is_some(),
        boost_words: plan.boost.len(),
        language_hint_applied: plan
            .language_hint_provided
            .then_some(plan.language_hint_applied),
        applied_language: plan.applied_language.clone(),
        language_evidence,
        timestamps_unavailable,
        target_language: plan.target_language.clone(),
    };

    let formatted = format_response(&transcript, &plan, samples, &extra)?;
    Ok(formatted_into_response(formatted))
}

pub async fn transcriptions(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Response> {
    transcribe_or_translate(app, headers, multipart, Endpoint::Transcriptions).await
}

pub async fn translations(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Response> {
    transcribe_or_translate(app, headers, multipart, Endpoint::Translations).await
}

fn invalid_request(message: impl Into<String>) -> ApiError {
    ApiError::new(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        message.into(),
    )
}

/// One optional numeric `/v1/audio/vad` field, `None` when it was not sent.
fn vad_option<T: std::str::FromStr>(
    options: &std::collections::HashMap<String, String>,
    name: &str,
) -> ApiResult<Option<T>> {
    options
        .get(name)
        .map(|raw| {
            raw.trim()
                .parse()
                .map_err(|_| invalid_request(format!("{name} must be a number")))
        })
        .transpose()
}

/// The multipart shape of the offline audio endpoints: a required `file` plus text fields from
/// `allowed`, each at most once, and the repeatable text fields from `lists` (any number of
/// times, in order); anything else is a 400.
struct AudioForm {
    file: Vec<u8>,
    options: std::collections::HashMap<String, String>,
    lists: std::collections::HashMap<String, Vec<String>>,
}

async fn read_audio_form(
    mut multipart: Multipart,
    allowed: &[&str],
    lists: &[&str],
) -> ApiResult<AudioForm> {
    let mut file: Option<Vec<u8>> = None;
    let mut options = std::collections::HashMap::new();
    let mut listed: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    while let Some(field) = multipart.next_field().await.map_err(invalid_multipart)? {
        let name = field.name().unwrap_or("").to_owned();
        if name == "file" {
            if file.is_some() {
                return Err(duplicate_field("file"));
            }
            file = Some(field.bytes().await.map_err(invalid_multipart)?.to_vec());
        } else if allowed.contains(&name.as_str()) {
            let text = field.text().await.map_err(invalid_multipart)?;
            if options.insert(name.clone(), text).is_some() {
                return Err(duplicate_field(&name));
            }
        } else if lists.contains(&name.as_str()) {
            let text = field.text().await.map_err(invalid_multipart)?;
            listed.entry(name).or_default().push(text);
        } else {
            return Err(invalid_request(format!("Field {name} is not supported")));
        }
    }
    let file = file.ok_or_else(|| {
        ApiError::new(StatusCode::BAD_REQUEST, "missing_file", "file is required")
    })?;
    Ok(AudioForm {
        file,
        options,
        lists: listed,
    })
}

/// `POST /v1/audio/vad`: speech segments of a finished recording. A local extension (OpenAI has
/// no equivalent) that needs no loaded model, so it neither uses the inference queue nor waits
/// for it; its own two-slot semaphore keeps a burst of requests from taking every core.
pub async fn audio_vad(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let AudioForm { file, options, .. } = read_audio_form(
        multipart,
        &[
            "threshold",
            "min_speech_ms",
            "min_silence_ms",
            "speech_pad_ms",
        ],
        &[],
    )
    .await?;
    let defaults = crate::vad::Params::default();
    let params = crate::vad::Params {
        threshold: vad_option(&options, "threshold")?.unwrap_or(defaults.threshold),
        min_speech_ms: vad_option(&options, "min_speech_ms")?.unwrap_or(defaults.min_speech_ms),
        min_silence_ms: vad_option(&options, "min_silence_ms")?.unwrap_or(defaults.min_silence_ms),
        speech_pad_ms: vad_option(&options, "speech_pad_ms")?.unwrap_or(defaults.speech_pad_ms),
    };
    params.validate().map_err(invalid_request)?;

    let _slot = app.vad_slots.acquire().await.map_err(internal)?;
    let report = tokio::task::spawn_blocking(move || {
        decode_wav(&file).map(|samples| crate::vad::report(&samples, &params))
    })
    .await
    .map_err(internal)??;
    Ok(Json(report))
}

/// `POST /v1/audio/embeddings`: a speaker embedding ("voice fingerprint") per speech segment of
/// a finished recording. A local extension (OpenAI's `/v1/embeddings` is for text) that needs no
/// loaded model; like the VAD it runs beside the inference queue, on its own slots.
pub async fn audio_embeddings(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Json<Value>> {
    authorize(&headers, &app, AccessLevel::User)?;
    let AudioForm { file, options, .. } =
        read_audio_form(multipart, &["segments", "encoding_format"], &[]).await?;
    let encoding = match options.get("encoding_format").map(|raw| raw.trim()) {
        None | Some("float") => crate::speaker::Encoding::Float,
        Some("base64") => crate::speaker::Encoding::Base64,
        Some(_) => {
            return Err(invalid_request("encoding_format must be float or base64"));
        }
    };
    let segments = options
        .get("segments")
        .map(|raw| crate::speaker::parse_segments(raw))
        .transpose()
        .map_err(invalid_request)?;

    let _slot = app.speaker_slots.acquire().await.map_err(internal)?;
    let report = tokio::task::spawn_blocking(move || {
        decode_wav(&file)
            .map(|samples| crate::speaker::report(&samples, segments.as_deref(), encoding))
    })
    .await
    .map_err(internal)??;
    Ok(Json(report))
}

/// `POST /v1/audio/diarize`: who spoke when in a finished recording, shaped like OpenAI's
/// `diarized_json` segments but without text. A local extension: CPU only, beside the inference
/// queue, on its own slot.
pub async fn audio_diarize(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    multipart: Multipart,
) -> ApiResult<Json<Value>> {
    use crate::speaker::diarize;
    authorize(&headers, &app, AccessLevel::User)?;
    let AudioForm {
        file,
        options,
        mut lists,
    } = read_audio_form(
        multipart,
        &["segments", "threshold", "max_speakers"],
        &[
            "known_speaker_names[]",
            "known_speaker_embeddings[]",
            "known_speaker_references[]",
        ],
    )
    .await?;
    let segments = options
        .get("segments")
        .map(|raw| crate::speaker::parse_segments(raw))
        .transpose()
        .map_err(invalid_request)?;
    let threshold = options
        .get("threshold")
        .map_or(Ok(diarize::DEFAULT_THRESHOLD), |raw| {
            diarize::parse_threshold(raw)
        })
        .map_err(invalid_request)?;
    let max_speakers = options
        .get("max_speakers")
        .map_or(Ok(diarize::MAX_SPEAKERS), |raw| {
            diarize::parse_max_speakers(raw)
        })
        .map_err(invalid_request)?;
    let mut take = |name: &str| lists.remove(name).unwrap_or_default();
    let (names, embeddings, references) = (
        take("known_speaker_names[]"),
        take("known_speaker_embeddings[]"),
        take("known_speaker_references[]"),
    );
    diarize::check_known_lists(&names, &embeddings, &references).map_err(invalid_request)?;
    let names = diarize::parse_names(&names).map_err(invalid_request)?;
    let profiles = embeddings
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            diarize::parse_embedding(raw)
                .map_err(|e| invalid_request(format!("known_speaker_embeddings[][{index}]: {e}")))
        })
        .collect::<ApiResult<Vec<_>>>()?;
    let clips = references
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            diarize::parse_reference(raw)
                .map_err(|e| invalid_request(format!("known_speaker_references[][{index}]: {e}")))
        })
        .collect::<ApiResult<Vec<_>>>()?;

    let _slot = app.diarize_slots.acquire().await.map_err(internal)?;
    let report = tokio::task::spawn_blocking(move || {
        let embedded = clips
            .iter()
            .enumerate()
            .map(|(index, clip)| {
                let reference_error = |detail: String| {
                    invalid_request(format!("known_speaker_references[][{index}]: {detail}"))
                };
                let samples = decode_wav(clip).map_err(|e| reference_error(e.message))?;
                diarize::reference_embedding(&samples).map_err(reference_error)
            })
            .collect::<ApiResult<Vec<_>>>()?;
        let known = names
            .into_iter()
            .zip(profiles.into_iter().chain(embedded))
            .map(|(name, embedding)| diarize::KnownSpeaker { name, embedding })
            .collect();
        decode_wav(&file).map(|samples| {
            diarize::report(
                &samples,
                &diarize::Request {
                    segments,
                    threshold,
                    max_speakers,
                    known,
                },
            )
        })
    })
    .await
    .map_err(internal)??;
    Ok(Json(report))
}

/// `POST /models/manage/refresh`: a durable operation (kind `refresh`)
/// that scans the drop-in `user_models_dir` for new/changed/removed `.gguf`
/// files. See `crate::dropin` for the scan/registration rules.
pub async fn refresh_models(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<(StatusCode, Json<Value>)> {
    authorized(&headers, &app)?;
    let op = Uuid::new_v4().to_string();
    {
        let db = app.db.lock().map_err(internal)?;
        let now = crate::store::now_ms();
        db.execute(
            "INSERT INTO operations(id,model_id,kind,state,error,progress_bytes,total_bytes,progress_items,total_items,created_at,updated_at) VALUES(?1,'','refresh','queued',NULL,0,0,0,0,?2,?2)",
            params![op, now],
        )
        .map_err(internal)?;
    }
    let task_app = app.clone();
    let task_op = op.clone();
    tokio::spawn(async move {
        run_refresh(task_app, task_op).await;
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({"operation_id":op,"state":"queued"})),
    ))
}

pub fn router(app: Arc<App>) -> Router {
    // The effective allow-list already resolved at `open_app_at_full` time
    // (CLI `--cors-origin` > stored `cors_allowed_origins` setting > default
    // empty). A `PATCH /v1/local/config` write to the setting takes effect
    // on the next start (`restart_required: true` in its response), matching
    // `bind_host`/`bind_port`.
    let cors = cors_layer(&app.cors_origins);
    Router::new()
        .route("/health", get(health))
        .route("/v1/local/update/validation", get(update_validation))
        .route("/readiness", get(readiness))
        .route("/v1/models", get(openai_models))
        .route("/v1/models/{id}", get(openai_model_by_id))
        .route(
            "/v1/chat/completions",
            post(crate::chat_api::chat_completions).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/v1/embeddings",
            post(crate::embeddings_api::embeddings).layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/transcriptions",
            post(transcriptions).layer(DefaultBodyLimit::max(40 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/translations",
            post(translations).layer(DefaultBodyLimit::max(40 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/vad",
            post(audio_vad).layer(DefaultBodyLimit::max(40 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/embeddings",
            post(audio_embeddings).layer(DefaultBodyLimit::max(40 * 1024 * 1024)),
        )
        .route(
            "/v1/audio/diarize",
            post(audio_diarize).layer(DefaultBodyLimit::max(40 * 1024 * 1024)),
        )
        .route("/v1/realtime", get(crate::realtime::realtime))
        .route("/v1/local/system", get(system_info))
        .route("/v1/local/config", get(get_config).patch(patch_config))
        .route("/v1/local/shutdown", post(shutdown_endpoint))
        .route("/v1/registry", get(registry_models))
        .route("/models/manage", get(local_models))
        .route("/models/manage/refresh", post(refresh_models))
        .route("/models/manage/unload", post(unload_model))
        .route("/models/manage/loaded", get(crate::chat_api::loaded_models))
        .route("/models/manage/recommendations", get(recommendations))
        .route(
            "/models/manage/default",
            get(selected_model).delete(deselect_model),
        )
        .route("/models/manage/{id}/default", post(select_model))
        .route("/models/manage/{id}", delete(remove_model))
        .route("/models/manage/{id}/download", post(install_model))
        .route("/models/manage/{id}/verify", post(verify_model))
        .route(
            "/models/manage/{id}/load",
            post(crate::chat_api::load_model),
        )
        .route(
            "/models/manage/{id}/unload",
            post(crate::chat_api::unload_one),
        )
        .route(
            "/models/manage/import",
            post(import_model).layer(DefaultBodyLimit::max(3 * 1024 * 1024 * 1024usize)),
        )
        .route(
            "/models/manage/import-user",
            post(crate::import_user::import_user_models),
        )
        .route("/models/manage/operations/{id}", get(operation))
        .route(
            "/models/manage/operations/{id}/cancel",
            post(cancel_operation),
        )
        .layer(cors)
        .layer(axum::middleware::from_fn_with_state(
            app.clone(),
            update_gate,
        ))
        .with_state(app)
}

async fn update_validation(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    authorized(&headers, &app)?;
    let ready_model = app
        .loaded
        .lock()
        .map_err(internal)?
        .as_ref()
        .map(|m| m.id.clone());
    let loading = app.loading.lock().map_err(internal)?.is_some();
    let journal = crate::update_transaction::read_journal(&app.data_dir).map_err(internal)?;
    let active_operations: i64 = app
        .db
        .lock()
        .map_err(internal)?
        .query_row(
            "SELECT count(*) FROM operations WHERE state IN ('queued','running')",
            [],
            |r| r.get(0),
        )
        .map_err(internal)?;
    Ok(Json(json!({
        "version": env!("CARGO_PKG_VERSION"), "api_level": API_LEVEL,
        "network_mode": if app.network_custom { "custom" } else { app.network_mode.as_str() },
        "ready_model": ready_model, "loading": loading, "active_operations": active_operations,
        "transaction": journal.filter(|j| !j.phase.terminal()).map(|j| j.id),
    })))
}

async fn update_gate(
    State(app): State<Arc<App>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if crate::update_transaction::maintenance(&app.data_dir) {
        let allowed = matches!(
            (request.method().as_str(), request.uri().path()),
            (
                "GET",
                "/health" | "/readiness" | "/v1/local/update/validation"
            ) | ("POST", "/v1/local/shutdown")
        );
        if !allowed {
            if let Err(error) = authorize(request.headers(), &app, AccessLevel::User) {
                return error.into_response();
            }
            return ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "update_in_progress",
                "Update validation/recovery is in progress",
            )
            .into_response();
        }
    }
    next.run(request).await
}

pub async fn run_http(
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn Error>> {
    run_http_with_overrides(crate::app::RuntimeLimits::default(), shutdown).await
}

/// Same as [`run_http`], but `cli_overrides` (from the binary's optional
/// queue/inference flags) takes precedence over the persisted settings for
/// this process; see `app::open_app_at_with_overrides`.
pub async fn run_http_with_overrides(
    cli_overrides: crate::app::RuntimeLimits,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn Error>> {
    run_http_full(
        crate::app::data_dir(),
        cli_overrides,
        crate::app::BindOverrides::default(),
        None,
        crate::app::install_scope(),
        shutdown,
    )
    .await
    .map_err(|error| -> Box<dyn Error> { Box::new(std::io::Error::other(error.to_string())) })
}

/// Errors distinguished so the CLI can map them to the spec's exit codes:
/// single-instance lock held (3) vs bind failure / port in use (4).
#[derive(Debug)]
pub enum ServeError {
    AlreadyRunning,
    BindFailed(std::io::Error),
    Other(Box<dyn Error>),
}

impl std::fmt::Display for ServeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServeError::AlreadyRunning => write!(f, "another instance holds the data dir's lock"),
            ServeError::BindFailed(e) => write!(f, "failed to bind: {e}"),
            ServeError::Other(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for ServeError {}

/// Full foreground server run: opens `App` at `data_dir` with the given
/// overrides, acquires the single-instance lock, enforces the LAN token
/// guard, writes `server.json`, serves until `shutdown` resolves, then
/// cleans up the discovery file. Used by both `run` and the detached process
/// `start` spawns.
///
/// Port fallback (several users on one PC, see the `install-scope-and-
/// shared-access` goal): a per-user install (`scope`) whose port was not
/// explicitly requested (`bind_overrides.port.is_none()` -- it came from the
/// default or a stored setting, not `--port`) falls back to an OS-assigned
/// free loopback port when the preferred one is already taken (typically by
/// another user's server, or a machine-wide one). A machine-wide install
/// keeps its fixed port and always fails clearly if it's taken -- it has
/// priority. An explicit `--port` also always fails clearly rather than
/// silently moving to a different port the caller didn't ask for.
pub async fn run_http_full(
    data_dir: std::path::PathBuf,
    cli_overrides: crate::app::RuntimeLimits,
    bind_overrides: crate::app::BindOverrides,
    network_override: Option<crate::network::NetworkMode>,
    scope: crate::app::InstallScope,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    // Single-instance guard: held for the process lifetime (the returned
    // file's lock releases on drop/exit).
    let startup_guard = crate::update_transaction::startup_guard(&data_dir)
        .map_err(|e| ServeError::Other(e.into()))?;
    let _lock =
        crate::discovery::acquire_lock(&data_dir).map_err(|_| ServeError::AlreadyRunning)?;

    let mut app = crate::app::open_app_at_full(
        data_dir.clone(),
        cli_overrides,
        bind_overrides.clone(),
        network_override,
    )
    .map_err(ServeError::Other)?;

    // "Network modes" (see `crate::network`): an explicit `--host`/stored
    // `bind_host` override always wins and is left exactly as
    // `open_app_at_full` resolved it (`network_custom` is already true and
    // `network_state` already reports mode "custom"). Otherwise the resolved
    // `network_mode` decides the actual bind host: `local` forces loopback,
    // `lan`/`tailscale` both bind every interface and rely on the
    // `network_gate` middleware plus live detection to decide, per request,
    // whether a non-loopback caller is currently allowed (see
    // `crate::network::peer_allowed_non_loopback` for why this -- rather
    // than dynamically rebinding sockets as the network changes -- is the
    // chosen enforcement mechanism).
    if !app.network_custom {
        let forced_host = match app.network_mode {
            crate::network::NetworkMode::Local => crate::app::DEFAULT_BIND_HOST.to_owned(),
            crate::network::NetworkMode::Lan | crate::network::NetworkMode::Tailscale => {
                "0.0.0.0".to_owned()
            }
        };
        Arc::get_mut(&mut app)
            .expect("no other Arc<App> clone exists yet")
            .bind_host = forced_host;
        if !matches!(app.network_mode, crate::network::NetworkMode::Local) {
            // Resolve the initial live report synchronously (bounded by
            // `network::DETECT_TIMEOUT`) so the very first requests already
            // see an accurate `/health` and enforcement decision, rather
            // than waiting for the first periodic tick.
            let initial = refresh_network_state(app.network_mode).await;
            *app.network_state
                .write()
                .map_err(|e| ServeError::Other(Box::new(std::io::Error::other(e.to_string()))))? =
                initial;
        }
    }

    // LAN guard: refuse to start on a non-loopback bind unless the token is
    // present and non-empty. `token_file`/`open_app_at_full` already fail if
    // the token can't be created/read, but re-check explicitly here so a
    // future refactor of that path can't silently weaken this guard.
    let loopback = crate::discovery::is_loopback_host(&app.bind_host);
    if !loopback {
        if app.token.is_empty() {
            return Err(ServeError::Other(
                "refusing to bind a non-loopback address without a usable auth token".into(),
            ));
        }
        eprintln!(
            "warning: binding to {}:{} is reachable from the network; all routes except /health require the bearer token",
            app.bind_host, app.bind_port
        );
    }

    let preferred_address: SocketAddr = format!("{}:{}", app.bind_host, app.bind_port)
        .parse()
        .map_err(|e| ServeError::Other(Box::new(e)))?;
    let listener = match tokio::net::TcpListener::bind(preferred_address).await {
        Ok(listener) => listener,
        Err(error)
            if error.kind() == std::io::ErrorKind::AddrInUse
                && scope == crate::app::InstallScope::PerUser
                && bind_overrides.port.is_none() =>
        {
            let fallback_address: SocketAddr = format!("{}:0", app.bind_host)
                .parse()
                .map_err(|e| ServeError::Other(Box::new(e)))?;
            let listener = tokio::net::TcpListener::bind(fallback_address)
                .await
                .map_err(ServeError::BindFailed)?;
            let actual_port = listener
                .local_addr()
                .map_err(ServeError::BindFailed)?
                .port();
            eprintln!(
                "port {} is already in use; bound a free port instead: {}",
                app.bind_port, actual_port
            );
            // Still the sole owner of this Arc (no clone taken yet), so this
            // mutates the same App the router below and every request handler
            // will share -- `/health`, `/v1/local/config`, and `server.json`
            // all end up reporting the port actually bound, not the one that
            // was merely preferred.
            Arc::get_mut(&mut app)
                .expect("no other Arc<App> clone exists yet")
                .bind_port = actual_port;
            listener
        }
        Err(error) => return Err(ServeError::BindFailed(error)),
    };
    let address = listener.local_addr().map_err(ServeError::BindFailed)?;
    // The network-reachability gate is only meaningful for real serving (it
    // needs a real peer address via `ConnectInfo`, provided below by
    // `into_make_service_with_connect_info`); the shared `router()` used
    // directly by unit tests stays ungated so those tests are unaffected.
    let router = router(app.clone()).layer(axum::middleware::from_fn_with_state(
        app.clone(),
        network_gate,
    ));
    println!(
        "listening on {address}; token file: {}",
        app.data_dir.join("auth.token").display()
    );
    let mut info = crate::discovery::ServerInfo::new(app.bind_host.clone(), app.bind_port);
    let launch = crate::update_transaction::Launch {
        executable: std::env::current_exe().map_err(|e| ServeError::Other(e.into()))?,
        service: crate::app::is_service_mode(),
        flags: crate::cli::RunFlags {
            data_dir: Some(data_dir.clone()),
            host: bind_overrides.host,
            port: bind_overrides.port,
            network: network_override,
            limits: cli_overrides,
            cors_origins: bind_overrides.cors_origins.unwrap_or_default(),
            models_dir: bind_overrides.models_dir,
        },
    };
    crate::update_transaction::atomic_json(&data_dir.join("last-launch.json"), &launch)
        .map_err(|e| ServeError::Other(e.into()))?;
    info.launch = Some(launch);
    if let Err(error) = crate::discovery::write_server_json(&data_dir, &info) {
        eprintln!("warning: could not write server.json: {error}");
    }
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    drop(startup_guard);
    *app.shutdown.lock().unwrap() = Some(shutdown_tx);
    // Periodic recheck (every `network::RECHECK_INTERVAL`) so a `lan`/
    // `tailscale` server picks up a network change (a laptop moving from a
    // Private home network to a Public coffee-shop one, or Tailscale
    // starting up after the server did) without a restart. Aborted
    // automatically when the task's `Arc<App>` is the last reference to drop
    // (server shutdown) since it's a plain detached `tokio::spawn`, not
    // tracked further -- there is nothing to cancel explicitly because it
    // only ever reads live state and writes `network_state`, both cheap and
    // safe to do right up until process exit.
    // Unloads models whose keep_alive ran out; the dictation model is pinned and stays.
    crate::residency::spawn_reaper(&app);
    // In the background, so a new model's check never delays the start.
    let ollama_app = app.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(error) = crate::ollama::sync_models_dir(&ollama_app) {
            eprintln!("warning: could not read Ollama's models: {error}");
        }
    });
    if !app.network_custom && !matches!(app.network_mode, crate::network::NetworkMode::Local) {
        let recheck_app = app.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(crate::network::RECHECK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let report = refresh_network_state(recheck_app.network_mode).await;
                if let Ok(mut state) = recheck_app.network_state.write() {
                    *state = report;
                }
            }
        });
    }
    let combined_shutdown = async move {
        tokio::select! {
            _ = shutdown => {},
            _ = shutdown_rx => {},
        }
    };
    let result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(combined_shutdown)
    .await;
    crate::discovery::remove_server_json(&data_dir);
    result.map_err(|e| ServeError::Other(Box::new(e)))
}

/// Runs the live detection for `mode` (`lan`/`tailscale` only) off the async
/// executor thread (both detectors shell out and poll synchronously) and
/// turns the result into the report shown on `/health` and used by
/// `network_gate`. Never panics or hangs: `spawn_blocking` failing (executor
/// shutting down) is treated the same as detection failing.
async fn refresh_network_state(mode: crate::network::NetworkMode) -> crate::network::NetworkReport {
    match mode {
        crate::network::NetworkMode::Local => crate::network::NetworkReport::local(mode),
        crate::network::NetworkMode::Lan => {
            let is_private = tokio::task::spawn_blocking(|| {
                crate::network::detect_lan_private(crate::network::DETECT_TIMEOUT)
            })
            .await
            .unwrap_or(false);
            if is_private {
                crate::network::NetworkReport::lan(Vec::new())
            } else {
                crate::network::NetworkReport::local_fallback(
                    mode,
                    "no active network connection is Private or Domain -- staying local-only",
                )
            }
        }
        crate::network::NetworkMode::Tailscale => {
            let address = tokio::task::spawn_blocking(|| {
                crate::network::detect_tailscale_ipv4(crate::network::DETECT_TIMEOUT)
            })
            .await
            .unwrap_or(None);
            match address {
                Some(ip) => crate::network::NetworkReport::tailscale(ip),
                None => crate::network::NetworkReport::local_fallback(
                    mode,
                    "tailscale is not running or has no address -- staying local-only",
                ),
            }
        }
    }
}

/// Rejects a non-loopback, non-`/health` request when the live network
/// report says the current mode doesn't currently allow it (see
/// `crate::network::peer_allowed_non_loopback`). Applied as an extra layer
/// in `run_http_full` only -- see the comment where it's attached.
async fn network_gate(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if request.uri().path() == "/health" || caller_is_loopback(peer) {
        return next.run(request).await;
    }
    let report = match app.network_state.read() {
        Ok(state) => state.clone(),
        Err(_) => return internal("network state lock poisoned").into_response(),
    };
    if crate::network::peer_allowed_non_loopback(
        app.network_mode,
        app.network_custom,
        &report,
        peer.ip(),
    ) {
        return next.run(request).await;
    }
    ApiError::new(
        StatusCode::FORBIDDEN,
        "network_not_private",
        format!(
            "not reachable from another device right now ({})",
            report
                .reason
                .as_deref()
                .unwrap_or("network mode does not currently allow this")
        ),
    )
    .into_response()
}

/// Pure decision used by [`shutdown_endpoint`] (and exercised directly by
/// tests without spinning up a real connection): only a loopback peer
/// address may request shutdown, regardless of token validity.
pub fn caller_is_loopback(peer: SocketAddr) -> bool {
    peer.ip().is_loopback()
}

/// `POST /v1/local/shutdown`: triggers graceful axum shutdown. Loopback-only
/// (rejected with 403 even when the bearer token is valid) and otherwise
/// token-protected like every other mutating route.
pub async fn shutdown_endpoint(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    if !caller_is_loopback(peer) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "loopback_only",
            "The shutdown endpoint only accepts loopback callers",
        ));
    }
    authorized(&headers, &app)?;
    if let Some(sender) = app.shutdown.lock().map_err(internal)?.take() {
        let _ = sender.send(());
    }
    Ok(Json(json!({"stopping": true})))
}

#[cfg(test)]
mod router_tests {
    use super::*;
    use crate::app::open_app_at;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use uuid::Uuid;

    /// Default (nothing stored, no CLI override): no browser origin is
    /// allowed, so a preflight for an arbitrary origin gets no CORS headers.
    /// See the "locked down by default" decision, 2026-09-27.
    #[tokio::test]
    async fn options_preflight_default_locked_down_reports_no_cors_headers() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        assert!(app.cors_origins.is_empty());
        let router = router(app.clone());
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/v1/audio/transcriptions")
            .header("origin", "http://tauri.localhost")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "authorization")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert!(!response
            .headers()
            .contains_key("access-control-allow-origin"));
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// A request with no `Origin` header at all (every non-browser client:
    /// Voice Typer, SDK, CLI, curl) is unaffected by the CORS layer either
    /// way; it still needs the token like any other protected route, but
    /// gets no CORS-related rejection or header.
    #[tokio::test]
    async fn request_without_origin_header_is_unaffected_by_cors() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response
            .headers()
            .contains_key("access-control-allow-origin"));
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// Once an origin is explicitly allowed (via the persisted setting, as a
    /// real client would get it there through `PATCH /v1/local/config`), its
    /// preflight succeeds with the expected headers (methods, Authorization,
    /// Content-Type) and an actual request from that origin gets
    /// `Access-Control-Allow-Origin` back; a different, non-allowed origin
    /// still gets no CORS headers.
    #[tokio::test]
    async fn allowed_origin_gets_cors_headers_and_preflight_others_do_not() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides {
                models_dir: None,
                host: None,
                port: None,
                cors_origins: Some(vec!["http://localhost:3000".to_owned()]),
            },
            None,
        )
        .unwrap();
        let router = router(app.clone());

        let preflight = Request::builder()
            .method("OPTIONS")
            .uri("/v1/audio/transcriptions")
            .header("origin", "http://localhost:3000")
            .header("access-control-request-method", "POST")
            .header(
                "access-control-request-headers",
                "authorization,content-type",
            )
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(preflight).await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .unwrap(),
            "http://localhost:3000"
        );
        let allow_headers = response
            .headers()
            .get("access-control-allow-headers")
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(allow_headers.contains("authorization"));
        assert!(allow_headers.contains("content-type"));

        let other_origin_preflight = Request::builder()
            .method("OPTIONS")
            .uri("/v1/audio/transcriptions")
            .header("origin", "http://evil.example")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(other_origin_preflight).await.unwrap();
        assert!(!response
            .headers()
            .contains_key("access-control-allow-origin"));

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `"*"` is only ever the enforced allow-list when explicitly set (never
    /// the implicit default): an app opened with it explicitly configured
    /// allows any origin's preflight.
    #[tokio::test]
    async fn wildcard_when_explicitly_set_allows_any_origin() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides {
                models_dir: None,
                host: None,
                port: None,
                cors_origins: Some(vec!["*".to_owned()]),
            },
            None,
        )
        .unwrap();
        let router = router(app.clone());
        let preflight = Request::builder()
            .method("OPTIONS")
            .uri("/v1/audio/transcriptions")
            .header("origin", "http://anything.example")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(preflight).await.unwrap();
        assert!(response.status().is_success());
        assert!(response
            .headers()
            .contains_key("access-control-allow-origin"));
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn get_protected_route_without_token_is_unauthorized() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/v1/local/config")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_rejects_a_bad_origin() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"cors_allowed_origins":["not-a-url"]}"#))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_accepts_valid_origins_and_requires_restart() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"cors_allowed_origins":["http://tauri.localhost"]}"#,
            ))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["restart_required"], true);
        assert_eq!(body["cors_allowed_origins"][0], "http://tauri.localhost");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn get_config_defaults_to_unbounded_limits() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["queue_max_waiting"].is_null());
        assert!(body["queue_wait_timeout_ms"].is_null());
        assert!(body["inference_timeout_ms"].is_null());
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_sets_and_clears_limits_live_and_round_trips_via_get() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());

        let set_request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"queue_max_waiting":5,"queue_wait_timeout_ms":2000,"inference_timeout_ms":30000}"#,
            ))
            .unwrap();
        let response = router.clone().oneshot(set_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        // No restart needed: these are applied live via app.limits.
        assert_eq!(body["restart_required"], false);
        assert_eq!(body["queue_max_waiting"], 5);
        assert_eq!(body["queue_wait_timeout_ms"], 2000);
        assert_eq!(body["inference_timeout_ms"], 30000);
        {
            let limits = *app.limits.read().unwrap();
            assert_eq!(limits.queue_max_waiting, Some(5));
            assert_eq!(limits.queue_wait_timeout_ms, Some(2000));
            assert_eq!(limits.inference_timeout_ms, Some(30000));
        }

        let get_request = Request::builder()
            .method("GET")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(get_request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["queue_max_waiting"], 5);
        assert_eq!(body["queue_wait_timeout_ms"], 2000);
        assert_eq!(body["inference_timeout_ms"], 30000);

        let clear_request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"queue_max_waiting":null}"#))
            .unwrap();
        let response = router.clone().oneshot(clear_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["queue_max_waiting"].is_null());
        assert_eq!(
            app.limits.read().unwrap().queue_max_waiting,
            None,
            "null should clear the setting"
        );
        // The other two limits are untouched by a patch that omits them.
        assert_eq!(app.limits.read().unwrap().queue_wait_timeout_ms, Some(2000));

        // The router holds its own clone of `Arc<App>` (hence its own handle
        // on the SQLite connection); drop it before `app` so the last handle
        // is actually released before removing the directory (Windows will
        // not delete a file still open by another handle).
        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_rejects_zero_and_negative_limits() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        for body in [
            r#"{"queue_max_waiting":0}"#,
            r#"{"queue_wait_timeout_ms":-1}"#,
            r#"{"inference_timeout_ms":0}"#,
        ] {
            let request = Request::builder()
                .method("PATCH")
                .uri("/v1/local/config")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "body: {body}");
        }
        // See the comment in the previous test: drop the router's own
        // `Arc<App>` clone before removing the directory on Windows.
        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn install_with_invalid_quant_returns_400() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/models/manage/parakeet-unified-en-0.6b/download")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"quant":"not-a-real-quant"}"#))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        drop(app);
        let resolved = path.canonicalize().unwrap();
        std::fs::remove_dir_all(resolved).unwrap();
    }

    /// A minimal valid WAV: 16 kHz mono 16-bit PCM, 200 ms of silence.
    fn sample_wav_bytes() -> Vec<u8> {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        {
            let mut writer = hound::WavWriter::new(&mut cursor, spec).unwrap();
            for _ in 0..3_200 {
                writer.write_sample(0i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        cursor.into_inner()
    }

    /// Build a `multipart/form-data` body from text fields plus one `file`
    /// field carrying `wav_bytes`. `text_fields` may repeat a key (e.g.
    /// `timestamp_granularities`) to produce multiple parts with that name.
    fn multipart_body(boundary: &str, text_fields: &[(&str, &str)], wav_bytes: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in text_fields {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(value.as_bytes());
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
        );
        body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
        body.extend_from_slice(wav_bytes);
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        body
    }

    #[tokio::test]
    async fn translations_without_token_is_unauthorized() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(boundary, &[("model", "default")], &sample_wav_bytes());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/translations")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn translations_with_token_and_no_model_loaded_is_server_not_ready() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(boundary, &[("model", "default")], &sample_wav_bytes());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/translations")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "server_not_ready");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// A transcription naming a model id that is neither a known catalog
    /// model nor an installed custom one is refused before ever joining the
    /// queue -- see the "openai-model-per-request" goal's "not installed /
    /// unknown -> 404 model_not_installed" rule. Never a download.
    #[tokio::test]
    async fn transcription_naming_an_unknown_model_is_404_model_not_installed() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(
            boundary,
            &[("model", "not-a-real-model-id")],
            &sample_wav_bytes(),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "model_not_installed");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// A transcription naming a model that is installed but still
    /// `needs_verification` is refused with `409 needs_verification`, the
    /// same check `select` already makes -- never silently served and never
    /// auto-verified.
    #[tokio::test]
    async fn transcription_naming_an_unverified_model_is_409_needs_verification() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let file_path = dropdir.join("mine.gguf");
        std::fs::write(&file_path, b"user file bytes").unwrap();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source,needs_verification) VALUES('custom-mine-abc12345',?1,'x','user_folder',1)",
                rusqlite::params![file_path.to_string_lossy().as_ref()],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(
            boundary,
            &[("model", "custom-mine-abc12345")],
            &sample_wav_bytes(),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "needs_verification");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `GET /v1/models` lists only callable (installed and verified) models,
    /// never a `needs_verification` one, and marks the default with
    /// `"default": true`. `GET /v1/models/{id}` mirrors the same rule for one
    /// model, 404 for a non-callable id.
    #[tokio::test]
    async fn openai_models_lists_only_callable_models_with_default_flag() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let verified_path = dropdir.join("verified.gguf");
        std::fs::write(&verified_path, b"verified file bytes").unwrap();
        let unverified_path = dropdir.join("unverified.gguf");
        std::fs::write(&unverified_path, b"unverified file bytes").unwrap();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source,custom_arch) VALUES('custom-verified-aaaaaaaa',?1,'x','user_folder','whisper')",
                rusqlite::params![verified_path.to_string_lossy().as_ref()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source,needs_verification,custom_arch) VALUES('custom-unverified-bbbbbbbb',?1,'x','user_folder',1,'whisper')",
                rusqlite::params![unverified_path.to_string_lossy().as_ref()],
            )
            .unwrap();
            db.execute(
                "INSERT INTO settings(key,value) VALUES('selected_model','custom-verified-aaaaaaaa')",
                [],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/v1/models")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let ids: Vec<&str> = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"custom-verified-aaaaaaaa"));
        assert!(
            !ids.contains(&"custom-unverified-bbbbbbbb"),
            "an unverified model must never be listed as callable"
        );
        let default_entry = body["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == "custom-verified-aaaaaaaa")
            .unwrap();
        assert_eq!(default_entry["object"], "model");
        assert_eq!(default_entry["owned_by"], "local");
        assert_eq!(default_entry["default"], true);
        assert!(default_entry["capabilities"].is_object());

        // GET /v1/models/{id}: 200 for the callable one, 404 for the
        // unverified (not-yet-callable) one.
        let get_one = |id: &'static str, token: String| {
            let router = router.clone();
            async move {
                let request = Request::builder()
                    .method("GET")
                    .uri(format!("/v1/models/{id}"))
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap();
                router.oneshot(request).await.unwrap()
            }
        };
        let response = get_one("custom-verified-aaaaaaaa", token.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["default"], true);

        let response = get_one("custom-unverified-bbbbbbbb", token.clone()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `GET /v1/models/{id}` reports top-level `languages`/`language_detect`
    /// for a callable catalog model, falling back to the catalog's static
    /// claim when this process has never loaded it.
    #[tokio::test]
    async fn openai_model_entry_reports_catalog_languages_when_unloaded() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let model = app.catalog[0].clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
                rusqlite::params![model.slug],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/models/{}", model.slug))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["languages"], json!(model.languages));
        assert_eq!(
            body["language_detect"],
            json!(model.capabilities.lang_detect)
        );

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `GET /v1/models/{id}` prefers the live `EffectiveCaps` view for
    /// `languages`/`language_detect` once this process has loaded the model,
    /// even when it differs from the catalog's static claim.
    #[tokio::test]
    async fn openai_model_entry_reports_live_languages_when_loaded() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let model = app.catalog[0].clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
                rusqlite::params![model.slug],
            )
            .unwrap();
        }
        let live_languages = vec!["zz".to_string(), "yy".to_string()];
        let live_caps = crate::capabilities::EffectiveCaps::new(crate::capabilities::LoadedCaps {
            arch: model.architecture.clone(),
            languages: live_languages.clone(),
            translate_target_languages: vec![],
            supports_translate: false,
            supports_language_detect: true,
            max_timestamp_kind: crate::capabilities::TimestampGranularity::None,
            feature_initial_prompt_flag: false,
            whisper_ext_accepted: None,
            prompt_max_tokens: None,
            timestamp_granularity_rejected: false,
            supports_streaming: false,
            ..Default::default()
        });
        app.live_caps
            .lock()
            .unwrap()
            .insert(model.slug.clone(), live_caps);

        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/models/{}", model.slug))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["languages"], json!(live_languages));
        assert_eq!(body["language_detect"], json!(true));

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `friendly_model_name` strips the `.gguf` extension, splits on `-`,
    /// `_` and spaces, title-cases each word, and keeps quantization tokens
    /// (`Q5_K_M`, `Q4_0`, `F16`, `Q8_0`) upper-case.
    #[test]
    fn friendly_model_name_derives_from_various_filename_patterns() {
        assert_eq!(
            friendly_model_name("ggml-tiny-en-q5_k_m.gguf"),
            "Ggml Tiny En Q5_K_M"
        );
        assert_eq!(
            friendly_model_name("parakeet_tdt_v2-Q4_0.gguf"),
            "Parakeet Tdt V2 Q4_0"
        );
        assert_eq!(
            friendly_model_name("My Custom Model F16.gguf"),
            "My Custom Model F16"
        );
        assert_eq!(
            friendly_model_name("whisper-large-v3-q8_0.gguf"),
            "Whisper Large V3 Q8_0"
        );
        assert_eq!(
            friendly_model_name("no-extension-here"),
            "No Extension Here"
        );
        assert_eq!(
            friendly_model_name("mixed_Case-AND spaces.gguf"),
            "Mixed Case And Spaces"
        );
    }

    /// `GET /v1/models/{id}` reports the catalog's `name` field verbatim
    /// for a catalog model.
    #[tokio::test]
    async fn openai_model_entry_reports_catalog_name() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let model = app.catalog[0].clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES(?1,'unused','x','catalog_download')",
                rusqlite::params![model.slug],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/models/{}", model.slug))
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["name"], json!(model.name));

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `GET /v1/models/{id}` for a drop-in (custom) model: a user-set
    /// `custom_name` wins over the derived friendly name; without one, the
    /// name is derived from the installed file's `filename`.
    #[tokio::test]
    async fn openai_model_entry_reports_custom_name_or_friendly_fallback() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source,custom_arch,custom_name) VALUES('custom-named-aaaaaaaa','unused','x','some-model-q4_0.gguf','user_folder','whisper','My Named Model')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source,custom_arch) VALUES('custom-unnamed-bbbbbbbb','unused','x','ggml-tiny-en-q5_k_m.gguf','user_folder','whisper')",
                [],
            )
            .unwrap();
        }
        let router = router(app.clone());

        let request = Request::builder()
            .method("GET")
            .uri("/v1/models/custom-named-aaaaaaaa")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["name"], "My Named Model");

        let request = Request::builder()
            .method("GET")
            .uri("/v1/models/custom-unnamed-bbbbbbbb")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["name"], "Ggml Tiny En Q5_K_M");

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `/models/manage`'s `custom_model_view` applies the same
    /// custom_name-override / friendly-name-derivation rule as
    /// `openai_model_entry`.
    #[tokio::test]
    async fn custom_model_view_reports_custom_name_or_friendly_fallback() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source,custom_arch,custom_name) VALUES('custom-named-aaaaaaaa','unused','x','some-model-q4_0.gguf','user_folder','whisper','My Named Model')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source,custom_arch) VALUES('custom-unnamed-bbbbbbbb','unused','x','parakeet_tdt_v2-Q4_0.gguf','user_folder','whisper')",
                [],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/models/manage")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let data = body["data"].as_array().unwrap();
        let named = data
            .iter()
            .find(|entry| entry["id"] == "custom-named-aaaaaaaa")
            .unwrap();
        assert_eq!(named["name"], "My Named Model");
        let unnamed = data
            .iter()
            .find(|entry| entry["id"] == "custom-unnamed-bbbbbbbb")
            .unwrap();
        assert_eq!(unnamed["name"], "Parakeet Tdt V2 Q4_0");

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// A callable catalog model and a drop-in carry the registry labels on `/v1/models`, `/models/manage` and
    /// `/v1/registry`, and the registry entry and state say what the other two rows say.
    #[tokio::test]
    async fn installed_models_carry_registry_labels_on_every_route() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,quant,source) VALUES('parakeet-unified-en-0.6b','unused','x','Q8_0','catalog_download')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,filename,source,custom_arch,custom_name) VALUES('custom-named-aaaaaaaa','unused','x','some-model-q4_0.gguf','user_folder','whisper','My Named Model')",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO settings(key,value) VALUES('selected_model','custom-named-aaaaaaaa')",
                [],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let get = |uri: &'static str| {
            let router = router.clone();
            let token = token.clone();
            async move {
                let request = Request::builder()
                    .method("GET")
                    .uri(uri)
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap();
                let response = router.oneshot(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            }
        };
        let find = |body: &Value, id: &str| {
            body["data"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == id)
                .unwrap_or_else(|| panic!("no {id}"))
                .clone()
        };
        let labels = |row: &Value, id: &str| {
            assert_eq!(row["kind"], "speech", "{id}");
            assert_eq!(row["provider"], "stt-server", "{id}");
            assert_eq!(row["ref"], format!("speech/stt-server/{id}"), "{id}");
            assert_eq!(row["locality"], "local", "{id}");
            assert_eq!(row["tasks"], json!(["speech-to-text"]), "{id}");
            assert_eq!(row["privacy"], json!({"sends": []}), "{id}");
        };

        // `/v1/models`: the callable catalog model keeps its catalog text; the drop-in has none.
        let callable = get("/v1/models").await;
        let catalog_entry = find(&callable, "parakeet-unified-en-0.6b");
        labels(&catalog_entry, "parakeet-unified-en-0.6b");
        assert_eq!(catalog_entry["parameters"], "0.6B");
        assert_eq!(catalog_entry["language_count"], 1);
        assert_eq!(
            catalog_entry["base_model"],
            "nvidia/parakeet-unified-en-0.6b"
        );
        assert_eq!(catalog_entry["owned_by"], "local");
        let custom_entry = find(&callable, "custom-named-aaaaaaaa");
        labels(&custom_entry, "custom-named-aaaaaaaa");
        assert!(custom_entry.get("description").is_none());
        assert!(custom_entry.get("parameters").is_none());

        // `/models/manage`: the drop-in is labelled too.
        let manage = get("/models/manage").await;
        labels(
            &find(&manage, "custom-named-aaaaaaaa"),
            "custom-named-aaaaaaaa",
        );

        // `/v1/registry`: the drop-in is an entry from the same row, with its state.
        let registry = get("/v1/registry").await;
        let entry = find(&registry, "custom-named-aaaaaaaa");
        labels(&entry, "custom-named-aaaaaaaa");
        assert_eq!(entry["name"], "My Named Model");
        assert_eq!(entry["local"]["custom"], true);
        assert_eq!(entry["local"]["source"], "user_folder");
        assert!(entry.get("editorial").is_none());
        assert!(entry.get("description").is_none());
        let state_of = |reference: &str| {
            registry["states"]
                .as_array()
                .unwrap()
                .iter()
                .find(|state| state["ref"] == reference)
                .unwrap()
                .clone()
        };
        let state = state_of("speech/stt-server/custom-named-aaaaaaaa");
        assert_eq!(state["installed"], true);
        assert_eq!(state["default"], true);
        assert_eq!(state["loaded"], false);
        let catalog_state = state_of("speech/stt-server/parakeet-unified-en-0.6b");
        assert_eq!(catalog_state["installed"], true);
        assert_eq!(catalog_state["installedQuant"], "Q8_0");
        assert_eq!(catalog_state["default"], false);
        assert_eq!(
            registry["states"].as_array().unwrap().len(),
            registry["data"].as_array().unwrap().len()
        );

        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `/readiness` while a background load is in progress (see
    /// `engine::spawn_tracked_load`/`app::open_app_at_full`): 503 with a
    /// `"loading model"` reason, the loading model's id, and `elapsed_ms`,
    /// distinct from the plain "no selected model" case above.
    #[tokio::test]
    async fn readiness_reports_loading_model_and_elapsed_while_loading() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        *app.loading.lock().unwrap() = Some(crate::engine::LoadingStatus::new(
            "voxtral-small-24b".to_owned(),
        ));
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("GET")
            .uri("/readiness")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "not_ready");
        assert_eq!(body["reason"], "loading model");
        assert_eq!(body["model"], "voxtral-small-24b");
        assert!(body["elapsed_ms"].is_u64());
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// A transcription request while the selected model is still loading
    /// gets the dedicated `model_loading` 503, not the generic
    /// `server_not_ready` -- see docs/client-contract.md's error table.
    #[tokio::test]
    async fn transcription_while_model_is_loading_is_503_model_loading() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        *app.loading.lock().unwrap() =
            Some(crate::engine::LoadingStatus::new("slow-model".to_owned()));
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(boundary, &[("model", "default")], &sample_wav_bytes());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "model_loading");
        assert_eq!(body["error"]["details"]["model"], "slow-model");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// Selecting another model while a background load is already in
    /// progress is rejected outright (409 `model_loading`) rather than
    /// queued -- the simplest sane behaviour for a load with no
    /// cancellation support. See `select_model`.
    #[tokio::test]
    async fn select_model_while_loading_is_409_model_loading() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        *app.loading.lock().unwrap() =
            Some(crate::engine::LoadingStatus::new("slow-model".to_owned()));
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/models/manage/some-other-model/default")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "model_loading");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn transcriptions_without_model_field_defaults_to_default_model() {
        // A request with no `model` field at all used to be a 400
        // `missing_model`. It's now treated as `model=default`: reaching the
        // loaded-model check (503 `server_not_ready`, no model loaded in this
        // test) proves the multipart parse no longer rejects it.
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(boundary, &[], &sample_wav_bytes());
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "server_not_ready");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn transcriptions_unknown_field_is_422_before_model_check() {
        // Validation order: multipart field-shape validation (unknown field)
        // happens before the loaded-model / capability-aware planning check,
        // so this is 422 even with no model loaded.
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(
            boundary,
            &[("model", "default"), ("vocabulary", "hello")],
            &sample_wav_bytes(),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "unsupported_capability");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn transcriptions_duplicate_field_is_400() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(
            boundary,
            &[("model", "default"), ("model", "default")],
            &sample_wav_bytes(),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/v1/audio/transcriptions")
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "duplicate_field");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// POST the sample WAV plus `fields` to `uri` on a fresh server (no model
    /// loaded); returns the status and the JSON error body.
    async fn post_audio_fields(uri: &str, fields: &[(&str, &str)]) -> (StatusCode, Value) {
        post_wav_fields(uri, &sample_wav_bytes(), fields).await
    }

    /// Like [`post_audio_fields`] with a caller-chosen WAV.
    async fn post_wav_fields(
        uri: &str,
        wav: &[u8],
        fields: &[(&str, &str)],
    ) -> (StatusCode, Value) {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let boundary = "X-BOUNDARY";
        let body = multipart_body(boundary, fields, wav);
        let request = Request::builder()
            .method("POST")
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
        (status, body)
    }

    const SPEECH_WAV: &[u8] = include_bytes!("../tests/fixtures/speech-16k.wav");

    #[tokio::test]
    async fn vad_reports_speech_segments_for_the_speech_fixture() {
        let (status, body) = post_wav_fields("/v1/audio/vad", SPEECH_WAV, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!((body["duration"].as_f64().unwrap() - 6.16).abs() < 0.01);
        assert!(body["speech_ratio"].as_f64().unwrap() > 0.5);
        let segments = body["segments"].as_array().unwrap();
        assert!(!segments.is_empty());
        let first = &segments[0];
        assert!(first["start"].as_f64().unwrap() < first["end"].as_f64().unwrap());
        assert!(body["speech_seconds"].as_f64().unwrap() <= body["duration"].as_f64().unwrap());
        let (status, strict) =
            post_wav_fields("/v1/audio/vad", SPEECH_WAV, &[("threshold", "0.95")]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            strict["speech_seconds"].as_f64().unwrap() <= body["speech_seconds"].as_f64().unwrap()
        );
    }

    #[tokio::test]
    async fn vad_reports_no_segments_for_silence() {
        let (status, body) = post_audio_fields("/v1/audio/vad", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["segments"], json!([]));
        assert_eq!(body["speech_seconds"], 0.0);
        assert_eq!(body["speech_ratio"], 0.0);
        assert_eq!(body["duration"], 0.2);
    }

    #[tokio::test]
    async fn vad_rejects_bad_parameters_with_invalid_request_error() {
        for fields in [
            ("threshold", "0.01"),
            ("threshold", "0.99"),
            ("threshold", "loud"),
            ("min_speech_ms", "-5"),
            ("speech_pad_ms", "99999999"),
            ("unknown", "1"),
        ] {
            let (status, body) = post_audio_fields("/v1/audio/vad", &[fields]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{fields:?}");
            assert_eq!(body["error"]["code"], "invalid_request_error", "{fields:?}");
        }
    }

    #[tokio::test]
    async fn embeddings_fingerprint_the_requested_segments() {
        let segments = r#"[{"start": 0.3, "end": 2.9}, {"start": 3.0, "end": 3.2}]"#;
        let (status, body) = post_wav_fields(
            "/v1/audio/embeddings",
            SPEECH_WAV,
            &[("segments", segments)],
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["model"], "campplus-voxceleb-v1");
        assert_eq!(body["dim"], 512);
        assert_eq!(body["duration"], 6.165);
        let entries = body["segments"].as_array().unwrap();
        assert_eq!(entries[0]["embedding"].as_array().unwrap().len(), 512);
        assert!(entries[1]["embedding"].is_null());
    }

    #[tokio::test]
    async fn embeddings_reject_bad_parameters_with_invalid_request_error() {
        for fields in [
            ("encoding_format", "hex"),
            ("segments", "not json"),
            ("segments", r#"[{"start": 2, "end": 1}]"#),
            ("unknown", "1"),
        ] {
            let (status, body) = post_audio_fields("/v1/audio/embeddings", &[fields]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{fields:?}");
            assert_eq!(body["error"]["code"], "invalid_request_error", "{fields:?}");
        }
    }

    #[tokio::test]
    async fn diarize_labels_the_speech_fixture_and_rejects_bad_parameters() {
        let (status, body) = post_wav_fields("/v1/audio/diarize", SPEECH_WAV, &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["duration"], 6.165);
        let segments = body["segments"].as_array().unwrap();
        assert!(!segments.is_empty());
        assert_eq!(segments[0]["type"], "transcript.text.segment");
        assert_eq!(segments[0]["speaker"], "A");
        for fields in [
            ("threshold", "2"),
            ("max_speakers", "0"),
            ("segments", "not json"),
            ("known_speaker_names[]", "Ann"),
            ("unknown", "1"),
        ] {
            let (status, body) = post_audio_fields("/v1/audio/diarize", &[fields]).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{fields:?}");
            assert_eq!(body["error"]["code"], "invalid_request_error", "{fields:?}");
        }
    }

    #[tokio::test]
    async fn vad_from_the_lan_without_a_token_is_unauthorized() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides::default(),
            Some(crate::network::NetworkMode::Lan),
        )
        .unwrap();
        *app.network_state.write().unwrap() = crate::network::NetworkReport::lan(Vec::new());
        let router = gated_router(app.clone());
        let boundary = "X-BOUNDARY";
        let request = with_peer(
            Request::builder()
                .method("POST")
                .uri("/v1/audio/vad")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(multipart_body(
                    boundary,
                    &[],
                    &sample_wav_bytes(),
                )))
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn system_info_reports_the_vad_embedding_and_diarization_engines() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let request = build_request("GET", "/v1/local/system", None, &app.user_token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body["vad"],
            json!({"engine": "silero-v5", "sample_rate": 16000})
        );
        assert_eq!(
            body["speaker_embedding"],
            json!({"engine": "campplus-voxceleb-v1", "dim": 512, "sample_rate": 16000})
        );
        assert_eq!(
            body["diarization"],
            json!({"engine": "campplus-voxceleb-v1-average-linkage", "max_speakers": 26})
        );
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn transcriptions_reject_target_language_as_an_unknown_field() {
        let (status, body) = post_audio_fields(
            "/v1/audio/transcriptions",
            &[("model", "default"), ("target_language", "de")],
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], "unsupported_capability");
    }

    #[tokio::test]
    async fn translations_accept_target_language_and_reach_the_model_check() {
        // Field shape passes; with no model selected the request then stops at
        // the model check, which proves the field was not rejected.
        let (status, body) = post_audio_fields(
            "/v1/audio/translations",
            &[("model", "default"), ("target_language", "de")],
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "server_not_ready");
    }

    #[tokio::test]
    async fn translations_duplicate_target_language_is_400() {
        let (status, body) = post_audio_fields(
            "/v1/audio/translations",
            &[("target_language", "de"), ("target_language", "fr")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "duplicate_field");
    }

    #[test]
    fn a_stream_that_outlasts_the_wait_is_engine_busy_stream_active() {
        let error = queue_api_error(crate::queue::QueueError::StreamActive);
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.code, "engine_busy");
        assert_eq!(error.details, Some(json!({"reason": "stream_active"})));
    }

    #[tokio::test]
    async fn both_endpoints_accept_a_priority_and_reach_the_model_check() {
        for uri in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
            for priority in ["interactive", "normal"] {
                let (status, body) = post_audio_fields(uri, &[("priority", priority)]).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri} {priority}");
                assert_eq!(body["error"]["code"], "server_not_ready");
            }
        }
    }

    #[tokio::test]
    async fn subtitle_formats_are_accepted_on_both_endpoints_and_reach_the_model_check() {
        for uri in ["/v1/audio/transcriptions", "/v1/audio/translations"] {
            for format in ["srt", "vtt"] {
                let (status, body) = post_audio_fields(uri, &[("response_format", format)]).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri} {format}");
                assert_eq!(body["error"]["code"], "server_not_ready");
            }
        }
    }

    #[tokio::test]
    async fn subtitle_text_is_served_as_plain_text() {
        let body = "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nHi\n\n";
        let response = formatted_into_response(Formatted::PlainText(body.to_string()));
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[axum::http::header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(bytes, body.as_bytes());
    }

    #[tokio::test]
    async fn an_unknown_priority_is_400() {
        let (status, body) =
            post_audio_fields("/v1/audio/transcriptions", &[("priority", "urgent")]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "invalid_priority");
    }

    #[tokio::test]
    async fn a_duplicate_priority_is_400() {
        let (status, body) = post_audio_fields(
            "/v1/audio/transcriptions",
            &[("priority", "normal"), ("priority", "interactive")],
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "duplicate_field");
    }

    /// `POST /models/manage/unload` frees the loaded model but, unlike
    /// `DELETE /models/manage/default`, keeps the saved default.
    #[tokio::test]
    async fn unload_keeps_the_saved_default_but_deselect_clears_it() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        app.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO settings(key,value) VALUES('selected_model','some-model')",
                [],
            )
            .unwrap();

        let request = build_request("POST", "/models/manage/unload", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body, json!({"unloaded": true, "loaded": false}));
        assert_eq!(selected_id(&app).unwrap().as_deref(), Some("some-model"));

        let request = build_request("DELETE", "/models/manage/default", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(selected_id(&app).unwrap(), None);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `POST /models/manage/{id}/load` refuses a model that is not installed, and
    /// `POST /models/manage/{id}/unload` of a model that is not loaded changes nothing.
    #[tokio::test]
    async fn loading_a_missing_model_is_refused_and_unloading_one_not_loaded_changes_nothing() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();

        let request = build_request("POST", "/models/manage/no-such-model/load", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert!(response.status().is_client_error(), "{}", response.status());

        let request = build_request("POST", "/models/manage/no-such-model/unload", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            body,
            json!({"model": "no-such-model", "unloaded": false, "loaded": false})
        );

        // A running request holds the queue; unloading a model it does not use still answers.
        let busy = app.inference.acquire_unbounded().await.unwrap();
        let request = build_request("POST", "/models/manage/no-such-model/unload", None, &token);
        let response =
            tokio::time::timeout(Duration::from_secs(5), router(app.clone()).oneshot(request))
                .await
                .expect("unload waited for the queue")
                .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(busy);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_rejects_nonexistent_or_relative_user_models_dir() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        for body in [
            r#"{"user_models_dir":"relative\\path"}"#,
            r#"{"user_models_dir":"C:\\definitely-not-a-real-directory-xyz-123"}"#,
        ] {
            let request = Request::builder()
                .method("PATCH")
                .uri("/v1/local/config")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "body: {body}");
        }
        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn patch_config_accepts_and_round_trips_an_existing_absolute_user_models_dir() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let dropdir_json = serde_json::to_string(&dropdir.to_string_lossy()).unwrap();

        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(
                "{{\"user_models_dir\":{dropdir_json}}}"
            )))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let get_request = Request::builder()
            .method("GET")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(get_request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["user_models_dir"], dropdir.to_string_lossy().as_ref());

        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
        std::fs::remove_dir_all(dropdir.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn refresh_returns_202_and_the_operation_completes() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        // Point the drop-in folder at an empty temp dir so the scan never
        // touches the real per-user models folder of whoever runs the tests.
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let dropdir_json = serde_json::to_string(&dropdir.to_string_lossy()).unwrap();
        let patch_request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(
                "{{\"user_models_dir\":{dropdir_json}}}"
            )))
            .unwrap();
        let response = router.clone().oneshot(patch_request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let request = Request::builder()
            .method("POST")
            .uri("/models/manage/refresh")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        let operation_id = body["operation_id"].as_str().unwrap().to_owned();

        let mut state = String::new();
        for _ in 0..100 {
            let get_request = Request::builder()
                .method("GET")
                .uri(format!("/models/manage/operations/{operation_id}"))
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(get_request).await.unwrap();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let record: Value = serde_json::from_slice(&bytes).unwrap();
            state = record["state"].as_str().unwrap().to_owned();
            if state != "queued" && state != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            state == "completed" || state == "failed",
            "operation did not finish: {state}"
        );

        drop(router);
        drop(app);
        // A background refresh can still hold a file briefly; a leftover temp dir is harmless.
        let _ = std::fs::remove_dir_all(path.canonicalize().unwrap());
    }

    #[tokio::test]
    async fn remove_of_user_folder_model_keeps_the_file() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let file_path = dropdir.join("mine.gguf");
        std::fs::write(&file_path, b"user file bytes").unwrap();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES('custom-mine-abc12345',?1,'x','user_folder')",
                rusqlite::params![file_path.to_string_lossy().as_ref()],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("DELETE")
            .uri("/models/manage/custom-mine-abc12345")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["file_deleted"], false);
        assert!(file_path.exists());
        assert!(installed_file(&app, "custom-mine-abc12345")
            .unwrap()
            .is_none());

        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
        std::fs::remove_dir_all(dropdir.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn select_of_a_needs_verification_model_is_refused() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let dropdir = parent.join(format!("stt-server-dropin-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dropdir).unwrap();
        let file_path = dropdir.join("mine.gguf");
        std::fs::write(&file_path, b"user file bytes").unwrap();
        {
            let db = app.db.lock().unwrap();
            db.execute(
                "INSERT INTO installed(id,path,sha256,source,needs_verification) VALUES('custom-mine-abc12345',?1,'x','user_folder',1)",
                rusqlite::params![file_path.to_string_lossy().as_ref()],
            )
            .unwrap();
        }
        let router = router(app.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/models/manage/custom-mine-abc12345/default")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "needs_verification");

        drop(router);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
        std::fs::remove_dir_all(dropdir.canonicalize().unwrap()).unwrap();
    }

    fn with_peer(mut request: Request<Body>, peer: SocketAddr) -> Request<Body> {
        request.extensions_mut().insert(ConnectInfo(peer));
        request
    }

    fn loopback_peer() -> SocketAddr {
        "127.0.0.1:55555".parse().unwrap()
    }

    fn lan_peer() -> SocketAddr {
        "192.168.1.50:55555".parse().unwrap()
    }

    #[test]
    fn caller_is_loopback_accepts_v4_and_v6_loopback_only() {
        assert!(caller_is_loopback("127.0.0.1:1".parse().unwrap()));
        assert!(caller_is_loopback("[::1]:1".parse().unwrap()));
        assert!(!caller_is_loopback(lan_peer()));
        assert!(!caller_is_loopback("0.0.0.0:1".parse().unwrap()));
    }

    #[tokio::test]
    async fn health_reports_version_and_api_level() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = router(app.clone());
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["api_level"], API_LEVEL);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `default_model`/`loaded_model` (the "openai-model-per-request" goal):
    /// both `null` when nothing has ever been selected or loaded.
    #[tokio::test]
    async fn health_and_readiness_report_default_and_loaded_model_fields() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());

        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["default_model"].is_null());
        assert!(body["loaded_model"].is_null());

        let request = Request::builder()
            .method("GET")
            .uri("/readiness")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["default_model"].is_null());
        assert!(body["loaded_model"].is_null());
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn health_reports_local_mode_by_default_with_no_reason_or_addresses() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = router(app.clone());
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["network"]["mode"], "local");
        assert_eq!(body["network"]["effective"], "local");
        assert!(body["network"].get("reason").is_none());
        assert!(body["network"].get("addresses").is_none());
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn health_reports_custom_mode_for_an_explicit_host_override() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides {
                models_dir: None,
                host: Some("0.0.0.0".to_owned()),
                port: None,
                cors_origins: None,
            },
            None,
        )
        .unwrap();
        let router = router(app.clone());
        let request = Request::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["network"]["mode"], "custom");
        assert_eq!(body["network"]["effective"], "custom");
        assert_eq!(body["network"]["addresses"][0], "0.0.0.0");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// `network_gate` is only attached in `run_http_full`, not the shared
    /// `router()` (see the comment where it's attached) -- built here
    /// directly the same way, so these tests exercise it without spinning up
    /// a real TCP listener.
    fn gated_router(app: Arc<App>) -> Router {
        router(app.clone()).layer(axum::middleware::from_fn_with_state(app, network_gate))
    }

    #[tokio::test]
    async fn network_gate_allows_health_from_anywhere_ungated() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = gated_router(app.clone());
        let request = with_peer(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn network_gate_rejects_lan_peer_when_mode_is_local() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = gated_router(app.clone());
        let request = with_peer(
            Request::builder()
                .uri("/v1/local/system")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "network_not_private");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn network_gate_allows_loopback_peer_regardless_of_mode() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = gated_router(app.clone());
        let request = with_peer(
            Request::builder()
                .uri("/v1/local/system")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            loopback_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn network_gate_allows_lan_peer_once_the_live_report_says_lan() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides::default(),
            Some(crate::network::NetworkMode::Lan),
        )
        .unwrap();
        let token = app.token.clone();
        // Simulate what the initial-detection step in `run_http_full` (or a
        // periodic recheck) would write once Windows reports a Private
        // network -- this test does not shell out to PowerShell.
        *app.network_state.write().unwrap() = crate::network::NetworkReport::lan(Vec::new());
        let router = gated_router(app.clone());
        let request = with_peer(
            Request::builder()
                .uri("/v1/local/system")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn network_gate_allows_a_custom_host_override_from_any_peer() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides {
                models_dir: None,
                host: Some("0.0.0.0".to_owned()),
                port: None,
                cors_origins: None,
            },
            None,
        )
        .unwrap();
        let token = app.token.clone();
        let router = gated_router(app.clone());
        let request = with_peer(
            Request::builder()
                .uri("/v1/local/system")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_patch_rejects_invalid_network_mode() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"network_mode":"public"}"#))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "invalid_network_mode");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_patch_accepts_a_valid_network_mode_and_reports_restart_required() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"network_mode":"lan"}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["network_mode"], "lan");
        assert_eq!(body["restart_required"], true);

        let request = Request::builder()
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["network_mode"], "lan");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn shutdown_without_token_is_unauthorized() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let router = router(app.clone());
        let request = with_peer(
            Request::builder()
                .method("POST")
                .uri("/v1/local/shutdown")
                .body(Body::empty())
                .unwrap(),
            loopback_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn shutdown_from_non_loopback_peer_is_forbidden_even_with_a_valid_token() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = with_peer(
            Request::builder()
                .method("POST")
                .uri("/v1/local/shutdown")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            lan_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn shutdown_from_loopback_with_valid_token_succeeds_and_fires_the_signal() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        *app.shutdown.lock().unwrap() = Some(tx);
        let router = router(app.clone());
        let request = with_peer(
            Request::builder()
                .method("POST")
                .uri("/v1/local/shutdown")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
            loopback_peer(),
        );
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        rx.await.expect("shutdown signal should have fired");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_get_reports_effective_and_stored_bind() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = crate::app::open_app_at_full(
            path.clone(),
            crate::app::RuntimeLimits::default(),
            crate::app::BindOverrides {
                models_dir: None,
                host: Some("0.0.0.0".to_owned()),
                port: Some(54400),
                cors_origins: None,
            },
            None,
        )
        .unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["bind"], "0.0.0.0:54400");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_patch_rejects_invalid_bind_host_and_port() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"bind_host":"not-an-ip"}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"bind_port":0}"#))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn config_patch_accepts_valid_bind_host_and_port_and_reports_restart_required() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let router = router(app.clone());
        let request = Request::builder()
            .method("PATCH")
            .uri("/v1/local/config")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"bind_host":"0.0.0.0","bind_port":54402}"#))
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["restart_required"], true);
        let (stored_host, stored_port) = crate::store::bind_settings(&app).unwrap();
        assert_eq!(stored_host.as_deref(), Some("0.0.0.0"));
        assert_eq!(stored_port, Some(54402));
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// Route classification for the "Access levels on a shared server" goal
    /// (see `docs/client-contract.md`'s route table). Each entry is
    /// (method, path, body) for a route that must be reachable with the
    /// user token; junk ids are fine since `authorize` runs before any
    /// business logic touches them.
    fn user_routes() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
        vec![
            ("GET", "/readiness", None),
            ("GET", "/v1/models", None),
            ("GET", "/models/manage", None),
            ("GET", "/v1/registry", None),
            ("GET", "/models/manage/default", None),
            ("GET", "/v1/local/system", None),
            ("GET", "/models/manage/recommendations", None),
            ("GET", "/models/manage/operations/not-a-real-id", None),
        ]
    }

    /// Admin-only routes: install, import, verify, cancel, select, unload,
    /// remove, refresh drop-in, PATCH config, shutdown. `import` needs a
    /// well-formed (if empty) multipart body or axum's extractor rejects the
    /// request before `authorize` ever runs.
    fn admin_routes() -> Vec<(&'static str, &'static str, Option<&'static str>)> {
        vec![
            ("GET", "/v1/local/config", None),
            ("PATCH", "/v1/local/config", Some(r#"{}"#)),
            ("POST", "/models/manage/refresh", None),
            ("DELETE", "/models/manage/default", None),
            ("POST", "/models/manage/unload", None),
            ("POST", "/models/manage/not-a-real-id/default", None),
            ("DELETE", "/models/manage/not-a-real-id", None),
            ("POST", "/models/manage/not-a-real-id/download", None),
            ("POST", "/models/manage/not-a-real-id/verify", None),
            (
                "POST",
                "/models/manage/operations/not-a-real-id/cancel",
                None,
            ),
        ]
    }

    fn build_request(
        method: &str,
        path: &str,
        body: Option<&'static str>,
        token: &str,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        builder
            .body(body.map(Body::from).unwrap_or_else(Body::empty))
            .unwrap()
    }

    #[tokio::test]
    async fn user_token_is_allowed_on_every_user_route() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let user_token = app.user_token.clone();
        for (method, route_path, body) in user_routes() {
            let router = router(app.clone());
            let request = build_request(method, route_path, body, &user_token);
            let response = router.oneshot(request).await.unwrap();
            assert_ne!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {route_path} should accept the user token"
            );
            assert_ne!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {route_path} should accept the user token"
            );
        }
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn user_token_is_forbidden_with_admin_required_on_every_admin_route() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let user_token = app.user_token.clone();
        for (method, route_path, body) in admin_routes() {
            let router = router(app.clone());
            let request = build_request(method, route_path, body, &user_token);
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {route_path} should reject the user token with 403"
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let json_body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                json_body["error"]["code"], "admin_required",
                "{method} {route_path} should report admin_required"
            );
        }

        // The shutdown endpoint is loopback-gated ahead of auth, so it needs
        // its own request with peer info.
        let shutdown_router = router(app.clone());
        let request = with_peer(
            Request::builder()
                .method("POST")
                .uri("/v1/local/shutdown")
                .header("authorization", format!("Bearer {user_token}"))
                .body(Body::empty())
                .unwrap(),
            loopback_peer(),
        );
        let response = shutdown_router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json_body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json_body["error"]["code"], "admin_required");

        // Import needs a syntactically valid (if empty) multipart body.
        let import_router = router(app.clone());
        let request = Request::builder()
            .method("POST")
            .uri("/models/manage/import")
            .header("authorization", format!("Bearer {user_token}"))
            .header("content-type", "multipart/form-data; boundary=X")
            .body(Body::from("--X--\r\n"))
            .unwrap();
        let response = import_router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn admin_token_is_allowed_on_every_route_user_and_admin() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let admin_token = app.token.clone();
        for (method, route_path, body) in
            user_routes().into_iter().chain(admin_routes().into_iter())
        {
            let router = router(app.clone());
            let request = build_request(method, route_path, body, &admin_token);
            let response = router.oneshot(request).await.unwrap();
            assert_ne!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {route_path} should accept the admin token"
            );
            assert_ne!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {route_path} should accept the admin token"
            );
        }
        // `refresh` (and possibly other admin routes above) spawns a
        // background `tokio::spawn` task that touches the data dir; give it
        // a moment to finish before deleting the dir, or Windows can refuse
        // the delete with "used by another process" (see
        // `refresh_returns_202_and_the_operation_completes` for the same
        // pattern, polled instead of slept there because it asserts on the
        // outcome; here we only need it to be done, not what it did).
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(app);
        // A background refresh can still hold a file briefly; a leftover temp dir is harmless.
        let _ = std::fs::remove_dir_all(path.canonicalize().unwrap());
    }

    /// The old `/v1/local/models*`, `/v1/local/recommendations` and
    /// `/v1/local/operations*` paths were removed outright (no clients yet,
    /// per the `openai-model-per-request` goal's second slice) and must 404,
    /// not fall through to some other handler.
    #[tokio::test]
    async fn old_local_models_paths_are_gone() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let old_paths: Vec<(&str, &str)> = vec![
            ("GET", "/v1/local/models"),
            ("GET", "/v1/local/models/selected"),
            ("DELETE", "/v1/local/models/selected"),
            ("GET", "/v1/local/recommendations"),
            ("POST", "/v1/local/models/refresh"),
            ("POST", "/v1/local/models/not-a-real-id/select"),
            ("POST", "/v1/local/models/not-a-real-id/load"),
            ("POST", "/v1/local/models/not-a-real-id/install"),
            ("POST", "/v1/local/models/not-a-real-id/verify"),
            ("DELETE", "/v1/local/models/not-a-real-id"),
            ("POST", "/v1/local/models/import"),
            ("POST", "/v1/local/models/import-user"),
            ("GET", "/v1/local/operations/not-a-real-id"),
            ("POST", "/v1/local/operations/not-a-real-id/cancel"),
        ];
        for (method, route_path) in old_paths {
            let router = router(app.clone());
            let request = build_request(method, route_path, None, &token);
            let response = router.oneshot(request).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{method} {route_path} should 404: the old path was removed"
            );
        }
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// Axum matches a literal path segment ahead of a `{id}` capture
    /// regardless of registration order, but this pins that behaviour for
    /// every static suffix under `/models/manage` that could otherwise be
    /// shadowed by `/models/manage/{id}` or `/models/manage/{id}/...`: an id
    /// literally named `default`, `refresh`, `import`, `import-user`,
    /// `recommendations` or `operations` must never reach `remove_model`/
    /// `select_model`/etc instead of the intended static handler.
    #[tokio::test]
    async fn static_models_manage_routes_take_precedence_over_id_capture() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();

        // GET /models/manage/default must hit `selected_model`, not
        // `remove_model` misrouted, or `openai_model_by_id`-style 404 for an
        // id literally called "default". With nothing selected yet this is a
        // 200 with a "no default set" shape (or 404 with a `no_default`-style
        // code), never the generic `model_not_installed` a stray id lookup
        // would produce.
        let router1 = router(app.clone());
        let request = build_request("GET", "/models/manage/default", None, &token);
        let response = router1.oneshot(request).await.unwrap();
        assert_ne!(
            response.status(),
            StatusCode::NOT_FOUND,
            "GET /models/manage/default must not be swallowed by /models/manage/{{id}}"
        );

        // POST /models/manage/refresh must hit `refresh_models` (202/200),
        // never `select_model` treating "refresh" as a model id (which would
        // 404 model_not_installed with the same status but is the wrong
        // handler -- checked indirectly via the recommendations/import routes
        // below returning their own distinct shapes).
        let router2 = router(app.clone());
        let request = build_request("POST", "/models/manage/refresh", None, &token);
        let response = router2.oneshot(request).await.unwrap();
        assert!(
            response.status() == StatusCode::OK || response.status() == StatusCode::ACCEPTED,
            "POST /models/manage/refresh must hit refresh_models, got {}",
            response.status()
        );

        // GET /models/manage/recommendations must hit `recommendations`
        // (200), not `openai_model_by_id`/`remove_model`-style handling of an
        // id named "recommendations".
        let router3 = router(app.clone());
        let request = build_request("GET", "/models/manage/recommendations", None, &token);
        let response = router3.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // GET /models/manage/operations/{id} must hit `operation`'s own
        // not-found handling for a bogus operation id, distinguishable from
        // routing failure only in that the route exists at all -- covered by
        // `user_routes()` above; here we additionally check the literal
        // "operations" segment isn't captured as a model id by asserting the
        // cancel route is also reachable (POST, admin token).
        let router4 = router(app.clone());
        let request = build_request(
            "POST",
            "/models/manage/operations/not-a-real-id/cancel",
            None,
            &token,
        );
        let response = router4.oneshot(request).await.unwrap();
        // A bogus operation id is itself a legitimate 404, so status alone
        // can't distinguish "routed to cancel_operation, which reported
        // operation_not_found" from "the route never matched"; the error
        // code can.
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "operation_not_found");

        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(app);
        // A background refresh can still hold a file briefly; a leftover temp dir is harmless.
        let _ = std::fs::remove_dir_all(path.canonicalize().unwrap());
    }
}

/// Port fallback for several users on one PC (see the `install-scope-and-
/// shared-access` goal, "Several users on one PC"): a per-user server whose
/// port was only preferred (not given via an explicit `--port`) falls back
/// to a free loopback port when the preferred one is taken; a machine-wide
/// server, and any server given an explicit `--port`, always fails clearly
/// instead.
#[cfg(test)]
mod port_fallback_tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("stt-port-fallback-test-{}", Uuid::new_v4()))
    }

    /// Occupies a loopback port and hands back both the port number and the
    /// listener (dropping it would free the port again).
    async fn occupy_a_port() -> (u16, tokio::net::TcpListener) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (port, listener)
    }

    #[tokio::test]
    async fn per_user_falls_back_to_a_free_port_when_preferred_one_is_busy() {
        let (busy_port, _occupying_listener) = occupy_a_port().await;
        let data_dir = temp_dir();

        // Persist the "preferred" (busy) port as a stored setting -- picked
        // up the same way a real default/configured port would be -- before
        // the server ever opens, so it isn't a race with `run_http_full`
        // reading it at startup. Crucially this is a stored setting, not an
        // explicit `--port` (`bind_overrides.port` stays `None` below), which
        // is what makes fallback eligible at all.
        {
            let app = crate::app::open_app_at(data_dir.clone()).unwrap();
            app.db
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)",
                    params![crate::store::SETTING_BIND_PORT, busy_port.to_string()],
                )
                .unwrap();
            drop(app);
        }

        let dir = data_dir.clone();
        let task = tokio::spawn(async move {
            let _ = run_http_full(
                dir,
                Default::default(),
                crate::app::BindOverrides {
                    models_dir: None,
                    host: Some("127.0.0.1".to_owned()),
                    port: None,
                    cors_origins: None,
                },
                None,
                crate::app::InstallScope::PerUser,
                std::future::pending::<()>(),
            )
            .await;
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let info = loop {
            if let Some(info) = crate::discovery::read_server_json(&data_dir) {
                break info;
            }
            if std::time::Instant::now() >= deadline {
                task.abort();
                panic!("server never wrote server.json");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        assert_ne!(
            info.port, busy_port,
            "must not have bound the already-occupied port"
        );
        assert!(info.port > 0);

        task.abort();
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn explicit_port_fails_clearly_instead_of_falling_back() {
        let (busy_port, _occupying_listener) = occupy_a_port().await;
        let data_dir = temp_dir();
        let overrides = crate::app::BindOverrides {
            models_dir: None,
            host: Some("127.0.0.1".to_owned()),
            port: Some(busy_port),
            cors_origins: None,
        };
        let result = run_http_full(
            data_dir.clone(),
            Default::default(),
            overrides,
            None,
            crate::app::InstallScope::PerUser,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(result, Err(ServeError::BindFailed(_))));
        assert!(crate::discovery::read_server_json(&data_dir).is_none());
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn machine_wide_fails_clearly_instead_of_falling_back() {
        let (busy_port, _occupying_listener) = occupy_a_port().await;
        let data_dir = temp_dir();
        let overrides = crate::app::BindOverrides {
            models_dir: None,
            host: Some("127.0.0.1".to_owned()),
            // Not an explicit `--port` -- only the scope should be what
            // stops the fallback here.
            port: None,
            cors_origins: None,
        };
        {
            let app = crate::app::open_app_at(data_dir.clone()).unwrap();
            app.db
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO settings(key,value) VALUES(?1,?2)",
                    params![crate::store::SETTING_BIND_PORT, busy_port.to_string()],
                )
                .unwrap();
            drop(app);
        }
        let result = run_http_full(
            data_dir.clone(),
            Default::default(),
            overrides,
            None,
            crate::app::InstallScope::MachineWide,
            std::future::pending::<()>(),
        )
        .await;
        assert!(matches!(result, Err(ServeError::BindFailed(_))));
        assert!(crate::discovery::read_server_json(&data_dir).is_none());
        let _ = std::fs::remove_dir_all(&data_dir);
    }
}

/// Smart loading over HTTP: the load call, keep_alive and the default keep-alive setting (the
/// keep-alive, expiry and eviction rules themselves are tested in `crate::residency`).
#[cfg(test)]
mod smart_loading_tests {
    use super::*;
    use crate::app::open_app_at;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;
    use uuid::Uuid;

    fn load_request(
        method: &str,
        path: &str,
        body: Option<&'static str>,
        token: &str,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {token}"));
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        builder
            .body(body.map(Body::from).unwrap_or_else(Body::empty))
            .unwrap()
    }

    async fn json_of(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The load call answers at once with `state: "loading"` and loads in the background; the
    /// state endpoint shows the load; a chat request for the model joins it and reports its
    /// failure (this file is not a GGUF, so llama.cpp is never opened); `keep_alive: 0` unloads.
    #[tokio::test]
    async fn the_load_call_answers_before_the_load_ends_and_keep_alive_zero_unloads() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let file = path.join("not-a-model.gguf");
        std::fs::write(&file, b"not a gguf file").unwrap();
        app.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO installed(id,path,sha256,source) VALUES('llm-fake',?1,'x','ollama')",
                params![file.to_string_lossy()],
            )
            .unwrap();

        let started = std::time::Instant::now();
        let request = load_request(
            "POST",
            "/models/manage/llm-fake/load",
            Some(r#"{"keep_alive":"30m"}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = json_of(response).await;
        assert_eq!(body["state"], "loading");
        assert_eq!(body["kind"], "llm");
        assert_eq!(body["keep_alive"], "1800s");

        // A chat request waits for the load (or loads itself) and gets its failure, not a hang.
        let request = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"model":"llm-fake","messages":[{"role":"user","content":"hi"}],"keep_alive":"5m"}"#,
            ))
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            router(app.clone()).oneshot(request),
        )
        .await
        .expect("the chat request hung")
        .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(
            json_of(response).await["error"]["code"],
            "model_load_failed"
        );

        let request = load_request("GET", "/models/manage/loaded", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_of(response).await;
        assert_eq!(body["default_keep_alive"], "300s");
        assert!(body["data"]
            .as_array()
            .unwrap()
            .iter()
            .all(|model| model["model"] != "llm-fake" || model["state"] == "loading"));

        // keep_alive 0 unloads at once (nothing is loaded here, so nothing changes).
        let request = load_request(
            "POST",
            "/models/manage/llm-fake/load",
            Some(r#"{"keep_alive":0}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_of(response).await["state"], "unloaded");

        // A bad keep_alive is refused.
        let request = load_request(
            "POST",
            "/models/manage/llm-fake/load",
            Some(r#"{"keep_alive":"soon"}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Let the background load finish before the folder goes.
        for _ in 0..100 {
            if app.residency.loading_role("llm-fake").is_none() && Arc::strong_count(&app) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }

    /// The default keep-alive is a live setting: PATCH sets it, GET shows it, null restores 5m.
    #[tokio::test]
    async fn the_default_keep_alive_is_a_live_setting() {
        let parent = std::env::temp_dir().canonicalize().unwrap();
        let path = parent.join(format!("stt-server-test-{}", Uuid::new_v4()));
        let app = open_app_at(path.clone()).unwrap();
        let token = app.token.clone();
        let request = load_request(
            "PATCH",
            "/v1/local/config",
            Some(r#"{"keep_alive":"30m"}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_of(response).await["keep_alive"], "1800s");
        assert_eq!(
            crate::residency::default_keep_alive(&app),
            crate::residency::KeepAlive::For(Duration::from_secs(1800))
        );
        let request = load_request("GET", "/v1/local/config", None, &token);
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(json_of(response).await["keep_alive"], "1800s");
        let request = load_request(
            "PATCH",
            "/v1/local/config",
            Some(r#"{"keep_alive":"later"}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let request = load_request(
            "PATCH",
            "/v1/local/config",
            Some(r#"{"keep_alive":null}"#),
            &token,
        );
        let response = router(app.clone()).oneshot(request).await.unwrap();
        assert_eq!(json_of(response).await["keep_alive"], "300s");
        drop(app);
        std::fs::remove_dir_all(path.canonicalize().unwrap()).unwrap();
    }
}
