---
id: goal:stt-server:smart-loading
title: Smart model loading
status: approved
description: Pinned dictation model, 5-minute idle unload, keep_alive, background warm-up, several roles loaded within memory.
---

# Smart model loading

**Gap.** The vision's four Loading rules are not built. A model loads only when a request needs it or the load call (`POST /models/manage/{id}/load`) is made, and that call waits until loading ends. Nothing unloads on its own, there is no `keep_alive`, the server does not know how much memory a model needs or how much is free, and it holds one language and one speech model with nothing let go when memory runs short.

**Outcome.**
1. The dictation model is pinned: always loaded, never let go.
2. Every other model stays loaded until it has been idle for five minutes.
3. Any request, and the warm-up call, can set `keep_alive`: `forever`, a duration such as `5m` or `30m`, or `0` to unload now (the same shape Ollama uses).
4. The warm-up call returns at once and the model loads in the background, also while a dictation runs; a request for a model still loading waits for it rather than failing.
5. Models of different roles stay loaded side by side, one per role. When memory is full, the least recently used model that is not pinned is let go; a load is refused, with the reason, only when pinned models alone fill memory.
6. The server never guesses what will be needed next.

**Done when:**
- The dictation model stays loaded all day; a language model left alone for five minutes is unloaded, and the server's state shows it.
- `keep_alive: "0"` unloads at once; `forever` keeps a model loaded.
- The warm-up call answers in under 100 ms, and a dictation started during the load is not delayed.
- On the owner's laptop (Intel Iris Xe, Vulkan), speech plus Qwen3 4B Instruct stay loaded together; a model too big for the memory left is refused with a clear reason, and nothing crashes.
- Stanzo's warm-up (`stt_server_load`) sends `keep_alive`, so Stanzo decides how long a model stays warm.
- Server and Stanzo tests pass.

**Not in this goal:** read-aloud and embedding models, predicting what will be needed, and mixture-of-experts expert tiers (Small machines).

**Changes:** STT Server `src/chat_api.rs` (load, unload, language model binding), `src/api.rs` (speech model binding, routes), `src/app.rs` (loaded models state), `src/queue.rs`; Stanzo `apps/desktop/src-tauri/src/models/providers/llm_stt_server.rs` (`stt_server_load`).
