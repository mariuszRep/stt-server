// LOCAL PATCH (stt-server): llama.cpp's own chat code (chat templates, tool-call parsing, JSON
// schema and tool grammars, the sampler chain) behind a C interface. llama-cpp-2 0.1.161 exposes
// none of it (its `common` feature only wraps json_schema_to_grammar and the grammar samplers), and
// the code is C++ in llama-common.dll. Every function calls what llama-server itself calls;
// nothing here parses or formats chat text.
#pragma once

#include "llama.cpp/include/llama.h"

#include <stdbool.h>
#include <stddef.h>

#include "wrapper_utils.h"

#ifdef __cplusplus
extern "C" {
#endif

struct llama_rs_chat_templates;
struct llama_rs_chat_turn;

// The chat templates of `model` (its own Jinja template; ChatML when it has none).
struct llama_rs_chat_templates * llama_rs_chat_templates_init(const struct llama_model * model);
void llama_rs_chat_templates_free(struct llama_rs_chat_templates * templates);

// One chat completion: renders the prompt of an OpenAI chat completions body (`messages`, `tools`,
// `tool_choice`, `parallel_tool_calls`, `response_format`, `chat_template_kwargs`) and sets up the
// sampler (`temperature`, `top_p`, `seed`, `presence_penalty`, `frequency_penalty`, the tool or JSON
// schema grammar). Returns NULL on failure with a message in `*error` (free with
// llama_rs_string_free).
struct llama_rs_chat_turn * llama_rs_chat_turn_init(
    const struct llama_rs_chat_templates * templates,
    const struct llama_model * model,
    const char * request_json,
    char ** error);
void llama_rs_chat_turn_free(struct llama_rs_chat_turn * turn);

// The prompt to tokenize with special tokens parsed. Owned by the turn.
const char * llama_rs_chat_turn_prompt(const struct llama_rs_chat_turn * turn);

// Strings, as a JSON array, on which the template ends the assistant turn. Owned by the turn.
const char * llama_rs_chat_turn_stops(const struct llama_rs_chat_turn * turn);

// True when the token must be rendered with its special text because the output parser needs it.
bool llama_rs_chat_turn_keeps_special(const struct llama_rs_chat_turn * turn, llama_token token);

// Feeds prompt tokens to the sampler's history (penalties look back over them).
void llama_rs_chat_turn_accept_prompt(
    struct llama_rs_chat_turn * turn,
    const llama_token * tokens,
    size_t count);

// `llama_decode` of `count` tokens that follow what `ctx` has already read. A C++ exception (a lost
// graphics device) becomes LLAMA_RS_DECODE_EXCEPTION with its message in `*error` (free with
// llama_rs_string_free); the context must not be used or freed after it.
#define LLAMA_RS_DECODE_EXCEPTION (-1000)
int32_t llama_rs_decode(struct llama_context * ctx, llama_token * tokens, int32_t count, char ** error);

// Samples the next token from the logits at `idx` of `ctx` and accepts it. Returns -1 on failure.
llama_token llama_rs_chat_turn_sample(
    struct llama_rs_chat_turn * turn,
    struct llama_context * ctx,
    int32_t idx);

// Parses everything the model has written so far. `*out_json` is `{"message": {...}, "deltas":
// [...]}`: the assistant message in OpenAI shape (content, reasoning_content, tool_calls) and the
// OpenAI streaming deltas since the previous call. `is_partial` is true while generation goes on;
// the call with false parses the finished text and fails when it does not match the format.
llama_rs_status llama_rs_chat_turn_parse(
    struct llama_rs_chat_turn * turn,
    const char * text,
    bool is_partial,
    char ** out_json,
    char ** error);

#ifdef __cplusplus
}
#endif
