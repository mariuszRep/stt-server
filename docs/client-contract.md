# Client discovery and API contract

The authoritative guide for any client (the Whisper Vibes desktop app, the
`stt-sdk` package, or a third party) that talks to `stt-server`. It
supersedes the old `stt-server`/faster-whisper/sherpa-onnx provider-lifecycle
contract entirely -- there is one engine, one selected model at a time, and
no provider descriptors. See the bottom of this document for the exact
old-call-to-new-call mapping.

All request/response shapes here are read from this repository's source
(`src/api.rs`, `src/run_plan.rs`, `src/format.rs`, `src/capabilities.rs`,
`src/errors.rs`, `src/discovery.rs`, `src/cli.rs`), not invented.

## 1. Two ways a client finds the server

### 1.1 Default (app-owned) mode

The app spawns the server as its own child process and owns its lifecycle:

```
stt-server run --port <p> --data-dir <d>
```

(or `stt-server --port <p> --data-dir <d>`, or omit both flags for the
CLI defaults `127.0.0.1:54321` and `crate::app::data_dir()`.)

Steps:

1. Spawn the process with the desired `--port`/`--data-dir` (and optionally
   `--host` for LAN mode, see 3 below).
2. Poll `GET http://<host>:<port>/health` until it returns `200 {"status":
   "ok", "service": "stt-server", "version": "0.1.0", "api_level": 1,
   "network": {...}}`. `/health` needs no token and is the only route that
   doesn't; check the `service` field, not just the status code, so an
   unrelated program already listening on that port is never mistaken for
   the server having started (see 7). See section 1.4 for `version`/
   `api_level`.
3. Read the bearer token from `<data-dir>\auth.token` (plain text, written
   once by the server on first start at that data dir; stable across
   restarts at the same data dir).
4. Use the token as `Authorization: Bearer <token>` on every other route.
5. On app quit: either kill the child process, or call
   `POST /v1/local/shutdown` (loopback-only; the server exits its own event
   loop cleanly, unlocks `server.lock`, and removes `server.json`) and wait
   for the process to exit before killing it as a fallback.

This is the process model the desktop app's Tauri sidecar (`lib.rs`, the
`stt run --port` spawn around lines 430-910) already assumes; only the
binary name and CLI surface change (`stt run --port` -> `stt-server run
--port <p> --data-dir <d>`).

### 1.2 Standalone mode

The server runs independently (started via `stt-server start`, a
per-user autostart entry, or a Windows Service). The app attaches without
starting or stopping it:

1. Read `<data dir>\server.json`:
   ```json
   { "pid": 12345, "host": "127.0.0.1", "port": 54321,
     "version": "0.1.0", "started_at": 1758859200000 }
   ```
   (`started_at` is Unix epoch milliseconds.) This file is written
   atomically at startup and removed on graceful shutdown -- its absence, or
   a `pid` that `tasklist`/`/proc` shows as dead, means "not running."
2. Read `<data dir>\auth.token` the same way as 1.1.
3. Confirm liveness with `GET /health` on `server.json`'s `host`/`port`
   (a dead-but-unremoved `server.json`, e.g. after a crash, fails this
   check -- treat it as not running).
4. Attach: use the token for all further calls. Never send
   `POST /v1/local/shutdown` or kill the PID in this mode.

`stt-server status --json` is the CLI-side equivalent of steps 1 and 3,
for a client that can shell out instead of reading the file directly:
```json
{ "running": true, "pid": 12345, "host": "127.0.0.1", "port": 54321,
  "data_dir": "C:\\Users\\...\\STT Server", "version": "0.1.0" }
```
(exact key set per `Command::Status`'s JSON in `src/cli.rs`/`src/bin/server.rs`
-- treat `status --json`'s `running: false` the same as a missing/dead
`server.json`.)

### 1.3 Several users on one PC: the port in `server.json` may not be the default

A per-user install (data under `%LOCALAPPDATA%`) whose port was only preferred -- the hard
default or a stored `bind_port` setting, not an explicit `--port` -- falls back to an
OS-assigned free loopback port if the preferred one is already taken (typically by another
user's own server, or a machine-wide one). A machine-wide install never falls back: it keeps its
fixed port and has priority for it, failing clearly if that port is taken. An explicit `--port`
also never falls back, on either scope.

This means **every** client and CLI command must find the server through `server.json` (1.2) --
never by assuming `127.0.0.1:54321` -- because a per-user server may be listening on a different,
OS-chosen port. `run_http_full` (`src/api.rs`) writes `server.json` with the port actually bound,
after any fallback, and every CLI command in `src/bin/server.rs` (`status`, `stop`, `restart`,
`health`, `models *`, `update *`) reads it from there rather than hard-coding the default; `start`
does the same when confirming the detached child came up, since the port it resolves internally
may differ from what the parent process assumed.

### 1.4 Versions and moving between scopes

`GET /health` (unauthenticated, per 1.1 step 2) and `GET /v1/local/system`'s `server` section both
report `version` (this build's `CARGO_PKG_VERSION`, a semver string) and `api_level` (an integer
constant, starting at `1`, defined as `api::API_LEVEL`). `api_level` is bumped only when a client
must change something to keep working against this server -- a breaking request/response shape
change, a route removed, a new field a client must now send. It is **not** bumped for an additive,
backward-compatible change (a new optional field, a new route, a new optional capability) -- those
never require an old client to change, so they don't need a new level.

A client that requires a minimum `api_level` should read it from `/health` before relying on any
other route (it's checkable before a token is even available, unlike every other route) and either
refuse to proceed or warn the user that the server is too old, rather than calling routes that may
not behave as the client expects. `stt-server health` and `status --json` print the same two
fields for CLI/script use; `status --json`'s `api_level` comes from `server.json` (written at
server startup) and defaults to `0` on a `server.json` written by a version of this server that
predates the field -- treat `0` the same as "older than any level you require."

**Moving models between scopes**: when a machine-wide install is set up on a PC where a user
already has models installed under their own per-user install, an admin can import those models
into the machine-wide install instead of downloading them again --
`POST /models/manage/import-user` (admin only; see section 3's route table), or the CLI
`stt-server models import-user [--from <per-user data dir>] [--wait]`. `--from` defaults to
the invoking OS user's own per-user data folder. Every `.gguf` under `<from>\models` is hashed and
matched against the catalog (the same check `POST /models/manage/refresh` uses for drop-in
files) before being copied into this install's managed store and re-verified in place; a file
already installed here, or one that doesn't match any catalog entry, is reported and left alone.
The source install is never modified or deleted -- the user's own copy stays exactly as it was
unless they remove it themselves. The response and behavior mirror install/import/refresh: `202
{"operation_id","state":"queued"}`, polled via `GET /models/manage/operations/{id}` to a terminal state,
with a `result` object of `{"imported":[{"model"}], "skipped":[{"model","reason"}],
"unsupported":[{"path"|"model","reason"}]}` once `completed`.

## 2. Data directory defaults and the drop-in folder

From `crate::app::data_dir()`:

- **Non-service (per-user) run:** `%LOCALAPPDATA%\STT Server`, or
  `%STT_SERVER_DATA_DIR%` if set (test/override hook only -- a real client
  should not rely on this env var).
- **Windows Service run** (`stt-server service run`, launched by SCM):
  `%PROGRAMDATA%\OpenVibeAI\STT Server` (falls back to
  `C:\ProgramData\...` if `PROGRAMDATA` is unset).

The **shared models folder** (`user_models_dir`) holds every model the server downloads or
imports, under the catalog's plain file name (for example `parakeet-unified-en-0.6b-Q4_K_M.gguf`;
a second file with the same name gets `-<first 8 hex of its SHA-256>` added, so nothing is ever
overwritten), and the `.gguf` files a person copies in by hand (picked up by
`POST /models/manage/refresh`). It belongs to the computer, not to the server, so other tools can
use the same files. Defaults: `%USERPROFILE%\models` for the normal per-user install;
`<data dir>\models` for a machine-wide install or any custom `--data-dir`. A client that wants to
tell the user where models are should read `GET /v1/local/config`'s `user_models_dir` rather than
hardcoding a path.

The folder can be changed at any time, with `--models-dir <folder>` when the server is started (for
that process) or `PATCH /v1/local/config` with `{"user_models_dir": "<folder>"}` (stored, applied at
once, and it replaces a `--models-dir` choice). `<folder>` is `"default"`, `"ollama"` (Ollama's own
folder: `OLLAMA_MODELS` or `%USERPROFILE%\.ollama\models`, whichever has models) or an absolute
path. New downloads go to the folder in effect; models already installed stay where they are and
stay usable. A folder another program manages (Ollama's) is only read: the server never writes,
renames or deletes there, and downloads then go to the default shared folder.

On the first start of 0.3.9 or later, models an older version downloaded into
`<data dir>\models` under their SHA-256 are moved to the shared folder with readable names (the
state database is copied to `state.db.before-shared-models-folder.bak` first; a move cut short is
finished or undone on the next start). Model ids and the selected model do not change.

## 3. Auth, CORS, LAN mode

- **Auth header:** `Authorization: Bearer <token>`. Every route except
  `GET /health` requires it (`src/auth.rs::authorize`); a missing/wrong
  token (one that matches neither token file below) is
  `401 {"error": {"code": "unauthorized", ...}}`.
- **Two tokens, two access levels** (see the "Access levels on a shared
  server" goal): `<data dir>\auth.token` is the **admin token** and works on
  every route; `<data dir>\user.token` is the **user token** and works only
  on the user-level routes in the table below. Both exist for every install
  (per-user and machine-wide) for uniformity, though a per-user install's
  owner has full access via `auth.token` regardless. On a machine-wide
  install the files carry different ACLs (`src/service.rs::install`):
  `auth.token` is readable only by `SYSTEM`/`Administrators`; `user.token`
  is additionally readable by the well-known local `Users` group SID
  (`*S-1-5-32-545`, so this works on non-English Windows), i.e. every local
  account on the machine. A valid user token used on an admin-only route is
  `403 {"error": {"code": "admin_required", ...}}` -- distinct from a
  missing/invalid token, which stays `401 unauthorized`.
- **Route classification:**

  | Level | Routes |
  |---|---|
  | Unauthenticated | `GET /health` |
  | User (admin token also works) | `GET /readiness`, `GET /v1/models`, `GET /models/manage`, `GET /v1/registry` (section 4.5), `GET /models/manage/default`, `GET /v1/local/system`, `GET /models/manage/recommendations`, `GET /models/manage/operations/{id}`, `POST /v1/audio/transcriptions`, `POST /v1/audio/translations`, `POST /v1/audio/vad` (section 5b), `POST /v1/audio/embeddings` (section 5c), `POST /v1/chat/completions` (section 5e), `GET /v1/realtime` (WebSocket, section 5a) |
  | Admin only | `GET`/`PATCH /v1/local/config`, `POST /models/manage/{id}/download`, `POST /models/manage/{id}/verify`, `POST /models/manage/{id}/default` (set default and load), `DELETE /models/manage/default` (unload and forget the default), `POST /models/manage/unload` (unload, keep the default; section 4), `DELETE /models/manage/{id}` (remove), `POST /models/manage/refresh` (drop-in refresh), `POST /models/manage/import`, `POST /models/manage/import-user` (copy another install's models in; see section 1.4), `POST /models/manage/operations/{id}/cancel`, `POST /v1/local/shutdown` |

  The CLI (`stt-server models ...`, `status`, `stop`, `update`, ...)
  reads `auth.token` when it can, falling back to `user.token` only when
  `auth.token` can't be read (`src/model_cli.rs::read_token` -- the case of
  an ordinary local user on a machine-wide install). A command that then
  hits an admin-only route gets the server's `403 admin_required` and prints
  "admin access required (run as administrator)", exiting non-zero.
- **CORS:** `GET /v1/local/config`'s `cors_allowed_origins` (default `[]` --
  no browser origin allowed; see "CORS locked down by default" below)
  controls `Access-Control-Allow-Origin`; set via `PATCH /v1/local/config`
  (admin only) or the CLI `--cors-origin <origin>` flag (repeatable) on
  `run`/`start`/`restart`. Precedence: CLI flag(s) for that process > stored
  setting > default `[]`. An origin must be `*` or an exact
  `http(s)://host[:port]` (no path/query/credentials) -- see
  `store::is_valid_cors_origin`; a malformed entry returns 400
  `invalid_cors_origins`. This only ever affects a browser page attaching an
  `Origin` header -- Voice Typer, `stt-sdk`, the CLI, and curl send no such
  header and are unaffected by this setting either way, and the bearer token
  is still required on every non-`/health` route regardless of CORS.
- **LAN mode:** binding `--host` to anything non-loopback (not `127.0.0.1`/
  `::1`) requires a non-empty token to exist already; the server refuses to
  start on a non-loopback bind with an empty/missing token
  (`api::run_http_full`'s LAN guard) and prints a warning that every route
  except `/health` now requires the token. A client offering LAN mode should
  surface that same warning and never disable the token for a LAN bind.

### 3.1 Network modes (`crate::network`)

A higher-level, simpler alternative to the advanced `--host` override above:
a `network_mode` setting (`local` | `lan` | `tailscale`, default `local`),
settable via `PATCH /v1/local/config` (admin only) or the CLI
`--network local|lan|tailscale` flag on `run`/`start`/`restart`/`autostart
enable`. Precedence: CLI flag > stored setting > default `local`. **An
explicit `--host` (or a stored `bind_host`, the older phase-1a setting)
always wins over `network_mode` entirely** -- when either is present the
server binds exactly that host/port as before, and `/health`'s `network`
object reports `mode: "custom"` (see 7a below) instead of resolving
`network_mode` at all.

- **`local` (default):** binds `127.0.0.1` only, same as before this
  setting existed.
- **`lan`:** binds every interface (`0.0.0.0`), but a non-loopback request
  (everything except `GET /health`) is only actually served while Windows
  currently reports **every** active network connection profile as
  `Private` or `DomainAuthenticated` -- detected via
  `(Get-NetConnectionProfile).NetworkCategory` in a short-lived PowerShell
  subprocess, bounded by a 5s timeout so a hung subprocess can never hang
  startup or a recheck. Any `Public` profile in the mix, no active profile
  at all, or a detection failure/timeout all fall back to local-only the
  same way. Rechecked every 30s while serving (`network::RECHECK_INTERVAL`),
  so plugging into (or leaving) a trusted network takes effect without a
  restart. A rejected non-loopback caller gets
  `403 {"error":{"code":"network_not_private", ...}}`.
- **`tailscale`:** also binds every interface, but a non-loopback request is
  only served while (a) this PC's own Tailscale IPv4 address is currently
  detected (`tailscale ip -4`, parsed for a `100.64.0.0/10` CGNAT address,
  same 5s-bounded subprocess pattern) **and** (b) the caller's own source
  address is itself a `100.64.0.0/10` address. (b) is what actually
  restricts reachability to the tailnet without a second listener or
  rebinding sockets as the Tailscale interface comes and goes: a connection
  that arrives over the Tailscale virtual network interface carries the
  *caller's* Tailscale address as its source address (WireGuard point-to-
  point tunnel), so a peer connecting from plain Wi-Fi/Ethernet -- even
  directly at the machine's own Tailscale-mode listener -- never has a
  `100.64.0.0/10` source address and is rejected the same as any other LAN
  caller. If Tailscale isn't running or has no address, or the peer's
  address isn't in range, the request is rejected with
  `403 network_not_private`; the server itself still falls back to
  local-only reporting on `/health`. Also rechecked every 30s.
- **Why bind-all-and-reject rather than bind only the target address(es):**
  binding exactly the LAN/Tailscale-assigned address would need the
  listening socket rebuilt every time Windows' network category or the
  Tailscale interface changes -- fragile (drops in-flight connections,
  races) and, since `axum::serve` owns one `TcpListener`, would require a
  second concurrent listener plus a shutdown signal shared across both. The
  chosen mechanism (bind once, gate every non-loopback request against a
  live-refreshed report) is simpler, cannot leave the process wedged
  half-rebound, and is exactly as secure: the peer-address check for
  `tailscale` mode is equivalent to having bound only that interface, and
  `lan` mode's threat model (an untrusted device on a Public network) is
  fully covered by rejecting the request rather than never accepting the
  connection.
- A CLI/API caller cannot force `lan`/`tailscale` to actually reach a device
  without the token: the existing LAN-guard rule (token required beyond
  `/health` for any non-loopback bind) is unchanged and still enforced first.
- **CORS locked down by default (superseded 2026-09-26 review; user decision
  2026-09-27):** the 2026-09-26 review below kept `*` as the default and
  accepted the residual risk of any web page probing `GET /health`. On
  2026-09-27 the user revisited that decision and reversed it now that the
  repo is headed toward public: the default is now no browser origin allowed
  at all (`cors_allowed_origins` defaults to `[]`, no
  `Access-Control-Allow-Origin` header for any `Origin`), configurable via
  `cors_allowed_origins` on `PATCH /v1/local/config` (admin) and the CLI
  `--cors-origin <origin>` flag (repeatable) on `run`/`start`/`restart`,
  precedence CLI > stored > default `[]`. `"*"` is still accepted but only
  when explicitly set -- an old install's implicit wide-open default was
  never itself a stored value (it only ever existed as `default_cors_origins`'s
  fallback return, never written to the `settings` table), so upgrading a
  process that never called `PATCH .../config` for CORS lands on the new
  empty default automatically, with no migration needed; a stored `"*"`
  found in the database can only have gotten there through an explicit past
  `PATCH`, so it is correctly honoured as an explicit choice, not silently
  narrowed. Non-browser clients (Voice Typer, `stt-sdk`, the CLI, curl) are
  unaffected either way, since CORS only ever reacts to a browser's `Origin`
  header and the bearer token requirement on every non-`/health` route is
  unchanged. See the README's "Browser access (CORS)" section for the
  operator-facing writeup, and the "install scope and shared access" goal's
  verification log for this decision's record.
- **Original CORS default review (2026-09-26, historical):** `*` was kept as
  the default at the time. It was judged safe against the LAN threat this
  server actually faces -- auth is a bearer header the browser can't attach
  on its own and a web page has no way to read `auth.token` off disk, so an
  allowed origin still couldn't call an authenticated route without the
  operator handing it the token some other way. The residual risk noted then
  (any web page probing `GET /health`, the one unauthenticated route) is what
  the 2026-09-27 decision above no longer accepts.
- **No idle timeout.** Unlike the old `stt`/faster-whisper CLI's
  `--idle-timeout-secs`, `stt-server` never shuts itself down for lack
  of requests. An app-owned launch (1.1) that used to rely on an idle timeout
  as a safety net must instead explicitly stop the server (`POST
  /v1/local/shutdown` or killing the child) -- the server will otherwise run
  indefinitely once started, in both app-owned and standalone mode.

## 4. Model-centric flow (replaces provider lifecycle)

There is one engine and at most one loaded model; no provider IDs, variants,
or descriptors.

- **List catalog + installed state:** `GET /models/manage` -- everything
  available (catalog entries plus any drop-in/custom models), each with
  `id`, `name`, `downloaded` (bool), `default` (bool), `source`,
  `needs_verification`, capability info. This is the model manager: it lists
  models the OpenAI-shaped `/v1/models` list never shows (not-yet-downloaded
  catalog entries), deliberately outside `/v1`. The body also carries
  `catalog_version` and `generated_at` of the embedded catalog, and every row
  the registry labels of section 4.5 (`kind`, `provider`, `ref`, `locality`,
  `tasks`, `privacy`), the catalog's own `description`, `parameters`,
  `base_model`, `language_count` (a drop-in has none of these four) and, for
  a catalog model, `recommended` (a model can have a `recommended_rank`
  without being recommended).
- **Ollama's models:** when the models folder is Ollama's (section 2), the language models Ollama
  has already downloaded are listed with `source: "ollama"` and their Ollama name as `id`
  (`qwen3:4b-instruct`), and are used in Ollama's own folder, which this server only reads. The list
  is brought up to date at startup (in the background), when the folder is changed and on
  `POST /models/manage/refresh`; Ollama need not be running. `context_length` is the longest context a request gets here, in tokens. A file this
  server cannot run stays in this list with `unsupported_reason`, is never in `GET /v1/models`, and
  a request naming it gets `409 model_unsupported`. `DELETE` is refused with
  `409 model_owned_by_ollama`. The chat template is the one inside the model file; Ollama's own
  template, system prompt and parameters for the model are not applied.
- **OpenAI-shaped list:** `GET /v1/models` -- `{"object": "list", "data":
  [{"id", "object": "model", "owned_by": "local", "name": string, "default":
  bool, "capabilities": ControlCapability-map, "languages": [string, ...],
  "language_detect": bool}, ...]}`, listing only **callable** models:
  downloaded and verified, catalog or custom (drop-in). A model that is
  downloaded but still `needs_verification` is never listed here (a request
  naming it gets `409 needs_verification`, same as before). `name` is a
  friendly display name: the catalog's `name` for a catalog model; for a
  custom/drop-in model, the user-set `custom_name` if present, otherwise a
  friendly name derived from the installed file's filename (extension
  stripped, words split on `-`/`_`/spaces and title-cased, with
  quantization/precision tokens such as `Q5_K_M`, `Q4_0`, `F16`, `F32` kept
  upper-case) -- the same derivation `GET /models/manage` uses for a
  drop-in's `name`. `default` marks the one model that a request with no
  `model` field, or `"model":"default"`, resolves to. `capabilities` is the
  live (`capabilities::EffectiveCaps`) view for any model this server
  process has loaded at least once (cached per model id even after it is no
  longer resident), falling back to the catalog's static view (4.1) for a
  callable model never yet loaded. `languages` and `language_detect` are
  top-level convenience fields derived from that same live-or-catalog view:
  the loaded model's supported language codes and whether it can
  auto-detect language, or the catalog/custom model's static claim when
  never loaded. Each entry also carries the registry labels of section 4.5
  and, for a catalog model, `description`, `parameters`, `base_model` and
  `language_count`. `GET /v1/models/{id}` returns one such entry directly (not
  wrapped in `{"data": [...]}}`), or `404 model_not_installed` if `id` is
  not callable.
- **Recommendations:** `GET /models/manage/recommendations` -- the curated,
  hardware-independent recommended subset in fixed rank order (`recommended`
  + `recommended_rank` from the catalog; per `CONVENTIONS.md`, hardware
  probing never reorders this list).
- **Install:** `POST /models/manage/{id}/download` -> `202 {"operation_id",
  "state": "queued"}` (or `409 already_installed` / `operation_conflict`).
  Poll `GET /models/manage/operations/{id}` until `state` is terminal
  (`completed`/`failed`/`cancelled`), reading `progress_bytes`/`total_bytes`
  for a progress bar; `POST /models/manage/operations/{id}/cancel` aborts it.
- **Verify:** `POST /models/manage/{id}/verify` -- same operation-polling
  shape; checks the immutable revision/size/SHA-256 before a model is
  trusted (`CONVENTIONS.md`'s trust rule).
- **Set default (and load):** `POST /models/manage/{id}/default` (was
  `.../select` and `.../load`, both removed) -> `200 {"model": id, "backend":
  {"observed_backend", "fallback_reason"}}`, or `409 needs_verification` if
  the model needs verification first. This persists `id` as the default
  (what an empty/`"default"` `model` field resolves to on every future
  request, and what loads at startup) **and** loads it immediately. Verify a
  managed model, or refresh a drop-in model, then set it as default again.
  Loading never triggers a download (`CONVENTIONS.md`: "nothing ever
  downloads on request"). The CLI keeps `models select` as an alias of
  `models default`.
- **Model per request:** every transcription/translation may name any
  callable model directly in its `model` field (see section 5) -- the server
  loads/swaps to it itself if it is not already resident, with no separate
  select call needed. A per-request `model` never changes the default.
- **Deselect / current selection:**
  `GET /models/manage/default` -> the loaded model's `id` plus its full
  effective-capability matrix (see 4.1), or `{"model": null,
  "effective_capabilities": null}` when nothing is loaded.
  `DELETE /models/manage/default` unloads it **and clears the saved default**
  (`{"model": null, "loaded": false}`).
- **Unload only (extension):** `POST /models/manage/unload` (admin) frees the
  loaded model's memory but **keeps the saved default** (`{"unloaded": true,
  "loaded": false}`). Like `DELETE /models/manage/default` it waits up to 30 s
  for a running inference to finish (`409 model_in_use` after that). The next
  request that needs the model loads it again on demand (section 4.3), so a
  client that needs the memory for something else can free it now and let the
  next transcription reload it, without losing the user's default. Safe to call
  when nothing is loaded.
- **Remove:** `DELETE /models/manage/{id}` -- removes the managed-store
  file (drop-in/`user_folder` models keep their file on disk:
  `{"removed": true, "file_deleted": false}`). For a drop-in model this only
  deletes the `installed` row, not the user's file (`CONVENTIONS.md`: refresh
  and removal never delete a user's file). There is no dismissed/ignore list:
  the file still sits in the drop-in folder, so the **next**
  `POST /models/manage/refresh` re-hashes and re-registers it, and it
  reappears in `GET /models/manage` as installed again. `removed: true`
  means "unregistered now," not "will never come back." A client that wants
  removal to stick must tell the operator to move or delete the file itself;
  the server has no separate dismiss action.
- **Refresh (drop-in scan, and Ollama's models):** `POST /models/manage/refresh` -> `202
  {"operation_id", "state": "queued"}`, polled the same way as
  install/verify.

### 4.1 Catalog view vs. selected (effective) view -- two different answers, on purpose

`GET /models/manage` (and any per-model view before a model is loaded)
reports `effective_capabilities` from **catalog/architecture metadata
alone** -- no engine has looked at the file yet. This is the *catalog view*
(`catalog::capability_matrix`): a control the catalog's own claim does not
rule out is `"unknown"` (an unverified claim, e.g. `prompt`/`temperature` on
a whisper-architecture model, `language_hint` on any multi-language model,
or `timestamp_granularity` whenever `capabilities.timestamps != "none"` --
trusted directly, per-model, for every architecture; see the timestamp-gate
note below for why); a control the catalog metadata itself rules out (e.g.
`timestamp_granularity` when `capabilities.timestamps == "none"`, or
`language_hint` on a single-language model) is `"unsupported"`. **Before
fixing this ledger's Bug 3, every control here hard-coded `"unsupported"`
regardless of the catalog's own claims -- that was a placeholder, not a
truthful static answer, and clients must not have relied on it.**

`GET /models/manage/default`'s `effective_capabilities` reports the
*live* view (`capabilities::EffectiveCaps`), computed from the actually
loaded `transcribe_cpp::Model` -- this is a verified fact, never `"unknown"`
for the controls it covers. **Always prefer the selected-model endpoint's
answer over the catalog view once a model is loaded**; the catalog view
exists only to let a client show a plausible pre-load capability hint (e.g.
graying out a control before the user has selected/loaded that model) and
is not authoritative. A `catalog_mismatch` array on the selected-model
response calls out any control where the catalog's claim and the live
answer disagree (excluding catalog `"unknown"`, which never counts as a
mismatch).

**Controls in the matrix.** Every entry is `{status, evidence, reason?, ...}`
with `status` `supported` | `unsupported` | `unknown`, `evidence`
`loaded_model` (read from the loaded model: capabilities struct and feature
probes) or `catalog_claim` (catalog view, unverified), and `reason`
`model_lacks` | `unverified` | `not_implemented` | `not_reported`.

| Control | Source when loaded | Extra fields |
|---|---|---|
| `prompt`, `temperature` | whisper architecture | `max_tokens` (prompt) |
| `word_boost` | the Parakeet decoder accepts the boost extension (TDT and RNN-T models; not CTC) | `max_words`, `default_weight` |
| `language_hint` | language list | `languages` |
| `language_detect` | `supports_language_detect` | |
| `translation` | `supports_translate` | `target_languages` (the model's own list of target languages; `null` when the model translates but does not advertise its targets, meaning English only; `[]` when unsupported) |
| `timestamp_granularity` | `max_timestamp_kind` | `max` (`none`/`segment`/`word`/`token`) |
| `streaming` | `supports_streaming` | `model_claim` |
| `punctuation` | PNC feature probe | |
| `itn` | ITN feature probe | |
| `cancellation` | cancellation feature probe | |
| `long_form` | long-form feature probe | |
| `spec_decode` | `supports_spec_decode` | |
| `native_sample_rate` | `native_sample_rate` | `hz` (`unknown`/`not_reported` when 0) |

Translation is per model: a multilingual Whisper reports `supported` with
`target_languages: ["en"]`; a model that translates into several languages
(Canary-style) lists them all; Parakeet and Unified report `unsupported`. In
the catalog view `translation` follows the catalog's `translate` claim
(`unknown` with `target_languages: null` when claimed, because the catalog
does not say into what; `unsupported` with `[]` otherwise). `punctuation`, `itn`, `cancellation`, `long_form`, `spec_decode`
and `native_sample_rate` have no catalog claim, so before a model has been
loaded they are `unknown` (`reason: "unverified"`, `evidence:
"catalog_claim"`); loading the model resolves them.

Each entry in either view is a `ControlCapability` object
per optional control (`prompt`, `temperature`, `language_hint`,
`word_timestamps`, `translation`, ...):

```json
{ "status": "supported" | "unsupported" | "unknown",
  "reason": "model_lacks" | null,
  "evidence": "loaded_model",
  "mechanism": "whisper_initial_prompt" | null,
  "extra": { "...": "..." } }
```

### 4.2 Background loading (instant startup, no blocking on a slow/huge model)

The HTTP server, `server.json`, and `/health` are available immediately at
startup; the previously selected model (from a prior `select`) reloads on a
detached background thread and is never joined before serving starts.
Previously, a huge model that fell back to CPU (e.g. Voxtral-Small-24B)
could take minutes to load, during which `server.json` did not exist yet, so
`stop`/`status`/`models list` all failed as if the server weren't running at
all -- only killing the process worked. Now:

- **`GET /health`** is `ok` throughout, whether or not a model is loaded or
  loading -- it never depends on model state, so `status`/`stop` always work.
- **`GET /readiness`** is `503 {"status": "not_ready", "reason": "loading
  model", "model": id, "elapsed_ms": n}` while the reload is in progress,
  distinct from the plain `{"reason": "No selected model loaded"}` case
  (nothing selected at all, or the load already failed). Once it finishes,
  readiness flips straight to `200 {"status": "ready", ...}` (see 7).
- **A `model=default` (or omitted) request while nothing is default yet and
  the startup reload is still in progress** gets `503 {"error": {"code":
  "model_loading", "message": "...", "details": {"model", "elapsed_ms"}}}`
  rather than the generic `server_not_ready` -- a client can tell "it's on
  its way, poll and retry" apart from "nothing is selected, go select one."
  This is checked once, up front, before the request joins the queue.
- **A request naming a specific model (or resolving to one once a default is
  configured) that needs a swap or a fresh load** joins the queue like any
  other request; once it is that request's turn, the server loads/swaps to
  the named model itself (see the model-per-request and queue rules below)
  rather than rejecting the request. If a background load already in
  progress targets that exact model (the startup reload case above), the
  request waits for it in place of the old immediate 503 -- bounded by the
  `queue_wait_timeout_ms` setting (4.2's queue timeout, same one
  `queue_timeout` already uses): only once that is exceeded does it give up
  with `503 model_loading`. A load the request starts itself is a plain
  synchronous attempt: it either finishes or fails outright as
  `409 model_load_failed`, leaving whatever model was previously resident
  untouched and serving the next request.
- **`POST /models/manage/{id}/default`** while a
  background load is already in progress is rejected with `409
  {"error": {"code": "model_loading", "details": {"model", "elapsed_ms"}}}`
  rather than queued -- the simplest sane behaviour, since the in-progress
  load has no cancellation support. Retry once `/readiness` clears.
- **A failed background load** (bad file, out of memory, ...) leaves nothing
  loaded and logs the error to stderr; there is no client-facing error for
  it specifically (startup has already moved on by the time it could
  complete) -- `/readiness`/transcription then report the plain "no selected
  model" case, and re-`select`ing (now unblocked, since `loading` has
  cleared) is how a client recovers.
- **`stop`/shutdown during a load** returns promptly: the server never joins
  the loading thread, so shutdown proceeds as soon as in-flight HTTP work
  drains, leaving the loader thread to be torn down with the process. The
  database is left consistent either way (the loader only ever writes into
  the in-memory `loaded`/`loading` slots, never the database, during a
  reload; a future `select` remains the only thing that persists a chosen
  model row).

### 4.3 Model per request and the queue

Every transcription/translation names a model (`model` field, defaulting to
`"default"` -- see section 5). The server resolves it before the request
joins the queue:

- **`"default"` or omitted** resolves to the current default model (the
  model a prior `select` set, and what loads at startup).
- **Any other value** names that model id directly, catalog or custom
  (drop-in), regardless of whether it is currently resident.
- **Not installed, or not a known id at all** -> `404 model_not_installed`,
  immediately, before the request ever joins the queue. Nothing is ever
  downloaded because of this.
- **Installed but `needs_verification`** -> `409 needs_verification`,
  same as `select`'s existing check.

Requests are served FIFO (per `CONVENTIONS.md`'s single-resident-
model queue; the optional `priority` field below is the one exception), and **each request keeps the model it resolved to even while
it waits** -- a later request naming a different model never changes an
earlier one's outcome. When a request reaches the head of the queue and the
resident model differs from the one it asked for, the server swaps before
running that request: loads the target model, swaps it into the single
resident-model slot, and only then runs the request. No swap ever happens
while another request is mid-run (the single inference permit rules this
out), and no two requests are ever mid-swap at once. If the swap's load
fails, the previously resident model is left untouched and only that one
request fails, with `409 model_load_failed`; the queue continues normally
for whatever request is next. A three-request sequence naming models A, B, A
in that order therefore causes two swaps (A->B, B->A), not one -- the second
A does not get to reuse the first A's load.

**Priority (extension).** A request may send the multipart field
`priority` (section 5): `interactive` or `normal` (the default). Interactive
requests wait ahead of every waiting normal request; within a class the order
is FIFO, and a request already running is never interrupted. It is for a
caller that has a person waiting on one request (a dictation turn) while other
callers queue background work on the same server. A server whose clients never
send `priority` is strictly FIFO, exactly as before. `queue_max_waiting` and
`queue_wait_timeout_ms` count and bound both classes alike. The live-stream
endpoint (section 5a) begins its stream as `interactive`.

**Batch requests wait for a live stream on the same model.** While a live
stream (section 5a) holds a model, the engine refuses any other run on that
model. A transcription/translation naming that model therefore waits for the
stream's item to end (items are short dictation utterances), and then joins
the queue as usual. The wait is bounded by `queue_wait_timeout_ms` together
with the queue wait (unbounded when that is `null`); when it runs out the
request gets `503 engine_busy` with `details: {"reason": "stream_active"}`,
which is safe to retry. A request for any other model is not delayed by the
stream.

**Timestamp gate (Bug 1, corrected):** an earlier revision of this fix
distrusted `transcribe_cpp::Model::capabilities().max_timestamp_kind` and
gated `timestamp_granularity` on a `"whisper"`/`"parakeet"`-only allowlist
copied from Handy's engine dispatch. That allowlist was itself wrong:
reading transcribe-cpp-sys 0.2.3's vendored C++ directly (not Handy, which
has no equivalent code paths) shows `max_timestamp_kind` **is** accurate --
`arch/{canary,cohere,moonshine,moonshine_streaming,qwen3_asr,voxtral,
sensevoice,funasr_nano}/capabilities.cpp` hard-code family default `NONE`
and `transcribe-meta.cpp`'s `read_capability_kv` never overlays it from any
GGUF KV for those families, so it stays `NONE` for the model's lifetime;
`arch/granite/model.cpp` lowers its `WORD` family default to `NONE`
per-variant from the GGUF's own `stt.capability.word_timestamps` *before*
`capabilities()` is ever read by us; `arch/{gigaam,medasr}/capabilities.cpp`
set `TOKEN` and never lower it. This catalog's own per-model
`capabilities.timestamps` field already matches every one of those
architectures' real ceiling (verified by inspection: `"none"` for
canary/cohere/moonshine*/voxtral/qwen3_asr/sensevoice/funasr_nano, `"word"`
only for `granite-speech-4.1-2b-plus`, `"token"` for `gigaam-v3-*`/`medasr`).
The actual bug was in *our* code: `EffectiveCaps::to_json`'s
`timestamp_granularity` branch reported `"supported"` unconditionally
whenever no run had yet been observed to reject it, without ever looking at
`max_timestamp_kind`. The fix removed the allowlist and made that branch
check `max_timestamp_granularity() != None` directly, and `catalog::
capability_matrix` trusts the catalog's own `capabilities.timestamps` claim
the same way it already trusted `translate`/`lang_detect`.
`response_format=verbose_json` on an architecture whose ceiling is `NONE`
returns `200` with an empty `segments` array rather than a `422`; an
*explicit* `timestamp_granularities=segment` or `=word` request on such a
model is rejected with `422 unsupported_capability` up front instead of
reaching the engine and coming back as a raw `engine_unsupported` failure.

**Bug 2 (gigaam-v3-*/medasr "200 but no usable timestamps"), corrected:**
these two families' `run()` (`arch/gigaam/model.cpp`, `arch/medasr/model.cpp`)
ignores the requested timestamp granularity entirely and always fills only
`transcript.tokens` (real per-token `t0_ms`/`t1_ms`, computed from the
decoder's frame index) -- never `transcript.segments` or `.words`, unlike
parakeet/whisper. Their engine-reported ceiling genuinely is `TOKEN`, so the
request was never rejected; our own `format::format_response` simply never
read `transcript.tokens`, so real timing data was silently dropped and the
response looked like the model produced nothing. Fixed by synthesizing a
`segments` entry (and, for an explicit word request, `words` rows) from
`transcript.tokens` whenever `segments`/`words` come back empty but
`tokens` doesn't.

**Rule (from `CONVENTIONS.md`: "Advertise a control only after verifying
its model-side effect... Clients omit unsupported or unknown controls
rather than sending defaults"):** before sending `prompt`, `boost`, `language`,
`temperature`, or `timestamp_granularities`, check this matrix; if a
control's `status` isn't `"supported"`, omit the field entirely rather than
sending a default or empty value. Sending an unsupported optional field is
rejected with `422 unsupported_capability` (see the error table in 6).
`model` itself is never gated this way -- see 5's "missing model" rule.

### 4.4 Operation retry behaviour (install/verify/import/refresh)

A long-running model operation (`install`, `verify`, `import`, `import-user`, `refresh`) is
tracked as one row in the `operations` table (`GET /models/manage/operations/{id}`), polled to a
terminal state (`completed`/`failed`/`cancelled`). What happens to it on failure, cancel, or a
server restart -- and whether a client should expect it to come back on its own -- differs by
cause; **the server never automatically resumes or retries an operation once its request has
returned**, only a client starting a new operation call does:

- **Failure during the operation itself** (e.g. a download's retry schedule exhausted, a hash
  mismatch, disk full): the operation is marked `failed` with a message and, for downloads, a
  machine-readable `error_code` (`insufficient_disk_space`, `stalled`, `source_unavailable`,
  `hash_mismatch`; see the error table in section 6). This is terminal -- the server does not
  requeue or retry it itself. A partially downloaded file's `.part` is left on disk rather than
  deleted; a **new** `install`/`import` call for the same model reuses it (`resume_decision` in
  `src/download.rs`: an exact-size partial goes straight to hash verification, a shorter one
  resumes via HTTP `Range`, an oversized or invalid one restarts from zero) -- so retrying is
  cheap, but it is still the client's job to issue that new call after seeing `failed`.
- **Explicit cancel** (`POST /models/manage/operations/{id}/cancel`): the operation is marked
  `cancelled` (a distinct terminal state, `error_code: "cancelled"`); an already-terminal operation
  cannot be cancelled (`409 operation_finished`). Any partial download bytes are likewise left on
  disk for a future `install` call to resume from, exactly as above -- cancel never deletes the
  `.part` file itself.
- **Server restart or crash while an operation was `queued`/`running`** (`app::reconcile_interrupted_imports`
  plus the unconditional sweep in `app::open_app`): every operation still in `queued`/`running` at
  the moment the database is reopened is marked `failed` with `error: "Interrupted by service
  restart"` (no dedicated `error_code` for this case). An `import` interrupted mid-copy additionally
  has its partially-copied file quarantined rather than left registered as installed. A `refresh`/
  `install`/`verify`/`import-user` operation interrupted this way is not resumed either -- its
  `.part` file (for a download) is still reusable by a fresh call the same way a failure's is, but
  the operation row itself stays `failed` and the client must start over.
- **In every case above, the client is responsible for retrying**: this server has no background
  retry loop, no exponential-backoff requeue, and no "resume this operation" endpoint -- only
  `state: "failed"`/`"cancelled"` plus (for downloads) a reusable `.part` file that makes the next
  attempt fast. Do not build a client that waits for a failed/cancelled/interrupted operation to
  change state on its own.

### 4.5 Registry fields and `GET /v1/registry`

The estate keeps one list of models in one format, defined by stt-sdk (`src/registry/`,
`ModelEntry`; its JSON Schema is `schema/model-entry.v1.json`). This server labels the models
**it serves itself** in that vocabulary and nothing else: it has no provider descriptors and
knows no other provider's models. All of it is additive; no existing field changed.

- **Labels** on every `/models/manage` row (catalog and drop-in), every `/v1/models` entry and
  every `/models/manage/recommendations` row:

  | Field | Value |
  |---|---|
  | `kind` | `"speech"` (`"llm"` for a language model) |
  | `provider` | `"stt-server"` |
  | `ref` | `"speech/stt-server/<id>"` (`kind/provider/id`; `<id>` is the row's `id`, a catalog slug or `custom-<slug>-<sha8>`) |
  | `locality` | `"local"` |
  | `tasks` | `["speech-to-text"]` (`["text-to-text"]` for a language model) |
  | `privacy` | `{"sends": []}` (nothing leaves this computer) |
  | `type` | `"speech"` (`"language"` for a language model) |
  | `roles` | `["dictation"]` (`["language"]` for a language model); one model is ready per role |

- **Catalog text** the server used to drop, on a catalog model's row and entry: `description`,
  `parameters` (size class, `"0.6B"`), `base_model` (the upstream model) and `language_count`.
  `/models/manage` catalog rows also carry `recommended` (bool).
- **`catalog_version`** (number) and **`generated_at`** (ISO 8601 text) of the embedded catalog
  (today `2` and `2026-08-17T11:27:14+00:00`): top-level on `GET /models/manage` and
  `GET /v1/registry`, and under `catalog` in `GET /v1/local/system` (section 8).
- **`GET /v1/registry`** (user token): every model this server serves in the registry's own shape,
  `ModelEntry` (camelCase, as the SDK types it) with its `ModelState` next to it:

  ```json
  { "object": "list", "schema_version": 1,
    "catalog_version": 2, "generated_at": "2026-08-17T11:27:14+00:00",
    "data": [ { "ref": "speech/stt-server/parakeet-unified-en-0.6b", "kind": "speech",
                "provider": "stt-server", "id": "parakeet-unified-en-0.6b",
                "name": "Parakeet Unified EN 0.6B", "description": "...",
                "tasks": ["speech-to-text"], "locality": "local", "access": "free",
                "privacy": { "sends": [] }, "capabilities": { "...": {"status": "..."} },
                "family": "parakeet", "architecture": "parakeet", "parameters": "0.6B",
                "baseModel": "nvidia/parakeet-unified-en-0.6b", "license": "cc-by-4.0",
                "languages": ["en"],
                "local": { "files": [ { "filename": "...", "quant": "Q8_0", "sizeBytes": 731357568, "sha256": "..." } ],
                           "revision": "...", "upstreamId": "...", "defaultQuant": "Q8_0", "sizeBytes": 731357568 },
                "editorial": { "recommended": true, "recommendedRank": 1, "speedScore": 79, "accuracyScore": 90, "source": "handy" } } ],
    "states": [ { "ref": "speech/stt-server/parakeet-unified-en-0.6b", "installed": false, "loaded": false,
                  "default": false, "installedQuant": null } ] }
  ```

  `data` and `states` have the same length and order. The speech entries are the rows of
  `GET /models/manage`, so a catalog model and a drop-in appear whether installed or not
  (`states[].installed` says which), followed by the two models compiled into the executable,
  which are not in `/models/manage` (they are no speech models and cannot be downloaded,
  selected or removed):

  | `ref` | `tasks` | `builtin` | file (`local.files[0]`) |
  |---|---|---|---|
  | `speaker/stt-server/campplus-voxceleb-v1` | `["speaker-embedding"]` | `true` | `campplus_vox_16k.f16`, 14339136 bytes, SHA-256 `11122726706b2cfe164966cdafb93cc7727176e1db9d45952ef999d90b53e65b` |
  | `vad/stt-server/silero-v5` | `["voice-activity-detection"]` | `true` | `silero_v5_16k.f32`, 1238532 bytes, SHA-256 `b8df2e6e32753b7aa47ab59571b0d9d0b490a223f8dc9118bb388efeaec6f8e3` |

  Their state is always `{"installed": true, "default": true}` (the only model of their kind).
  CAM++ reports `speaker_embedding` (`dim`, `sample_rate`) and `diarization` (`max_speakers`) as
  `supported` with `evidence: "builtin"`; Silero has no controls (`capabilities: {}`).
- **Capabilities in the registry shape** give every control a `status`: a speech row's matrix
  (section 4.1) with `response_formats`, which is a plain map in the rows, turned into `{"status":
  "supported"|"unknown", "extra": {"values": <the map>}}`, and facts that are not controls
  (`arch`, ...) left out. `/models/manage` and `/v1/models` keep the shapes of section 4.1.
- `access` is `"free"` on every entry (a local model); plan tiers are an application matter.

### 4.6 Model residency: `keep_alive`, idle unload, warm-up (`crate::residency`)

The shape follows Ollama's scheduler (`keep_alive`, `OLLAMA_KEEP_ALIVE`, `/api/ps`).

- **The dictation model is pinned.** The default speech model (section 4) is always loaded: it is
  never unloaded for being idle and never let go to make room. `keep_alive` does not apply to it.
  If a request swaps another speech model into the speech slot, that model is not pinned; once it
  idles out the dictation model is loaded back.
- **Every other model unloads after it has been idle for its `keep_alive`**: five minutes by
  default. The default is the `keep_alive` setting (`GET`/`PATCH /v1/local/config`, live, `null`
  restores five minutes; CLI `--keep-alive <duration>` for one process). A model a request is
  using is never unloaded; its keep-alive counts from the end of the request.
- **`keep_alive` values** (Ollama's): `"forever"` or any negative number/duration (`-1`, `"-1m"`)
  keeps the model loaded; a duration (`"5m"`, `"30m"`, `"1h30m"`, `"300ms"`) or a number of
  seconds (`300`, `"300"`) keeps it that long after its last use; `0` / `"0"` unloads it as soon
  as it is free. An unusable value is `400 invalid_keep_alive`. Accepted on
  `POST /v1/chat/completions` and `POST /v1/embeddings` (JSON field), on `/v1/audio/transcriptions` and
  `/v1/audio/translations` (multipart field), and on the warm-up call. A request without
  `keep_alive` keeps the keep-alive the model already has (the warm-up's, or an earlier
  request's); a model loaded without one gets the default. So the application that warms a model
  up decides how long it stays warm.
- **Warm-up: `POST /models/manage/{id}/load`** (user token; optional JSON body
  `{"keep_alive": ...}`) answers at once: `200 {"state": "loaded", ...}` when the model is already
  loaded (its keep-alive is renewed), else `202 {"model", "kind": "llm" | "speech", "state":
  "loading", "loaded": false, "keep_alive"}` while it loads in the background (`kind` is
  `"embedding"` for an embedding model). A request for the
  model meanwhile **waits for that load** rather than failing or loading a second copy. A language
  or embedding model loads beside the inference queue, so dictation is never held up by it; a speech model
  shares the engine with transcription and takes its turn in the queue. `keep_alive: 0` unloads now
  (`200 {"state": "unloaded", "unloaded": bool}`). A model that cannot load at all (not installed,
  needs verification) is refused before anything starts; a load that fails in the background is
  logged and the next request for the model reports `409 model_load_failed`.
- **`POST /models/manage/{id}/unload`** frees the model at once and cancels a load of it still
  running (the loaded model is dropped the moment that load ends). A request still running on a
  language model keeps its own handle; the speech model waits for a running transcription.
- **Several roles side by side, within memory.** One model per role (speech, language,
  embeddings) stays loaded; the embedding model is never pinned and is let go by the same
  least-recently-used rule as a language model. Before a load the server estimates the model's need (file size plus a context
  allowance: half the file again, at least 512 MiB, for a language model; a quarter, at least
  128 MiB, for a speech model; half the file again, at least 128 MiB, for an embedding model) against free memory (the graphics device's free memory when it
  reports one and the backend is not `cpu`, else available RAM). The model already loaded for the
  same role is replaced, so its memory counts as free. When that is not enough, the least
  recently used model that is not pinned and not in use is unloaded; only when pinned models alone
  leave too little is the load refused: `409 insufficient_memory` with `details: {"model",
  "needed_bytes", "free_bytes", "pinned"}` and the reason in `message`. The server never loads a
  model nobody asked for.
- **State.** `GET /models/manage/loaded` (user token) lists the loaded and loading models:
  `{"object": "list", "default_keep_alive": "300s", "data": [{"model", "kind", "state": "loaded" |
  "loading", "loaded", "pinned", "keep_alive" ("forever" or "<n>s"), "expires_at" (RFC 3339 UTC, `null`
  when pinned or forever), "size_bytes" (the estimate), "in_use"}]}`. The registry's states
  (section 4.5) carry the same facts for a loaded or loading model: `loaded`, `loading`, `pinned`,
  `expiresAt`, `keepAlive`.

## 5. Transcription / translation requests

`POST /v1/audio/transcriptions` and `POST /v1/audio/translations`, both
`multipart/form-data`:

| Field | Required | Notes |
|---|---|---|
| `file` | yes | audio bytes |
| `model` | no | **Omit entirely, or send `"default"`, to use the current default model.** Any other value names a specific installed model directly (OpenAI-style, per model): the server loads/swaps to it itself, with no separate select call. `404 model_not_installed` if it is not downloaded or is unknown; `409 needs_verification` if it is downloaded but not yet verified. A request with no `model` field at all is treated as `model=default` -- do not synthesize a value just to satisfy a "required" assumption; the field is genuinely optional now. See 4.3 for the full per-request/queue/swap behaviour. |
| `language` | no | BCP-47-ish hint; omit unless the selected model's `language_hint` capability is `supported` |
| `prompt` | no | opaque, verbatim text; omit unless `prompt` capability is `supported` |
| `temperature` | no | `0.0..=1.0`; omit unless `temperature` capability is `supported` |
| `boost` (repeatable, also `boost[]`) | no | **Extension.** One word (or short phrase) the speech is expected to hold per field, written the way it should appear; at most 100, each at most 80 bytes (`400 invalid_boost`). The decoder leans towards them, see Word boost below. Omit unless the `word_boost` capability is `supported`; blank values are ignored. |
| `boost_weight` | no | **Extension.** How hard the decoder leans towards the `boost` words: above 0, at most 10; default 3. Needs at least one `boost` word (`400 invalid_boost`). |
| `response_format` | no | `json` (default) \| `text` \| `verbose_json` \| `srt` \| `vtt` (subtitles, see Subtitle formats below) |
| `timestamp_granularities` (repeatable) | no | `word` \| `segment`; only meaningful with `verbose_json` (ignored with `srt`/`vtt`); omit `word` unless `word_timestamps` capability is `supported` |
| `priority` | no | **Extension.** `normal` (default) or `interactive`. Interactive requests are served before waiting normal ones, FIFO within each class; see 4.3. Any other value is `400 invalid_priority`. |
| `target_language` | no | **`/v1/audio/translations` only** (extension, see below). The language to translate into; default `en`. On `/v1/audio/transcriptions` it is an unknown field. |

Any other field name is rejected as `422 unsupported_capability` before any
model-aware planning happens; a field sent twice is `400 duplicate_field`.

### Word boost (`boost`, the Parakeet family)

A Parakeet transducer model (TDT or RNN-T) takes no prompt, but its decoder can be told words to expect. While the
pieces it writes spell the start of a `boost` word, each piece that continues the word gets `boost_weight` added to
its score before the decoder picks. A word that only the bonus brought in is kept when it is completed and a word
boundary follows; otherwise the decoder goes back to before it and writes what it would have written. Words the model
writes anyway are never changed, and a request without `boost` decodes exactly as before. `x_diagnostics.boost_words`
is the number of words the decoder was given (left out when none). The live socket (5a) does not boost. The decoder
change lives in this repository's copy of `transcribe-cpp` (`vendor/README.md`).

### Translation (`/v1/audio/translations`)

OpenAI's translations endpoint translates into English only and accepts just
`file`, `model`, `prompt`, `response_format` and `temperature`. This server
follows that, with documented extensions:

- **`target_language`** (extension): translate into any language the loaded model
  offers (`translation.target_languages` in the capability view; a model that
  translates but does not advertise targets offers `en` only). Default `en`, so an
  OpenAI client sees no difference. A BCP-47 region suffix or alias on the source
  is ignored when comparing it with the target (`en-US` is `en`).
- **`language`** (extension; OpenAI has no `language` on translations): a hint for the
  *source* language, resolved like on transcriptions.
- **`timestamp_granularities`** (extension on translations, as on transcriptions
  here): with `verbose_json`, segment/word timestamps where the model provides them.
- **Source equals target**: when the source language (the hint, or the single
  language of a one-language model) is the target, the audio is transcribed
  instead, as Handy does; `task` reports `transcribe` and `x_diagnostics.target_language`
  is omitted.
- **`verbose_json` `language`** is the *source* language (the spoken one, as in OpenAI's
  verbose translations response); `text` is the translation.
- Errors: `422 unsupported_capability` when the model does not translate at all,
  `422 unsupported_target_language` (with `details.target_language` and
  `details.target_languages`) when it translates but not into the requested language.

### Format and size limits (reviewed 2026-09-26)

- `file` must be a WAV container (`src/audio.rs::decode_wav`): mono or
  stereo, 8-192 kHz, 16/24-bit PCM or 32-bit float. No other container or
  codec is accepted -- **do not claim full OpenAI audio-endpoint format
  compatibility** (OpenAI also accepts mp3/mp4/mpeg/mpga/m4a/ogg/webm); a
  client that needs one of those must transcode to WAV itself before
  uploading.
- `POST /v1/audio/transcriptions`/`translations` bodies are capped at 40 MiB
  (`api.rs`'s `DefaultBodyLimit`, also reported as `max_audio_bytes` from
  `GET /v1/local/config`) -- about 21 minutes of 16 kHz mono 16-bit PCM.
  Oversize bodies get `413 audio_too_long`.
- Reviewed against the intended local/LAN clients (Whisper Vibes desktop app,
  `stt-sdk`): both send short dictation-length WAV clips well under 40 MiB,
  so the limit is kept as-is. Streaming *upload* is not planned (live transcription has its own endpoint, section 5a), so raising the cap to support
  arbitrarily long single uploads is not planned; a client with a longer
  recording should chunk it into multiple requests rather than expect a
  larger limit here. Any future change to the WAV-only/40 MiB bounds (e.g. to
  support a new client's format or duration) needs its own compatibility
  check against every client that depends on this contract, recorded in this
  file and the change's goal log -- it is not a drop-in change.
- `POST /models/manage/import` (a locally supplied GGUF, not audio) has its
  own, much larger limit (3 GiB) since it streams a model file, not a
  request body meant to be quick.

### Response (`json`/default)

```json
{ "text": "...",
  "language": "en",
  "duration": 12.34,
  "segments": [ { "text", "start", "end", "avg_logprob", "no_speech_prob",
                  "compression_ratio", "words": [ { "word", "start", "end",
                  "probability" } ] } ] }
```
`text` only for `response_format: "text"` (plain body, not JSON). For
`verbose_json`, the same shape as `json` with `segments` (and `words`, if
timestamps allow) always populated.

### Subtitle formats (`srt`, `vtt`)

`response_format=srt` or `vtt` works on both endpoints and returns the subtitle file as the body
with `Content-Type: text/plain; charset=utf-8` (as OpenAI does; no `x_diagnostics`). One cue per
segment the engine returns, so the cue timing and text are the `verbose_json` segments':

- `srt`: numbered cues, `HH:MM:SS,mmm --> HH:MM:SS,mmm`, the text lines, a blank line after each
  cue. Text is written verbatim apart from trimming and dropping blank lines.
- `vtt`: the `WEBVTT` header and a blank line, then `HH:MM:SS.mmm --> HH:MM:SS.mmm` cues with `&`,
  `<` and `>` escaped as entities.
- Hours are not capped (`01:02:03,456`, `100:00:00,000`); a cue whose end precedes its start is
  clamped to a zero-length cue; segments with no text are skipped and the numbering stays dense.
- Silence gives an empty `srt` body and a header-only `vtt` body.
- Models whose timestamp ceiling is `token` (gigaam, medasr) return no segments, so, as in
  `verbose_json`, one cue spans the decoded tokens.
- A model with no segment timestamps (`timestamp_granularity` unsupported) is
  `422 unsupported_capability` ("... does not produce segment timestamps ..."), never an empty or
  invented file; the same code comes back if a model that should have produced timing returned none
  for text it recognised. There is no silent downgrade: the timestamps are an explicit request.
- Capabilities: `response_formats.srt` and `.vtt` in the capability view are `supported` when the
  loaded model supports segment timestamps, `unsupported` when it does not, and `unknown` for a
  model that is not loaded (catalog claims it can, or custom model).
- `timestamp_granularities` is ignored with these formats.

### `x_diagnostics` (present on every JSON response)

```json
{ "queue_wait_ms", "inference_ms", "audio_ms", "model", "backend",
  "fallback_reason", "language_evidence", "prompt_applied",
  "engine_timings": { "mel_ms", "encode_ms", "decode_ms" },
  "language_hint_applied": true,      // omitted entirely if no hint was sent
  "applied_language": "en",           // omitted if nothing was resolved
  "target_language": "de",            // omitted unless the audio was translated
  "truncated": true,                   // omitted if false
  "boost_words": 12                   // omitted when the request had no boost words
}
```

`language_evidence` is one of:

- `"user_selected"` -- the request's `language` hint matched a language the
  model supports (this now also covers a `translations` request whose
  hint is `en`: transcribing instead of translating is correct because the
  source is already English, but the hint was explicit, so the evidence is
  `user_selected`, not a "translation" that never happened).
- `"model_constrained"` -- no hint (or an unmatched one) and the model isn't
  language-agnostic, so the Handy fallback picked English (or the model's
  first language) for it -- this also covers a single-language `en` model on
  `translations`.
- `"model_detected"` -- no hint, the model auto-detected the language at run
  time.
- `"translated_to_english"` -- reserved for an actual translation run
  (`task: "translate"`); a same-source-language "translation" no longer
  reports this label (fixed 2026-09-26; see `run_plan.rs`'s
  `resolve_language`/`plan`).
- `"unknown"` -- none of the above applied.

## 5a. Live transcription (WebSocket)

`GET /v1/realtime?intent=transcription` upgrades to a WebSocket that transcribes audio while it is
being spoken. It follows OpenAI's Realtime API in transcription mode, so an OpenAI Realtime client
works with a base-URL change, and adds Handy's committed/tentative text as one extension event.
Source: `src/realtime.rs`.

- **Auth**: the same bearer token as every other route (user or admin token), sent as the
  `Authorization: Bearer ...` header on the upgrade request. A missing or wrong token is a plain
  `401 unauthorized` before any upgrade. Browsers cannot set that header on a WebSocket; the target
  clients (the SDK, Stanzo) are native. A request that is not a WebSocket upgrade is
  `400 websocket_required`; an `intent` other than `transcription` is `400 unsupported_intent`.
- **Query**: `intent=transcription` (optional, the only intent), `model=<id>` (optional initial model,
  like OpenAI's `model` query parameter; default `default`).
- **Models**: only models that report `streaming` (parakeet-unified, nemotron streaming, ...; see
  `capabilities.streaming` in `GET /v1/models` and `/models/manage`). Others get the error code
  `streaming_unsupported` and the socket is closed: the client falls back to
  `POST /v1/audio/transcriptions`. The one exception is a *translation session* (see
  "Live translation" below), which also works on models that translate but cannot stream.
- **Turns**: client-driven only. Audio between the first `append` and the `commit` is one *item*. After
  `completed` the next `append` starts a new item on the same socket. One item is transcribed at a time.

### Client events (JSON text frames)

| Event | Fields | Effect |
|---|---|---|
| `transcription_session.update` (also `session.update`) | `session.input_audio_format` (`"pcm16"`), `session.input_audio_sample_rate` (8000-48000, default 24000; extension), `session.input_audio_transcription.{model, language, prompt, target_language}` (`target_language` is an extension, see "Live translation"), `session.audio.output.language` (OpenAI's name for the same thing), `session.turn_detection` (must be null) | Changes the session for the *next* item. Reply: `transcription_session.updated` (or `session.updated` when the client used `session.update`). The GA shape (`session.audio.input.{format{type:"audio/pcm", rate}, transcription{model, language or languages[0], prompt}, turn_detection}`) is read too. |
| `input_audio_buffer.append` | `audio`: base64 PCM16 little-endian mono | Feeds the engine immediately. The first one of an item starts the stream (model bind or swap happens here). |
| `input_audio_buffer.commit` | none | Ends the item: the server replies `input_audio_buffer.committed {item_id, previous_item_id}`, then a last `delta` and `partial`, then `completed`. Error `input_audio_buffer_commit_empty` when no audio was appended. |
| `input_audio_buffer.clear` | none | Discards the item without a transcript. Reply `input_audio_buffer.cleared`. |

An item with no client event for 60 s is discarded with error `idle_timeout`.

### Server events

| Event | Fields |
|---|---|
| `transcription_session.created` | `session` (sent on connect): `{id, object:"realtime.transcription_session", input_audio_format, input_audio_sample_rate, input_audio_transcription{model, language, target_language, prompt}, turn_detection:null}` |
| `transcription_session.updated` / `session.updated` | `session` |
| `input_audio_buffer.committed` / `input_audio_buffer.cleared` | as above |
| `conversation.item.input_audio_transcription.delta` | `item_id`, `content_index:0`, `delta`: the text *newly committed* since the last delta. Committed text is append-only and never changes, so concatenating deltas gives the committed transcript. |
| `conversation.item.input_audio_transcription.partial` | **Extension.** `item_id`, `content_index`, `committed` (everything committed so far), `tentative` (the volatile suffix the engine may still rewrite), `revision` (monotonic). Sent on every change of either; render `committed + tentative`. |
| `conversation.item.input_audio_transcription.completed` | `item_id`, `content_index:0`, `transcript` (the final text, trimmed) |
| `error` | `{type: "invalid_request_error" or "server_error", code, message, param:null, event_id:null}` |

Every event also carries `event_id`. Error codes on the socket: `invalid_json`, `invalid_event`,
`invalid_audio`, `unsupported_audio_format`, `turn_detection_unsupported`,
`input_audio_buffer_commit_empty`, `idle_timeout`, `streaming_unsupported`, `stream_busy`,
`unsupported_capability` and `unsupported_target_language` (translation sessions), plus the
batch codes of section 6 for model resolution and the queue (`server_not_ready`, `model_not_installed`,
`needs_verification`, `model_load_failed`, `queue_full`, `queue_timeout`, `engine_busy`, ...).
Only `streaming_unsupported` closes the socket; other errors leave it usable.

### Live translation

Setting a target language turns the session into a translation session: every turn is
translated into that language. Send it as
`session.input_audio_transcription.target_language` (extension) or as OpenAI's
`session.audio.output.language`; clear it with an empty string. The languages are the model's
`translation.target_languages` (section 4.1; English only when a translating model advertises
none). Without a target the session is a plain transcription session.

- **Errors** come as `error` events on the first `append` of an item (the model is only known
  then): `unsupported_capability` when the model cannot translate at all,
  `unsupported_target_language` when it cannot translate into that language. The socket stays open.
  A source that already is the target (the `language` hint) is simply transcribed.
- **Models that can stream** translate through the normal streaming path (events as above).
- **Models that cannot stream** (Whisper-family `translate`, Canary, ...) use the *buffered turn path*:
  the server collects the turn's audio, and on `input_audio_buffer.commit` runs one batch
  translation. The batch permit is held only for that run, so the session does not tie up the
  queue while the user speaks. The reply is `input_audio_buffer.committed`, then **one** `delta`
  carrying the whole translated turn, a `partial` with the same text as `committed`, and `completed`.
  There is no text while speaking; the latency is the batch run after the commit. A `clear` before the
  commit discards the audio without running anything.

### Concurrency

At most **one live stream** runs at a time (an `append` that would start a second one gets
`stream_busy`). A stream takes the single batch permit only while it begins, in FIFO order with batch
requests (as `interactive`, ahead of waiting normal ones; see 4.3), then releases it: batch requests are not queued
behind it. The transcribe-cpp library refuses overlapping runs on the *same* model while it streams, so a
batch request for the streaming model waits until the item ends (items are short dictation utterances) and
then runs, bounded by `queue_wait_timeout_ms`; when that runs out it gets `503 engine_busy` with
`details.reason: "stream_active"` (see 4.3). A request for another model proceeds normally.

### Deviations from OpenAI

- Models are local GGUF ids (or `default`), not `gpt-*` names; unknown ids are `model_not_installed`.
- `input_audio_format` is only `pcm16`. The sample rate is 24 kHz by default as in OpenAI; 8-48 kHz can be
  set with the extension `input_audio_sample_rate` (or the GA `rate`), and audio is resampled to 16 kHz.
  Sending 16000 avoids the resampling.
- `turn_detection` must be null (no server VAD); the client commits. No `noise_reduction`, `include` or
  `logprobs`, and no conversation items beyond the transcription ones.
- `delta` events are *committed* text, which trails the audio by the model's chunk latency; the
  lower-latency volatile text is only in the `partial` extension.
- `prompt` is accepted but only used by whisper-family models, which do not stream, so it has no effect
  today. `language` is a hint, resolved like the batch endpoint.
- The `previous_item_id` chain only covers items of the current socket.
- Live translation is an extension (OpenAI's Realtime transcription mode has none). `target_language` may
  be any language the model offers, not only English; models that cannot stream translate per turn
  (one delta at commit, see "Live translation").

## 5b. Offline speech detection (local extension)

`POST /v1/audio/vad` finds where speech is in a finished recording. OpenAI has no equivalent;
this is a local extension, so an OpenAI-compatible client never calls it. It is for audio the
server already has (an uploaded file, a finished recording); live VAD and chunking stay on the
client, which owns the microphone.

- **Auth and limits:** user token (the admin token also works), same network gate as the other
  routes. `multipart/form-data`, 40 MiB body, `file` decoded and converted to 16 kHz mono
  exactly as for transcription (section 5, `decode_wav`: WAV only, at least 100 ms, at most ten
  minutes). It needs no loaded model, never enters the inference queue (section 4.3) and so
  never waits behind a transcription; at most two detections run at once, the rest wait for a
  slot.
- **Fields:** `file` (required) and optional text fields, all validated before any audio work:

  | Field | Default | Range | Meaning |
  |---|---|---|---|
  | `threshold` | 0.5 | 0.05-0.95 | A frame at or above it starts speech. Speech ends after the probability stays below `threshold - 0.15` (never below 0.01) for `min_silence_ms`. |
  | `min_speech_ms` | 250 | 0-60000 | Shorter segments are dropped. |
  | `min_silence_ms` | 100 | 0-60000 | A pause shorter than this does not split a segment. |
  | `speech_pad_ms` | 30 | 0-60000 | Padding added to both ends of every segment. |

  A duplicate field is `400 duplicate_field`, a missing `file` `400 missing_file`, an unknown
  field, a non-numeric value or one out of range `400 invalid_request_error`. A bad WAV gets the
  same `invalid_audio` / `unsupported_audio` / `audio_too_short` / `audio_too_long` errors as
  transcription.
- **Response** (the repository's speech fixture):

  ```json
  { "duration": 6.165, "speech_seconds": 5.048, "speech_ratio": 0.8188,
    "segments": [ { "start": 0.258, "end": 2.942 }, { "start": 3.074, "end": 5.438 } ] }
  ```

  Times are seconds from the start of the audio, rounded to milliseconds; `speech_ratio` is
  `speech_seconds / duration`. Silence, a tone or faint noise gives `"segments": []` and
  `"speech_seconds": 0`.
- **Engine:** Silero VAD v5 at 16 kHz (MIT), reimplemented in pure Rust in `src/vad.rs` with
  its weights embedded in the executable (about 1.2 MB); no ONNX runtime is linked. Frames are
  32 ms; segmenting follows the rules of Silero's `get_speech_timestamps` (without its optional
  maximum-speech-length splitting), and segments that end up touching after padding are merged.
  A test pins the frame probabilities to onnxruntime's within 1e-3 on a speech fixture.
- **Discovery:** `GET /v1/local/system` reports `vad: {engine, sample_rate}` (section 8).
  `/v1/realtime` is unchanged.

## 5c. Speaker embeddings (local extension)

`POST /v1/audio/embeddings` returns a speaker embedding (a "voice fingerprint") for each speech
segment of a finished recording. OpenAI's `/v1/embeddings` is for text and has no audio
equivalent, so this is a local extension that an OpenAI-compatible client never calls. It is the
groundwork for speaker separation: embeddings say how alike two stretches of speech sound, which
a client uses to match a voice against saved profiles or to cluster a recording by speaker. The
server does not decide who is who; the SDK has the comparison helpers (`cosineSimilarity`,
`matchSpeaker`, `clusterSpeakers`).

- **Auth and limits:** exactly as section 5b: user token (the admin token also works),
  `multipart/form-data`, 40 MiB body, `file` decoded and converted to 16 kHz mono as for
  transcription. It needs no loaded model, never enters the inference queue (section 4.3), runs on
  the CPU only and never touches the GPU; at most two requests run at once, the rest wait for a
  slot.
- **Fields:** `file` (required) and optional text fields:

  | Field | Default | Meaning |
  |---|---|---|
  | `segments` | the server's own speech detection | JSON array `[{"start": 0.3, "end": 2.9}, ...]`, seconds from the start of the audio; other keys are ignored. At most 1000 entries, each with `start >= 0` and `end > start`. An `end` past the audio is clamped. |
  | `encoding_format` | `float` | `float` (JSON numbers) or `base64` (the little-endian `f32` bytes, a third of the size). |

  Without `segments` the server runs the same detection as `POST /v1/audio/vad` with its default
  parameters and embeds every segment it finds. A duplicate field is `400 duplicate_field`, a
  missing `file` `400 missing_file`, an unknown field, a bad `encoding_format` or malformed
  `segments` `400 invalid_request_error`; a bad WAV gets the usual `invalid_audio` /
  `unsupported_audio` / `audio_too_short` / `audio_too_long`.
- **Response** (abridged; each embedding has `dim` entries):

  ```json
  { "model": "campplus-voxceleb-v1", "dim": 512, "duration": 11.67,
    "segments": [ { "start": 0.0,   "end": 2.535, "embedding": [0.0213, -0.0087, ...] },
                  { "start": 2.935, "end": 5.77,  "embedding": [-0.0102, 0.0341, ...] },
                  { "start": 6.0,   "end": 6.3,   "embedding": null } ] }
  ```

  `start` and `end` echo the requested segment (or the detected one), rounded to milliseconds.
  A segment shorter than 0.5 s, or one that starts beyond the end of the audio, has
  `"embedding": null`. Embeddings are unit vectors, so cosine similarity is their dot product.
  `model` names the embedding space: vectors of different models never compare, so a client that
  saves voice profiles stores `model` with them and discards them when it changes.
- **Long segments:** a segment up to 3 s is embedded whole. A longer one is cut into 3 s windows
  every 1.5 s (the last aligned to the end), and the window embeddings are averaged and
  normalised again; one request uses at most four threads for the windows.
- **How alike:** with this model, two stretches of the same voice usually score a cosine similarity
  of 0.5 and up and different voices 0.3 and below (the repository's two-voice fixture: 0.70-0.88
  against 0.26-0.30). The model's published verification threshold is about 0.4.
- **Engine:** CAM++ trained on VoxCeleb ([3D-Speaker](https://github.com/modelscope/3D-Speaker),
  Apache-2.0; the `iic/speech_campplus_sv_en_voxceleb_16k` checkpoint), reimplemented in pure Rust
  in `src/speaker/`: Kaldi-style 80-bin log-mel filterbank, per-recording mean subtraction, the
  CAM++ forward pass, L2 normalisation. The weights are embedded in the executable as `f16` (about
  14 MB); no ONNX runtime is linked. Tests pin the features to PyTorch's within 1e-3 and the
  embeddings to a cosine similarity of at least 0.9999 (measured 0.999995) on a speech fixture,
  normal and attenuated. Speed in a release build on a 12-thread machine: 60 s of audio in about
  3 s (real-time factor 0.05; about 0.16 on one thread).
- **Discovery:** `GET /v1/local/system` reports `speaker_embedding: {engine, dim, sample_rate}`
  (section 8). A client that finds the key absent is talking to an older server.
- **Diarization:** `POST /v1/audio/diarize` (section 5d) builds on these embeddings and returns who
  spoke when by itself.

## 5d. Diarization: who spoke when (local extension)

`POST /v1/audio/diarize` splits a finished recording by speaker. It is a local extension that an
OpenAI-compatible client never has to call, but its answer follows OpenAI's `diarized_json`
(`gpt-4o-transcribe-diarize` on `/v1/audio/transcriptions`, verified against the OpenAI
speech-to-text guide and API reference 2026-10-18): a `segments` array whose entries are
`{"type": "transcript.text.segment", "id", "start", "end", "speaker"}` (OpenAI adds `text`), where
`speaker` is a label such as "A" and, when known speakers are given, one of their names. A parser
written for OpenAI's segments reads this response unchanged.

**It carries no text.** This endpoint answers who spoke when; it does not transcribe. Combining
diarization and transcription in one call (a `text` per segment) is a later option; until then a
client transcribes the recording (or each segment) with `/v1/audio/transcriptions` and joins the
two by time.

- **Auth and limits:** exactly as section 5c: user token (the admin token also works),
  `multipart/form-data`, 40 MiB body, `file` decoded and converted to 16 kHz mono as for
  transcription. It needs no loaded model, never enters the inference queue (section 4.3), runs on
  the CPU only and never touches the GPU. Its own slot limit: one diarization at a time, the rest
  wait (separate from the embedding and VAD slots).
- **Fields:** `file` (required) and optional text fields, all validated before any audio work:

  | Field | Default | Range | Meaning |
  |---|---|---|---|
  | `segments` | the server's own speech detection | as section 5c | The speech to label, `[{"start", "end"}, ...]` in seconds. |
  | `threshold` | 0.4 | 0.05-0.95 | Cosine similarity at which two voices count as one speaker: clusters merge while their average similarity is at least this. Also the least similarity for a cluster to be matched to a known speaker. |
  | `max_speakers` | 26 | 1-26 | Clusters keep merging past `threshold` until at most this many remain. |
  | `known_speaker_names[]` | none | up to 26, each 1-64 characters, distinct | Names for voices the caller knows (OpenAI's field). |
  | `known_speaker_embeddings[]` | none | one per name | Base64 of 512 little-endian `f32` values, exactly what `POST /v1/audio/embeddings` returns with `encoding_format=base64` (our extension: save a voice profile once, reuse it). |
  | `known_speaker_references[]` | none | one per name, at most 4 | A WAV clip of 2-10 s of that person speaking, as a `data:audio/wav;base64,...` URL (OpenAI's form) or plain base64; the server embeds it itself. |

  The three `known_speaker_*[]` fields repeat once per speaker, in the same order. Send either the
  embeddings or the reference clips, not both; each name needs exactly one of them. A duplicate
  `file`, `segments`, `threshold` or `max_speakers` is `400 duplicate_field`, a missing `file`
  `400 missing_file`; an unknown field, a value out of range, lists of different lengths, a
  malformed embedding, or a reference clip that is no WAV or not 2-10 s is
  `400 invalid_request_error`; a bad main WAV gets the usual `invalid_audio` /
  `unsupported_audio` / `audio_too_short` / `audio_too_long`. OpenAI's `response_format`, `model`,
  `chunking_strategy` and `prompt` are not accepted (there is one response shape and one engine,
  no chunking beyond the ten-minute maximum, and nothing to prompt).
- **Response** (the repository's two-voice fixture, segments given):

  ```json
  { "model": "campplus-voxceleb-v1-average-linkage", "duration": 11.67,
    "segments": [ { "type": "transcript.text.segment", "id": "seg_0", "start": 0.0,   "end": 2.535, "speaker": "A" },
                  { "type": "transcript.text.segment", "id": "seg_1", "start": 2.935, "end": 5.77,  "speaker": "B" },
                  { "type": "transcript.text.segment", "id": "seg_2", "start": 6.17,  "end": 8.885, "speaker": "A" },
                  { "type": "transcript.text.segment", "id": "seg_3", "start": 9.285, "end": 11.67, "speaker": "B" } ] }
  ```

  Segments keep the order of the input (or of the time); `id` counts the returned segments from
  0; times are seconds rounded to milliseconds. A segment shorter than 0.5 s cannot be
  fingerprinted and is **left out** of the answer. Unnamed speakers are "A", "B", ... in order of
  first appearance; a label equal to a known name is skipped.
- **Pipeline:** speech segments (given, or section 5b's detection with default parameters) ->
  a CAM++ embedding per segment (section 5c) -> average-linkage agglomerative clustering with
  cosine similarity -> one label per cluster. A cluster is represented by the normalised mean of
  its segment embeddings; each known speaker is matched to the most similar cluster that reaches
  `threshold`, the best pairs first and every name and every cluster at most once. A known speaker
  who is not in the recording simply does not appear.
- **One algorithm in two languages:** the clustering is implemented once per language, in Rust
  (`src/speaker/cluster.rs`) and in stt-sdk (`clusterSpeakers` in `src/speakers.ts`), and the two are
  identical: same merge order (highest mean pairwise similarity first, ties to the earlier
  clusters), same stopping rule, labels in order of first appearance. Both are tested against the
  same cases (`tests/fixtures/cluster-golden.json`, copied into stt-sdk's `test/fixtures/`); change
  them together. The SDK's `diarize()` calls this endpoint; it does not cluster by itself.
- **Discovery:** `GET /v1/local/system` reports `diarization: {engine, max_speakers}`
  (section 8); `engine` is also the `model` of the responses. A client that finds the key absent is
  talking to an older server.
- **Accuracy:** the repository's synthetic two-voice recording (two Windows voices alternating) is
  split into exactly its two speakers, by given segments and by the server's own detection. Real
  conversations are harder (overlapping speech is not handled, a very short turn gives too little
  voice to cluster, similar voices may need a higher `threshold`): tune `threshold` and
  `max_speakers` rather than expect a perfect split.

## 5e. Chat completions (language models)

`POST /v1/chat/completions` runs an installed **language model** (role `language`, section 4.5)
in the OpenAI shape, modelled on llama.cpp's `llama-server`. User token. The body is JSON.

```json
{ "model": "qwen3-0.6b",
  "messages": [{"role": "user", "content": "What is the capital of France?"}],
  "temperature": 0.7, "max_tokens": 256 }
```

- **Model.** `model` is required and names an installed, verified language model; a speech model
  gets `400 model_not_language`, an id that is no model at all `404 model_not_found`, a catalog model that is not installed `404 model_not_installed`, one that needs verification `409 needs_verification` (section 4.3). The catalog
  ships one, `qwen3-0.6b` (Qwen3 0.6B, Q8_0, about 640 MB), installed like any other model
  (`POST /models/manage/{id}/install`). The model loads on the **first request** that names it
  (or on a warm-up, section 4.6) and stays loaded until it has been idle for its `keep_alive`
  (five minutes by default) or a request names a *different* language model, which replaces it
  (one language model at a time; the speech model slot is separate). Dictation routes refuse a
  language model (`400 model_not_speech`); `DELETE` of the loaded language model is
  `409 model_in_use`. `GET /v1/models` lists language models next to speech models, each with
  `type: "language"` and `roles: ["language"]` (section 4.5); dictation models carry
  `type: "speech"`, `roles: ["dictation"]`.
- **Template.** The model's own chat template (Jinja, from its GGUF) is applied by llama.cpp's
  own chat code (the code `llama-server` uses). There is no fallback template: a model without
  one is refused.
- **Honoured fields:** `model`, `messages` (roles `system`, `developer`, `user`, `assistant`,
  `tool`; text content or text parts; assistant `tool_calls`; `tool` results with
  `tool_call_id`), `stream`, `stream_options` (`{"include_usage": true}` only; usage is always
  sent when streaming), `temperature` (0 to 2), `top_p` (0 to 1), `max_tokens` /
  `max_completion_tokens` (one of them), `stop` (a string or up to 4), `seed`,
  `presence_penalty`, `frequency_penalty` (-2 to 2), `tools`, `tool_choice` (`auto`, `none`,
  `required`, or a named function, which keeps only that tool and requires a call),
  `parallel_tool_calls` (default `false`, as in `llama-server`), `response_format`
  (`text`, `json_object`, `json_schema`), `user`, `chat_template_kwargs` (a `llama-server`
  extension, e.g. `{"enable_thinking": false}`), and `keep_alive` (Ollama's field: how long the
  model stays loaded after this request; section 4.6).
- **Sampling defaults** are `llama-server`'s: temperature 0.8, top_p 0.95, top_k 40, min_p 0.05,
  a random seed. `temperature: 0` is greedy.
- **Unsupported options are refused, never ignored.** Any other field (`n` above 1, `logprobs`,
  `top_logprobs`, `logit_bias`, `audio`, `functions`, `web_search_options`, ...), an image or
  audio content part, or a value out of range gives `400` with the OpenAI error shape and
  `param` naming the field. Values that ask for nothing (`n: 1`, `logprobs: false`,
  `store: false`, `modalities: ["text"]`, `null`) are accepted.
- **Tools.** With `tools`, llama.cpp's own parser turns the model's output into
  `message.tool_calls` (`id` `call_...`, `type: "function"`, `function.name`,
  `function.arguments` as a JSON string) with `finish_reason: "tool_calls"` and `content: null`
  when there is no text. `tool_choice: "required"` and a named function constrain the output
  with a grammar, so a call is always produced.
- **JSON output.** `response_format` `json_schema` (`json_schema.schema`) and `json_object`
  are enforced by a grammar built by llama.cpp's own JSON-schema converter; the answer is valid
  JSON for the schema unless it is cut off (`finish_reason: "length"`).
- **Thinking.** Models that think (Qwen3) put their reasoning in `message.reasoning_content`
  (and `delta.reasoning_content` when streaming), as `llama-server` does; it counts in
  `max_tokens`, so a small limit can end in thinking with empty `content` (`finish_reason:
  "length"`), also with a `response_format`. Turn it off per request with
  `chat_template_kwargs: {"enable_thinking": false}`; a `response_format` or a required tool
  call then starts with the answer itself, also on models whose template has no such switch.
- **Context.** The window is the model's trained length capped at 8192 tokens. A prompt plus
  `max_tokens` that does not fit is `400 context_length_exceeded` (before anything runs); with
  no `max_tokens` the answer may use the rest of the window and ends with `finish_reason:
  "length"`.
- **Response** (`stream` false): `{"id": "chatcmpl-...", "object": "chat.completion",
  "created", "model", "choices": [{"index": 0, "message": {"role": "assistant", "content",
  "reasoning_content"?, "tool_calls"?}, "finish_reason": "stop" | "length" | "tool_calls"}],
  "usage": {"prompt_tokens", "completion_tokens", "total_tokens"}, "x_diagnostics": {"model",
  "backend", "fallback_reason", "queue_wait_ms", "inference_ms"}}`. Usage is in every response.
- **Streaming** (`stream: true`): `text/event-stream` of `data: {...}\n\n` chunks
  (`object: "chat.completion.chunk"`): a first chunk `delta: {"role": "assistant", "content":
  ""}`, then deltas (`content`, `reasoning_content`, `tool_calls` with `index`; `id`, `type` and
  `function.name` only in the first piece of a call, `function.arguments` as fragments), a chunk
  with `finish_reason`, a last chunk with `choices: []` and `usage` (and `x_diagnostics`), and
  `data: [DONE]`. A failure before the first token is an ordinary HTTP error; one after it is a
  `data: {"error": {...}}` event followed by `[DONE]`. A client that disconnects stops the
  generation.
- **Queue and dictation.** Chat requests wait in the same single queue as transcription
  (`queue_max_waiting`, `queue_wait_timeout_ms`, section 4.3). A generation holds the slot only
  between steps: **a live dictation turn (priority `interactive`, section 4.3) takes the slot
  before the generation's next prompt chunk or token**, and the generation resumes when the turn
  has finished. `inference_timeout_ms` bounds a non-streamed chat request; a streamed one is
  not time-limited (stop it by disconnecting).
- **Errors** use the envelope of section 6 plus OpenAI's `type` (`invalid_request_error`,
  `server_error`) and `param` fields; only chat completions errors carry them.

## 5f. Text embeddings (embedding models)

`POST /v1/embeddings` returns text embeddings from an installed **embedding model** (role
`embeddings`, type `embedding`, registry kind `embedding` with task `text-embedding`) in the
OpenAI shape. User token. The body is JSON.

```json
{ "model": "nomic-embed-text-v1.5",
  "input": ["search_document: The cat sat on the mat.", "search_query: where did the cat sit?"],
  "encoding_format": "float", "dimensions": 256, "keep_alive": "10m" }
```

- **Model.** `model` names an installed, verified embedding model; a speech or language model gets
  `400 model_not_embedding`, an id that is no model `404 model_not_found`, a catalog model not
  installed `404 model_not_installed`, one needing verification `409 needs_verification`. Chat
  completions refuse an embedding model (`400 model_not_language`) and the speech routes
  (transcription, translation, setting the default) refuse it too (`400 model_not_speech`). The
  catalog ships `nomic-embed-text-v1.5` (nomic-ai/nomic-embed-text-v1.5-GGUF,
  `nomic-embed-text-v1.5.Q8_0.gguf`, 146,146,432 bytes, 768 dimensions), installed like any other
  model and downloaded only when chosen.
- **Task prefixes are the client's.** The server embeds the text exactly as sent. nomic-embed-text
  expects each input to start with its task: `search_query: ` for a query, `search_document: ` for
  a text to be found (also `clustering: `, `classification: `).
- **Fields.** `input`: a string or a list of up to 2048 strings, none empty (one vector per input,
  in order). Token arrays (lists of integers) are refused, `400 unsupported_input`: their ids
  belong to OpenAI's tokenizer, not the local model's. `encoding_format`: `float` (default, JSON
  numbers) or `base64` (the little-endian `f32` bytes, as OpenAI sends them). `dimensions`: on a
  Matryoshka model (the catalog's `matryoshka_dimensions`; nomic v1.5 was trained at 768, 512,
  256, 128 and 64) the vectors are cut to that length and normalised again; any length up to the
  model's own is accepted, the trained ones are best. On any other model only its own length is
  accepted (`400 unsupported_parameter`); more than the model's length is `400 invalid_value`.
  `keep_alive` (Ollama's, section 4.6) and `user` are accepted; other fields are ignored.
- **Engine.** llama.cpp in embedding mode with the pooling the model declares (mean for nomic);
  each input gets the model's trained window capped at 8192 tokens (2048 for nomic), and a longer
  input is `400 context_length_exceeded` (no silent truncation). Inputs are packed into passes of
  up to 16. Every vector is normalised to unit length, so a dot product is the cosine similarity.
- **Response:** `{"object": "list", "data": [{"object": "embedding", "index", "embedding"}],
  "model", "usage": {"prompt_tokens", "total_tokens"}}`.
- **Loading and queue.** The model loads on the first request or a warm-up (section 4.6), beside
  the inference queue, so dictation is never held up by the load. The computation waits in the
  single queue like a chat request and hands the slot to a live dictation turn between passes.
  `inference_timeout_ms` bounds it.
- **Errors** carry OpenAI's `type` and `param` as in section 5e.

## 6. Error envelope and codes

Every non-2xx JSON error:
```json
{ "error": { "code": "unsupported_capability", "message": "...",
             "details": { "...": "..." } } }
```
(`details` omitted when absent.) This is the full catalog found in the
source (`src/api.rs`, `src/audio.rs`, `src/auth.rs`, `src/catalog.rs`,
`src/download.rs`, `src/errors.rs`, `src/import.rs`, `src/operations.rs`,
`src/run_plan.rs`, `src/verify.rs`), by status, pinned by router tests
(`src/api.rs` test module):

| Status | Codes |
|---|---|
| 400 | `invalid_request_error` (`/v1/audio/vad` and `/v1/audio/embeddings` only: an out-of-range or non-numeric parameter, a malformed `segments`, or an unknown field -- sections 5b and 5c), `missing_file`, `missing_model`, `invalid_boost` (too many or too long `boost` words, or a `boost_weight` that is not a number above 0 and at most 10, or sent without words), `duplicate_field`, `unexpected_field`, `invalid_multipart`, `invalid_body`, `invalid_audio`, `unsupported_audio`, `audio_too_short`, `invalid_temperature`, `invalid_priority`, `invalid_bind_host`, `invalid_bind_port`, `invalid_network_mode`, `invalid_cors_origins`, `invalid_queue_max_waiting`, `invalid_queue_wait_timeout_ms`, `invalid_inference_timeout_ms`, `invalid_user_models_dir`, `invalid_model`, `invalid_quant`, `invalid_backend`; chat completions only (section 5e): `invalid_json`, `invalid_request`, `unsupported_parameter`, `unsupported_content_type`, `invalid_value`, `invalid_type`, `missing_required_parameter`, `context_length_exceeded`, `model_not_language`, `model_not_speech` (a language or embedding model sent to a speech route); embeddings only (section 5f): `model_not_embedding`, `unsupported_input` |
| 401 | `unauthorized` |
| 403 | `loopback_only` (`/v1/local/shutdown` from a non-loopback caller), `admin_required` (a valid user token used on an admin-only route -- see section 3), `network_not_private` (a non-loopback caller under `network_mode: "lan"`/`"tailscale"` while the live check doesn't currently allow it -- see 3.1) |
| 404 | `model_not_found`, `operation_not_found`, `model_not_installed` (verify and remove of a never-installed id; **a transcription/translation or chat completion naming a model that isn't downloaded or isn't a known id at all -- see 4.3**; `GET /v1/models/{id}` for a non-callable id) |
| 409 | `already_installed`, `operation_conflict`, `operation_finished` (cancelling a terminal operation), `model_in_use` (removing the selected model), `model_not_installed` (select, before install), **`needs_verification`** (select, or a transcription/translation naming a downloaded-but-unverified model -- see 4), `model_load_failed` (select, or a per-request swap whose load failed -- see 4.3; the previously resident model is left untouched), `unowned_model_path` (refusing to remove a file outside the managed store), `model_loading` (select/load of a different model while a background load is already in progress -- see 4.2), `insufficient_memory` (a load that does not fit beside the pinned dictation model -- see 4.6) |
| 413 | `audio_too_long` (payload too large) |
| 422 | `streaming_unsupported` (socket event only, section 5a), `unsupported_capability`, `unsupported_target_language` (translation into a language the model does not offer; also a socket event, section 5a), `engine_unsupported`, `engine_rejected_option`, `prompt_too_long`, `size_mismatch` (import exceeds catalog size), `hash_mismatch` (import/verify SHA-256 or size mismatch) |
| 429 | `queue_full`, `stream_busy` (socket event only, section 5a) |
| 500 | `internal_error`, `inference_failed` (message only; not meant to be pattern-matched) |
| 503 | `server_not_ready` (no default model configured and nothing loading; includes an `operation_id` in `details` when an install/verify that would fix this is already running), `not_ready`, `model_loading` (a `model=default` request while the startup reload is still in progress and nothing is default yet, *or* a request whose named model is being loaded in the background for longer than `queue_wait_timeout_ms` -- `details` carries `model`/`elapsed_ms` -- see 4.2/4.3), `engine_busy` (the engine refused an overlapping run; `details.reason: "stream_active"` when a live stream held the requested model for the whole `queue_wait_timeout_ms` -- see 4.3), `queue_timeout` |
| 504 | `inference_timeout` |
| 507 | `insufficient_memory` (insufficient storage) |

`missing_model` (400) means "no `model` field and no `file` field either" at
the *import* endpoint (`POST /models/manage/import`, "send model before
file") -- unrelated to transcription's "missing model" question, which no
longer exists there; see 5.

A long-running operation's own terminal state (`GET /models/manage/operations/
{id}`, state `failed`) carries a separate, narrower `error_code` for
operation-specific failures that are never top-level HTTP errors because
the request that started them already returned `202`:
`insufficient_disk_space`, `stalled` (no bytes for 60s), `source_unavailable`,
`hash_mismatch`, `cancelled`. Poll the operation rather than expecting these
on the initiating response.

## 7. Health-card data sources

A client's health/status card should combine, all authenticated except the
first:

- `GET /health` -- liveness only, no token needed:
  ```json
  { "status": "ok", "service": "stt-server",
    "network": { "mode": "lan", "effective": "local",
                 "reason": "no active network connection is Private or Domain -- staying local-only" },
    "default_model": "whisper-tiny", "loaded_model": "whisper-tiny" }
  ```
  `default_model` is the id a prior `select` set (`null` if none); `loaded_model`
  is the id currently resident (`null` if nothing is loaded yet, e.g. still
  starting up). They can differ: the default is what a `model=default`
  request resolves to and what loads at startup, while `loaded_model` is
  whatever the last-run request actually swapped in (see 4.3). Both are
  best-effort here and never fail `/health` itself.
  `start`/`status` (1.2) check the `service` field, not just the 200 status,
  so an unrelated program answering on the configured port is never mistaken
  for this server. `network.mode` is the resolved setting (`"local"` |
  `"lan"` | `"tailscale"`, or `"custom"` when an explicit `--host`/stored
  `bind_host` override is in play); `network.effective` is what's actually
  in effect right now, which can differ from `mode` when a `lan`/`tailscale`
  server has fallen back to local-only (see 3.1) -- `reason` is then present
  explaining why, and `addresses` (only present when non-empty) lists the
  non-loopback address(es) actually reachable, never the token. A client's
  network-mode UI should read this object rather than infer reachability
  from `mode` alone.
- `GET /readiness` -- `200 {"status": "ready", "model": id, "backend":
  {...}, "default_model": id_or_null, "loaded_model": id}` when a model is
  loaded; `503 {"status": "not_ready", "reason": "loading model", "model":
  id, "elapsed_ms": n, "default_model": id_or_null, "loaded_model": null}`
  while it is still loading in the background (see 4.2); else `503
  {"status": "not_ready", "reason": "No selected model loaded",
  "default_model": id_or_null, "loaded_model": null}`. The legacy `model`
  field is kept for compatibility within this slice; prefer `default_model`/
  `loaded_model` going forward (see 7's `/health` note for the distinction).
- `GET /models/manage/default` -- which model, and its full capability
  matrix (4.1).
- `GET /v1/local/system` -- hardware: see 8.

## 8. `GET /v1/local/system`

Authenticated. Reports the server's own hardware, since in LAN mode only the
server can see the machine it's running on. Fields are omitted (not
fabricated or reported as `null`) when unobtainable -- always check for a
key's presence before reading it:

```json
{ "os": { "name": "Windows 11", "version": "10.0.26200.7462" },
  "cpu": { "model": "...", "logical_cores": 32, "physical_cores": 16 },
  "memory": { "total_bytes": 68448595968, "available_bytes": 41000000000 },
  "gpu": { "vulkan_available": true,
           "devices": [ { "name": "NVIDIA GeForce RTX 4080", "backend": "vulkan",
                           "memory_bytes": 17179869184 } ] },
  "process": { "pid": 12345, "uptime_ms": 60000, "rss_bytes": 52428800 },
  "vad": { "engine": "silero-v5", "sample_rate": 16000 },
  "speaker_embedding": { "engine": "campplus-voxceleb-v1", "dim": 512, "sample_rate": 16000 },
  "diarization": { "engine": "campplus-voxceleb-v1-average-linkage", "max_speakers": 26 },
  "catalog": { "catalog_version": 2, "generated_at": "2026-08-17T11:27:14+00:00" },
  "server": { "version": "0.1.0", "host": "127.0.0.1", "port": 54321,
              "data_dir": "C:\\Users\\...\\STT Server" } }
```

Notes:

- `os.version` is `<CurrentBuildNumber>.<UBR>` from the registry
  (`HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion`); `os.name` is
  "Windows 11" once the build number is >= 22000, else "Windows 10" (or the
  raw `ProductName` if the build number can't be read).
  `cpu.model` is read from
  `HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\0\ProcessorNameString`.
  `cpu.physical_cores` comes from `GetLogicalProcessorInformation`; either
  can be absent (key missing, permissions) and is then omitted.
- `memory` is `GlobalMemoryStatusEx`'s physical totals -- system RAM, not
  this process's usage (that's `process.rss_bytes`, this process's working
  set from `GetProcessMemoryInfo`).
- `gpu.vulkan_available` is `transcribe_cpp::backend_available(Backend::
  Vulkan)` -- whether the Vulkan backend can actually be used for a model
  load, independent of whether a device enumerated below.
  `gpu.devices` comes from `transcribe_cpp::devices()`, the native
  process-global compute-device registry, filtered to non-CPU entries. In
  this crate's static build that registry is already populated at process
  start, so **device enumeration does not require a loaded model** --
  `gpu.devices` reflects real hardware even before any model has ever been
  selected. (If a future build mode can't enumerate without a model loaded,
  it should add a `gpu.note` field explaining that and fall back to
  reporting only `vulkan_available` plus the loaded model's observed
  device -- no such fallback is needed on this build.)
- `vad` advertises offline speech detection (`POST /v1/audio/vad`, section 5b). A client that
  finds the key absent is talking to an older server and should keep its own detection.
- `speaker_embedding` advertises speaker embeddings (`POST /v1/audio/embeddings`, section 5c);
  `engine` is also the `model` of its responses. A client that finds the key absent is talking to
  an older server.
- `diarization` advertises speaker diarization (`POST /v1/audio/diarize`, section 5d); `engine` is
  also the `model` of its responses and `max_speakers` the most speakers (and known speakers) one
  request can handle. A client that finds the key absent is talking to an older server.
- `catalog` is the version of the embedded model catalog (also on `GET /models/manage`, section
  4.5). A client that finds the key absent is talking to an older server.
- `process.uptime_ms` is `now - GetProcessTimes` process creation time (the
  real process start, correct even on the very first call after startup); on
  a platform where that's unavailable it falls back to measuring from the
  first time anything in this process asked for a snapshot.

## 9. Old call -> new call mapping

From `whisper-vibes/apps/web/src/lib/stt-server-client.ts` and
`stt-sdk/src/providers/local-runtime.ts`:

| Old call | New call |
|---|---|
| `getOrStartProviderDescriptor(providerId, opts)` | App-owned mode: spawn `stt-server run --port <p> --data-dir <d>` directly (1.1); no descriptor, no per-provider install |
| `installVariant` / `removeProviderVariant` | removed: no provider variants -- see model install/remove (4) instead |
| `cancelOperation` / `pollInstallOperation` (`/v1/install-operations/{id}`) | `POST /models/manage/operations/{id}/cancel` / `GET /models/manage/operations/{id}` (same polling shape, different path, model-scoped not provider-scoped) |
| `getProviders()` (`/v1/providers`) | removed: no provider catalog -- use `GET /models/manage` |
| `getModels()` (`/v1/models`) | `GET /v1/models` (kept, OpenAI-shaped) or `GET /models/manage` for the richer view |
| `getRecommendations()` (`/v1/recommendations`) | `GET /models/manage/recommendations` |
| `getHardware()` (`/v1/hardware`) | `GET /v1/local/system` (`os`/`cpu`/`memory`/`gpu`; no `hasNvidiaGpu`/`driverVersion` fields -- Vulkan device presence via `gpu.devices`/`gpu.vulkan_available` instead) |
| `getSystemMemory()` (`/v1/system/memory`) | `GET /v1/local/system`'s `memory` (queried live on every call, same as before; no separate VRAM figures) |
| `selectModel(providerId, modelId)` (`/v1/models/select`) | `POST /models/manage/{id}/default` |
| `switchModel` | `POST /models/manage/{id}/default` (same call now covers both "first load" and "switch"; response shape differs -- see 4) |
| `setModelLanguage` | removed: language is a per-request hint (`language` field), not a load-time model setting -- see 5 and `run_plan.rs`'s Handy fallback |
| `loadModel` | `POST /models/manage/{id}/default` |
| `pullModel` | `POST /models/manage/{id}/download` |
| `verifyModel` | `POST /models/manage/{id}/verify` |
| `removeModel(providerId, modelId)` | `DELETE /models/manage/{id}` |
| `stopProvider` / `pinProvider` / `unpinProvider` | removed: no provider lifecycle to stop/pin -- the server itself is stopped via `POST /v1/local/shutdown` (app-owned mode) or left running (standalone mode) |
| `getProviderStatus` (`/v1/providers/{id}/status`) | `GET /readiness` (server-wide, not per-provider) |
| `getProviderDescriptor` | removed: no descriptor object -- see 1's discovery contract |
| `getActiveProviderId` / `waitForDevRuntimeDescriptor` | removed: one server, one base URL from discovery (1) -- no "which provider is active" question |
| `LocalRuntimeProvider.listModels()` (`GET /v1/config`) | `GET /models/manage` or `GET /v1/models` |
| `LocalRuntimeProvider.transcribe()` (`POST /v1/audio/transcriptions`, `{ text }`) | same path, same multipart shape, richer response (`language`/`duration`/`segments`/`x_diagnostics`); **always send `model` going forward** even though the server now defaults it (see 5) |
| sherpa-onnx per-runtime quirks (`prompt` dropped, no per-request `language`) | not applicable: one engine (whisper-family via `transcribe-cpp`); use the capability matrix (4.1) instead of hardcoding per-runtime quirks |

## Startup and model-file recovery

Startup checks installed model size and modification time against the fingerprint recorded
after a successful install or verification; it does not hash every managed model on each
launch. Changed, missing or temporarily inaccessible managed files stay registered with
their saved selection, but are marked as needing verification and are not automatically
loaded. Existing installations without a recorded modification time need one explicit
verification to establish that fingerprint. No model download is required for this step.
The selected model's normal loading cost still applies; this change removes catalog-wide
hashing, not inference-engine initialization.

Explicit verification distinguishes an unreadable or concurrently changing file from a
confirmed size/hash mismatch. Read failures preserve the file and registration and report
a retryable failure. A successful retry records the fingerprint and clears the verification
flag. Confirmed corruption retains the existing rejection/quarantine policy for managed
files; user-folder files are never moved or deleted.

Folder refresh continues past individual unreadable files, listing their reasons and
retryable: true in the existing unsupported result list. Existing registrations are
preserved and flagged for verification on read errors. A later refresh retries flagged
files even if their size and timestamp are unchanged. An unreadable folder itself fails
the operation instead of reporting a successful empty scan.

The CLI stop command uses the data-folder lock and authenticated shutdown. It never
force-kills a saved PID. Stale discovery is cleared only while holding that lock. If
shutdown cannot be requested or confirmed, stop returns failure and leaves processes alone;
retry after the server finishes starting or its outstanding work completes.
