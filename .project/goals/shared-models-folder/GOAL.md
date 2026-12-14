---
id: goal:stt-server:shared-models-folder
title: Shared models folder
status: approved
description: Models live in one shared folder apart from any app, downloaded with readable names; Ollama's folder only read; existing models moved safely.
---

# Shared models folder

**Gap.** Models belong to the app, not the computer. Catalog downloads are staged in `<data dir>\staging` and promoted to `<data dir>\models\<sha256>.gguf` (`store.rs` `promote_verified_model`), a folder inside STT Server's own data, named by hash, so no other tool can tell what a file is. `--models-dir` (`ollama | default | path`, stored as `user_models_dir`) only chooses an extra folder to scan for drop-in files (`dropin.rs`, `ollama.rs`); it does not decide where downloads go, and its default is that same app-owned `<data dir>\models`. Startup reconciliation (`app.rs`) and the machine-wide import (`import_user.rs`) also assume `<data dir>\models`.

**Outcome.**
1. There is one shared models folder of its own, outside any app's data folder, used by default on a fresh install.
2. The server downloads into it, and each file gets a plain, readable name (from the catalog's file name, for example `ggml-large-v3-turbo-q5_0.gguf`), so other tools can use it without the server. The registry still records each file's SHA-256 and verifies it.
3. A person can choose any folder as the shared models folder (CLI and settings API); the server then downloads into and reads from it.
4. A folder another program manages, such as Ollama's, is only read: the server never writes, renames or deletes there, and does not download into it.
5. Models already downloaded under `<data dir>\models` are moved to the shared folder with readable names, safely: each file is verified after the move before the old one is removed, the state database is backed up first (a forward migration), an interrupted move resumes or rolls back on the next start, and no model file is ever lost or deleted unverified.

**Done when:**
- On a fresh data dir, downloading a catalog model puts a readable-named `.gguf` in the shared folder, and nothing under the data dir's `models`.
- Choosing another folder (`--models-dir <path>` and the settings API) makes the next download land there.
- With Ollama's folder in use, a refresh and a download leave its files and folder unchanged (test compares file list, sizes and mtimes before and after on a temp copy, never `C:\Users\mariu\.ollama`).
- A test data dir with hash-named models from 0.3.x upgrades: every model is in the shared folder with a readable name, the hashes match, the models still load and are still selected, and a crash injected mid-move leaves every model recoverable on restart.
- Two files with the same readable name (different quantisations or hashes) never overwrite each other.
- `docs/client-contract.md` describes the folder setting; server tests pass.

**Stanzo (whisper-vibes).** No code change needed: it calls the server's API and never reads model paths. Its settings screen shows `user_models_dir`; if the setting's meaning or name changes, the Stanzo label follows in a later Stanzo change.

**Not in this goal:** sharing one folder between a per-user and a machine-wide install, removing files from the shared folder that the server did not download, and Ollama's own blob format.

**Open decisions (owner):** the default folder location (proposed `%USERPROFILE%\models`, as Ollama keeps `%USERPROFILE%\.ollama`, or `%LOCALAPPDATA%\models`); whether the existing `user_models_dir` setting becomes the shared folder or a new setting is added beside it.

**Changes:** `src/store.rs` (promote path, migration, `resolve_models_dir`), `src/download.rs` (staging beside the target, disk check), `src/app.rs` (default folder, startup reconciliation, move of existing models), `src/cli.rs` (`--models-dir`), `src/api.rs` (settings), `src/dropin.rs`, `src/ollama.rs` (read only guarantee), `src/import_user.rs`, `docs/client-contract.md`.
