---
id: goal:stt-server:chat-completions
title: Chat completions
status: approved
description: Serve installed GGUF language models through /v1/chat/completions with streaming, tools and JSON schema.
---

# Chat completions

**Gap.** llama.cpp builds into the server (goal llama-cpp-engine), but nothing calls it: no
endpoint serves a language model, `/v1/models` lists none, and the catalog has none to install.

**Outcome.** `POST /v1/chat/completions` runs any installed GGUF language model the way
llama.cpp's own `llama-server` does:

- Text messages, formatted with the model's own chat template.
- `stream: true` returns OpenAI-style SSE chunks ending in `[DONE]`.
- `tools` and `tool_choice` return `tool_calls`.
- `response_format` with `json_schema` (or `json_object`) constrains output to the schema.
- `temperature`, `top_p`, `max_tokens`, `stop`, `seed`; an option the model cannot honour is
  refused, never ignored. Every response reports token usage.
- llama.cpp's own code does templates, tool-call parsing and JSON schema: the `llama-cpp-2`
  `common` feature is turned back on rather than writing our own.

The catalog gets its first language model, a small Qwen3. `/v1/models` lists language models with
their type and the `language` role. A language model loads on its first request and stays loaded
until a different language model is asked for (one per role); the full loading rules are a later
goal. A live dictation turn always goes first on the graphics chip; generation waits.

From this goal `stt-server.exe` loads llama.cpp and cannot start without the llama.cpp DLLs and the
Visual C++ runtime beside it. `scripts/build-local.ps1` copies them into `s\release`, and Stanzo's
local staging (`whisper-vibes/scripts/stage-stt-runtime.mjs`) copies them with the exe. No public
release is published until the shipping-as-a-folder goal, because release and self-update still
carry only the exe.

**Done when:**

- `cargo test --release` passes, with new tests for a plain answer, a streamed answer, a tool call,
  JSON-schema output (parsed and checked against the schema), a refused unsupported option, and
  dictation going first while a generation runs. Model tests use a small local model (for example
  the Ollama `s1-mini` blob, read-only) and skip when none is set.
- The official OpenAI Python or JS client works against the running server, streamed and not.
- `/v1/models` shows the language model with its type and role.
- Stanzo's speech tests pass with the staged exe plus DLLs (`npm run vt -- windows aidev test`, the
  speech projects). Stanzo's full test runs before a public release, not for each goal.

**Not in this goal:** image and audio input (vision goal); `keep_alive`, warm-up and idle unload
(loading goal); stt-sdk chat support; the release zip and folder self-update.

**Next goals, in order:** Stanzo's AI steps run on STT Server (`goal:stanzo:ai-from-stt-server`, in
the Stanzo app project), using the models Ollama already downloaded, read in place; model loading
(pinned dictation, `keep_alive`, warm-up call, least-recently-used eviction); vision and combined input;
read-aloud; embeddings; shipping as a folder; transcribe-cpp update to upstream; expert placement
and measurement; hot-expert cache (only if measured worthwhile).
