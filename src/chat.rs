//! `POST /v1/chat/completions`: what a request may ask for, and the shapes of the answers.
//!
//! Pure JSON in and out; the model runs in `llama_chat.rs` and the route lives in `api.rs`. A
//! request is checked completely before anything is queued or loaded: every field that is not
//! honoured is refused with an OpenAI-style error naming it, never ignored.

use axum::http::StatusCode;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::errors::ApiError;

/// Request fields this endpoint honours. `chat_template_kwargs` is llama-server's, not OpenAI's.
const HONOURED: &[&str] = &[
    "model",
    "messages",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "presence_penalty",
    "frequency_penalty",
    "chat_template_kwargs",
    "user",
    // Read by the route, not the generation: how long the model stays loaded (crate::residency).
    "keep_alive",
];

const ROLES: &[&str] = &["system", "developer", "user", "assistant", "tool"];

/// llama.cpp reads the seed as a `u32` and keeps the largest value for "random".
const MAX_SEED: u64 = u32::MAX as u64 - 1;

/// A chat completion request that passed every check.
#[derive(Debug)]
pub struct ChatRequest {
    pub model: String,
    pub stream: bool,
    pub max_tokens: Option<u32>,
    pub stop: Vec<String>,
    /// What llama.cpp's chat code reads: the messages, tools and sampling options.
    pub engine_body: Value,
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

fn unsupported(param: &str) -> ApiError {
    invalid(
        "unsupported_parameter",
        param,
        format!("'{param}' is not supported by this server"),
    )
}

/// The number at `key`, within `low..=high`, or `None` when it is absent or null.
fn number_in(
    body: &Map<String, Value>,
    key: &str,
    low: f64,
    high: f64,
) -> Result<Option<f64>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_f64() {
            Some(number) if (low..=high).contains(&number) => Ok(Some(number)),
            _ => Err(invalid(
                "invalid_value",
                key,
                format!("'{key}' must be a number from {low} to {high}"),
            )),
        },
    }
}

fn count(body: &Map<String, Value>, key: &str) -> Result<Option<u64>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            invalid(
                "invalid_value",
                key,
                format!("'{key}' must be a non-negative integer"),
            )
        }),
    }
}

fn flag(body: &Map<String, Value>, key: &str) -> Result<Option<bool>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(invalid(
            "invalid_type",
            key,
            format!("'{key}' must be a boolean"),
        )),
    }
}

/// An option set to its default asks for nothing the server would have to refuse.
fn is_default(key: &str, value: &Value) -> bool {
    match key {
        "n" => value == 1,
        "logprobs" | "store" => value == false,
        "modalities" => value == &json!(["text"]),
        _ => false,
    }
}

fn check_messages(messages: &Value) -> Result<(), ApiError> {
    let list = messages
        .as_array()
        .filter(|list| !list.is_empty())
        .ok_or_else(|| {
            invalid(
                "invalid_type",
                "messages",
                "'messages' must be a non-empty array",
            )
        })?;
    for (index, message) in list.iter().enumerate() {
        let role = message["role"].as_str().unwrap_or_default();
        if !ROLES.contains(&role) {
            return Err(invalid(
                "invalid_value",
                &format!("messages[{index}].role"),
                format!("'{role}' is not a role this server knows"),
            ));
        }
        for (part_index, part) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let kind = part["type"].as_str().unwrap_or_default();
            if kind != "text" {
                return Err(invalid(
                    "unsupported_content_type",
                    &format!("messages[{index}].content[{part_index}].type"),
                    format!("this server reads text only; '{kind}' content is not supported"),
                ));
            }
        }
    }
    Ok(())
}

/// The tools to offer and how the model must use them, in llama.cpp's terms.
fn check_tools(body: &Map<String, Value>) -> Result<Option<(Value, &'static str)>, ApiError> {
    let tool_choice = body.get("tool_choice").filter(|choice| !choice.is_null());
    let Some(tools) = body.get("tools").filter(|tools| !tools.is_null()) else {
        return match tool_choice {
            None => Ok(None),
            Some(_) => Err(invalid(
                "invalid_value",
                "tool_choice",
                "'tool_choice' is only allowed when 'tools' are given",
            )),
        };
    };
    let mut list = tools
        .as_array()
        .filter(|list| !list.is_empty())
        .cloned()
        .ok_or_else(|| invalid("invalid_type", "tools", "'tools' must be a non-empty array"))?;
    for (index, tool) in list.iter().enumerate() {
        if tool["type"] != "function" || !tool["function"]["name"].is_string() {
            return Err(invalid(
                "invalid_value",
                &format!("tools[{index}]"),
                "each tool must be {\"type\": \"function\", \"function\": {\"name\": ...}}",
            ));
        }
    }
    let mode = match tool_choice {
        None => "auto",
        Some(Value::String(mode)) => match mode.as_str() {
            "auto" => "auto",
            "none" => "none",
            "required" => "required",
            _ => {
                return Err(invalid(
                    "invalid_value",
                    "tool_choice",
                    "'tool_choice' must be 'auto', 'none', 'required' or a named function",
                ))
            }
        },
        // Naming one function is the same as offering only that one and requiring a call.
        Some(choice) if choice["type"] == "function" => {
            let name = &choice["function"]["name"];
            list.retain(|tool| &tool["function"]["name"] == name);
            if list.is_empty() {
                return Err(invalid(
                    "invalid_value",
                    "tool_choice",
                    format!("'tool_choice' names {name}, which is not among 'tools'"),
                ));
            }
            "required"
        }
        Some(_) => return Err(unsupported("tool_choice")),
    };
    Ok(Some((Value::Array(list), mode)))
}

fn check_response_format(format: &Value) -> Result<(), ApiError> {
    match format["type"].as_str() {
        Some("text" | "json_object") => Ok(()),
        Some("json_schema") if format["json_schema"]["schema"].is_object() => Ok(()),
        Some("json_schema") => Err(invalid(
            "invalid_value",
            "response_format.json_schema.schema",
            "a 'json_schema' response format needs a schema object",
        )),
        _ => Err(invalid(
            "invalid_value",
            "response_format.type",
            "'type' must be 'text', 'json_object' or 'json_schema'",
        )),
    }
}

fn check_stop(body: &Map<String, Value>) -> Result<Vec<String>, ApiError> {
    let stop = match body.get("stop") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(stop)) => vec![stop.clone()],
        Some(Value::Array(list)) => list
            .iter()
            .map(|stop| stop.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid("invalid_type", "stop", "'stop' must hold strings"))?,
        Some(_) => {
            return Err(invalid(
                "invalid_type",
                "stop",
                "'stop' must be a string or an array of strings",
            ))
        }
    };
    if stop.len() > 4 || stop.iter().any(String::is_empty) {
        return Err(invalid(
            "invalid_value",
            "stop",
            "'stop' takes up to 4 non-empty strings",
        ));
    }
    Ok(stop)
}

impl ChatRequest {
    pub fn parse(body: &Value) -> Result<Self, ApiError> {
        let body = body.as_object().ok_or_else(|| {
            invalid(
                "invalid_type",
                "body",
                "the request body must be a JSON object",
            )
        })?;
        for (key, value) in body {
            if !HONOURED.contains(&key.as_str()) && !value.is_null() && !is_default(key, value) {
                return Err(unsupported(key));
            }
        }

        let model = body
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| invalid("missing_required_parameter", "model", "'model' is required"))?
            .to_owned();
        let messages = body.get("messages").cloned().unwrap_or(Value::Null);
        check_messages(&messages)?;
        let stream = flag(body, "stream")?.unwrap_or(false);
        match body
            .get("stream_options")
            .filter(|options| !options.is_null())
        {
            None => {}
            Some(options)
                if stream
                    && options.as_object().is_some_and(|map| {
                        map.keys().all(|key| key == "include_usage")
                            && map.values().all(Value::is_boolean)
                    }) => {}
            Some(_) => {
                return Err(invalid(
                    "invalid_value",
                    "stream_options",
                    "'stream_options' is {\"include_usage\": bool} and needs 'stream': true",
                ))
            }
        }

        let max_tokens = match (
            count(body, "max_tokens")?,
            count(body, "max_completion_tokens")?,
        ) {
            (Some(_), Some(_)) => {
                return Err(invalid(
                    "invalid_value",
                    "max_tokens",
                    "give 'max_tokens' or 'max_completion_tokens', not both",
                ))
            }
            (limit, other) => limit.or(other),
        };
        let max_tokens = max_tokens
            .map(|limit| {
                u32::try_from(limit)
                    .ok()
                    .filter(|limit| *limit > 0)
                    .ok_or_else(|| {
                        invalid(
                            "invalid_value",
                            "max_tokens",
                            "'max_tokens' must be a positive 32-bit integer",
                        )
                    })
            })
            .transpose()?;

        let mut engine_body = json!({"messages": messages});
        for (key, low, high) in [
            ("temperature", 0.0, 2.0),
            ("top_p", 0.0, 1.0),
            ("presence_penalty", -2.0, 2.0),
            ("frequency_penalty", -2.0, 2.0),
        ] {
            if let Some(number) = number_in(body, key, low, high)? {
                engine_body[key] = json!(number);
            }
        }
        if let Some(seed) = count(body, "seed")? {
            if seed > MAX_SEED {
                return Err(invalid(
                    "invalid_value",
                    "seed",
                    format!("'seed' must be from 0 to {MAX_SEED}"),
                ));
            }
            engine_body["seed"] = json!(seed);
        }
        if let Some((tools, mode)) = check_tools(body)? {
            engine_body["tools"] = tools;
            engine_body["tool_choice"] = json!(mode);
        }
        if let Some(parallel) = flag(body, "parallel_tool_calls")? {
            engine_body["parallel_tool_calls"] = json!(parallel);
        }
        if let Some(format) = body
            .get("response_format")
            .filter(|format| !format.is_null())
        {
            check_response_format(format)?;
            engine_body["response_format"] = format.clone();
        }
        if let Some(kwargs) = body
            .get("chat_template_kwargs")
            .filter(|kwargs| !kwargs.is_null())
        {
            if !kwargs.is_object() {
                return Err(invalid(
                    "invalid_type",
                    "chat_template_kwargs",
                    "'chat_template_kwargs' must be an object",
                ));
            }
            engine_body["chat_template_kwargs"] = kwargs.clone();
        }

        Ok(Self {
            model,
            stream,
            max_tokens,
            stop: check_stop(body)?,
            engine_body,
        })
    }
}

/// What the model returned, in the numbers every response carries.
#[derive(Clone, Copy)]
pub struct Usage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
}

impl Usage {
    pub fn to_json(self) -> Value {
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.prompt_tokens + self.completion_tokens,
        })
    }
}

/// The identity every chunk or the one response of a completion shares.
pub struct Completion {
    id: String,
    created: u64,
    model: String,
}

impl Completion {
    pub fn new(model: &str) -> Self {
        Self {
            id: format!("chatcmpl-{}", Uuid::new_v4().simple()),
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs()),
            model: model.to_owned(),
        }
    }

    fn envelope(&self, object: &str, choices: Value) -> Value {
        json!({
            "id": self.id,
            "object": object,
            "created": self.created,
            "model": self.model,
            "choices": choices,
        })
    }

    /// The whole answer of a request without `stream`.
    pub fn response(
        &self,
        message: &Value,
        finish_reason: &str,
        usage: Usage,
        diagnostics: Value,
    ) -> Value {
        let mut body = self.envelope(
            "chat.completion",
            json!([{"index": 0, "message": message, "finish_reason": finish_reason}]),
        );
        body["usage"] = usage.to_json();
        body["x_diagnostics"] = diagnostics;
        body
    }

    /// One piece of a streamed answer: a delta, with the finish reason on the last one.
    pub fn chunk(&self, delta: &Value, finish_reason: Option<&str>) -> Value {
        self.envelope(
            "chat.completion.chunk",
            json!([{"index": 0, "delta": delta, "finish_reason": finish_reason}]),
        )
    }

    /// The last chunk of a streamed answer, after the one with the finish reason.
    pub fn usage_chunk(&self, usage: Usage, diagnostics: Value) -> Value {
        let mut chunk = self.envelope("chat.completion.chunk", json!([]));
        chunk["usage"] = usage.to_json();
        chunk["x_diagnostics"] = diagnostics;
        chunk
    }
}

/// One server-sent event.
pub fn sse_event(data: &Value) -> String {
    format!("data: {data}\n\n")
}

/// The event that ends every stream.
pub const SSE_DONE: &str = "data: [DONE]\n\n";

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(body: Value) -> Result<ChatRequest, ApiError> {
        ChatRequest::parse(&body)
    }

    fn minimal() -> Value {
        json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]})
    }

    fn refused(body: Value) -> (String, Option<String>) {
        let error = parse(body).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        let openai = error.openai.expect("an OpenAI-shaped error");
        assert_eq!(openai.error_type, "invalid_request_error");
        (error.code.to_owned(), openai.param)
    }

    #[test]
    fn a_minimal_request_is_accepted() {
        let request = parse(minimal()).unwrap();
        assert_eq!(request.model, "m");
        assert!(!request.stream);
        assert_eq!(request.max_tokens, None);
        assert!(request.stop.is_empty());
    }

    #[test]
    fn unsupported_options_are_refused_by_name() {
        for key in [
            "logprobs",
            "logit_bias",
            "top_logprobs",
            "audio",
            "reasoning_effort",
            "n",
        ] {
            let mut body = minimal();
            body[key] = match key {
                "logprobs" => json!(true),
                "n" => json!(2),
                _ => json!({"x": 1}),
            };
            assert_eq!(
                refused(body),
                ("unsupported_parameter".to_owned(), Some(key.to_owned()))
            );
        }
    }

    #[test]
    fn options_at_their_default_or_null_are_not_refused() {
        let mut body = minimal();
        body["n"] = json!(1);
        body["logprobs"] = json!(false);
        body["store"] = json!(false);
        body["logit_bias"] = Value::Null;
        body["temperature"] = Value::Null;
        assert!(parse(body).is_ok());
    }

    #[test]
    fn images_are_refused_not_dropped() {
        let body = json!({"model": "m", "messages": [{"role": "user", "content": [
            {"type": "text", "text": "what is this"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
        ]}]});
        assert_eq!(
            refused(body),
            (
                "unsupported_content_type".to_owned(),
                Some("messages[0].content[1].type".to_owned())
            )
        );
    }

    #[test]
    fn values_out_of_range_are_refused() {
        for (key, value) in [
            ("temperature", json!(2.5)),
            ("top_p", json!(1.5)),
            ("max_tokens", json!(0)),
            ("seed", json!(-1)),
            ("seed", json!(u64::from(u32::MAX))),
            ("stop", json!(["a", "b", "c", "d", "e"])),
        ] {
            let mut body = minimal();
            body[key] = value;
            assert_eq!(refused(body).1.as_deref(), Some(key), "{key}");
        }
    }

    #[test]
    fn sampling_options_reach_the_engine_body() {
        let mut body = minimal();
        body["temperature"] = json!(0.0);
        body["top_p"] = json!(0.5);
        body["seed"] = json!(7);
        body["max_completion_tokens"] = json!(12);
        body["stop"] = json!("END");
        let request = parse(body).unwrap();
        assert_eq!(request.engine_body["temperature"], 0.0);
        assert_eq!(request.engine_body["top_p"], 0.5);
        assert_eq!(request.engine_body["seed"], 7);
        assert_eq!(request.max_tokens, Some(12));
        assert_eq!(request.stop, vec!["END".to_owned()]);
    }

    #[test]
    fn a_named_tool_choice_offers_only_that_tool_and_requires_it() {
        let mut body = minimal();
        body["tools"] = json!([
            {"type": "function", "function": {"name": "a"}},
            {"type": "function", "function": {"name": "b"}},
        ]);
        body["tool_choice"] = json!({"type": "function", "function": {"name": "b"}});
        let request = parse(body.clone()).unwrap();
        assert_eq!(request.engine_body["tool_choice"], "required");
        assert_eq!(request.engine_body["tools"].as_array().unwrap().len(), 1);

        body["tool_choice"] = json!({"type": "function", "function": {"name": "zzz"}});
        assert_eq!(refused(body).1.as_deref(), Some("tool_choice"));
    }

    #[test]
    fn tool_choice_without_tools_is_refused() {
        let mut body = minimal();
        body["tool_choice"] = json!("auto");
        assert_eq!(refused(body).1.as_deref(), Some("tool_choice"));
    }

    #[test]
    fn response_format_needs_a_schema_for_json_schema() {
        let mut body = minimal();
        body["response_format"] = json!({"type": "json_schema", "json_schema": {"name": "x"}});
        assert_eq!(
            refused(body.clone()).1.as_deref(),
            Some("response_format.json_schema.schema")
        );
        body["response_format"] = json!({"type": "json_schema", "json_schema": {
            "name": "x", "schema": {"type": "object"}}});
        assert!(parse(body).is_ok());
    }

    #[test]
    fn stream_options_need_a_stream() {
        let mut body = minimal();
        body["stream_options"] = json!({"include_usage": true});
        assert_eq!(refused(body.clone()).1.as_deref(), Some("stream_options"));
        body["stream"] = json!(true);
        assert!(parse(body).is_ok());
    }

    #[test]
    fn chunks_and_responses_have_openai_shape() {
        let completion = Completion::new("m");
        let usage = Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
        };
        let chunk = completion.chunk(&json!({"content": "x"}), None);
        assert_eq!(chunk["object"], "chat.completion.chunk");
        assert_eq!(chunk["choices"][0]["delta"]["content"], "x");
        assert!(chunk["choices"][0]["finish_reason"].is_null());

        let last = completion.usage_chunk(usage, json!({}));
        assert_eq!(last["choices"], json!([]));
        assert_eq!(last["usage"]["total_tokens"], 7);

        let whole = completion.response(
            &json!({"role": "assistant", "content": "hi"}),
            "stop",
            usage,
            json!({}),
        );
        assert_eq!(whole["object"], "chat.completion");
        assert_eq!(whole["choices"][0]["finish_reason"], "stop");
        assert_eq!(whole["usage"]["prompt_tokens"], 3);
        assert_eq!(whole["id"], chunk["id"]);
        assert_eq!(sse_event(&json!({"a": 1})), "data: {\"a\":1}\n\n");
    }
}
