---
id: goal:stt-server:embeddings
title: Text embeddings
status: approved
description: /v1/embeddings through llama.cpp, one curated embedding model, an embeddings role managed by smart loading, and embed() in the SDK.
---

# Text embeddings

**Gap.** The embedding-models vision is not built. The server has no `/v1/embeddings` endpoint, no text embedding model in its catalog, and no embeddings role. The only embeddings it makes are voice embeddings from CAM++ (`/v1/audio/embeddings`), which tell speakers apart. The SDK has no call for text embeddings.

**Outcome.**
1. `POST /v1/embeddings` takes OpenAI's request shape: `model`, `input` as a string or a list of strings, `encoding_format` as `float` or `base64`, and optional `dimensions`. It answers in OpenAI's shape, with `data[].embedding`, `index` and `usage`. An OpenAI client works unchanged.
2. Embedding models run through the llama.cpp engine already in the server, in embedding mode with the pooling the model declares. Vectors are normalised.
3. The curated catalog gains one small embedding model from HuggingFace: nomic-embed-text v1.5 GGUF. It states the type `embedding` and the role `embeddings`, and it downloads only when the person chooses it.
4. Embeddings is a role of its own: one embedding model loaded beside the speech and language models, under the smart-loading rules. It loads on first request or on the load call, takes `keep_alive`, unloads after it has been idle, is let go first when memory is short, and is never pinned.
5. `/v1/models` and `/v1/registry` list embedding models with their role. Chat and transcription refuse an embedding model, and embeddings refuses a model that is not one, each with a clear error.
6. The STT SDK gains `embed(input, { model, keepAlive })` for the STT Server provider, returning the vectors.

**Done when:**
- An OpenAI client calls `/v1/embeddings` with one string and with a list of strings, and gets one vector per input, in order, with the model's dimension.
- Two sentences that mean the same thing score clearly higher than two that don't (a cosine-similarity test with the real model).
- The embedding model loads beside speech and a language model; it unloads after its `keep_alive`; dictation is not delayed while it loads.
- The wrong kind of model gets a clear 400 from each endpoint.
- The SDK's `embed()` works against a running server, and its tests pass.
- Server tests, clippy and `npm run vt -- server dev` pass.

**Not in this goal:** a vector store or search inside the server, reranking models, image embeddings, Stanzo using embeddings (Stanzo writes its own goal when its vision needs it), and speaker embeddings, which stay as they are.

**Changes:**
- STT Server:
  - new `src/embeddings_api.rs` (route and request/response shapes);
  - `src/llama_engine.rs` (embedding context and pooling);
  - `src/residency.rs` (`Role::Embeddings`, memory estimate);
  - `src/catalog.rs` and the curated list (the nomic-embed-text entry, `ModelRole::Embeddings`);
  - `src/registry.rs`, `src/api.rs` (routes, the `/v1/models` role);
  - `README.md`, `docs/client-contract.md`.
- STT SDK: `src/providers/stt-server.ts` (`embed`) and its tests.
