//! The llama.cpp engine, behind [`Engine`]: llama.cpp built and linked as its own DLL set
//! (`llama-cpp-2` with `dynamic-link`), so its ggml never meets the ggml that transcribe-cpp links
//! statically.
//!
//! Never call a `ggml_*` function from this crate (`llama_cpp_2::list_llama_ggml_backend_devices`
//! and `send_logs_to_tracing` do): the executable also holds transcribe-cpp's ggml, a different
//! version, and the linker would bind such a call to one copy or the other. Only `llama_*` and
//! `mtmd_*` functions are safe; they live in the DLLs and use the DLLs' own ggml.

use std::ffi::{c_char, c_void, CStr};
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use llama_cpp_2::context::params::LlamaContextParams;
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_sys_2::ggml_log_level;

use crate::engine::{BackendDiagnostic, Engine, EngineInput, MemoryReport};
use crate::llama_chat::ChatTemplates;

/// More layers than any model has: llama.cpp puts every layer on the device.
const ALL_LAYERS: u32 = 999;

/// A model loaded in llama.cpp with what chat completions need beside it.
pub struct LoadedLlama {
    // Declared first so the templates go before the model they were made from.
    pub(crate) templates: ChatTemplates,
    pub(crate) model: LlamaModel,
    pub diagnostic: BackendDiagnostic,
}

#[derive(Default)]
pub struct LlamaEngine {
    loaded: Option<Arc<LoadedLlama>>,
}

impl LlamaEngine {
    /// The loaded model, shared with a request that runs while the engine stays where it is.
    pub fn loaded(&self) -> Option<Arc<LoadedLlama>> {
        self.loaded.clone()
    }
}

impl Engine for LlamaEngine {
    fn load(&mut self, path: &Path, preference: &str) -> Result<BackendDiagnostic, String> {
        self.unload();
        let (model, observed_backend, fallback_reason) = load_best(path, preference)?;
        self.keep(model, observed_backend, fallback_reason)
    }

    fn unload(&mut self) {
        self.loaded = None;
    }

    fn run(&mut self, input: EngineInput<'_>) -> Result<String, String> {
        let EngineInput::Prompt { text, max_tokens } = input else {
            return Err("llama.cpp runs text prompts only".to_owned());
        };
        let loaded = self.loaded.as_ref().ok_or("no model is loaded")?;
        generate(&loaded.model, text, max_tokens)
    }

    fn memory(&self) -> Option<MemoryReport> {
        let loaded = self.loaded.as_ref()?;
        Some(MemoryReport {
            backend: loaded.diagnostic.observed_backend.clone(),
            model_bytes: Some(loaded.model.size()),
            device_free_bytes: None,
        })
    }
}

impl LlamaEngine {
    fn keep(
        &mut self,
        model: LlamaModel,
        observed_backend: &str,
        fallback_reason: Option<String>,
    ) -> Result<BackendDiagnostic, String> {
        let diagnostic = BackendDiagnostic {
            observed_backend: observed_backend.to_owned(),
            fallback_reason,
        };
        self.loaded = Some(Arc::new(LoadedLlama {
            templates: ChatTemplates::new(&model)?,
            model,
            diagnostic: diagnostic.clone(),
        }));
        Ok(diagnostic)
    }
}

/// Loads `path` on the Vulkan device unless `preference` is `cpu` or Vulkan cannot hold it, else on
/// the CPU. Returns the model, the backend that holds it and why it is not the GPU, if it is not.
fn load_best(
    path: &Path,
    preference: &str,
) -> Result<(LlamaModel, &'static str, Option<String>), String> {
    let backend = backend()?;
    let mut fallback_reason = None;
    if preference != "cpu" {
        if backend.supports_gpu_offload() {
            match load_model(backend, path, ALL_LAYERS) {
                Ok((model, log)) if places_weights_on_vulkan(&log) => {
                    return Ok((model, "Vulkan", None));
                }
                Ok(_) => {
                    fallback_reason =
                        Some("llama.cpp placed no weights on the Vulkan device".to_owned());
                }
                Err(error) => fallback_reason = Some(error),
            }
        } else {
            fallback_reason = Some("Vulkan backend unavailable".to_owned());
        }
    }
    let (model, _) = load_model(backend, path, 0)?;
    Ok((model, "CPU", fallback_reason))
}

/// llama.cpp's process-wide backend: initialised once, never freed, shared by every engine. Its
/// log goes to [`log_sink`], so nothing reaches stderr except what a failed load reports.
fn backend() -> Result<&'static LlamaBackend, String> {
    static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
    BACKEND
        .get_or_init(|| {
            unsafe { llama_cpp_sys_2::llama_log_set(Some(log_sink), std::ptr::null_mut()) };
            LlamaBackend::init().map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Checks that `path` is a chat model this llama.cpp can run, without reading its weights, and
/// returns the context length it was trained for. `Err` is the reason to show.
pub fn check_chat_model(path: &Path) -> Result<u32, String> {
    let params = LlamaModelParams::default()
        .with_n_gpu_layers(0)
        .with_no_alloc(true);
    let (model, _) = load_with(backend()?, path, &params)?;
    if model.chat_template(None).is_err() {
        return Err("it has no chat template, so it is not a chat model".to_owned());
    }
    Ok(model.n_ctx_train())
}

/// Loads `path` with `gpu_layers` layers on the GPU and returns llama.cpp's log of the load,
/// the only place it says which device holds the weights.
fn load_model(
    backend: &LlamaBackend,
    path: &Path,
    gpu_layers: u32,
) -> Result<(LlamaModel, String), String> {
    let params = LlamaModelParams::default().with_n_gpu_layers(gpu_layers);
    load_with(backend, path, &params)
}

fn load_with(
    backend: &LlamaBackend,
    path: &Path,
    params: &LlamaModelParams,
) -> Result<(LlamaModel, String), String> {
    let (result, log) = capture_log(|| LlamaModel::load_from_file(backend, path, params));
    match result {
        Ok(model) => Ok((model, log)),
        Err(error) => {
            let mut tail: Vec<&str> = log.lines().rev().take(3).collect();
            tail.reverse();
            Err(format!("{error}: {}", tail.join(" | ")))
        }
    }
}

/// A line like `load_tensors:      Vulkan0 model buffer size =   458.00 MiB`; `Vulkan_Host` is
/// pinned host memory, not the device.
fn places_weights_on_vulkan(log: &str) -> bool {
    log.lines().any(|line| {
        line.contains("model buffer size")
            && line.contains("Vulkan")
            && !line.contains("Vulkan_Host")
    })
}

static CAPTURING: AtomicBool = AtomicBool::new(false);
static CAPTURED_LOG: Mutex<String> = Mutex::new(String::new());

/// llama.cpp's log callback: keeps the text while a load is being captured and drops it otherwise.
unsafe extern "C" fn log_sink(
    _level: ggml_log_level,
    text: *const c_char,
    _user_data: *mut c_void,
) {
    if !text.is_null() && CAPTURING.load(Ordering::Acquire) {
        let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
        CAPTURED_LOG
            .lock()
            .expect("captured log poisoned")
            .push_str(&text);
    }
}

/// Runs `work` and returns llama.cpp's log of it alongside the result.
/// One at a time: a file being checked and a model being loaded would mix their logs.
fn capture_log<T>(work: impl FnOnce() -> T) -> (T, String) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    CAPTURED_LOG.lock().expect("captured log poisoned").clear();
    CAPTURING.store(true, Ordering::Release);
    let result = work();
    CAPTURING.store(false, Ordering::Release);
    let log = std::mem::take(&mut *CAPTURED_LOG.lock().expect("captured log poisoned"));
    (result, log)
}

/// Greedy completion of `prompt`, stopping at an end-of-generation token or after `max_tokens`.
fn generate(model: &LlamaModel, prompt: &str, max_tokens: usize) -> Result<String, String> {
    let vocab = model.vocab();
    let prompt_tokens = vocab.tokenize(prompt.as_bytes(), true, true);
    if prompt_tokens.is_empty() {
        return Err("the prompt has no tokens".to_owned());
    }
    let window = u32::try_from(prompt_tokens.len() + max_tokens)
        .map_err(|_| "prompt and token limit exceed the context window".to_owned())?;
    let params = LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(window))
        .with_n_batch(window);
    let mut context = model
        .new_context(backend()?, params)
        .map_err(|error| error.to_string())?;

    let mut batch = LlamaBatch::new(prompt_tokens.len(), 1);
    let last = prompt_tokens.len() - 1;
    for (position, token) in prompt_tokens.iter().enumerate() {
        batch
            .add(*token, position as i32, &[0], position == last)
            .map_err(|error| error.to_string())?;
    }
    context
        .decode(&mut batch)
        .map_err(|error| error.to_string())?;

    let mut sampler = LlamaSampler::greedy();
    let mut text = Vec::new();
    for position in (prompt_tokens.len() as i32..).take(max_tokens) {
        let token = sampler.sample(&context, batch.n_tokens() - 1);
        if vocab.is_eog(token) {
            break;
        }
        text.extend(vocab.token_to_piece(token, false, None));
        batch.clear();
        batch
            .add(token, position, &[0], true)
            .map_err(|error| error.to_string())?;
        context
            .decode(&mut batch)
            .map_err(|error| error.to_string())?;
    }
    Ok(String::from_utf8_lossy(&text).into_owned())
}

// ---- Embedding models ----

/// The longest input an embedding request gets, in tokens, whatever the model was trained for.
const MAX_EMBEDDING_WINDOW: u32 = 8192;
/// Inputs embedded together in one pass of the model.
const MAX_SEQUENCES: usize = 16;

/// An embedding model loaded in llama.cpp. Each request makes its own embedding context with the
/// pooling the model declares (llama.cpp's default when the pooling is left unspecified).
pub struct LoadedEmbedder {
    pub(crate) model: LlamaModel,
    pub diagnostic: BackendDiagnostic,
}

/// Why an embedding request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbedError {
    /// Input `index` has `tokens` tokens and the window holds `window`.
    TooLong {
        index: usize,
        tokens: usize,
        window: usize,
    },
    /// Input `index` has no tokens.
    Empty {
        index: usize,
    },
    /// The request was stopped between passes (the client went away, the queue closed).
    Stopped,
    Failed(String),
}

/// The vectors of a request, in input order, each normalised to unit length, and the tokens read.
#[derive(Debug, Clone, PartialEq)]
pub struct Embedded {
    pub vectors: Vec<Vec<f32>>,
    pub prompt_tokens: usize,
}

/// Loads an embedding model the way [`LlamaEngine::load`] loads a chat model, without the chat
/// templates an embedding model does not have.
pub fn load_embedder(path: &Path, preference: &str) -> Result<LoadedEmbedder, String> {
    let (model, observed_backend, fallback_reason) = load_best(path, preference)?;
    if model.n_embd() <= 0 {
        return Err("the model has no embedding length".to_owned());
    }
    Ok(LoadedEmbedder {
        model,
        diagnostic: BackendDiagnostic {
            observed_backend: observed_backend.to_owned(),
            fallback_reason,
        },
    })
}

impl LoadedEmbedder {
    /// The length of the vectors the model makes.
    pub fn dimensions(&self) -> usize {
        usize::try_from(self.model.n_embd_out())
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or_else(|| usize::try_from(self.model.n_embd()).unwrap_or(0))
    }

    /// The token window each input gets: what the model was trained for, at most 8192.
    pub fn window(&self) -> u32 {
        self.model.n_ctx_train().clamp(1, MAX_EMBEDDING_WINDOW)
    }

    pub fn size_bytes(&self) -> u64 {
        self.model.size()
    }

    /// Embeds `inputs` in order. Inputs are packed into passes of up to [`MAX_SEQUENCES`]
    /// sequences and the window's worth of tokens; `between_passes` runs before every pass and
    /// stops the request when it returns false (it hands the graphics chip to dictation).
    pub fn embed(
        &self,
        inputs: &[String],
        mut between_passes: impl FnMut() -> bool,
    ) -> Result<Embedded, EmbedError> {
        let window = self.window();
        let limit = window as usize;
        let vocab = self.model.vocab();
        let tokenized: Vec<_> = inputs
            .iter()
            .map(|text| vocab.tokenize(text.as_bytes(), true, false))
            .collect();
        for (index, tokens) in tokenized.iter().enumerate() {
            if tokens.is_empty() {
                return Err(EmbedError::Empty { index });
            }
            if tokens.len() > limit {
                return Err(EmbedError::TooLong {
                    index,
                    tokens: tokens.len(),
                    window: limit,
                });
            }
        }
        let failed = |error: &dyn std::fmt::Display| EmbedError::Failed(error.to_string());
        let params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(window))
            .with_n_batch(window)
            .with_n_ubatch(window)
            .with_n_seq_max(MAX_SEQUENCES as u32)
            .with_kv_unified(true)
            .with_embeddings(true);
        let backend = backend().map_err(|error| failed(&error))?;
        let mut context = self
            .model
            .new_context(backend, params)
            .map_err(|error| failed(&error))?;
        let mut vectors = Vec::with_capacity(inputs.len());
        let mut batch = LlamaBatch::new(limit, MAX_SEQUENCES as i32);
        for pass in plan_passes(&tokenized, limit, MAX_SEQUENCES) {
            if !between_passes() {
                return Err(EmbedError::Stopped);
            }
            batch.clear();
            for (sequence, index) in pass.clone().enumerate() {
                for (position, token) in tokenized[index].iter().enumerate() {
                    batch
                        .add(*token, position as i32, &[sequence as i32], true)
                        .map_err(|error| failed(&error))?;
                }
            }
            context.clear_kv_cache();
            context.decode(&mut batch).map_err(|error| failed(&error))?;
            for sequence in 0..pass.len() {
                let vector = context.embeddings_seq_ith(sequence as i32).map_err(|_| {
                    EmbedError::Failed(
                        "the model gives no pooled embedding (it declares no pooling)".to_owned(),
                    )
                })?;
                vectors.push(normalized(vector));
            }
        }
        Ok(Embedded {
            vectors,
            prompt_tokens: tokenized.iter().map(Vec::len).sum(),
        })
    }
}

/// Groups inputs, in order, into passes of at most `max_sequences` inputs and `window` tokens.
fn plan_passes<T>(
    tokenized: &[Vec<T>],
    window: usize,
    max_sequences: usize,
) -> Vec<std::ops::Range<usize>> {
    let mut passes = Vec::new();
    let mut start = 0;
    let mut tokens = 0;
    for (index, input) in tokenized.iter().enumerate() {
        if index > start && (index - start == max_sequences || tokens + input.len() > window) {
            passes.push(start..index);
            start = index;
            tokens = 0;
        }
        tokens += input.len();
    }
    if start < tokenized.len() {
        passes.push(start..tokenized.len());
    }
    passes
}

/// `vector` scaled to unit length (a zero vector stays zero).
pub fn normalized(vector: &[f32]) -> Vec<f32> {
    let norm = vector
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    if norm == 0.0 {
        return vector.to_vec();
    }
    vector
        .iter()
        .map(|x| (f64::from(*x) / norm) as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_keep_order_and_respect_the_window_and_sequence_limits() {
        let inputs: Vec<Vec<u8>> = [3, 3, 3, 5, 1, 1, 1].iter().map(|n| vec![0; *n]).collect();
        assert_eq!(plan_passes(&inputs, 8, 16), vec![0..2, 2..4, 4..7]);
        assert_eq!(plan_passes(&inputs, 100, 3), vec![0..3, 3..6, 6..7]);
        assert_eq!(plan_passes(&inputs[..1], 3, 1), vec![0..1]);
        assert!(plan_passes::<u8>(&[], 8, 16).is_empty());
    }

    #[test]
    fn vectors_are_scaled_to_unit_length() {
        assert_eq!(normalized(&[3.0, 4.0]), vec![0.6, 0.8]);
        assert_eq!(normalized(&[0.0, 0.0]), vec![0.0, 0.0]);
    }
}
