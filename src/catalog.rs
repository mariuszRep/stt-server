use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::app::App;
use crate::capabilities;
use crate::errors::{ApiError, ApiResult};
use crate::registry;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogFile {
    pub filename: String,
    pub quant: String,
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelClaims {
    pub streaming: bool,
    pub translate: bool,
    pub lang_detect: bool,
    pub timestamps: String,
}

/// The job a model does for a client; a server keeps one model ready per role.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelRole {
    /// Speech-to-text, the role of every model in the Handy catalog.
    #[default]
    Dictation,
    /// Chat completions.
    Language,
    /// Text embeddings (`/v1/embeddings`).
    Embeddings,
}

impl ModelRole {
    /// The `roles` entry of a model row.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dictation => "dictation",
            Self::Language => "language",
            Self::Embeddings => "embeddings",
        }
    }

    /// The `type` of a model row.
    pub fn model_type(self) -> &'static str {
        match self {
            Self::Dictation => "speech",
            Self::Language => "language",
            Self::Embeddings => "embedding",
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CatalogModel {
    pub id: String,
    pub revision: String,
    pub slug: String,
    pub name: String,
    pub architecture: String,
    pub family: String,
    /// The Handy catalog has no such key: every model there is a dictation model.
    #[serde(default, skip_serializing_if = "is_dictation")]
    pub role: ModelRole,
    /// Size class as the catalog writes it (`0.6B`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The upstream model the GGUF was converted from (`nvidia/parakeet-unified-en-0.6b`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_model: Option<String>,
    pub license: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_count: Option<u32>,
    /// An embedding model trained Matryoshka-style: its vectors keep their meaning when cut to a
    /// shorter length, so `dimensions` may shorten them. The lengths it was trained at, longest
    /// (its own) first. `None`: `dimensions` may only name the model's own length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matryoshka_dimensions: Option<Vec<u32>>,
    pub languages: Vec<String>,
    pub capabilities: ModelClaims,
    pub speed_score: Option<u32>,
    pub accuracy_score: Option<u32>,
    pub files: Vec<CatalogFile>,
    pub default_quant: String,
    pub recommended: bool,
    pub recommended_rank: Option<u32>,
    /// Mirror information is not implemented yet; kept deserializable so the
    /// embedded catalog stays byte-identical to upstream and forward-compatible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirrors: Option<Value>,
}

#[derive(Deserialize)]
pub struct Catalog {
    /// The catalog format's own version (`2`), reported by `/models/manage`,
    /// `/v1/registry` and `/v1/local/system`.
    pub catalog_version: u32,
    /// When the catalog was generated upstream (ISO 8601, as the file writes it).
    pub generated_at: String,
    /// Unused (user decision): we do not use Handy's `blob.handy.computer`
    /// mirror without that project's permission, so downloads are
    /// HuggingFace-only (see `download::candidate_urls`). Kept deserializable
    /// so the embedded catalog JSON stays byte-identical to upstream.
    #[serde(default)]
    pub mirrors: Vec<String>,
    pub models: Vec<CatalogModel>,
}

/// Which catalog the server was built with: what clients read to know how old the model list is.
#[derive(Debug, Clone)]
pub struct CatalogInfo {
    pub catalog_version: u32,
    pub generated_at: String,
}

impl CatalogInfo {
    pub fn to_json(&self) -> Value {
        json!({"catalog_version": self.catalog_version, "generated_at": self.generated_at})
    }

    /// Sets `catalog_version` and `generated_at` on the top level of a response body.
    pub fn stamp(&self, body: &mut Value) {
        for (key, value) in self.to_json().as_object().into_iter().flatten() {
            body[key] = value.clone();
        }
    }
}

fn is_dictation(role: &ModelRole) -> bool {
    *role == ModelRole::Dictation
}

/// This server's own language models (`catalog/language-models.json`), which come after Handy's
/// speech catalog in the one list.
pub fn language_models() -> Result<Vec<CatalogModel>, serde_json::Error> {
    let language: Catalog = serde_json::from_str(include_str!("../catalog/language-models.json"))?;
    Ok(language.models)
}

/// This server's own embedding models (`catalog/embedding-models.json`), after the language models.
pub fn embedding_models() -> Result<Vec<CatalogModel>, serde_json::Error> {
    let embedding: Catalog =
        serde_json::from_str(include_str!("../catalog/embedding-models.json"))?;
    Ok(embedding.models)
}

pub fn catalog_model<'a>(app: &'a App, id: &str) -> ApiResult<&'a CatalogModel> {
    app.catalog
        .iter()
        .find(|model| model.slug == id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "model_not_found", "Unknown model ID"))
}

/// Pure validation: resolve the requested quant (or the model's default when
/// absent/empty) to a catalog file. Returns 400 invalid_quant when unknown.
pub fn resolve_quant<'a>(
    model: &'a CatalogModel,
    requested: Option<&str>,
) -> ApiResult<&'a CatalogFile> {
    let quant = match requested {
        Some(value) if !value.is_empty() => value,
        _ => model.default_quant.as_str(),
    };
    model
        .files
        .iter()
        .find(|file| file.quant == quant)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_quant",
                format!("Unknown quant '{quant}' for model {}", model.slug),
            )
        })
}

/// Find a catalog model/file whose size and SHA-256 match a candidate
/// drop-in file, across every model and quant. Used by `crate::dropin` to
/// register a drop-in file under its catalog identity when the bytes match a
/// known artifact, regardless of which quant or model happened to produce it.
pub fn catalog_match_by_hash<'a>(
    catalog: &'a [CatalogModel],
    size_bytes: u64,
    sha256: &str,
) -> Option<(&'a CatalogModel, &'a CatalogFile)> {
    for model in catalog {
        for file in &model.files {
            if file.size_bytes == size_bytes && file.sha256.eq_ignore_ascii_case(sha256) {
                return Some((model, file));
            }
        }
    }
    None
}

/// Catalog (unloaded) capability view: the *best truthful static answer*
/// derivable from architecture/catalog metadata alone, before any engine has
/// looked at the file. Unlike the effective (loaded-model) view in
/// `capabilities::EffectiveCaps`, nothing here has been verified against a
/// real run, so a claim the architecture does not rule out is reported
/// "unknown" (unverified), never "supported" outright; only a control the
/// catalog metadata or architecture itself rules out is "unsupported". This
/// mirrors how Handy trusts its per-architecture engine dispatch, not a
/// blanket claim field, to decide what is real; the catalog can only echo
/// the claim here, the selected-model endpoint (`EffectiveCaps`) gives the
/// live answer. See `docs/client-contract.md` for the documented difference
/// between the two endpoints.
pub fn capability_matrix(model: &CatalogModel) -> Value {
    match model.role {
        ModelRole::Language => return language_capabilities(),
        ModelRole::Embeddings => {
            return embedding_capabilities(model.matryoshka_dimensions.as_deref())
        }
        ModelRole::Dictation => {}
    }
    let multi_language = model.languages.len() > 1;
    let has_timestamps = model.capabilities.timestamps != "none";
    // Prompt/temperature are only wired in *our own code* through the
    // whisper run-extension slot (`run_plan::to_run_options`'s
    // `RunExtension::Whisper(WhisperRunOptions)`), so today they only ever
    // work on `architecture == "whisper"` — this is a statement about our
    // implementation, not a hard architecture limit in transcribe-cpp
    // (voxtral's own `capabilities.cpp` sets `FEATURE_INITIAL_PROMPT` too,
    // via its own free-text-instruction mechanism; we just haven't wired
    // that mechanism, hence `reason: "not_implemented"` rather than
    // `"model_lacks"` below for that case).
    let is_whisper_arch = model.architecture == "whisper";
    let is_parakeet_arch = model.architecture == "parakeet";
    // Timestamps: NOT architecture-restricted here. Verified against
    // transcribe-cpp-sys 0.2.3's vendored C++ (see the long comment on
    // `capabilities::EffectiveCaps::max_timestamp_granularity`) that this
    // catalog's own per-model `capabilities.timestamps` claim already
    // matches each architecture's real, engine-reported
    // `max_timestamp_kind` -- including `"token"` for gigaam-v3-*/medasr
    // and `"word"` for granite-speech-4.1-2b-plus, which an earlier,
    // Handy-copied "whisper/parakeet only" allowlist here incorrectly
    // reported as ruled out. Trust the catalog claim directly, like every
    // other control in this function.
    let claim = |claimed: bool, model_claim: Value, arch_ruled_out: bool| {
        if arch_ruled_out || !claimed {
            json!({
                "status": "unsupported",
                "reason": if !claimed { "model_lacks" } else { "not_implemented" },
                "evidence": "catalog_claim",
                "model_claim": model_claim,
            })
        } else {
            // Claimed by the catalog and not ruled out by architecture:
            // unverified until a real model is loaded.
            json!({
                "status": "unknown",
                "reason": "unverified",
                "evidence": "catalog_claim",
                "model_claim": model_claim,
            })
        }
    };
    // The catalog says whether a model translates, not into what: the targets
    // are unknown (null) until the model is loaded and reports its own.
    let mut translation = claim(
        model.capabilities.translate,
        json!(model.capabilities.translate),
        false,
    );
    translation["target_languages"] = if model.capabilities.translate {
        Value::Null
    } else {
        json!([])
    };
    // Subtitles are rendered from segment timestamps; only the loaded model confirms them.
    let subtitles = if has_timestamps {
        "unknown"
    } else {
        "unsupported"
    };
    let mut matrix = json!({
        "prompt": claim(is_whisper_arch, Value::Null, !is_whisper_arch),
        // Word boosting lives in the Parakeet decoder (transducer heads only,
        // which the catalog does not say): unverified until the model is loaded.
        "word_boost": claim(is_parakeet_arch, Value::Null, !is_parakeet_arch),
        "temperature": claim(is_whisper_arch, Value::Null, !is_whisper_arch),
        "language_hint": claim(
            multi_language && model.architecture != "granite",
            json!(model.languages),
            false,
        ),
        "language_detect": claim(model.capabilities.lang_detect, json!(model.capabilities.lang_detect), false),
        "translation": translation,
        "timestamp_granularity": claim(has_timestamps, json!(model.capabilities.timestamps), false),
        "streaming": claim(model.capabilities.streaming, json!(model.capabilities.streaming), false),
        "response_formats": {"json": "supported", "text": "supported", "verbose_json": "unknown", "srt": subtitles, "vtt": subtitles},
    });
    capabilities::add_unverified_engine_controls(&mut matrix);
    matrix
}

/// What chat completions honour on every language model. Tool calls depend on the model's chat
/// template, so they are known only once llama.cpp has read it.
pub fn language_capabilities() -> Value {
    let supported = json!({"status": "supported"});
    json!({
        "streaming": supported,
        "temperature": supported,
        "top_p": supported,
        "max_tokens": supported,
        "stop": supported,
        "seed": supported,
        "json_schema": supported,
        "tools": {"status": "unknown", "reason": "depends on the model's chat template"},
        "image_input": {"status": "unsupported", "reason": "not_implemented"},
    })
}

/// What `/v1/embeddings` honours on an embedding model. `dimensions` shortens the vectors only on
/// a Matryoshka model (`trained`: the lengths it was trained at).
pub fn embedding_capabilities(trained: Option<&[u32]>) -> Value {
    let dimensions = match trained {
        Some(lengths) => json!({"status": "supported", "trained_dimensions": lengths}),
        None => json!({"status": "unsupported", "reason": "model_lacks"}),
    };
    json!({
        "input_list": {"status": "supported"},
        "encoding_format": {"status": "supported", "values": ["float", "base64"]},
        "dimensions": dimensions,
        "token_input": {"status": "unsupported", "reason": "not_implemented"},
    })
}

pub fn model_view(model: &CatalogModel, installed_quant: Option<&str>) -> Value {
    let files: Vec<Value> = model
        .files
        .iter()
        .map(|file| {
            json!({
                "filename": file.filename,
                "quant": file.quant,
                "size_bytes": file.size_bytes,
                "sha256": file.sha256,
            })
        })
        .collect();
    let mut view = json!({
        "id": model.slug,
        "name": model.name,
        "upstream_id": model.id,
        "revision": model.revision,
        "architecture": model.architecture,
        "family": model.family,
        "license": model.license,
        "languages": model.languages,
        "model_capabilities": model.capabilities,
        "effective_capabilities": capability_matrix(model),
        "default_quant": model.default_quant,
        "files": files,
        "speed_score": model.speed_score,
        "accuracy_score": model.accuracy_score,
        "benchmark_source": "Handy catalog generated 2026-08-17; scores are derived display values, not local measurements",
        "recommended": model.recommended,
        "recommended_rank": model.recommended_rank,
        "downloaded": installed_quant.is_some(),
        "installed_quant": installed_quant,
        "installable": true,
    });
    if let (ModelRole::Language | ModelRole::Embeddings, Some(row)) =
        (model.role, view.as_object_mut())
    {
        for speech_only in [
            "model_capabilities",
            "speed_score",
            "accuracy_score",
            "benchmark_source",
        ] {
            row.remove(speech_only);
        }
    }
    add_catalog_text(&mut view, model);
    registry::label_row(&mut view, model.role, &model.slug);
    view
}

/// The catalog's descriptive fields, left out of a row when the catalog does not carry them.
pub fn add_catalog_text(view: &mut Value, model: &CatalogModel) {
    for (key, value) in [
        ("description", model.description.as_ref().map(|v| json!(v))),
        ("parameters", model.parameters.as_ref().map(|v| json!(v))),
        ("base_model", model.base_model.as_ref().map(|v| json!(v))),
        ("language_count", model.language_count.map(|v| json!(v))),
    ] {
        if let Some(value) = value {
            view[key] = value;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recommendations_are_curated_and_capabilities_are_conservative() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let mut recommended: Vec<_> = catalog
            .models
            .iter()
            .filter(|model| model.recommended)
            .collect();
        recommended.sort_by_key(|model| model.recommended_rank.unwrap_or(u32::MAX));
        assert_eq!(
            recommended.first().unwrap().slug,
            "parakeet-unified-en-0.6b"
        );
        let parakeet = recommended.first().unwrap();
        let matrix = capability_matrix(parakeet);
        assert_eq!(matrix["prompt"]["status"], "unsupported");
        assert!(matrix.get("vocabulary").is_none());
        assert_eq!(matrix["streaming"]["status"], "unknown");
        let nemotron = catalog
            .models
            .iter()
            .find(|model| model.slug == "nemotron-3.5-asr-streaming-0.6b")
            .unwrap();
        assert_eq!(
            capability_matrix(nemotron)["streaming"]["status"],
            "unknown"
        );
        // Nemotron's catalog entry claims `lang_detect: true`; the catalog
        // view cannot verify that (no engine has looked at the file yet),
        // so it must be "unknown" (unverified), not a blanket "unsupported"
        // -- that blanket answer was bug 3.
        assert_eq!(
            capability_matrix(nemotron)["language_detect"]["status"],
            "unknown"
        );
    }

    #[test]
    fn capability_matrix_for_a_whisper_model_reports_unknown_where_architecture_supports_it() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let whisper = catalog
            .models
            .iter()
            .find(|model| model.slug.starts_with("whisper-") && model.languages.len() > 1)
            .expect("expected a multilingual whisper model in the catalog");
        let matrix = capability_matrix(whisper);
        // Whisper is the architecture that actually supports prompt and
        // multi-language hints (see `capabilities::whisper_gate`); the
        // catalog can rule out neither, so it reports "unknown" (unverified)
        // rather than a blanket "unsupported" — that was bug 3.
        assert_eq!(matrix["prompt"]["status"], "unknown");
        assert_eq!(matrix["prompt"]["reason"], "unverified");
        assert_eq!(matrix["language_hint"]["status"], "unknown");
        assert_eq!(matrix["language_hint"]["reason"], "unverified");
        assert_eq!(matrix["streaming"]["status"], "unsupported");
        assert_eq!(matrix["streaming"]["reason"], "model_lacks");
        assert_eq!(
            matrix["streaming"]["model_claim"],
            whisper.capabilities.streaming
        );
    }

    #[test]
    fn capability_matrix_never_reports_a_blanket_unsupported_for_every_control() {
        // Bug 3 regression: the catalog list must give a truthful static
        // answer, not hard-code "unsupported" for every capability of every
        // model regardless of what the catalog metadata itself claims.
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let saw_non_unsupported = catalog.models.iter().any(|model| {
            let matrix = capability_matrix(model);
            [
                "prompt",
                "language_hint",
                "language_detect",
                "translation",
                "timestamp_granularity",
            ]
            .iter()
            .any(|control| matrix[control]["status"] != "unsupported")
        });
        assert!(
            saw_non_unsupported,
            "expected at least one model/control pair to report something other than unsupported"
        );
    }

    #[test]
    fn capability_matrix_trusts_the_catalog_timestamps_claim_for_every_architecture() {
        // Corrected understanding of Bug 1 (see the long comment on
        // `capabilities::EffectiveCaps::max_timestamp_granularity`):
        // gigaam-v3-*/medasr genuinely support token-level timestamps in
        // transcribe-cpp (family default `TRANSCRIBE_TIMESTAMPS_TOKEN`,
        // never lowered), and granite-speech-4.1-2b-plus genuinely supports
        // word-level timestamps (its GGUF sets `stt.capability.
        // word_timestamps`) -- this catalog's own `capabilities.timestamps`
        // field already reflects that per-model, verified against the
        // vendored engine source. An earlier revision of this function
        // wrongly ruled these out with a "whisper/parakeet only" allowlist
        // copied from Handy's differently-scoped engine dispatch; that was
        // itself a bug, not a fix. A claim of anything other than "none"
        // must surface as "unknown" (unverified until loaded), never
        // "unsupported".
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        for slug in ["gigaam-v3-ctc", "medasr", "granite-speech-4.1-2b-plus"] {
            let model = catalog
                .models
                .iter()
                .find(|m| m.slug == slug)
                .unwrap_or_else(|| panic!("expected {slug} in the catalog"));
            assert_ne!(model.capabilities.timestamps, "none", "{slug}");
            let matrix = capability_matrix(model);
            assert_eq!(
                matrix["timestamp_granularity"]["status"], "unknown",
                "{slug} claims {} timestamps and should be unknown (unverified), not unsupported",
                model.capabilities.timestamps
            );
        }
        // A model whose catalog entry genuinely claims no timestamps (e.g.
        // canary, whose transcribe-cpp family default is
        // `TRANSCRIBE_TIMESTAMPS_NONE` and is never overlaid from GGUF KV)
        // is correctly ruled out "unsupported".
        let canary = catalog
            .models
            .iter()
            .find(|m| m.architecture == "canary")
            .expect("expected a canary model in the catalog");
        assert_eq!(canary.capabilities.timestamps, "none");
        assert_eq!(
            capability_matrix(canary)["timestamp_granularity"]["status"],
            "unsupported"
        );
    }

    #[test]
    fn capability_matrix_for_a_single_language_model_marks_language_hint_as_model_lacks() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let single_language = catalog
            .models
            .iter()
            .find(|model| model.languages.len() == 1)
            .expect("expected a single-language model in the catalog");
        let matrix = capability_matrix(single_language);
        assert_eq!(matrix["language_hint"]["status"], "unsupported");
        assert_eq!(matrix["language_hint"]["reason"], "model_lacks");
        if !single_language.capabilities.translate {
            assert_eq!(matrix["translation"]["reason"], "model_lacks");
        }
        if !single_language.capabilities.lang_detect {
            assert_eq!(matrix["language_detect"]["reason"], "model_lacks");
        }
    }

    #[test]
    fn catalog_translation_is_visible_per_model() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let by_slug = |slug: &str| catalog.models.iter().find(|m| m.slug == slug).unwrap();
        let whisper = capability_matrix(by_slug("whisper-small"));
        assert_eq!(whisper["translation"]["status"], "unknown");
        assert_eq!(whisper["translation"]["evidence"], "catalog_claim");
        assert_eq!(whisper["translation"]["target_languages"], Value::Null);
        for slug in ["parakeet-unified-en-0.6b", "parakeet-tdt-0.6b-v3"] {
            let parakeet = capability_matrix(by_slug(slug));
            assert_eq!(parakeet["translation"]["status"], "unsupported", "{slug}");
            assert_eq!(parakeet["translation"]["reason"], "model_lacks", "{slug}");
            assert_eq!(
                parakeet["translation"]["target_languages"],
                json!([]),
                "{slug}"
            );
        }
    }

    #[test]
    fn catalog_view_marks_engine_only_controls_unverified() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let matrix = capability_matrix(&catalog.models[0]);
        for control in [
            "punctuation",
            "itn",
            "cancellation",
            "long_form",
            "spec_decode",
            "native_sample_rate",
        ] {
            assert_eq!(matrix[control]["status"], "unknown", "{control}");
            assert_eq!(matrix[control]["reason"], "unverified", "{control}");
            assert_eq!(matrix[control]["evidence"], "catalog_claim", "{control}");
        }
    }

    #[test]
    fn resolve_quant_validates_default_explicit_and_invalid() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        let model = catalog
            .models
            .iter()
            .find(|model| model.slug == "parakeet-unified-en-0.6b")
            .unwrap();
        let default = resolve_quant(model, None).unwrap();
        assert_eq!(default.quant, model.default_quant);
        let explicit = resolve_quant(model, Some(&model.files[0].quant)).unwrap();
        assert_eq!(explicit.quant, model.files[0].quant);
        assert!(resolve_quant(model, Some("not-a-real-quant")).is_err());
    }

    #[test]
    fn every_catalog_model_is_installable_in_its_view() {
        let catalog: Catalog =
            serde_json::from_str(include_str!("../catalog/handy-2026-08-17.json")).unwrap();
        for model in &catalog.models {
            let view = model_view(model, None);
            assert_eq!(view["installable"], true, "{}", model.slug);
            assert_eq!(view["downloaded"], false);
            assert!(!view["files"].as_array().unwrap().is_empty());
        }
    }
}
