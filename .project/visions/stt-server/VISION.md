---
id: vision:stt-server
title: STT Server
status: approved
description: "An independent local service that runs the models a person chooses, plus small built-in helpers."
---
# STT Server

STT Server is an independent local model service. A person installs one program that installs, loads and runs local models a person chooses (see Models of every type), plus small built-in helpers, for Stanzo or any other application. It replaces Ollama for local AI. It is the local provider of the Local model platform: it behaves like a cloud provider, and stt-sdk combines it with them. Clients own microphone capture, dictation sessions, chunking, speech detection, prompts and vocabulary, and editing the result.

**One installed program, two engines.** Speech-to-text runs on transcribe-cpp (handy-computer/transcribe.cpp, MIT, vendored with our word-boosting patch), which covers the whole speech catalog: Parakeet in every variant including Unified, Canary, Whisper, Nemotron, Voxtral, Qwen3-ASR, GigaAM, Moonshine and the rest. Every other model type runs on llama.cpp (ggml-org/llama.cpp, MIT) through the `llama-cpp-2` Rust crate (utilityai/llama-cpp-rs) with its `mtmd` feature. llama.cpp is built as its own libraries (DLLs) so the two engines' ggml copies never meet; the program ships as one folder, stt-server.exe with those DLLs, and self-update replaces the folder as a whole. No helper processes, no Python, and nothing that needs ONNX Runtime, PyTorch or a third runtime. Both engine versions are pinned and moved forward only after a test loads one model per role. It runs on the CPU everywhere, uses the graphics chip (Vulkan) when it can, and always says which one it actually used.

**Models of every type.** It runs every kind of local model a person chooses: speech-to-text, language, vision, models that combine image, sound and text, read-aloud and embeddings. Models of different roles (dictation, language, read-aloud, embeddings) can be ready at once, one per role; where one model can fill several roles, it fills them all. It borrows existing open-source engines rather than building its own.

**Open API.** It speaks the OpenAI-compatible API for every model type (see OpenAI API for every model type), so any tool that understands it can use any local model. Live transcripts stream while the person is still speaking. On finished audio it can also tell speakers apart and say who spoke when; where OpenAI has no such endpoint, the server adds its own in the same style. The server runs every model itself; there is no separate runtime behind it.

**Models.** A client may pick any downloaded model per request and the server swaps models itself. One request runs on the engine at a time and others wait in order; a live dictation turn goes first, and a client can free a model's memory without losing the saved default. A language the model cannot honour falls back to the closest it can, and the server says which it used. Temperature only goes to models that support it. The prompt limit comes from the model; there is no separate vocabulary field. Translation follows OpenAI's endpoint, English by default. Results can come back as SRT or WebVTT.

**Loading.** Loading a model on demand causes delays, so the server keeps models ready by four rules. (1) By default the dictation model is pinned: always loaded, never evicted; every other model stays loaded until it has been idle for five minutes. (2) Any request, and a separate warm-up call, can override this with `keep_alive`: `forever`, a duration such as `5m` or `30m`, or `0` to unload now (the same shape Ollama uses). (3) A warm-up call returns at once and the model loads in the background, also while a dictation runs; a request for a model still loading waits for it rather than failing. (4) Several models of different roles stay loaded at once, one per role; when memory is full, the least recently used model that is not pinned is let go, and a load is refused, with the reason, only when pinned models alone fill memory. The server never guesses what will be needed next. A live dictation goes first on the graphics chip and other work waits. A client's instructions are kept warm for every model until the model or the instructions change.

**Built-in helpers.** Small fixed models come inside the server and are never chosen or downloaded: CAM++ tells speakers apart (see Speaker detection). They run in Rust inside the server.

Uninstalling keeps the downloaded models; they are removed only if the person ticks delete in the uninstaller.

**Honest capabilities.** Each model states which options it really supports. Clients use that to show or hide controls. The server never pretends an option worked, passes a prompt through unchanged, and never rewrites a result.

**Runs the way people need it.** By default it starts and stops with the app that uses it, installed just for that person. It can also run on its own at sign-in, or for the whole machine as a shared server. Each install has one data folder used by every way of running it. Who can reach it is in Network and access. Health reports the version and an API level clients check. Self-update keeps one previous version and returns to it if the new one cannot start.

**Open source.** It is published as an open-source project, with public releases it can update itself from. Cloud or multi-tenant hosting is out of scope.

## Considered and not chosen (checked 2026-12)
- **Magnitude** (magnitudedev/magnitude, Apache-2.0) as the engine: language models only, own GPU
  runtime ("Seismic"), not published as a library, Windows not tested on real hardware, manages
  memory itself. Its expert-handling method is borrowed (see Small machines).
- **llama.cpp replacing transcribe-cpp for speech** (checked 2026-12-11): llama.cpp has only Parakeet's encoder inside Nemotron-3-Nano-Omni (PR #22520), with no TDT/CTC/RNN-T decoding, no Parakeet Unified, no standalone Whisper, and none of Canary, GigaAM, Moonshine, Fun-ASR, SenseVoice, MedASR, MOSS; transcribe.cpp's GGUF files do not load in llama.cpp.
- **transcribe-cpp + llama.cpp sharing one ggml**: transcribe-cpp vendors ggml 0.20.2 (upstream
  transcribe.cpp is on 1.1.0), llama.cpp on 1.2.0; ggml has no stable ABI, so keeping several
  libraries on one ggml breaks on every update.
- **CrispASR** (CrispStrobe/CrispASR, whisper.cpp fork): strong speech and read-aloud on ggml with
  Vulkan, but its own ggml pin; redundant once llama.cpp covers speech. Fallback for Whisper and
  multilingual read-aloud.
- **kokoro.cpp** (simonfxr/kokoro.cpp): Kokoro on ggml 0.17.0, inactive since 2026-07.
- **mistral.rs, candle**: no Vulkan; machines without NVIDIA run on the CPU only.
- **Burn**: Vulkan through wgpu, but every model written by us.
- **Wavo, parakeet-rs, sherpa-onnx**: speech only; the latter two need ONNX Runtime.
- **MNN, ONNX Runtime GenAI, ExecuTorch, MLC-LLM**: a second runtime; MNN is mobile-first.
- **chatllm.cpp**: ggml, but far smaller model coverage than llama.cpp.
- **LocalAI, Lemonade, Nexa SDK, llamafile, koboldcpp**: servers gluing several engines, not
  libraries. koboldcpp's Windows Vulkan single-exe build is a useful reference.
- **Writing our own engine**: years of work, always behind upstream.

## Sources
llama.cpp multimodal docs (docs/multimodal.md); PRs #22520 (Parakeet encoder in Nemotron-Omni), #32722 (its rel-pos fix), #32571 and #33135
(Qwen3-ASR), #34309 (transcriptions endpoint, open), #26871, #31429, #31655, #31763 (Pocket TTS
and `/v1/audio/speech`), #26563 (hot-expert cache, closed), issue #20757; llama-cpp-rs
`llama-cpp-2/Cargo.toml`; transcribe.cpp `scripts/sync-ggml.sh` and `ggml/UPSTREAM`; Magnitude
README, `inference/docs/compatibility.md`, `inference/engine/executor/src/experts/`.
