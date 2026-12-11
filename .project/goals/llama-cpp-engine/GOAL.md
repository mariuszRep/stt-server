---
id: goal:stt-server:llama-cpp-engine
title: llama.cpp as the engine
status: approved
description: Load llama.cpp as its own library beside transcribe-cpp, prove both in one process, and report Parakeet parity.
---

# llama.cpp as the engine

**Gap.** The server has one engine, transcribe-cpp (ggml 0.20.2), for speech only. STT Server
needs llama.cpp for every type; linking both statically would clash.

**Outcome.** stt-server.exe loads llama.cpp (pinned version, Vulkan, mtmd) as its own library
beside transcribe-cpp, behind one internal engine interface, and a test serves a small language
model and Parakeet through llama.cpp in the same process as a transcribe-cpp transcription. A
parity report compares llama.cpp's Parakeet with transcribe-cpp's. No new public endpoints yet.

**Done checks.**
- `cargo build --release` succeeds with no duplicate ggml symbols and no `/FORCE`.
- `cargo test` passes, including existing transcription, VAD and speaker tests.
- New integration test: llama.cpp generates tokens from a small GGUF language model on Vulkan,
  and transcribes a fixture clip with Parakeet, after a transcribe-cpp transcription.
- `docs/` holds the parity report: word error rate, CPU and Vulkan speed, streaming feasibility,
  word-boosting port effort, on the same clips.
- `vendor/README.md` (or a new engine note) names the pinned llama.cpp version.

Removal: `shared-ggml-runtime` is deleted (approved but not started).

Next goals, proposed one at a time after this: chat completions API; vision and combined input;
model loading (pinned dictation, `keep_alive`, warm-up call, least-recently-used eviction); read-aloud; embeddings; Parakeet parity and transcribe-cpp retirement; expert
placement and measurement; hot-expert cache (only if measured worthwhile).
