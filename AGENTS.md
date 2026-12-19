# AGENTS.md — STT Server

This repository owns `stt-server`: a single Windows executable that manages local GGUF models
of every type (speech-to-text, language, vision, combined, read-aloud, embeddings) and serves
them through an OpenAI-compatible API. It is the local provider of the Local model platform
workspace, which lives in this repository at `.projectflows/workspace/`, beside stt-sdk (`../stt-sdk`).
Start from `vision:local-model-platform`. Direction: `.projectflows/visions/stt-server/`.

## Read Order

1. The vision in `.projectflows/visions/` (read it with the projectflows MCP `graph_read context`); it is the product intent
2. The working rules at the end of this file
3. This file
4. The relevant goal: `.projectflows/goals/<slug>/GOAL.md` in this repository (read it with `graph_read context`; older goals are in Git history, removed in `5d4a308`). The
   old cross-repo workspace goals (`build-stt-server-next`, `migrate-voice-typer-to-stt-server-next`,
   `promote-stt-server-next-to-stt-server`: historical slugs, all completed) were folded into the
   visions; the files remain in the `mariuszRep/voice-typer` git history (removed in `d669d09`)
5. `README.md`, `docs/client-contract.md`, then the relevant source

## Repository

- `mariuszRep/stt-server`, checked out as `Projects/stt-server` beside `Projects/stanzo` (the
  workspace); `main` is production, each goal has its own `feature/<goal-name>` branch (see `../stanzo/AGENTS.md` for the
  branch rules and the cross-repo train).
- This code was first developed under the working name `stt-server-next` and took over this repository at 0.3.0. The
  earlier provider-based server is preserved at tag `legacy-provider-final` and branch
  `legacy`; the previous `main` at tag `legacy-main-final`. Its releases (up to v0.2.10) are
  untouched. Do not delete those refs.
- Do not force-push, rebase, or amend.
- Current names: executable `stt-server.exe`; Windows service `OpenVibeSttServer` (display name `STT Server`; renamed from `OpenVibeSttNext` in 0.3.2: `service install` migrates and `service uninstall` removes a legacy one); autostart
  value `OpenVibeSttServer`; per-user data `%LOCALAPPDATA%\OpenVibeAI\STT Server`; machine-wide
  program `%ProgramFiles%\OpenVibeAI\STT Server`, data `%ProgramData%\OpenVibeAI\STT Server`.
  The `STT Server Next` folders in `src/app.rs` are legacy-migration only.

## Boundaries

| Owns | Must not own |
|---|---|
| Model catalog for every model type, download, import, drop-in refresh, verification, selection, loading (one model ready per role), removal; the inference engine (transcribe-cpp today, llama.cpp as the target for every model type); OpenAI-style serving of every model type: transcription and translation, live transcription, chat completions (text, image and audio input), read-aloud (`/v1/audio/speech`), embeddings; offline speech detection and speaker embeddings on finished audio (Silero and CAM++, pure Rust); capability matrix; queue; CLI and process modes; install scope and data folder; auth with admin and user tokens; network modes (local, LAN, Tailscale); CORS; self-update; system information; SQLite state | Microphone capture, live VAD and chunking (client-side; offline speech detection on finished audio is a server capability, owner direction 2026-10-17), the dictation session, prompt or vocabulary construction, transcript editing (all client-side); combining local and cloud providers (stt-sdk); provider processes or descriptors; any second compute runtime (ONNX Runtime, PyTorch, Python); hardware-based model ranking |

## Layout

- `src/bin/server.rs` — thin entry point; `src/cli.rs` commands and flags
- `src/api.rs` router and handlers; `src/app.rs` state and startup reconciliation
- `src/catalog.rs`, `src/capabilities.rs`, `src/run_plan.rs`, `src/format.rs` — models,
  capabilities, request planning, responses
- `src/subtitles.rs` — SRT and WebVTT rendering for `response_format=srt|vtt` (pure; cues come from `format.rs`)
- `src/download.rs`, `src/import.rs`, `src/verify.rs`, `src/dropin.rs`, `src/gguf_probe.rs`
- `src/queue.rs`, `src/engine.rs` — inference queue and model load/swap
- `src/chat.rs` (chat completions request checks and response shapes), `src/chat_api.rs` (the route,
  the language-model slot, streaming), `src/llama_chat.rs` (the generation loop over llama.cpp's own
  chat code, wrapped in `vendor/llama-cpp-sys-2/wrapper_chat.*`), `src/llama_engine.rs` (load)
- `src/ollama.rs` — lists the language models in Ollama's folder and uses them in place (read only)
- `src/realtime.rs` — live streaming transcription over WebSocket (`GET /v1/realtime`)
- `src/vad.rs` — offline speech detection (`POST /v1/audio/vad`): pure-Rust Silero v5 forward pass,
  weights in `assets/silero_v5_16k.f32` (exported by `scripts/export_silero_weights.py`; golden
  probabilities from `scripts/silero_golden.py` in `tests/vad_golden.json`) and the segmenter
- `src/speaker/` — speaker embeddings (`POST /v1/audio/embeddings`) and diarization (`POST /v1/audio/diarize`:
  `diarize.rs`, clustering in `cluster.rs`, identical to stt-sdk's `clusterSpeakers` and pinned by
  `tests/fixtures/cluster-golden.json`): pure-Rust CAM++ (VoxCeleb) forward
  pass and Kaldi fbank, f16 weights in `assets/campplus_vox_16k.f16` (exported by
  `scripts/export_campplus_weights.py`; golden features and embeddings from `scripts/campplus_golden.py` in
  `tests/speaker_golden.json`; the two-voice fixture from `scripts/make_two_speaker_fixture.ps1`)
- `src/import_user.rs` — copy a user's models into a machine-wide install
- `src/shared_models.rs` — one-time, journaled move of pre-0.3.9 hash-named downloads into the
  shared models folder (`user_models_dir`, default `%USERPROFILE%\models`) with readable names
- `src/store.rs` migrations; `src/discovery.rs`, `src/autostart.rs`, `src/service.rs`,
  `src/sysinfo.rs`
- `src/auth.rs` access levels; `src/network.rs` network modes; `src/selfupdate.rs` updates;
  `src/model_cli.rs` CLI model commands over the API
- `tests/` — tests that run the real compiled binary
- `catalog/` — Handy catalog copy (byte-identical, with `SOURCE.md`) and `language-models.json`
  (this project's own entries for language models)
- `scripts/build-local.ps1` (static release build), `scripts/bench_corpus.py` (corpus bench),
  `scripts/catalog_sweep.py` (unattended every-model check, one model on disk at a time)

## Build and Verify

PowerShell environment (as `scripts/build-local.ps1` sets it):

```powershell
$env:PATH="C:\Program Files\CMake\bin;$env:PATH"
$env:VULKAN_SDK='C:\VulkanSDK\1.4.357.0'; $env:LIB="$env:VULKAN_SDK\Lib;$env:LIB"
$env:TRANSCRIBE_CMAKE_ARGS='-DGGML_NATIVE=OFF -DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded'
$env:RUSTFLAGS='-C target-feature=+crt-static'
$env:LIBCLANG_PATH='C:\Program Files\LLVM\bin'    # LLVM (libclang.dll) is a build requirement (bindgen)
$env:PATH="C:\Program Files\Microsoft Visual Studio\2022\BuildTools\Common7\IDE\CommonExtensions\Microsoft\CMake\Ninja;$env:PATH"   # Ninja builds llama.cpp
$env:CARGO_TARGET_DIR='D:\Users\mariu\Projects\stt-server\s'
```

Required before any commit:

```powershell
cargo fmt --check
cargo clippy --release --all-targets --offline -- -D warnings
cargo test --release --offline
scripts\build-local.ps1 -Offline   # prints binary size and SHA-256
```

- Everyday development can use a second target folder (`CARGO_TARGET_DIR=...	`) with plain
  `cargo clippy --all-targets -- -D warnings` and `cargo test`, so a running release or sweep
  exe under `s\` is never locked or overwritten. The release commands above remain the gate
  before tagging a release.
- Real-model checks use a temporary `--data-dir` and a spare port (54400+), never the user's
  real data folders. Stop every server you start (`stt-server stop --data-dir <dir>`).
- Language-model tests (`tests/chat_completions.rs`, `tests/llama_engine.rs`) run when
  `STT_TEST_LLM_GGUF` names a chat GGUF whose template takes tools (read only; Qwen3 4B Instruct
  works); without it they skip. Never run them while the Stanzo app is running (one graphics chip).
- Never install the Windows Service or change system settings yourself; give the user the
  commands to run in an admin terminal.
- On Windows, tests must drop the app and router before deleting temp dirs (file locks).
- Run long commands with explicit timeouts and log output to a file; read the tail.
- Audit native imports after dependency changes with `dumpbin /DEPENDENTS` (Visual Studio
  Build Tools): only Windows system DLLs, `vulkan-1.dll`, the llama.cpp DLLs and the
  Visual C++ runtime (`MSVCP140.dll`, `VCRUNTIME140.dll`, `VCRUNTIME140_1.dll`) are allowed.
  The llama.cpp DLLs and the three runtime DLLs ship in the program's folder beside the exe.
  The llama.cpp DLLs must use the shared runtime: a static runtime crashes model loading.

## Build, test, release

Nothing builds or ships on its own: every workflow is `workflow_dispatch`-only. The stages run
from `stanzo/` (vt lives there and finds this repo beside it), never from this folder:

```text
npm run vt -- server dev                 local gate (scripts/dev-gate.ps1): fmt, clippy, tests
npm run vt -- server uat [--local]       build the candidate; store it as a private draft release
                                         candidate-<sha> with stt-server.exe, .sha256, manifest.json, DLLs
                                         (--local builds with scripts/build-local.ps1: zero Actions minutes)
human acceptance                         install the candidate and test it by hand
npm run vt -- server prod <ver> [--local]  tag the tested SHA; release.yml (or --local) promotes those exact
                                         files, never rebuilds, then bumps the patch version
```

- The version in `Cargo.toml` must equal the release version when UAT runs; `prod` refuses
  to promote a candidate whose `Cargo.toml` disagrees.
- Release assets are `stt-server.exe`, `stt-server.exe.sha256`, `manifest.json`, the ten DLLs
  the exe needs beside it (`ggml.dll`, `ggml-base.dll`, `ggml-cpu.dll`, `ggml-vulkan.dll`,
  `llama.dll`, `llama-common.dll`, `mtmd.dll`, `MSVCP140.dll`, `VCRUNTIME140.dll`,
  `VCRUNTIME140_1.dll`, each its own asset) and `libraries.sha256` (one `<sha256> *<name>` line per
  DLL, in that order; list and checks in `scripts/release-libraries.mjs`). The self-updater
  (`update check` / `update install`) reads them from this repository's releases and installs the
  DLLs beside the exe in the same transaction as the exe swap, rolling all of them back together.

## Rules

- Commit messages are conventional; record evidence (tests, real checks, binary size and
  SHA-256) in the pull request or goal.
- Never commit models, audio, transcripts, databases, tokens, or anything under `s/` or
  `test-data*`.
- Do not implement destructive data purge without explicit approval of that exact scope.
- Architectural choices the goal does not settle are the user's to make: ask, or list them
  as open decisions; do not settle them silently.

## Working rules

- Build and test locally first; candidate and release builds are dispatch-only and promote the tested binary and its checksum.
- Health reports version and api_level; bump api_level whenever clients must change.
- State changes go through versioned forward migrations with a backup before each.
- Code adapted from Handy keeps its attribution and the third-party notice.
- Capabilities come from what the engine really does for the loaded model, never a hand-kept list.
- Keep source benchmarks, editorial rank and local measurements as separately labelled facts.
- Unsettled architecture is the owner's call: ask.
- docs/client-contract.md is the authoritative client contract; update it with every API change.
- Real-model checks never touch the owner's running server (port 54321) or his data folders.
- Catalog models are checked at their default quantisation only.
- Reused Handy ideas are pinned to an upstream commit with the licence reviewed.
- Prefer OpenAI field names for any new request or response field.
