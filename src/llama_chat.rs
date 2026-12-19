//! Chat completions on a loaded llama.cpp model.
//!
//! llama.cpp's own chat code does the language-specific work, the way `llama-server` does it:
//! the model's chat template renders the prompt, the sampler carries the tool-call or JSON-schema
//! grammar, and the output parser turns the model's text into content, reasoning and tool calls.
//! All of that is C++ in `llama-common.dll`, reached through `vendor/llama-cpp-sys-2/wrapper_chat.cpp`
//! (`llama-cpp-2` 0.1.161 does not expose it). This module owns what is left: the decode loop,
//! the context window, stop strings and the streaming of what the parser returns.
//!
//! Like the rest of the llama.cpp use here, it calls `llama_*` and `llama_rs_*` functions only,
//! never `ggml_*` (see `llama_engine.rs`).

use std::ffi::{c_char, CStr, CString};
use std::num::NonZeroU16;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use llama_cpp_2::model::LlamaModel;
use llama_cpp_2::token::LlamaToken;
use llama_cpp_sys_2 as sys;
use serde_json::Value;

use crate::llama_engine::LoadedLlama;

/// The longest context a request gets, in tokens, whatever the model was trained for: the cache of
/// a model trained for 40960 tokens would otherwise take gigabytes.
pub const MAX_CONTEXT: u32 = 8192;

/// The most tokens given to the model in one decode call while it reads the prompt.
const PROMPT_BATCH: usize = 512;

/// The fewest, and what the first decode call of a prompt gets: the model's speed is not known yet.
const PROMPT_PIECE_MIN: usize = 32;

/// How long one decode call should take while the model reads the prompt. A live dictation that
/// arrives meanwhile waits for the call to end (`ChatHooks::before_decode`).
const PROMPT_PIECE_TIME: Duration = Duration::from_millis(200);

/// How many tokens of the prompt the next decode call gets, when the last one read `last` tokens in
/// `took`: what the model reads in `PROMPT_PIECE_TIME`, at most twice as many as before.
fn next_piece(last: usize, took: Duration) -> usize {
    let fits = last as f64 * PROMPT_PIECE_TIME.as_secs_f64() / took.as_secs_f64().max(1e-6);
    (fits as usize)
        .min(last * 2)
        .clamp(PROMPT_PIECE_MIN, PROMPT_BATCH)
}

/// `LLAMA_RS_DECODE_EXCEPTION` of `wrapper_chat.h`; bindgen does not export the macro.
const DECODE_EXCEPTION: i32 = -1000;

/// The chat templates of one loaded model.
pub struct ChatTemplates(NonNull<sys::llama_rs_chat_templates>);

// SAFETY: the templates are read-only after creation, and a request uses them only while it holds
// the inference slot.
unsafe impl Send for ChatTemplates {}
unsafe impl Sync for ChatTemplates {}

impl ChatTemplates {
    pub fn new(model: &LlamaModel) -> Result<Self, String> {
        let templates = unsafe { sys::llama_rs_chat_templates_init(raw_model(model)) };
        NonNull::new(templates)
            .map(Self)
            .ok_or_else(|| "the model's chat template could not be read".to_owned())
    }
}

impl Drop for ChatTemplates {
    fn drop(&mut self) {
        unsafe { sys::llama_rs_chat_templates_free(self.0.as_ptr()) };
    }
}

/// `LlamaModel` is `#[repr(transparent)]` over the pointer to the C model, and llama-cpp-2 offers
/// no accessor for it.
fn raw_model(model: &LlamaModel) -> *mut sys::llama_model {
    const _: () =
        assert!(std::mem::size_of::<LlamaModel>() == std::mem::size_of::<*mut sys::llama_model>());
    unsafe { *(model as *const LlamaModel).cast::<*mut sys::llama_model>() }
}

/// Takes ownership of a string that a `llama_rs_*` function allocated.
fn take_string(pointer: *mut c_char) -> Option<String> {
    if pointer.is_null() {
        return None;
    }
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    unsafe { sys::llama_rs_string_free(pointer) };
    Some(text)
}

/// One chat completion in llama.cpp: the rendered prompt, the sampler and the output parser.
struct Turn(NonNull<sys::llama_rs_chat_turn>);

impl Turn {
    /// `Err` carries llama.cpp's reason when the request cannot be rendered: a malformed message,
    /// a tool or schema the template cannot take.
    fn new(templates: &ChatTemplates, model: &LlamaModel, request: &Value) -> Result<Self, String> {
        let request = CString::new(request.to_string()).map_err(|error| error.to_string())?;
        let mut error = std::ptr::null_mut();
        let turn = unsafe {
            sys::llama_rs_chat_turn_init(
                templates.0.as_ptr(),
                raw_model(model),
                request.as_ptr(),
                &mut error,
            )
        };
        NonNull::new(turn).map(Self).ok_or_else(|| {
            take_string(error).unwrap_or_else(|| "the request could not be rendered".to_owned())
        })
    }

    fn prompt(&self) -> &str {
        unsafe { CStr::from_ptr(sys::llama_rs_chat_turn_prompt(self.0.as_ptr())) }
            .to_str()
            .unwrap_or_default()
    }

    /// Strings the chat template ends the assistant turn with, besides the end-of-generation token.
    fn template_stops(&self) -> Vec<String> {
        let json = unsafe { CStr::from_ptr(sys::llama_rs_chat_turn_stops(self.0.as_ptr())) }
            .to_string_lossy();
        serde_json::from_str(&json).unwrap_or_default()
    }

    fn keeps_special(&self, token: sys::llama_token) -> bool {
        unsafe { sys::llama_rs_chat_turn_keeps_special(self.0.as_ptr(), token) }
    }

    fn accept_prompt(&mut self, tokens: &[sys::llama_token]) {
        unsafe {
            sys::llama_rs_chat_turn_accept_prompt(self.0.as_ptr(), tokens.as_ptr(), tokens.len());
        }
    }

    fn sample(&mut self, context: &Context) -> Result<sys::llama_token, ChatError> {
        let token =
            unsafe { sys::llama_rs_chat_turn_sample(self.0.as_ptr(), context.raw.as_ptr(), -1) };
        if token < 0 {
            return Err(ChatError::Failed("sampling failed".to_owned()));
        }
        Ok(token)
    }

    /// Parses the text so far into the message and the streaming deltas since the last call.
    fn parse(&mut self, text: &str, is_partial: bool) -> Result<Parsed, ChatError> {
        let text = CString::new(text).map_err(|error| ChatError::Failed(error.to_string()))?;
        let mut json = std::ptr::null_mut();
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            sys::llama_rs_chat_turn_parse(
                self.0.as_ptr(),
                text.as_ptr(),
                is_partial,
                &mut json,
                &mut error,
            )
        };
        if status != sys::LLAMA_RS_STATUS_OK {
            return Err(ChatError::Failed(take_string(error).unwrap_or_else(|| {
                "the model's output could not be read".to_owned()
            })));
        }
        let json = take_string(json).unwrap_or_default();
        serde_json::from_str(&json).map_err(|error| ChatError::Failed(error.to_string()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        unsafe { sys::llama_rs_chat_turn_free(self.0.as_ptr()) };
    }
}

#[derive(serde::Deserialize)]
struct Parsed {
    message: Value,
    deltas: Vec<Value>,
}

/// A llama.cpp context: the key-value cache of one request.
struct Context {
    raw: NonNull<sys::llama_context>,
    /// llama.cpp threw while using it: freeing it would throw again, where nothing can catch it.
    broken: bool,
}

impl Context {
    fn new(model: &LlamaModel, window: usize) -> Result<Self, ChatError> {
        let threads = std::thread::available_parallelism().map_or(4, |count| count.get() as i32);
        let mut params = unsafe { sys::llama_context_default_params() };
        params.n_ctx = window as u32;
        params.n_batch = PROMPT_BATCH as u32;
        params.n_ubatch = PROMPT_BATCH as u32;
        params.n_threads = threads;
        params.n_threads_batch = threads;
        params.no_perf = true;
        let context = unsafe { sys::llama_init_from_model(raw_model(model), params) };
        NonNull::new(context)
            .map(|raw| Self { raw, broken: false })
            .ok_or_else(|| ChatError::Failed("llama.cpp could not create a context".to_owned()))
    }

    fn decode(&mut self, tokens: &mut [sys::llama_token]) -> Result<(), ChatError> {
        let mut error = std::ptr::null_mut();
        let status = unsafe {
            sys::llama_rs_decode(
                self.raw.as_ptr(),
                tokens.as_mut_ptr(),
                tokens.len() as i32,
                &mut error,
            )
        };
        match status {
            0 => Ok(()),
            DECODE_EXCEPTION => {
                self.broken = true;
                let reason = take_string(error).unwrap_or_default();
                Err(ChatError::Failed(format!(
                    "the model stopped with an error: {reason}"
                )))
            }
            code => Err(ChatError::Failed(format!("llama_decode failed ({code})"))),
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if !self.broken {
            unsafe { sys::llama_free(self.raw.as_ptr()) };
        }
    }
}

/// What a chat completion is asked to do. `body` is the validated OpenAI request.
pub struct ChatRun<'a> {
    pub body: &'a Value,
    pub max_tokens: Option<u32>,
    pub stop: &'a [String],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flow {
    Continue,
    Stop,
}

/// What the caller of [`LoadedLlama::chat`] sees of a generation as it happens.
pub trait ChatHooks {
    /// Whether [`ChatHooks::delta`] is wanted; without it the output is parsed once, at the end.
    fn streaming(&self) -> bool;
    /// The prompt is ready and the first token is about to be decoded.
    fn started(&mut self);
    /// One OpenAI streaming delta (`content`, `reasoning_content` or `tool_calls`).
    fn delta(&mut self, delta: &Value) -> Flow;
    /// Called before every decode step, where a caller can wait or give up.
    fn before_decode(&mut self) -> Flow;
}

pub struct ChatOutput {
    /// The assistant message in OpenAI shape.
    pub message: Value,
    pub finish_reason: &'static str,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

#[derive(Debug)]
pub enum ChatError {
    /// llama.cpp cannot render this request for this model.
    Request(String),
    /// The prompt and the tokens asked for do not fit in the context window.
    ContextExceeded {
        prompt_tokens: usize,
        requested: usize,
        window: usize,
    },
    Failed(String),
    /// A hook asked to stop.
    Cancelled,
}

impl LoadedLlama {
    /// Runs one chat completion to its end.
    pub fn chat(
        &self,
        run: &ChatRun<'_>,
        hooks: &mut dyn ChatHooks,
    ) -> Result<ChatOutput, ChatError> {
        let mut turn =
            Turn::new(&self.templates, &self.model, run.body).map_err(ChatError::Request)?;
        let vocab = self.model.vocab();
        let prompt: Vec<sys::llama_token> = vocab
            .tokenize(turn.prompt().as_bytes(), true, true)
            .into_iter()
            .map(|token| token.0)
            .collect();

        let window = self.model.n_ctx_train().min(MAX_CONTEXT) as usize;
        let room = window.saturating_sub(prompt.len());
        let max_new = run.max_tokens.map_or(room, |max| max as usize);
        if prompt.is_empty() || max_new == 0 || max_new > room {
            return Err(ChatError::ContextExceeded {
                prompt_tokens: prompt.len(),
                requested: max_new,
                window,
            });
        }
        let mut context = Context::new(&self.model, prompt.len() + max_new)?;
        turn.accept_prompt(&prompt);
        let mut stops = run.stop.to_vec();
        stops.extend(turn.template_stops());
        hooks.started();

        let mut read = 0;
        let mut piece = PROMPT_PIECE_MIN;
        while read < prompt.len() {
            if hooks.before_decode() == Flow::Stop {
                return Err(ChatError::Cancelled);
            }
            let end = prompt.len().min(read + piece);
            let started = Instant::now();
            context.decode(&mut prompt[read..end].to_vec())?;
            piece = next_piece(end - read, started.elapsed());
            read = end;
        }

        let mut bytes = Vec::new();
        let mut completion_tokens = 0u32;
        let mut hit_stop = false;
        loop {
            let token = turn.sample(&context)?;
            if vocab.is_eog(LlamaToken(token)) {
                hit_stop = true;
                break;
            }
            bytes.extend(vocab.token_to_piece(
                LlamaToken(token),
                turn.keeps_special(token),
                None::<NonZeroU16>,
            ));
            completion_tokens += 1;

            let text = valid_prefix(&bytes);
            if let Some(end) = find_stop(text, &stops) {
                bytes.truncate(end);
                hit_stop = true;
                break;
            }
            if hooks.streaming() {
                let shown = text.len() - held_back(text, &stops);
                for delta in turn.parse(&text[..shown], true)?.deltas {
                    if hooks.delta(&delta) == Flow::Stop {
                        return Err(ChatError::Cancelled);
                    }
                }
            }
            if completion_tokens as usize >= max_new {
                break;
            }
            if hooks.before_decode() == Flow::Stop {
                return Err(ChatError::Cancelled);
            }
            context.decode(&mut [token])?;
        }

        // Text cut off by the token limit may end in the middle of a tool call: read it leniently.
        let parsed = turn.parse(&String::from_utf8_lossy(&bytes), !hit_stop)?;
        for delta in &parsed.deltas {
            if hooks.delta(delta) == Flow::Stop {
                return Err(ChatError::Cancelled);
            }
        }
        let mut message = parsed.message;
        let has_tool_calls = message["tool_calls"]
            .as_array()
            .is_some_and(|calls| !calls.is_empty());
        if has_tool_calls && message["content"] == "" {
            message["content"] = Value::Null;
        }
        Ok(ChatOutput {
            message,
            finish_reason: if has_tool_calls {
                "tool_calls"
            } else if hit_stop {
                "stop"
            } else {
                "length"
            },
            prompt_tokens: prompt.len() as u32,
            completion_tokens,
        })
    }
}

/// The text of `bytes` up to the first incomplete UTF-8 sequence, which the next token completes.
fn valid_prefix(bytes: &[u8]) -> &str {
    match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default(),
    }
}

/// Where the earliest stop string starts in `text`.
fn find_stop(text: &str, stops: &[String]) -> Option<usize> {
    stops
        .iter()
        .filter(|stop| !stop.is_empty())
        .filter_map(|stop| text.find(stop.as_str()))
        .min()
}

/// How many bytes at the end of `text` are the beginning of a stop string and must not be
/// streamed yet: the next token may complete the stop string.
fn held_back(text: &str, stops: &[String]) -> usize {
    stops
        .iter()
        .filter(|stop| !stop.is_empty())
        .flat_map(|stop| {
            (1..stop.len())
                .rev()
                .filter(|length| stop.is_char_boundary(*length))
                .find(|length| text.ends_with(&stop[..*length]))
        })
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stops(list: &[&str]) -> Vec<String> {
        list.iter().map(|stop| (*stop).to_owned()).collect()
    }

    #[test]
    fn a_prompt_is_read_in_pieces_of_about_the_same_time() {
        let ms = Duration::from_millis;
        assert_eq!(next_piece(32, ms(10)), 64, "grows no faster than double");
        assert_eq!(next_piece(128, ms(200)), 128);
        assert_eq!(next_piece(256, ms(800)), 64, "shrinks at once");
        assert_eq!(next_piece(32, ms(5_000)), PROMPT_PIECE_MIN);
        assert_eq!(next_piece(512, ms(1)), PROMPT_BATCH);
        assert_eq!(next_piece(32, Duration::ZERO), 64);
    }

    #[test]
    fn valid_prefix_stops_before_a_split_character() {
        let bytes = "aé".as_bytes();
        assert_eq!(valid_prefix(bytes), "aé");
        assert_eq!(valid_prefix(&bytes[..2]), "a");
    }

    #[test]
    fn the_earliest_stop_string_wins() {
        assert_eq!(
            find_stop("one two three", &stops(&["three", "two"])),
            Some(4)
        );
        assert_eq!(find_stop("one", &stops(&["two", ""])), None);
    }

    #[test]
    fn a_partial_stop_string_is_held_back() {
        let list = stops(&["END", "STOP"]);
        assert_eq!(held_back("hello EN", &list), 2);
        assert_eq!(held_back("hello S", &list), 1);
        assert_eq!(held_back("hello", &list), 0);
        assert_eq!(held_back("hello EN", &[]), 0);
    }
}
