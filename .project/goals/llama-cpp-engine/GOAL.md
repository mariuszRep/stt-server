---
id: goal:stt-server:llama-cpp-engine
title: llama.cpp as the engine
status: done
description: Load llama.cpp as its own libraries beside transcribe-cpp and prove both run in one process.
---

# llama.cpp as the engine

**Gap.** The server has one engine, transcribe-cpp (ggml 0.20.2), for speech only. STT Server
needs llama.cpp for every other model type; linking both statically would clash.

**Outcome.** stt-server.exe loads llama.cpp (pinned version, Vulkan, mtmd) as its own library
beside transcribe-cpp, behind one internal engine interface, and a test runs a small language
model through llama.cpp in the same process after a transcribe-cpp transcription. No new public
endpoints yet.

**Done checks.**
- `cargo build --release` succeeds with no duplicate ggml symbols and no `/FORCE`.
- `cargo test` passes, including existing transcription, VAD and speaker tests.
- New integration test: llama.cpp generates tokens from a small GGUF language model on Vulkan
  (CPU fallback reported), after a transcribe-cpp transcription in the same process.
- The llama.cpp DLLs and the exe hold separate ggml copies (dumpbin evidence).
- The llama.cpp DLLs use the shared Visual C++ runtime (a static runtime crashes model
  loading); the three runtime DLLs ship in the folder, as AGENTS.md allows. LLVM's libclang
  and Ninja are documented build requirements in `scripts/build-local.ps1` and AGENTS.md.
- `vendor/README.md` (or a new engine note) names the pinned llama.cpp version.
- Stanzo, built against this stt-server, passes `npm run vt -- windows test full`: dictation and
  every speech path work exactly as before, with the server shipped as a folder of exe, llama.cpp DLLs and the Visual C++ runtime DLLs.


Next goals, proposed one at a time after this: chat completions API; vision and combined input;
model loading (pinned dictation, `keep_alive`, warm-up call, least-recently-used eviction); read-aloud; embeddings; shipping as a folder (release zip of exe plus DLLs, self-update swaps the folder); transcribe-cpp update to upstream; expert
placement and measurement; hot-expert cache (only if measured worthwhile).
