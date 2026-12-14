//! Hand-parsed CLI: no argument-parsing dependency. See `AGENTS.md`/CLI spec
//! for the full command surface. `parse` is pure (no I/O), so every branch is
//! covered by ordinary unit tests without touching a real process or port.

use std::path::PathBuf;

use crate::app::RuntimeLimits;
use crate::network::NetworkMode;

pub const USAGE: &str = "\
stt-server -- local batch STT server

USAGE:
    stt-server [run] [flags]           foreground (default when no command given)
    stt-server start [flags]           detached background process
    stt-server stop                    graceful stop of the running instance
    stt-server restart [flags]         stop then start
    stt-server status [--json]         running?, pid, host:port, data dir, version
    stt-server autostart enable [flags]   per-user \"start with Windows\"
    stt-server autostart disable
    stt-server autostart status
    stt-server service install|uninstall|run
    stt-server health [--json] [--data-dir <path>]
    stt-server models list [--json] [--data-dir <path>]
    stt-server models recommended [--json] [--data-dir <path>]
    stt-server models selected [--json] [--data-dir <path>]
    stt-server models download <id> [--wait] [--json] [--data-dir <path>]  (alias: install)
    stt-server models import <path> --model <id> [--quant <q>] [--wait] [--json] [--data-dir <path>]
    stt-server models import-user [--from <per-user data dir>] [--wait] [--json] [--data-dir <path>]
                                      admin-only: copy another install's models into this one
    stt-server models verify <id> [--wait] [--json] [--data-dir <path>]
    stt-server models cancel <operation_id> [--data-dir <path>]
    stt-server models default <id> [--json] [--data-dir <path>]  (alias: select)
    stt-server models unload [--json] [--data-dir <path>]
    stt-server models remove <id> [--json] [--data-dir <path>]
    stt-server models refresh [--wait] [--json] [--data-dir <path>]
    stt-server update check [--json]
    stt-server update install [--yes] [--json] [--data-dir <path>]
    stt-server --help

FLAGS:
    --port <n>                    bind port (default 54321)
    --host <addr>                 bind host (default 127.0.0.1); an explicit
                                   --host is an advanced override that wins
                                   over --network/the stored network_mode
                                   setting, and is reported as mode \"custom\"
    --network <mode>              local | lan | tailscale (default: local, or
                                   the stored network_mode setting)
    --data-dir <path>              data directory
    --models-dir <folder>          where to find models already on this computer:
                                   ollama | default | an absolute path.
                                   Overrides the stored user_models_dir setting
                                   for this process. Ollama's folder is only
                                   read; downloads stay in the data directory
    --queue-max-waiting <n>
    --queue-wait-timeout-ms <n>
    --inference-timeout-ms <n>
    --keep-alive <duration>        how long a model that is not the dictation
                                   model stays loaded after its last use: 5m
                                   (the default), 30m, 300 (seconds), forever
                                   or -1, 0 (unload when done). Overrides the
                                   stored keep_alive setting
    --cors-origin <origin>         allow a browser origin (e.g.
                                   http://localhost:3000) to call the API;
                                   repeatable. \"*\" is accepted only if given
                                   explicitly. Overrides the stored
                                   cors_allowed_origins setting for this
                                   process; default (no flag, nothing stored)
                                   is no browser origin allowed. Non-browser
                                   clients are never affected.

The `models`/`health` commands talk to an already-running server over its
existing authenticated local API (same discovery/token as `stop`/`status`);
they do not start or manage the process themselves. `--wait` polls the
returned operation until it reaches a terminal state, printing progress.

`update check` looks at the release source (GitHub Releases; overridable via
STT_SERVER_UPDATE_URL for local rehearsal) and reports whether a newer version
is available; it never downloads anything. `update install` downloads and
verifies the release, then stops the running server (if any), replaces this
executable, and restarts it; without `--yes` it asks for confirmation first.
If the new version does not become healthy, the previous executable and
server are restored automatically.
";

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct RunFlags {
    pub port: Option<u16>,
    pub host: Option<String>,
    pub network: Option<NetworkMode>,
    pub data_dir: Option<PathBuf>,
    pub limits: RuntimeLimits,
    /// `--cors-origin <origin>` (repeatable); empty means the flag was not
    /// given at all (see `App::cors_origins` for how this combines with the
    /// stored setting and the default).
    pub cors_origins: Vec<String>,
    /// `--models-dir`: `ollama`, `default` or an absolute path.
    #[serde(default)]
    pub models_dir: Option<String>,
}

impl RunFlags {
    /// Shared by detached start, autostart and update recovery. Preserve absent
    /// overrides: a resolved address is not an explicit --host choice.
    pub fn arguments(&self, data_dir: &std::path::Path) -> Vec<String> {
        let mut args = vec!["--data-dir".into(), data_dir.display().to_string()];
        for (flag, value) in [
            ("--port", self.port.map(|v| v.to_string())),
            ("--host", self.host.clone()),
            ("--network", self.network.map(|v| v.as_str().to_owned())),
            ("--models-dir", self.models_dir.clone()),
            (
                "--queue-max-waiting",
                self.limits.queue_max_waiting.map(|v| v.to_string()),
            ),
            (
                "--queue-wait-timeout-ms",
                self.limits.queue_wait_timeout_ms.map(|v| v.to_string()),
            ),
            (
                "--inference-timeout-ms",
                self.limits.inference_timeout_ms.map(|v| v.to_string()),
            ),
            (
                "--keep-alive",
                self.limits.keep_alive_ms.map(|v| format!("{v}ms")),
            ),
        ] {
            if let Some(value) = value {
                args.extend([flag.into(), value]);
            }
        }
        for origin in &self.cors_origins {
            args.extend(["--cors-origin".into(), origin.clone()]);
        }
        args
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    Install,
    Uninstall,
    Run,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartAction {
    Enable,
    Disable,
    Status,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Run(RunFlags),
    Start(RunFlags),
    Stop {
        data_dir: Option<PathBuf>,
    },
    Restart(RunFlags),
    Status {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Autostart {
        action: AutostartAction,
        flags: RunFlags,
    },
    Service(ServiceAction),
    Health {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Models(ModelsCommand),
    Update(UpdateCommand),
    Help,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateCommand {
    Check {
        json: bool,
    },
    Install {
        yes: bool,
        json: bool,
        data_dir: Option<PathBuf>,
        ready_timeout_seconds: u64,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelsCommand {
    List {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Recommended {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Selected {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Install {
        id: String,
        wait: bool,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Import {
        path: PathBuf,
        model: String,
        quant: Option<String>,
        wait: bool,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Verify {
        id: String,
        wait: bool,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Cancel {
        operation_id: String,
        data_dir: Option<PathBuf>,
    },
    Select {
        id: String,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Unload {
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Remove {
        id: String,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    Refresh {
        wait: bool,
        json: bool,
        data_dir: Option<PathBuf>,
    },
    ImportUser {
        from: Option<PathBuf>,
        wait: bool,
        json: bool,
        data_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliError {
    pub message: String,
    /// Exit code the binary should use: 2 for a usage error.
    pub exit_code: i32,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        CliError {
            message: message.into(),
            exit_code: 2,
        }
    }
}

fn next_value(iter: &mut std::slice::Iter<'_, String>, flag: &str) -> Result<String, CliError> {
    iter.next()
        .cloned()
        .ok_or_else(|| CliError::usage(format!("{flag} requires a value")))
}

fn parse_positive_u64(flag: &str, value: &str) -> Result<u64, CliError> {
    value
        .parse::<u64>()
        .ok()
        .filter(|parsed| *parsed > 0)
        .ok_or_else(|| {
            CliError::usage(format!("{flag} requires a positive integer, got '{value}'"))
        })
}

/// Parses the shared run/start/restart/autostart-enable flag set:
/// `--port`, `--host`, `--data-dir`, and the three queue/inference limit
/// flags. Unknown flags or bad values are a usage error (exit code 2).
pub fn parse_run_flags(args: &[String]) -> Result<RunFlags, CliError> {
    let mut flags = RunFlags::default();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--port" => {
                let raw = next_value(&mut iter, flag)?;
                let port = raw.parse::<u16>().ok().filter(|p| *p != 0).ok_or_else(|| {
                    CliError::usage(format!("--port requires a 1-65535 integer, got '{raw}'"))
                })?;
                flags.port = Some(port);
            }
            "--host" => {
                flags.host = Some(next_value(&mut iter, flag)?);
            }
            "--network" => {
                let raw = next_value(&mut iter, flag)?;
                flags.network = Some(NetworkMode::parse(&raw).ok_or_else(|| {
                    CliError::usage(format!(
                        "--network requires 'local', 'lan', or 'tailscale', got '{raw}'"
                    ))
                })?);
            }
            "--data-dir" => {
                flags.data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?));
            }
            "--models-dir" => {
                let raw = next_value(&mut iter, flag)?;
                if !matches!(raw.as_str(), "ollama" | "default")
                    && !std::path::Path::new(&raw).is_absolute()
                {
                    return Err(CliError::usage(format!(
                        "--models-dir requires 'ollama', 'default' or an absolute path, got '{raw}'"
                    )));
                }
                flags.models_dir = Some(raw);
            }
            "--queue-max-waiting" => {
                let raw = next_value(&mut iter, flag)?;
                flags.limits.queue_max_waiting = Some(parse_positive_u64(flag, &raw)? as usize);
            }
            "--queue-wait-timeout-ms" => {
                let raw = next_value(&mut iter, flag)?;
                flags.limits.queue_wait_timeout_ms = Some(parse_positive_u64(flag, &raw)?);
            }
            "--inference-timeout-ms" => {
                let raw = next_value(&mut iter, flag)?;
                flags.limits.inference_timeout_ms = Some(parse_positive_u64(flag, &raw)?);
            }
            "--keep-alive" => {
                let raw = next_value(&mut iter, flag)?;
                let keep_alive = crate::residency::KeepAlive::parse_text(&raw)
                    .map_err(|reason| CliError::usage(format!("--keep-alive: {reason}")))?;
                flags.limits.keep_alive_ms = Some(keep_alive.as_ms());
            }
            "--cors-origin" => {
                let raw = next_value(&mut iter, flag)?;
                if !crate::store::is_valid_cors_origin(&raw) {
                    return Err(CliError::usage(format!(
                        "--cors-origin requires '*' or an http(s)://host[:port] origin, got '{raw}'"
                    )));
                }
                flags.cors_origins.push(raw);
            }
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok(flags)
}

fn parse_status_flags(args: &[String]) -> Result<(bool, Option<PathBuf>), CliError> {
    let mut json = false;
    let mut data_dir = None;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--json" => json = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok((json, data_dir))
}

fn parse_data_dir_only(args: &[String]) -> Result<Option<PathBuf>, CliError> {
    let mut data_dir = None;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok(data_dir)
}

/// `--json`/`--wait`/`--data-dir`, no positional argument (e.g. `models
/// refresh`).
fn parse_json_wait_data_dir(args: &[String]) -> Result<(bool, bool, Option<PathBuf>), CliError> {
    let mut json = false;
    let mut wait = false;
    let mut data_dir = None;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--json" => json = true,
            "--wait" => wait = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok((json, wait, data_dir))
}

/// A required leading `<id>` positional, followed by `--json`/`--wait`/
/// `--data-dir` (e.g. `models install <id>`).
fn parse_id_json_wait_data_dir(
    args: &[String],
    command: &str,
) -> Result<(String, bool, bool, Option<PathBuf>), CliError> {
    let mut iter = args.iter();
    let id = iter
        .next()
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| CliError::usage(format!("{command} requires an <id>")))?;
    let mut json = false;
    let mut wait = false;
    let mut data_dir = None;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--json" => json = true,
            "--wait" => wait = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok((id, json, wait, data_dir))
}

/// A required leading `<id>` positional, followed by `--json`/`--data-dir`
/// only (no `--wait`; e.g. `models select <id>`/`models remove <id>`).
fn parse_id_json_data_dir(
    args: &[String],
    command: &str,
) -> Result<(String, bool, Option<PathBuf>), CliError> {
    let (id, json, wait, data_dir) = parse_id_json_wait_data_dir(args, command)?;
    if wait {
        return Err(CliError::usage(format!("{command} does not accept --wait")));
    }
    Ok((id, json, data_dir))
}

/// A required leading `<operation_id>` positional plus `--data-dir` only
/// (`models cancel <operation_id>`).
fn parse_operation_id_data_dir(args: &[String]) -> Result<(String, Option<PathBuf>), CliError> {
    let mut iter = args.iter();
    let operation_id = iter
        .next()
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| CliError::usage("models cancel requires an <operation_id>"))?;
    let mut data_dir = None;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok((operation_id, data_dir))
}

/// `(path, model, quant, wait, json, data_dir)` -- see [`parse_import_flags`].
type ImportFlags = (PathBuf, String, Option<String>, bool, bool, Option<PathBuf>);

/// `models import <path> --model <id> [--quant <q>] [--wait] [--json]
/// [--data-dir <path>]`. The API's import endpoint (`src/import.rs`) needs
/// the target catalog model id before it will accept the file, so unlike
/// the other model subcommands this one has a required `--model` flag in
/// addition to its `<path>` positional.
fn parse_import_flags(args: &[String]) -> Result<ImportFlags, CliError> {
    let mut iter = args.iter();
    let path = iter
        .next()
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| CliError::usage("models import requires a <path>"))?;
    let mut model = None;
    let mut quant = None;
    let mut json = false;
    let mut wait = false;
    let mut data_dir = None;
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--model" => model = Some(next_value(&mut iter, flag)?),
            "--quant" => quant = Some(next_value(&mut iter, flag)?),
            "--json" => json = true,
            "--wait" => wait = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    let model = model.ok_or_else(|| CliError::usage("models import requires --model <id>"))?;
    Ok((PathBuf::from(path), model, quant, wait, json, data_dir))
}

/// `--from`/`--json`/`--wait`/`--data-dir`, no required positional (`models
/// import-user`; `--from` defaults server-side to the invoking user's own
/// per-user data folder when omitted).
type ImportUserFlags = (Option<PathBuf>, bool, bool, Option<PathBuf>);

fn parse_import_user_flags(args: &[String]) -> Result<ImportUserFlags, CliError> {
    let mut from = None;
    let mut json = false;
    let mut wait = false;
    let mut data_dir = None;
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--from" => from = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            "--json" => json = true,
            "--wait" => wait = true,
            "--data-dir" => data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?)),
            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
        }
    }
    Ok((from, wait, json, data_dir))
}

fn parse_no_flags(args: &[String], command: &str) -> Result<(), CliError> {
    if let Some(first) = args.first() {
        return Err(CliError::usage(format!(
            "{command} takes no arguments, got '{first}'"
        )));
    }
    Ok(())
}

/// Parses the full argument vector (already stripped of argv[0]). Backward
/// compatible: no command at all, or the first token itself looking like a
/// flag (`--...`), means "run" with those flags -- matching the previous
/// (pre-CLI) default-run behavior.
pub fn parse(args: &[String]) -> Result<Command, CliError> {
    let Some(first) = args.first() else {
        return Ok(Command::Run(RunFlags::default()));
    };
    if matches!(first.as_str(), "--help" | "-h" | "help") {
        return Ok(Command::Help);
    }
    if first.starts_with("--") {
        return Ok(Command::Run(parse_run_flags(args)?));
    }
    match first.as_str() {
        "run" => Ok(Command::Run(parse_run_flags(&args[1..])?)),
        "start" => Ok(Command::Start(parse_run_flags(&args[1..])?)),
        "stop" => Ok(Command::Stop {
            data_dir: parse_data_dir_only(&args[1..])?,
        }),
        "restart" => Ok(Command::Restart(parse_run_flags(&args[1..])?)),
        "status" => {
            let (json, data_dir) = parse_status_flags(&args[1..])?;
            Ok(Command::Status { json, data_dir })
        }
        "autostart" => {
            let sub = args
                .get(1)
                .ok_or_else(|| CliError::usage("autostart requires enable|disable|status"))?;
            match sub.as_str() {
                "enable" => Ok(Command::Autostart {
                    action: AutostartAction::Enable,
                    flags: parse_run_flags(&args[2..])?,
                }),
                "disable" => {
                    parse_no_flags(&args[2..], "autostart disable")?;
                    Ok(Command::Autostart {
                        action: AutostartAction::Disable,
                        flags: RunFlags::default(),
                    })
                }
                "status" => {
                    parse_no_flags(&args[2..], "autostart status")?;
                    Ok(Command::Autostart {
                        action: AutostartAction::Status,
                        flags: RunFlags::default(),
                    })
                }
                other => Err(CliError::usage(format!(
                    "unknown autostart subcommand: {other}"
                ))),
            }
        }
        // `service`, plus the pre-existing top-level `install`/`uninstall`
        // spellings kept working as aliases for `service install`/`service
        // uninstall`.
        "service" => {
            // Bare `service` is what older installs registered with the SCM; treat it as `service run`.
            let Some(sub) = args.get(1) else {
                return Ok(Command::Service(ServiceAction::Run));
            };
            match sub.as_str() {
                "install" => {
                    parse_no_flags(&args[2..], "service install")?;
                    Ok(Command::Service(ServiceAction::Install))
                }
                "uninstall" => {
                    parse_no_flags(&args[2..], "service uninstall")?;
                    Ok(Command::Service(ServiceAction::Uninstall))
                }
                "run" => {
                    parse_no_flags(&args[2..], "service run")?;
                    Ok(Command::Service(ServiceAction::Run))
                }
                other => Err(CliError::usage(format!(
                    "unknown service subcommand: {other}"
                ))),
            }
        }
        "install" => {
            parse_no_flags(&args[1..], "install")?;
            Ok(Command::Service(ServiceAction::Install))
        }
        "uninstall" => {
            parse_no_flags(&args[1..], "uninstall")?;
            Ok(Command::Service(ServiceAction::Uninstall))
        }
        "health" => {
            let (json, data_dir) = parse_status_flags(&args[1..])?;
            Ok(Command::Health { json, data_dir })
        }
        "models" => {
            let sub = args.get(1).ok_or_else(|| {
                CliError::usage(
                    "models requires a subcommand: list|recommended|selected|download|install|import|import-user|verify|cancel|default|select|unload|remove|refresh",
                )
            })?;
            let rest = &args[2..];
            match sub.as_str() {
                "list" => {
                    let (json, data_dir) = parse_status_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::List { json, data_dir }))
                }
                "recommended" => {
                    let (json, data_dir) = parse_status_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::Recommended {
                        json,
                        data_dir,
                    }))
                }
                "selected" => {
                    let (json, data_dir) = parse_status_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::Selected { json, data_dir }))
                }
                "unload" => {
                    let (json, data_dir) = parse_status_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::Unload { json, data_dir }))
                }
                "refresh" => {
                    let (json, wait, data_dir) = parse_json_wait_data_dir(rest)?;
                    Ok(Command::Models(ModelsCommand::Refresh {
                        wait,
                        json,
                        data_dir,
                    }))
                }
                "download" | "install" => {
                    let (id, json, wait, data_dir) =
                        parse_id_json_wait_data_dir(rest, "models download")?;
                    Ok(Command::Models(ModelsCommand::Install {
                        id,
                        wait,
                        json,
                        data_dir,
                    }))
                }
                "verify" => {
                    let (id, json, wait, data_dir) =
                        parse_id_json_wait_data_dir(rest, "models verify")?;
                    Ok(Command::Models(ModelsCommand::Verify {
                        id,
                        wait,
                        json,
                        data_dir,
                    }))
                }
                "default" | "select" => {
                    let (id, json, data_dir) = parse_id_json_data_dir(rest, "models default")?;
                    Ok(Command::Models(ModelsCommand::Select {
                        id,
                        json,
                        data_dir,
                    }))
                }
                "remove" => {
                    let (id, json, data_dir) = parse_id_json_data_dir(rest, "models remove")?;
                    Ok(Command::Models(ModelsCommand::Remove {
                        id,
                        json,
                        data_dir,
                    }))
                }
                "cancel" => {
                    let (operation_id, data_dir) = parse_operation_id_data_dir(rest)?;
                    Ok(Command::Models(ModelsCommand::Cancel {
                        operation_id,
                        data_dir,
                    }))
                }
                "import" => {
                    let (path, model, quant, wait, json, data_dir) = parse_import_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::Import {
                        path,
                        model,
                        quant,
                        wait,
                        json,
                        data_dir,
                    }))
                }
                "import-user" => {
                    let (from, wait, json, data_dir) = parse_import_user_flags(rest)?;
                    Ok(Command::Models(ModelsCommand::ImportUser {
                        from,
                        wait,
                        json,
                        data_dir,
                    }))
                }
                other => Err(CliError::usage(format!(
                    "unknown models subcommand: {other}"
                ))),
            }
        }
        "update" => {
            let sub = args
                .get(1)
                .ok_or_else(|| CliError::usage("update requires a subcommand: check|install"))?;
            let rest = &args[2..];
            match sub.as_str() {
                "check" => {
                    let mut json = false;
                    for flag in rest {
                        match flag.as_str() {
                            "--json" => json = true,
                            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
                        }
                    }
                    Ok(Command::Update(UpdateCommand::Check { json }))
                }
                "install" => {
                    let mut json = false;
                    let mut yes = false;
                    let mut data_dir = None;
                    let mut ready_timeout_seconds = 600;
                    let mut iter = rest.iter();
                    while let Some(flag) = iter.next() {
                        match flag.as_str() {
                            "--json" => json = true,
                            "--yes" => yes = true,
                            "--ready-timeout-seconds" => {
                                ready_timeout_seconds =
                                    parse_positive_u64(flag, &next_value(&mut iter, flag)?)?;
                            }
                            "--data-dir" => {
                                data_dir = Some(PathBuf::from(next_value(&mut iter, flag)?))
                            }
                            other => return Err(CliError::usage(format!("unknown flag: {other}"))),
                        }
                    }
                    Ok(Command::Update(UpdateCommand::Install {
                        yes,
                        json,
                        data_dir,
                        ready_timeout_seconds,
                    }))
                }
                other => Err(CliError::usage(format!(
                    "unknown update subcommand: {other}"
                ))),
            }
        }
        other => Err(CliError::usage(format!("unknown command: {other}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn no_command_defaults_to_run_with_no_flags() {
        assert_eq!(parse(&[]).unwrap(), Command::Run(RunFlags::default()));
    }

    #[test]
    fn backward_compatible_bare_flags_mean_run() {
        let cmd = parse(&args(&["--queue-max-waiting", "5"])).unwrap();
        match cmd {
            Command::Run(flags) => assert_eq!(flags.limits.queue_max_waiting, Some(5)),
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn parses_network_flag_for_each_valid_mode() {
        for (raw, expected) in [
            ("local", NetworkMode::Local),
            ("lan", NetworkMode::Lan),
            ("tailscale", NetworkMode::Tailscale),
        ] {
            let cmd = parse(&args(&["run", "--network", raw])).unwrap();
            match cmd {
                Command::Run(flags) => assert_eq!(flags.network, Some(expected)),
                _ => panic!("expected Run"),
            }
        }
    }

    #[test]
    fn rejects_an_invalid_network_flag_value() {
        let error = parse(&args(&["run", "--network", "public"])).unwrap_err();
        assert_eq!(error.exit_code, 2);
        assert!(error.message.contains("--network"));
    }

    #[test]
    fn explicit_run_parses_port_host_data_dir() {
        let cmd = parse(&args(&[
            "run",
            "--port",
            "9999",
            "--host",
            "0.0.0.0",
            "--data-dir",
            "C:\\data",
        ]))
        .unwrap();
        match cmd {
            Command::Run(flags) => {
                assert_eq!(flags.port, Some(9999));
                assert_eq!(flags.host.as_deref(), Some("0.0.0.0"));
                assert_eq!(flags.data_dir, Some(PathBuf::from("C:\\data")));
            }
            _ => panic!("expected Run"),
        }
    }

    #[test]
    fn start_parses_like_run() {
        let cmd = parse(&args(&["start", "--port", "1234"])).unwrap();
        match cmd {
            Command::Start(flags) => assert_eq!(flags.port, Some(1234)),
            _ => panic!("expected Start"),
        }
    }

    #[test]
    fn stop_accepts_only_data_dir() {
        assert_eq!(
            parse(&args(&["stop"])).unwrap(),
            Command::Stop { data_dir: None }
        );
        assert_eq!(
            parse(&args(&["stop", "--data-dir", "C:\\d"])).unwrap(),
            Command::Stop {
                data_dir: Some(PathBuf::from("C:\\d"))
            }
        );
        assert!(parse(&args(&["stop", "--port", "1"])).is_err());
    }

    #[test]
    fn restart_parses_flags() {
        let cmd = parse(&args(&["restart", "--port", "1"])).unwrap();
        match cmd {
            Command::Restart(flags) => assert_eq!(flags.port, Some(1)),
            _ => panic!("expected Restart"),
        }
    }

    // Regression: `start`/`restart` spawn a detached child via
    // `RunFlags::arguments`, and it must carry every explicitly-given
    // `--cors-origin` (repeatable) through to that child -- a dropped origin
    // would silently disable a browser client's access after a restart.
    #[test]
    fn models_dir_is_parsed_checked_and_passed_on() {
        let flags = parse_run_flags(&args(&["--models-dir", "ollama"])).unwrap();
        assert_eq!(flags.models_dir.as_deref(), Some("ollama"));
        assert_eq!(
            flags.arguments(Path::new("C:\\data")),
            args(&["--data-dir", "C:\\data", "--models-dir", "ollama"])
        );
        assert!(parse_run_flags(&args(&["--models-dir", "models"])).is_err());
    }

    #[test]
    fn arguments_carries_repeated_cors_origins() {
        let flags = RunFlags {
            cors_origins: vec![
                "https://a.example".to_owned(),
                "https://b.example".to_owned(),
            ],
            ..Default::default()
        };
        let built = flags.arguments(Path::new("C:\\data"));
        assert_eq!(
            built,
            args(&[
                "--data-dir",
                "C:\\data",
                "--cors-origin",
                "https://a.example",
                "--cors-origin",
                "https://b.example",
            ])
        );
    }

    #[test]
    fn arguments_omits_cors_origin_when_not_given() {
        let built = RunFlags::default().arguments(Path::new("C:\\data"));
        assert!(!built.iter().any(|a| a == "--cors-origin"));
    }

    #[test]
    fn arguments_carries_network_mode_when_given() {
        let flags = RunFlags {
            network: Some(NetworkMode::Lan),
            ..Default::default()
        };
        let built = flags.arguments(Path::new("C:\\data"));
        assert_eq!(built, args(&["--data-dir", "C:\\data", "--network", "lan"]));
    }

    #[test]
    fn status_defaults_to_non_json_and_accepts_json_flag() {
        assert_eq!(
            parse(&args(&["status"])).unwrap(),
            Command::Status {
                json: false,
                data_dir: None
            }
        );
        assert_eq!(
            parse(&args(&["status", "--json"])).unwrap(),
            Command::Status {
                json: true,
                data_dir: None
            }
        );
        assert_eq!(
            parse(&args(&["status", "--json", "--data-dir", "C:\\d"])).unwrap(),
            Command::Status {
                json: true,
                data_dir: Some(PathBuf::from("C:\\d"))
            }
        );
    }

    #[test]
    fn autostart_subcommands() {
        assert_eq!(
            parse(&args(&["autostart", "status"])).unwrap(),
            Command::Autostart {
                action: AutostartAction::Status,
                flags: RunFlags::default()
            }
        );
        assert_eq!(
            parse(&args(&["autostart", "disable"])).unwrap(),
            Command::Autostart {
                action: AutostartAction::Disable,
                flags: RunFlags::default()
            }
        );
        let cmd = parse(&args(&["autostart", "enable", "--port", "8080"])).unwrap();
        match cmd {
            Command::Autostart {
                action: AutostartAction::Enable,
                flags,
            } => assert_eq!(flags.port, Some(8080)),
            _ => panic!("expected Autostart Enable"),
        }
        assert!(parse(&args(&["autostart"])).is_err());
        assert!(parse(&args(&["autostart", "bogus"])).is_err());
    }

    #[test]
    fn service_subcommands_and_legacy_aliases() {
        assert_eq!(
            parse(&args(&["service", "install"])).unwrap(),
            Command::Service(ServiceAction::Install)
        );
        assert_eq!(
            parse(&args(&["service", "uninstall"])).unwrap(),
            Command::Service(ServiceAction::Uninstall)
        );
        assert_eq!(
            parse(&args(&["service", "run"])).unwrap(),
            Command::Service(ServiceAction::Run)
        );
        assert_eq!(
            parse(&args(&["install"])).unwrap(),
            Command::Service(ServiceAction::Install)
        );
        assert_eq!(
            parse(&args(&["uninstall"])).unwrap(),
            Command::Service(ServiceAction::Uninstall)
        );
        assert_eq!(
            parse(&args(&["service"])).unwrap(),
            Command::Service(ServiceAction::Run)
        );
        assert!(parse(&args(&["service", "bogus"])).is_err());
    }

    #[test]
    fn unknown_command_is_exit_code_2() {
        let error = parse(&args(&["bogus"])).unwrap_err();
        assert_eq!(error.exit_code, 2);
    }

    #[test]
    fn unknown_flag_is_exit_code_2() {
        let error = parse(&args(&["run", "--bogus"])).unwrap_err();
        assert_eq!(error.exit_code, 2);
    }

    #[test]
    fn help_flag_is_recognized() {
        assert_eq!(parse(&args(&["--help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["help"])).unwrap(), Command::Help);
        assert_eq!(parse(&args(&["-h"])).unwrap(), Command::Help);
    }

    #[test]
    fn rejects_zero_and_too_large_port() {
        assert!(parse(&args(&["run", "--port", "0"])).is_err());
        assert!(parse(&args(&["run", "--port", "70000"])).is_err());
    }

    #[test]
    fn rejects_missing_flag_value() {
        assert!(parse(&args(&["run", "--port"])).is_err());
    }

    #[test]
    fn health_defaults_to_non_json_and_accepts_json_and_data_dir() {
        assert_eq!(
            parse(&args(&["health"])).unwrap(),
            Command::Health {
                json: false,
                data_dir: None
            }
        );
        assert_eq!(
            parse(&args(&["health", "--json", "--data-dir", "C:\\d"])).unwrap(),
            Command::Health {
                json: true,
                data_dir: Some(PathBuf::from("C:\\d"))
            }
        );
        assert!(parse(&args(&["health", "--bogus"])).is_err());
    }

    #[test]
    fn models_requires_subcommand() {
        let error = parse(&args(&["models"])).unwrap_err();
        assert_eq!(error.exit_code, 2);
        let error = parse(&args(&["models", "bogus"])).unwrap_err();
        assert_eq!(error.exit_code, 2);
    }

    #[test]
    fn models_list_recommended_selected_unload_parse_json_and_data_dir() {
        for sub in ["list", "recommended", "selected", "unload"] {
            let cmd = parse(&args(&["models", sub])).unwrap();
            let (json, data_dir) = match &cmd {
                Command::Models(ModelsCommand::List { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Recommended { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Selected { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Unload { json, data_dir }) => (*json, data_dir),
                _ => panic!("unexpected command for {sub}"),
            };
            assert!(!json);
            assert_eq!(data_dir, &None);

            let cmd = parse(&args(&["models", sub, "--json", "--data-dir", "C:\\d"])).unwrap();
            let (json, data_dir) = match &cmd {
                Command::Models(ModelsCommand::List { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Recommended { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Selected { json, data_dir }) => (*json, data_dir),
                Command::Models(ModelsCommand::Unload { json, data_dir }) => (*json, data_dir),
                _ => panic!("unexpected command for {sub}"),
            };
            assert!(json);
            assert_eq!(data_dir, &Some(PathBuf::from("C:\\d")));

            assert!(parse(&args(&["models", sub, "--bogus"])).is_err());
        }
    }

    #[test]
    fn models_refresh_parses_wait_json_data_dir() {
        assert_eq!(
            parse(&args(&["models", "refresh"])).unwrap(),
            Command::Models(ModelsCommand::Refresh {
                wait: false,
                json: false,
                data_dir: None
            })
        );
        assert_eq!(
            parse(&args(&["models", "refresh", "--wait", "--json"])).unwrap(),
            Command::Models(ModelsCommand::Refresh {
                wait: true,
                json: true,
                data_dir: None
            })
        );
    }

    #[test]
    fn models_install_requires_id_and_parses_wait_json_data_dir() {
        assert!(parse(&args(&["models", "install"])).is_err());
        assert!(parse(&args(&["models", "install", "--wait"])).is_err());
        assert_eq!(
            parse(&args(&["models", "install", "tiny-en"])).unwrap(),
            Command::Models(ModelsCommand::Install {
                id: "tiny-en".to_owned(),
                wait: false,
                json: false,
                data_dir: None
            })
        );
        assert_eq!(
            parse(&args(&[
                "models",
                "install",
                "tiny-en",
                "--wait",
                "--json",
                "--data-dir",
                "C:\\d"
            ]))
            .unwrap(),
            Command::Models(ModelsCommand::Install {
                id: "tiny-en".to_owned(),
                wait: true,
                json: true,
                data_dir: Some(PathBuf::from("C:\\d"))
            })
        );
    }

    #[test]
    fn models_download_is_an_alias_of_install() {
        assert_eq!(
            parse(&args(&["models", "download", "tiny-en", "--wait"])).unwrap(),
            parse(&args(&["models", "install", "tiny-en", "--wait"])).unwrap()
        );
    }

    #[test]
    fn models_default_is_an_alias_of_select() {
        assert_eq!(
            parse(&args(&["models", "default", "tiny-en", "--json"])).unwrap(),
            parse(&args(&["models", "select", "tiny-en", "--json"])).unwrap()
        );
    }

    #[test]
    fn models_verify_requires_id_and_parses_wait_json_data_dir() {
        assert!(parse(&args(&["models", "verify"])).is_err());
        assert_eq!(
            parse(&args(&["models", "verify", "tiny-en", "--wait"])).unwrap(),
            Command::Models(ModelsCommand::Verify {
                id: "tiny-en".to_owned(),
                wait: true,
                json: false,
                data_dir: None
            })
        );
    }

    #[test]
    fn models_select_and_remove_require_id_and_reject_wait() {
        assert!(parse(&args(&["models", "select"])).is_err());
        assert!(parse(&args(&["models", "select", "tiny-en", "--wait"])).is_err());
        assert_eq!(
            parse(&args(&["models", "select", "tiny-en", "--json"])).unwrap(),
            Command::Models(ModelsCommand::Select {
                id: "tiny-en".to_owned(),
                json: true,
                data_dir: None
            })
        );
        assert!(parse(&args(&["models", "remove"])).is_err());
        assert!(parse(&args(&["models", "remove", "tiny-en", "--wait"])).is_err());
        assert_eq!(
            parse(&args(&["models", "remove", "tiny-en"])).unwrap(),
            Command::Models(ModelsCommand::Remove {
                id: "tiny-en".to_owned(),
                json: false,
                data_dir: None
            })
        );
    }

    #[test]
    fn models_cancel_requires_operation_id_and_has_no_json_or_wait() {
        assert!(parse(&args(&["models", "cancel"])).is_err());
        assert!(parse(&args(&["models", "cancel", "op-1", "--json"])).is_err());
        assert!(parse(&args(&["models", "cancel", "op-1", "--wait"])).is_err());
        assert_eq!(
            parse(&args(&["models", "cancel", "op-1"])).unwrap(),
            Command::Models(ModelsCommand::Cancel {
                operation_id: "op-1".to_owned(),
                data_dir: None
            })
        );
        assert_eq!(
            parse(&args(&["models", "cancel", "op-1", "--data-dir", "C:\\d"])).unwrap(),
            Command::Models(ModelsCommand::Cancel {
                operation_id: "op-1".to_owned(),
                data_dir: Some(PathBuf::from("C:\\d"))
            })
        );
    }

    #[test]
    fn update_check_parses_json_flag() {
        assert_eq!(
            parse(&args(&["update", "check"])).unwrap(),
            Command::Update(UpdateCommand::Check { json: false })
        );
        assert_eq!(
            parse(&args(&["update", "check", "--json"])).unwrap(),
            Command::Update(UpdateCommand::Check { json: true })
        );
        assert!(parse(&args(&["update", "check", "--bogus"])).is_err());
    }

    #[test]
    fn update_install_parses_yes_json_data_dir() {
        assert_eq!(
            parse(&args(&["update", "install"])).unwrap(),
            Command::Update(UpdateCommand::Install {
                yes: false,
                json: false,
                data_dir: None,
                ready_timeout_seconds: 600,
            })
        );
        assert_eq!(
            parse(&args(&[
                "update",
                "install",
                "--yes",
                "--json",
                "--data-dir",
                "C:\\d"
            ]))
            .unwrap(),
            Command::Update(UpdateCommand::Install {
                yes: true,
                json: true,
                data_dir: Some(PathBuf::from("C:\\d")),
                ready_timeout_seconds: 600,
            })
        );
    }

    #[test]
    fn update_requires_subcommand() {
        assert!(parse(&args(&["update"])).is_err());
        assert!(parse(&args(&["update", "bogus"])).is_err());
    }

    #[test]
    fn models_import_requires_path_and_model_flag() {
        assert!(parse(&args(&["models", "import"])).is_err());
        assert!(parse(&args(&["models", "import", "C:\\m.gguf"])).is_err());
        assert_eq!(
            parse(&args(&[
                "models",
                "import",
                "C:\\m.gguf",
                "--model",
                "tiny-en"
            ]))
            .unwrap(),
            Command::Models(ModelsCommand::Import {
                path: PathBuf::from("C:\\m.gguf"),
                model: "tiny-en".to_owned(),
                quant: None,
                wait: false,
                json: false,
                data_dir: None
            })
        );
        assert_eq!(
            parse(&args(&[
                "models",
                "import",
                "C:\\m.gguf",
                "--model",
                "tiny-en",
                "--quant",
                "q5_1",
                "--wait",
                "--json",
                "--data-dir",
                "C:\\d"
            ]))
            .unwrap(),
            Command::Models(ModelsCommand::Import {
                path: PathBuf::from("C:\\m.gguf"),
                model: "tiny-en".to_owned(),
                quant: Some("q5_1".to_owned()),
                wait: true,
                json: true,
                data_dir: Some(PathBuf::from("C:\\d"))
            })
        );
    }

    #[test]
    fn models_import_user_defaults_from_to_none_and_parses_flags() {
        assert_eq!(
            parse(&args(&["models", "import-user"])).unwrap(),
            Command::Models(ModelsCommand::ImportUser {
                from: None,
                wait: false,
                json: false,
                data_dir: None,
            })
        );
        assert_eq!(
            parse(&args(&[
                "models",
                "import-user",
                "--from",
                "C:\\source",
                "--wait",
                "--json",
                "--data-dir",
                "C:\\d"
            ]))
            .unwrap(),
            Command::Models(ModelsCommand::ImportUser {
                from: Some(PathBuf::from("C:\\source")),
                wait: true,
                json: true,
                data_dir: Some(PathBuf::from("C:\\d")),
            })
        );
        assert!(parse(&args(&["models", "import-user", "--bogus"])).is_err());
    }
}
