//! On-demand diagnostics for the local agent, masil server, and saved configuration.

use crate::{detection::Engine, managed::endpoints, native_ui, provider_support, providers};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::timeout;

const VERSION: u32 = 1;
const MANAGED_PANE_LIMIT: u64 = crate::managed::MAX_INVENTORY_PANES as u64;
const AGENT_PANE_LIMIT: u64 = crate::managed::MAX_AGENT_PANES as u64;
const ENDPOINT_LIMIT: u64 = 8;
const NATIVE_RESPONSE_LIMIT: u64 = 64 * 1024;
const COMMAND_DEADLINE_SECONDS: u64 = 3;
const VERSION_DEADLINE: Duration = Duration::from_secs(2);
const PROCESS_OUTPUT_LIMIT: usize = 64 * 1024;
const SETTINGS_LIMIT: u64 = 64 * 1024;
const MAX_OVERRIDE_FILES: usize = 128;
const MAX_SNAPSHOTS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Serialize)]
struct Check {
    id: &'static str,
    status: Status,
    summary: String,
    detail: Value,
}

#[derive(Debug, Default, Eq, PartialEq, Serialize)]
struct Summary {
    ok: usize,
    warn: usize,
    fail: usize,
    skip: usize,
}

#[derive(Debug, Serialize)]
struct Report {
    stage: &'static str,
    version: u32,
    generated_at_ms: u64,
    summary: Summary,
    checks: Vec<Check>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bundle: Option<String>,
}

#[derive(Debug)]
struct Options {
    socket: Option<PathBuf>,
    /// The socket came from `TMUX`, which a stock tmux pane also sets.
    socket_from_tmux: bool,
    versions: bool,
    bundle: Option<PathBuf>,
}

#[derive(Debug)]
struct ServerInfo {
    boot_id: String,
    generation: String,
    core_version: String,
    pid: u32,
    sessions: usize,
    windows: usize,
    panes: usize,
    clients: usize,
}

#[derive(Debug, PartialEq)]
struct ServerProcess {
    rss_kib: u64,
    cpu_percent: f64,
    elapsed: String,
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    if args == ["--help"] || args == ["help"] {
        println!("usage: masil-agent doctor [--socket MASIL_SOCKET] [--versions] [--bundle DIR]");
        return Ok(0);
    }
    let options = parse_options(args)?;
    let bundle = options.bundle.as_deref().map(prepare_bundle).transpose()?;
    let homes = home_prefixes();
    let secrets = secret_values();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let checks = runtime.block_on(diagnose(&options));
    let failed = checks.iter().any(|check| check.status == Status::Fail);
    let mut report = Report {
        stage: "diagnosed",
        version: VERSION,
        generated_at_ms: now_ms(),
        summary: count_summary(&checks),
        checks,
        bundle: bundle.as_deref().map(|path| redact_home_path(path, &homes)),
    };
    sanitize_report(&mut report, &homes, &secrets);
    let mut output = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
    output.push('\n');
    if let Some(directory) = bundle {
        write_bundle(&directory, output.as_bytes())?;
    }
    print!("{output}");
    Ok(i32::from(failed))
}

fn parse_options(args: &[String]) -> Result<Options, String> {
    let mut socket = None;
    let mut versions = false;
    let mut bundle = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--socket" if socket.is_none() => {
                let value = args
                    .get(index + 1)
                    .ok_or("doctor --socket requires a path")?;
                if value.is_empty() || value.len() > 4096 {
                    return Err("invalid doctor socket path".into());
                }
                socket = Some(PathBuf::from(value));
                index += 2;
            }
            "--versions" if !versions => {
                versions = true;
                index += 1;
            }
            "--bundle" if bundle.is_none() => {
                let value = args
                    .get(index + 1)
                    .ok_or("doctor --bundle requires a directory")?;
                if value.is_empty() || value.len() > 4096 {
                    return Err("invalid doctor bundle directory".into());
                }
                bundle = Some(PathBuf::from(value));
                index += 2;
            }
            option => return Err(format!("unknown or repeated doctor option: {option}")),
        }
    }
    let mut socket_from_tmux = false;
    if socket.is_none() {
        let from_tmux = std::env::var("TMUX")
            .ok()
            .and_then(|value| value.rsplitn(3, ',').last().map(str::to_owned))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        socket_from_tmux = from_tmux.is_some();
        socket = from_tmux.or_else(|| {
            std::env::var_os("MASIL_AGENT_SOCKET")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        });
    }
    Ok(Options {
        socket_from_tmux,
        socket,
        versions,
        bundle,
    })
}

async fn diagnose(options: &Options) -> Vec<Check> {
    let mut checks = Vec::with_capacity(11);
    checks.push(binary_check());
    checks.push(platform_check());

    let (reachable, server) =
        server_check(options.socket.as_deref(), options.socket_from_tmux).await;
    checks.push(reachable);
    let terminals = match (options.socket.as_deref(), server.as_ref()) {
        (Some(socket), Some(_)) => Some(server_terminals(socket).await),
        _ => None,
    };
    checks.push(environment_check(
        &|name| std::env::var(name).ok(),
        options.socket.as_deref(),
        terminals,
    ));
    checks.push(identity_check(options.socket.as_deref(), server.as_ref()));

    let (resources, observer) = match (options.socket.as_deref(), server.as_ref()) {
        (Some(socket), Some(server)) => {
            let context = native_ui::Context {
                socket: socket.to_owned(),
                client: None,
            };
            let server_pid = server.pid.to_string();
            let observer = observer_query(context);
            let server_ps = native_ui::run_process(
                ps_program(),
                [
                    OsString::from("-o"),
                    OsString::from("rss=,pcpu=,etime="),
                    OsString::from("-p"),
                    OsString::from(server_pid),
                ],
                None,
            );
            let user_ps = agent_processes();
            let (observer, server_ps, user_ps) = tokio::join!(observer, server_ps, user_ps);
            (
                resources_check(socket, server.pid, server_ps, user_ps),
                observer_check(observer),
            )
        }
        _ => (
            server_skip("server resources require a socket"),
            server_skip("observer status requires a socket"),
        ),
    };
    checks.push(resources);
    let agent_panes = match (options.socket.as_deref(), server.as_ref()) {
        (Some(socket), Some(_)) => agent_pane_count(socket).await,
        _ => None,
    };
    checks.push(limits_check(server.as_ref(), agent_panes));
    checks.push(providers_check(options.versions).await);
    checks.push(detection_check());
    checks.push(endpoints_check());
    checks.push(settings_check());
    checks.push(observer);
    checks.push(sessions_check());
    let recorded = match (options.socket.as_deref(), server.as_ref()) {
        (Some(socket), Some(_)) => native_ui::Context {
            socket: socket.to_owned(),
            client: None,
        }
        .tmux(
            [
                OsString::from("show-options"),
                OsString::from("-gqv"),
                OsString::from("@masil-operation-store"),
            ],
            None,
        )
        .await
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned()),
        _ => None,
    };
    checks.push(operations_check(
        options.socket.as_deref().filter(|_| server.is_some()),
        recorded,
    ));
    checks.push(coordinator_check(
        options.socket.as_deref().filter(|_| server.is_some()),
    ));
    checks.push(callbacks_check());
    checks.push(sandbox_check());
    checks
}

fn sandbox_check() -> Check {
    let st = crate::sandbox::status();
    Check {
        id: "sandbox.backend",
        status: if st.available {
            Status::Ok
        } else {
            Status::Warn
        },
        summary: st.detail.clone(),
        detail: json!({
            "available": st.available,
            "backend": st.backend,
            "default_enabled": st.default_enabled,
            "default_profile": st.default_profile,
            "fail_closed": st.fail_closed,
        }),
    }
}

/// Integration callbacks refused in the last day because they did not come
/// from their pane's own provider process; a provider rarely shows a hook's
/// error output.
fn callbacks_check() -> Check {
    const DAY_MS: u64 = 24 * 60 * 60 * 1000;
    let id = "integration.callbacks";
    let path = crate::managed::state_base()
        .ok()
        .map(|base| base.join("masil/integration-refusals.log"));
    let text = path
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    let now = now_ms();
    let recent: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["at_ms"].as_u64().is_some_and(|at| at + DAY_MS >= now))
        .collect();
    if recent.is_empty() {
        return Check {
            id,
            status: Status::Ok,
            summary: "no integration callback was refused in the last day".into(),
            detail: json!({"refused": 0}),
        };
    }
    let mut counts = serde_json::Map::new();
    for entry in &recent {
        let key = format!(
            "{}: {}",
            entry["provider"].as_str().unwrap_or("?"),
            crate::managed::failure::human(entry["reason"].as_str().unwrap_or("?"))
        );
        let count = counts.get(&key).and_then(Value::as_u64).unwrap_or(0);
        counts.insert(key, json!(count + 1));
    }
    Check {
        id,
        status: Status::Warn,
        summary: format!(
            "{} integration callback(s) were refused in the last day because they did not come from their pane's provider process; for Codex, start it with masil or with --no-daemon",
            recent.len()
        ),
        detail: json!({"refused": recent.len(), "by_reason": counts}),
    }
}

/// The coordinator for the server, read without starting, stopping or
/// replacing anything.
fn coordinator_check(socket: Option<&Path>) -> Check {
    let id = "coordinator";
    let Some(socket) = socket else {
        return Check {
            id,
            status: Status::Skip,
            summary: "the coordinator is checked for a reachable server".into(),
            detail: json!({}),
        };
    };
    let report = match crate::coordinator::status(socket) {
        Ok(report) => report,
        Err(error) => {
            return Check {
                id,
                status: Status::Warn,
                summary: format!("the coordinator could not be checked: {error}"),
                detail: json!({}),
            };
        }
    };
    let state = report["state"].as_str().unwrap_or_default().to_owned();
    let (status, summary) = match state.as_str() {
        "running" => (Status::Ok, "the coordinator is running".to_owned()),
        "not_running" => (
            Status::Ok,
            "no coordinator runs and no feature needs one".to_owned(),
        ),
        "enabled_but_not_running" => (
            Status::Warn,
            coordinator_revival_message(socket),
        ),
        "stale" => (
            Status::Warn,
            "a coordinator from an earlier server boot, an older masil-agent, or an executable that changed still answers; the next mutating command or autosave replaces it".to_owned(),
        ),
        "unresponsive" => (
            Status::Warn,
            "a coordinator holds its lock but does not answer; the next mutating command restarts it".to_owned(),
        ),
        "socket_path_too_long" => (
            Status::Warn,
            "the coordinator socket path beside the server socket is too long for a Unix socket; use a shorter socket path".to_owned(),
        ),
        other => (Status::Warn, format!("unexpected coordinator state {other}")),
    };
    // A coordinator that runs another binary or reads other detection
    // manifests can judge a screen differently from this command.
    let running = &report["coordinator"];
    let own_exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .ok();
    let (status, summary) = if state != "running" {
        (status, summary)
    } else if running["action_bridge"]["state"].as_str() == Some("bridge_unavailable") {
        (
            Status::Warn,
            format!(
                "the selected core action ledger bridge remained unavailable after its native retry{}",
                running["action_bridge"]["detail"]
                    .as_str()
                    .map(|detail| format!(": {detail}"))
                    .unwrap_or_default()
            ),
        )
    } else if running["exe"]["path"].as_str().map(Path::new) != own_exe.as_deref() {
        (
            Status::Warn,
            format!(
                "the coordinator runs {}, not this masil-agent",
                running["exe"]["path"]
                    .as_str()
                    .unwrap_or("an unknown executable")
            ),
        )
    } else if running["detection_dir"].as_str().map(Path::new)
        != crate::detection::override_directory().as_deref()
    {
        (
            Status::Warn,
            "the coordinator reads detection overrides from another directory than this command (XDG_CONFIG_HOME differs from the server's)".to_owned(),
        )
    } else {
        (status, summary)
    };
    Check {
        id,
        status,
        summary,
        detail: report,
    }
}

fn coordinator_revival_message(socket: &Path) -> String {
    if crate::session::autosave_running(socket) {
        "a feature needs the coordinator but none runs; autosave is running for this socket and will revive it within 30 seconds".to_owned()
    } else if coordinator_boot_marked(socket) {
        "a feature needs the coordinator but none runs; autosave will start with the next server start or after `masil-agent session save`".to_owned()
    } else {
        "a feature needs the coordinator but none runs; run `masil-agent agent coordinator start`"
            .to_owned()
    }
}

fn coordinator_boot_marked(socket: &Path) -> bool {
    let Ok(socket) = socket.canonicalize() else {
        return false;
    };
    let Some(socket) = socket.to_str() else {
        return false;
    };
    crate::ui::settings::store::settings_path()
        .and_then(|path| crate::ui::settings::store::load(&path).ok())
        .and_then(|saved| saved.get_value("@masil-coordinator-boot"))
        .is_some_and(|value| crate::ui::settings::store::socket_marker_contains(&value, socket))
}

fn binary_check() -> Check {
    let result = (|| -> Result<Value, String> {
        let executable = std::env::current_exe()
            .map_err(|error| format!("locating executable: {error}"))?
            .canonicalize()
            .map_err(|error| format!("resolving executable: {error}"))?;
        let mut file =
            File::open(&executable).map_err(|error| format!("opening executable: {error}"))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let count = file
                .read(&mut buffer)
                .map_err(|error| format!("reading executable: {error}"))?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        let digest = hasher.finalize();
        let sha256 = digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "executable": executable.to_string_lossy(),
            "sha256": sha256,
        }))
    })();
    match result {
        Ok(detail) => Check {
            id: "agent.binary",
            status: Status::Ok,
            summary: "masil-agent binary identified".into(),
            detail,
        },
        Err(error) => Check {
            id: "agent.binary",
            status: Status::Fail,
            summary: "could not inspect the masil-agent binary".into(),
            detail: json!({"error": error}),
        },
    }
}

fn platform_check() -> Check {
    let release = kernel_release();
    let status = if release.is_ok() {
        Status::Ok
    } else {
        Status::Warn
    };
    Check {
        id: "platform",
        status,
        summary: if status == Status::Ok {
            "platform identified".into()
        } else {
            "kernel release is unavailable".into()
        },
        detail: json!({
            "os": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
            "kernel_release": release.as_deref().ok(),
            "error": release.err(),
        }),
    }
}

/// What the server knows of the terminals attached to it and its key
/// reporting options, which decide what a terminal's keys arrive as (R-12).
/// Inside a pane the environment names the pane, not the outer terminal.
async fn server_terminals(socket: &Path) -> Value {
    let context = native_ui::Context {
        socket: socket.to_owned(),
        client: None,
    };
    let keys = context.tmux(
        [
            OsString::from("display-message"),
            OsString::from("-p"),
            OsString::from("#{extended-keys}\t#{extended-keys-format}\t#{escape-time}"),
        ],
        None,
    );
    let clients = context.tmux(
        [
            OsString::from("list-clients"),
            OsString::from("-F"),
            OsString::from("#{client_termname}\t#{client_termtype}\t#{client_utf8}"),
        ],
        None,
    );
    let (keys, clients) = tokio::join!(keys, clients);
    let keys = match keys {
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut fields = text.trim_end().split('\t');
            json!({
                "extended_keys": fields.next(),
                "extended_keys_format": fields.next(),
                "escape_time_ms": fields.next().and_then(|value| value.parse::<u64>().ok()),
            })
        }
        Err(error) => json!({"error": error}),
    };
    let clients = match clients {
        Ok(output) => Value::Array(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .take(8)
                .map(|line| {
                    let mut fields = line.split('\t');
                    let mut field = || fields.next().map(|v| v.chars().take(128).collect::<String>());
                    json!({"termname": field(), "termtype": field(), "utf8": field().as_deref() == Some("1")})
                })
                .collect(),
        ),
        Err(error) => json!({"error": error}),
    };
    json!({"keys": keys, "clients": clients})
}

/// The terminal, locale and session path a report came from (R-12). SSH,
/// WSL and nesting are reported as present or not; their values (addresses,
/// sockets) stay out.
fn environment_check(
    var: &dyn Fn(&str) -> Option<String>,
    socket: Option<&Path>,
    terminals: Option<Value>,
) -> Check {
    let bounded = |name: &str| var(name).map(|value| value.chars().take(128).collect::<String>());
    // TMUX names the server whose pane doctor runs in; that pane's TERM and
    // TERM_PROGRAM are the server's, not the terminal around it.
    let pane_socket = var("TMUX").and_then(|value| value.split(',').next().map(PathBuf::from));
    let in_diagnosed_pane = pane_socket
        .as_deref()
        .zip(socket)
        .is_some_and(|(pane, socket)| {
            pane == socket
                || pane
                    .canonicalize()
                    .ok()
                    .zip(socket.canonicalize().ok())
                    .is_some_and(|(left, right)| left == right)
        });
    let wsl = var("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/version")
            .is_ok_and(|version| version.to_ascii_lowercase().contains("microsoft"));
    Check {
        id: "environment",
        status: Status::Ok,
        summary: "terminal and session environment recorded".into(),
        detail: json!({
            "term": bounded("TERM"),
            "term_program": bounded("TERM_PROGRAM"),
            "term_program_version": bounded("TERM_PROGRAM_VERSION"),
            "colorterm": bounded("COLORTERM"),
            "locale": {
                "LANG": bounded("LANG"),
                "LC_ALL": bounded("LC_ALL"),
                "LC_CTYPE": bounded("LC_CTYPE"),
            },
            "ssh": var("SSH_CONNECTION").is_some() || var("SSH_TTY").is_some(),
            "wsl": wsl,
            "source": if in_diagnosed_pane { "masil_pane" } else { "process" },
            "nested": {
                "tmux_or_masil": var("TMUX").is_some() && !in_diagnosed_pane,
                "screen": var("STY").is_some(),
            },
            "server": terminals,
        }),
    }
}

fn kernel_release() -> Result<String, String> {
    let mut name = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname initializes the supplied utsname on success.
    if unsafe { libc::uname(name.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    // SAFETY: the successful uname call initialized a NUL-terminated release field.
    let name = unsafe { name.assume_init() };
    // SAFETY: uname fields are fixed-size NUL-terminated C strings.
    let release = unsafe { CStr::from_ptr(name.release.as_ptr()) };
    release
        .to_str()
        .map(str::to_owned)
        .map_err(|_| "kernel release is not UTF-8".into())
}

async fn server_check(socket: Option<&Path>, from_tmux: bool) -> (Check, Option<ServerInfo>) {
    let Some(socket) = socket else {
        return (
            Check {
                id: "server.reachable",
                status: Status::Skip,
                summary: "no masil socket was resolved".into(),
                detail: json!({"socket": Value::Null}),
            },
            None,
        );
    };
    let context = native_ui::Context {
        socket: socket.to_owned(),
        client: None,
    };
    let script = b"display-message -p 'META\t#{masil_core_boot_id}\t#{masil_pty_generation}\t#{version}\t#{pid}'\nlist-sessions -F SESSION\nlist-windows -a -F WINDOW\nlist-panes -a -F PANE\nlist-clients -F CLIENT\n".to_vec();
    let output = context
        .tmux(
            [OsString::from("source-file"), OsString::from("-")],
            Some(script),
        )
        .await;
    let info = output.and_then(|output| parse_server_output(&output.stdout));
    match info {
        Ok(info) => {
            let detail = json!({
                "core_boot_id": info.boot_id,
                "core_version": info.core_version,
                "server_pid": info.pid,
                "socket": socket.to_string_lossy(),
                "sessions": info.sessions,
                "windows": info.windows,
                "panes": info.panes,
                "clients": info.clients,
            });
            (
                Check {
                    id: "server.reachable",
                    status: Status::Ok,
                    summary: "masil server answered display-message".into(),
                    detail,
                },
                Some(info),
            )
        }
        Err(error) => (unreachable_check(socket, &error, from_tmux), None),
    }
}

/// The failed `server.reachable` check. A protocol mismatch on a socket that
/// came from `TMUX` means the user is in a stock tmux pane, not a masil one.
fn unreachable_check(socket: &Path, error: &str, from_tmux: bool) -> Check {
    if from_tmux && error.contains("protocol version mismatch") {
        return Check {
            id: "server.reachable",
            status: Status::Warn,
            summary: "TMUX points at a server that is not masil; pass --socket".into(),
            detail: json!({"socket": socket.to_string_lossy(), "error": error}),
        };
    }
    Check {
        id: "server.reachable",
        status: Status::Fail,
        summary: "masil server did not answer".into(),
        detail: json!({"socket": socket.to_string_lossy(), "error": error}),
    }
}

fn parse_server_output(bytes: &[u8]) -> Result<ServerInfo, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "server response is not UTF-8")?;
    let mut boot_id = None;
    let mut generation = None;
    let mut core_version = None;
    let mut pid = None;
    let mut sessions = 0usize;
    let mut windows = 0usize;
    let mut panes = 0usize;
    let mut clients = 0usize;
    for line in text.lines().take(8192) {
        if let Some(value) = line.strip_prefix("META\t") {
            let fields = value.split('\t').collect::<Vec<_>>();
            if fields.len() != 4 {
                return Err("server metadata has an invalid shape".into());
            }
            boot_id = Some(fields[0].to_owned());
            generation = Some(fields[1].to_owned());
            core_version = Some(fields[2].to_owned());
            pid = Some(
                fields[3]
                    .parse::<u32>()
                    .map_err(|_| "server PID is invalid")?,
            );
        } else {
            match line {
                "SESSION" => sessions += 1,
                "WINDOW" => windows += 1,
                "PANE" => panes += 1,
                "CLIENT" => clients += 1,
                _ => {}
            }
        }
    }
    Ok(ServerInfo {
        boot_id: boot_id.ok_or("server response has no metadata")?,
        generation: generation.ok_or("server response has no PTY generation")?,
        core_version: core_version.ok_or("server response has no version")?,
        pid: pid.ok_or("server response has no PID")?,
        sessions,
        windows,
        panes,
        clients,
    })
}

fn identity_check(socket: Option<&Path>, server: Option<&ServerInfo>) -> Check {
    let Some(server) = server else {
        return Check {
            id: "server.identity",
            status: Status::Skip,
            summary: if socket.is_some() {
                "server identity requires a reachable server"
            } else {
                "server identity requires a socket"
            }
            .into(),
            detail: json!({}),
        };
    };
    let boot_valid = valid_uuid(&server.boot_id);
    let generation_valid = !server.generation.is_empty()
        && server.generation.bytes().all(|byte| byte.is_ascii_digit());
    let valid = boot_valid && generation_valid;
    Check {
        id: "server.identity",
        status: if valid { Status::Ok } else { Status::Warn },
        summary: if valid {
            "masil server identity formats are valid".into()
        } else {
            "restart the server with the current build".into()
        },
        detail: json!({
            "core_boot_id_present": !server.boot_id.is_empty(),
            "core_boot_id_valid": boot_valid,
            "pty_generation_present": !server.generation.is_empty(),
            "pty_generation_valid": generation_valid,
        }),
    }
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn resources_check(
    socket: &Path,
    pid: u32,
    server_ps: Result<native_ui::ProcessOutput, String>,
    user_ps: Result<String, String>,
) -> Check {
    let server_process = server_ps.and_then(|output| {
        let text = std::str::from_utf8(&output.stdout).map_err(|_| "ps output is not UTF-8")?;
        parse_server_ps(text)
    });
    let agents = user_ps.map(|text| parse_agent_ps(&text, &socket.to_string_lossy()));
    let status = if server_process.is_ok() && agents.is_ok() {
        Status::Ok
    } else {
        Status::Warn
    };
    let detail = json!({
        "server_pid": pid,
        "server_rss_mib": server_process.as_ref().ok().map(|value| mib(value.rss_kib)),
        "server_cpu_percent": server_process.as_ref().ok().map(|value| value.cpu_percent),
        "server_elapsed": server_process.as_ref().ok().map(|value| value.elapsed.as_str()),
        "agent_process_count": agents.as_ref().ok().map(|value| value.0),
        "agent_total_rss_mib": agents.as_ref().ok().map(|value| mib(value.1)),
        "server_ps_error": server_process.err(),
        "agent_ps_error": agents.err(),
    });
    Check {
        id: "server.resources",
        status,
        summary: if status == Status::Ok {
            "server and related agent process resources sampled".into()
        } else {
            "one or more ps samples were unavailable".into()
        },
        detail,
    }
}

fn parse_server_ps(text: &str) -> Result<ServerProcess, String> {
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .ok_or("ps returned no server sample")?;
    let fields = line.split_whitespace().collect::<Vec<_>>();
    if fields.len() != 3 {
        return Err("ps returned an invalid server sample".into());
    }
    let rss_kib = fields[0]
        .parse::<u64>()
        .map_err(|_| "ps returned invalid server RSS")?;
    let cpu_percent = fields[1]
        .parse::<f64>()
        .map_err(|_| "ps returned invalid server CPU")?;
    if !cpu_percent.is_finite() || cpu_percent < 0.0 || !valid_elapsed(fields[2]) {
        return Err("ps returned invalid server resource values".into());
    }
    Ok(ServerProcess {
        rss_kib,
        cpu_percent,
        elapsed: fields[2].to_owned(),
    })
}

fn valid_elapsed(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b':' | b'-'))
        && value.bytes().any(|byte| byte == b':')
}

/// `rss command` lines for this user's masil-agent processes. The full
/// argument list is fetched only for those PIDs: listing every process's
/// command line can exceed the 64 KiB native output limit.
async fn agent_processes() -> Result<String, String> {
    let uid = unsafe { libc::geteuid() }.to_string();
    let names = native_ui::run_process(
        ps_program(),
        [
            OsString::from("-U"),
            OsString::from(uid),
            OsString::from("-o"),
            OsString::from("pid=,ucomm="),
        ],
        None,
    )
    .await?;
    let names = String::from_utf8(names.stdout).map_err(|_| "ps output is not UTF-8")?;
    let pids = agent_pids(&names);
    if pids.is_empty() {
        return Ok(String::new());
    }
    let output = native_ui::run_process(
        ps_program(),
        [
            OsString::from("-o"),
            OsString::from("rss=,command="),
            OsString::from("-p"),
            OsString::from(pids.join(",")),
        ],
        None,
    )
    .await?;
    String::from_utf8(output.stdout).map_err(|_| "ps output is not UTF-8".into())
}

fn agent_pids(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?;
            (fields.next()? == "masil-agent" && pid.bytes().all(|b| b.is_ascii_digit()))
                .then(|| pid.to_owned())
        })
        .take(256)
        .collect()
}

/// Whether the value of `--socket`, `--core-native` or `--core` is exactly
/// `socket`.
fn names_socket(command: &str, socket: &str) -> bool {
    // `ps` joins arguments with spaces, so match by prefix and require the
    // value to end at whitespace or the end of the line.
    // The unmanaged sidebar passes the core socket as `--core-native`, and
    // `serve` as `--core`.
    [
        "--socket ",
        "--socket=",
        "--core-native ",
        "--core-native=",
        "--core ",
        "--core=",
    ]
    .iter()
    .any(|flag| {
        command.match_indices(flag).any(|(at, _)| {
            let before_ok = at == 0 || command[..at].ends_with(char::is_whitespace);
            let rest = &command[at + flag.len()..];
            before_ok
                && rest.starts_with(socket)
                && rest[socket.len()..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
        })
    })
}

fn parse_agent_ps(text: &str, socket: &str) -> (usize, u64) {
    let mut count = 0usize;
    let mut total_rss_kib = 0u64;
    for line in text.lines().take(4096) {
        let line = line.trim_start();
        let split = line.find(char::is_whitespace).unwrap_or(line.len());
        let (rss, command) = line.split_at(split);
        let command = command.trim_start();
        let role = command
            .split_whitespace()
            .any(|word| matches!(word, "ui" | "sidebar" | "serve"));
        if !command.contains("masil-agent") || !names_socket(command, socket) || !role {
            continue;
        }
        let Ok(rss) = rss.parse::<u64>() else {
            continue;
        };
        count += 1;
        total_rss_kib = total_rss_kib.saturating_add(rss);
    }
    (count, total_rss_kib)
}

fn mib(kib: u64) -> f64 {
    (kib as f64 / 1024.0 * 1000.0).round() / 1000.0
}

/// Agent panes on the server, counted as agent management counts them; none
/// when the read fails or takes longer than a command may.
async fn agent_pane_count(socket: &Path) -> Option<u64> {
    let manager = crate::managed::Manager::new(socket.to_owned(), None).ok()?;
    let agents = timeout(
        Duration::from_secs(COMMAND_DEADLINE_SECONDS),
        manager.native_identities(),
    )
    .await
    .ok()?
    .ok()?;
    Some(agents.len() as u64)
}

fn limits_check(server: Option<&ServerInfo>, agent_panes: Option<u64>) -> Check {
    let live_panes = server.map(|value| value.panes as u64);
    let too_many_panes = live_panes.is_some_and(|value| value > MANAGED_PANE_LIMIT);
    let too_many_agents = agent_panes.is_some_and(|value| value > AGENT_PANE_LIMIT);
    Check {
        id: "limits",
        status: if too_many_panes || too_many_agents {
            Status::Warn
        } else {
            Status::Ok
        },
        summary: if too_many_panes {
            "live pane count exceeds the pane limit agent management reads".into()
        } else if too_many_agents {
            "live agent pane count exceeds the managed agent limit".into()
        } else {
            "diagnostic limits are within their configured bounds".into()
        },
        detail: json!({
            "managed_panes_per_server": MANAGED_PANE_LIMIT,
            "agent_panes_per_server": AGENT_PANE_LIMIT,
            "configured_endpoints": ENDPOINT_LIMIT,
            "native_response_bytes": NATIVE_RESPONSE_LIMIT,
            "command_deadline_seconds": COMMAND_DEADLINE_SECONDS,
            "live_panes": live_panes,
            "live_agent_panes": agent_panes,
        }),
    }
}

async fn providers_check(include_versions: bool) -> Check {
    let engine = Engine::load().ok();
    let executables: Vec<_> = providers::all()
        .iter()
        .map(|provider| resolve_provider(provider.executables))
        .collect();
    let found_count = executables.iter().filter(|path| path.is_some()).count();
    // Concurrent, so --versions takes one 2 s deadline rather than one per provider.
    let versions = futures_util::future::join_all(executables.iter().map(|executable| async {
        match executable.as_deref() {
            Some(path) if include_versions => match provider_version(path).await {
                Ok(version) => (Some(version), None),
                Err(error) => (None, Some(error)),
            },
            _ => (None, None),
        }
    }))
    .await;
    let mut entries = Vec::with_capacity(providers::all().len());
    for ((provider, executable), (version, version_error)) in
        providers::all().iter().zip(&executables).zip(versions)
    {
        entries.push(provider_entry(
            provider,
            executable.as_deref(),
            version.as_deref(),
            version_error.as_deref(),
            include_versions,
            engine.as_ref(),
        ));
    }
    Check {
        id: "providers",
        status: if found_count == 0 {
            Status::Warn
        } else {
            Status::Ok
        },
        summary: if found_count == 0 {
            "no supported provider executable was found".into()
        } else {
            format!("found {found_count} supported provider executable(s)")
        },
        detail: json!({"versions_requested": include_versions, "providers": entries}),
    }
}

fn provider_entry(
    provider: &providers::Provider,
    executable: Option<&Path>,
    version: Option<&str>,
    version_error: Option<&str>,
    versions_requested: bool,
    engine: Option<&Engine>,
) -> Value {
    let declarations = crate::managed::provider_declarations(engine, provider.id);
    json!({
        "id": provider.id,
        "found": executable.is_some(),
        "executable": executable.map(|path| path.to_string_lossy()),
        "version": version,
        "version_error": version_error,
        "support": provider_support::report(
            provider.id,
            declarations,
            Some(provider_support::RuntimeProbe {
                found: executable.is_some(),
                versions_requested,
                version_output: version,
                version_error,
            }),
        ),
    })
}

fn resolve_provider(executables: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for executable in executables {
        if executable.contains('/') {
            continue;
        }
        for directory in std::env::split_paths(&path).take(256) {
            let candidate = directory.join(executable);
            let Ok(metadata) = fs::metadata(&candidate) else {
                continue;
            };
            if metadata.is_file() && metadata.mode() & 0o111 != 0 {
                return candidate.canonicalize().ok().or(Some(candidate));
            }
        }
    }
    None
}

async fn provider_version(executable: &Path) -> Result<String, String> {
    let mut child = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("version command could not start: {error}"))?;
    let stdout = child.stdout.take().ok_or("version command has no stdout")?;
    let stderr = child.stderr.take().ok_or("version command has no stderr")?;
    let operation = async {
        tokio::join!(
            read_process_output(stdout),
            read_process_output(stderr),
            child.wait()
        )
    };
    let (stdout, stderr, status) = match timeout(VERSION_DEADLINE, operation).await {
        Ok(result) => result,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err("version command timed out after 2 seconds".into());
        }
    };
    let stdout = stdout?;
    let stderr = stderr?;
    let status = status.map_err(|error| format!("version command wait failed: {error}"))?;
    if !status.success() {
        return Err(format!("version command exited with {status}"));
    }
    let bytes = if stdout.iter().any(|byte| !byte.is_ascii_whitespace()) {
        &stdout
    } else {
        &stderr
    };
    let text = String::from_utf8_lossy(bytes);
    let line = text.lines().next().unwrap_or_default();
    Ok(line.chars().take(200).collect())
}

async fn read_process_output<R>(reader: R) -> Result<Vec<u8>, String>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    reader
        .take((PROCESS_OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("reading version output: {error}"))?;
    if bytes.len() > PROCESS_OUTPUT_LIMIT {
        return Err("version output exceeds 65536 bytes".into());
    }
    Ok(bytes)
}

fn detection_check() -> Check {
    let override_files = detection_override_files();
    match Engine::load() {
        Ok(engine) if !engine.override_warnings().is_empty() => Check {
            id: "detection",
            status: Status::Warn,
            summary: "detection manifests loaded, but some override files are not read".into(),
            detail: json!({
                "override_files": override_files,
                "warnings": engine.override_warnings(),
            }),
        },
        Ok(_) => Check {
            id: "detection",
            status: Status::Ok,
            summary: "detection manifests loaded".into(),
            detail: json!({"override_files": override_files}),
        },
        Err(error) => Check {
            id: "detection",
            status: Status::Fail,
            summary: "detection manifests did not load".into(),
            detail: json!({"override_files": override_files, "error": error}),
        },
    }
}

fn detection_override_files() -> Vec<String> {
    let Some(directory) = config_base().map(|base| base.join("masil/agent-detection")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = entries
        .take(MAX_OVERRIDE_FILES)
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.len() <= 255 && name.ends_with(".toml"))
        .collect::<Vec<_>>();
    files.sort();
    files
}

fn endpoints_check() -> Check {
    match endpoints::load() {
        Ok(endpoints) => Check {
            id: "endpoints",
            status: Status::Ok,
            summary: "endpoint configuration loaded".into(),
            detail: json!({
                "configured": endpoints.len(),
                "enabled": endpoints.iter().filter(|endpoint| endpoint.enabled).count(),
            }),
        },
        Err(error) => Check {
            id: "endpoints",
            status: Status::Warn,
            summary: "endpoint configuration could not be read".into(),
            detail: json!({"configured": Value::Null, "enabled": Value::Null, "error": error}),
        },
    }
}

fn settings_check() -> Check {
    let Some(path) = config_base().map(|base| base.join("masil/settings.conf")) else {
        return Check {
            id: "settings",
            status: Status::Warn,
            summary: "settings path is unavailable".into(),
            detail: json!({"path": Value::Null, "exists": false, "size": Value::Null}),
        };
    };
    match inspect_settings(&path) {
        Ok((exists, size)) => Check {
            id: "settings",
            status: Status::Ok,
            summary: if exists {
                "settings file is readable".into()
            } else {
                "settings file is not present".into()
            },
            detail: json!({"path": path.to_string_lossy(), "exists": exists, "size": size}),
        },
        Err(error) => Check {
            id: "settings",
            status: Status::Warn,
            summary: "settings file could not be parsed".into(),
            detail: json!({
                "path": path.to_string_lossy(),
                "exists": fs::symlink_metadata(&path).is_ok(),
                "size": fs::symlink_metadata(&path).ok().map(|metadata| metadata.len()),
                "error": error,
            }),
        },
    }
}

fn inspect_settings(path: &Path) -> Result<(bool, Option<u64>), String> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((false, None)),
        Err(error) => return Err(format!("settings file: {error}")),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > SETTINGS_LIMIT {
        return Err("settings file is not a small regular file".into());
    }
    let mut text = String::new();
    file.take(SETTINGS_LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|_| "settings file is not UTF-8 text".to_string())?;
    Ok((true, Some(metadata.len())))
}

/// What the server says about its observer bridge: the live path from the
/// `#{masil_bridge_socket}` format, and the `MASIL_BRIDGE_SOCKET` global
/// environment value (the fallback for a core without the format).
struct ObserverProbe {
    format: Result<String, String>,
    environment: Result<String, String>,
}

async fn observer_query(context: native_ui::Context) -> ObserverProbe {
    let format = async {
        let output = context
            .tmux(
                [
                    OsString::from("display-message"),
                    OsString::from("-p"),
                    OsString::from("#{masil_bridge_socket}"),
                ],
                None,
            )
            .await?;
        String::from_utf8(output.stdout)
            .map_err(|_| "observer bridge path is not UTF-8".to_string())
    };
    let environment = async {
        let output = context
            .tmux(
                [
                    OsString::from("show-environment"),
                    OsString::from("-g"),
                    OsString::from("MASIL_BRIDGE_SOCKET"),
                ],
                None,
            )
            .await?;
        String::from_utf8(output.stdout)
            .map_err(|_| "observer environment is not UTF-8".to_string())
    };
    let (format, environment) = tokio::join!(format, environment);
    ObserverProbe {
        format,
        environment,
    }
}

fn observer_check(probe: ObserverProbe) -> Check {
    let live = probe
        .format
        .as_ref()
        .ok()
        .map(|text| text.trim_end_matches('\n'))
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .map(|value| (PathBuf::from(value), "format"));
    // `show-environment` fails when the variable is unset, so `None` means
    // unset and `Some("")` means set to the empty string.
    let environment = probe.environment.as_ref().ok().and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("MASIL_BRIDGE_SOCKET="))
            .map(str::to_owned)
    });
    let env_path = environment
        .as_deref()
        .filter(|value| !value.is_empty() && *value != "off" && value.len() <= 4096)
        .map(PathBuf::from);
    // The environment path stands in for the live one only when the format
    // query failed (a core without the format). An empty answer means the
    // server is not listening, whatever the environment says.
    let format_failed = probe.format.is_err();
    let (path, source) = match (live, env_path) {
        (Some((path, source)), _) => (path, source),
        (None, Some(path)) if format_failed => (path, "environment"),
        (None, Some(path)) => {
            let (exists, is_socket) = socket_facts(&path);
            return Check {
                id: "observer",
                status: Status::Warn,
                summary: "observer bridge is not listening on the configured path".into(),
                detail: json!({
                    "configured": true,
                    "path": path.to_string_lossy(),
                    "exists": exists,
                    "is_socket": is_socket,
                    "state": "not_listening",
                    "source": "environment",
                    "note": "the server did not start its bridge on that path; a socket file there belongs to another server or is stale",
                }),
            };
        }
        (None, None) => {
            let disabled = matches!(environment.as_deref(), Some("" | "off"));
            return Check {
                id: "observer",
                status: if disabled { Status::Ok } else { Status::Warn },
                summary: if disabled {
                    "observer bridge is off".into()
                } else {
                    "observer bridge is not running although it is on by default; check the server messages".into()
                },
                detail: json!({
                    "configured": false,
                    "path": Value::Null,
                    "exists": false,
                    "is_socket": false,
                    "state": if disabled { "off" } else { "not_started" },
                    "source": "none",
                }),
            };
        }
    };
    let (exists, is_socket) = socket_facts(&path);
    Check {
        id: "observer",
        status: if is_socket { Status::Ok } else { Status::Warn },
        summary: if is_socket {
            "observer bridge socket exists".into()
        } else {
            "observer bridge path is not a socket".into()
        },
        detail: json!({
            "configured": true,
            "path": path.to_string_lossy(),
            "exists": exists,
            "is_socket": is_socket,
            "state": "on",
            "source": source,
        }),
    }
}

/// Whether `path` exists and whether it is a socket.
fn socket_facts(path: &Path) -> (bool, bool) {
    let metadata = fs::metadata(path).ok();
    let is_socket = metadata
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_socket());
    (metadata.is_some(), is_socket)
}

/// The durable operation store for this server: present, readable, the one
/// the server recorded, and how many operations are unresolved.
fn operations_check(socket: Option<&Path>, recorded: Option<String>) -> Check {
    let Some(socket) = socket else {
        return Check {
            id: "operations.store",
            status: Status::Skip,
            summary: "the operation store is checked for a reachable server".into(),
            detail: json!({}),
        };
    };
    match crate::managed::operation_store_status(socket) {
        Ok(None) => Check {
            id: "operations.store",
            status: Status::Ok,
            summary: "no durable management operation has been recorded for this server".into(),
            detail: json!({"exists": false}),
        },
        Ok(Some(status))
            if status["supported"] == false
                && status["min_reader"].as_i64() > status["reader_generation"].as_i64() =>
        {
            Check {
                id: "operations.store",
                status: Status::Fail,
                summary: "a newer masil-agent upgraded the operation store; use that masil-agent and restart long-running masil-agent processes such as agent ui and session autosave".into(),
                detail: status,
            }
        }
        Ok(Some(status)) if status["initialized"] != true || status["supported"] == false => {
            Check {
                id: "operations.store",
                status: Status::Warn,
                summary: "the operation store file exists but is not a usable schema; the next management command creates or refuses it".into(),
                detail: status,
            }
        }
        Ok(Some(mut status)) => {
            let instance = status["instance"].to_string();
            let replaced = recorded
                .as_deref()
                .is_some_and(|recorded| !recorded.is_empty() && recorded != instance);
            let unresolved = status["unresolved"].as_u64().unwrap_or(0);
            status["exists"] = json!(true);
            status["server_instance_matches"] = json!(!replaced);
            Check {
                id: "operations.store",
                status: if replaced {
                    Status::Fail
                } else if unresolved > 0 {
                    Status::Warn
                } else {
                    Status::Ok
                },
                summary: if replaced {
                    "the operation store differs from the one this server recorded; run `masil-agent agent operations adopt` after inspecting agents".into()
                } else if unresolved > 0 {
                    format!(
                        "{unresolved} unresolved operation(s); see `masil-agent agent operations`"
                    )
                } else {
                    "operation store is readable with no unresolved operations".into()
                },
                detail: status,
            }
        }
        Err(error) => Check {
            id: "operations.store",
            status: Status::Fail,
            summary: "the operation store could not be read".into(),
            detail: json!({"error": error}),
        },
    }
}

fn sessions_check() -> Check {
    let Some(path) = data_base().map(|base| base.join("masil/sessions")) else {
        return Check {
            id: "sessions",
            status: Status::Warn,
            summary: "session snapshot directory is unavailable".into(),
            detail: json!({"path": Value::Null, "snapshot_count": 0, "newest_snapshot_age_ms": Value::Null}),
        };
    };
    match inspect_snapshots(&path) {
        Ok((count, age)) => Check {
            id: "sessions",
            status: Status::Ok,
            summary: format!("found {count} session snapshot(s)"),
            detail: json!({
                "path": path.to_string_lossy(),
                "snapshot_count": count,
                "newest_snapshot_age_ms": age,
            }),
        },
        Err(error) => Check {
            id: "sessions",
            status: Status::Warn,
            summary: "session snapshots could not be inspected".into(),
            detail: json!({
                "path": path.to_string_lossy(),
                "snapshot_count": Value::Null,
                "newest_snapshot_age_ms": Value::Null,
                "error": error,
            }),
        },
    }
}

fn inspect_snapshots(path: &Path) -> Result<(usize, Option<u64>), String> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((0, None)),
        Err(error) => return Err(error.to_string()),
    };
    let now = SystemTime::now();
    let mut count = 0usize;
    let mut newest = None;
    for entry in entries.take(MAX_SNAPSHOTS) {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".json") {
            continue;
        }
        let metadata = entry.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            continue;
        }
        count += 1;
        if let Ok(modified) = metadata.modified() {
            newest = Some(newest.map_or(modified, |value: SystemTime| value.max(modified)));
        }
    }
    let age = newest.map(|modified| {
        now.duration_since(modified)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64
    });
    Ok((count, age))
}

fn config_base() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".config"))
        })
}

fn data_base() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/share"))
        })
}

fn ps_program() -> &'static OsStr {
    if Path::new("/bin/ps").is_file() {
        OsStr::new("/bin/ps")
    } else {
        OsStr::new("ps")
    }
}

fn server_skip(summary: &str) -> Check {
    Check {
        id: if summary.starts_with("server resources") {
            "server.resources"
        } else {
            "observer"
        },
        status: Status::Skip,
        summary: summary.into(),
        detail: json!({}),
    }
}

fn count_summary(checks: &[Check]) -> Summary {
    let mut summary = Summary::default();
    for check in checks {
        match check.status {
            Status::Ok => summary.ok += 1,
            Status::Warn => summary.warn += 1,
            Status::Fail => summary.fail += 1,
            Status::Skip => summary.skip += 1,
        }
    }
    summary
}

fn prepare_bundle(path: &Path) -> Result<PathBuf, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err("doctor bundle directory must not be a symlink".into());
            }
            if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
                return Err("doctor bundle directory must be a directory you own".into());
            }
            if fs::read_dir(path)
                .map_err(|error| format!("doctor bundle directory: {error}"))?
                .next()
                .is_some()
            {
                return Err("doctor bundle directory must be empty".into());
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
            builder
                .create(path)
                .map_err(|error| format!("creating doctor bundle directory: {error}"))?;
        }
        Err(error) => return Err(format!("doctor bundle directory: {error}")),
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("securing doctor bundle directory: {error}"))?;
    Ok(path.to_owned())
}

fn write_bundle(directory: &Path, bytes: &[u8]) -> Result<(), String> {
    let path = directory.join("doctor.json");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|error| format!("creating doctor bundle: {error}"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("writing doctor bundle: {error}"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("securing doctor bundle: {error}"))
}

fn home_prefixes() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut homes = vec![home.clone()];
    if let Ok(canonical) = home.canonicalize()
        && canonical != home
    {
        homes.push(canonical);
    }
    homes.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().len()));
    homes
}

fn redact_home_path(path: &Path, homes: &[PathBuf]) -> String {
    for home in homes {
        if let Ok(suffix) = path.strip_prefix(home) {
            if suffix.as_os_str().is_empty() {
                return "~".into();
            }
            return format!("~/{}", suffix.to_string_lossy());
        }
    }
    path.to_string_lossy().into_owned()
}

/// Name fragments that mark an environment variable as holding a secret.
const SECRET_NAME_PARTS: [&str; 8] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "CREDENTIAL",
    "API_KEY",
    "PASSWD",
    "COOKIE",
    "PRIVATE_KEY",
];

/// Whether an uppercased variable name marks a secret. A bare `AUTH` would
/// also match `GIT_AUTHOR_NAME`, `SSH_AUTH_SOCK` and `XAUTHORITY`.
fn is_secret_name(name: &str) -> bool {
    if SECRET_NAME_PARTS.iter().any(|word| name.contains(word)) || name.contains("AUTHORIZATION") {
        return true;
    }
    if name.contains("AUTHOR") || name == "SSH_AUTH_SOCK" {
        return false;
    }
    name.ends_with("_AUTH") || name.contains("_AUTH_") || name.starts_with("AUTH_")
}

fn secret_values() -> Vec<String> {
    std::env::vars()
        .filter(|(name, value)| value.len() >= 8 && is_secret_name(&name.to_ascii_uppercase()))
        .map(|(_, value)| value)
        .take(128)
        .collect()
}

fn sanitize_report(report: &mut Report, homes: &[PathBuf], secrets: &[String]) {
    for check in &mut report.checks {
        check.summary = sanitize_text(&check.summary, homes, secrets);
        sanitize_value(&mut check.detail, homes, secrets);
    }
    if let Some(bundle) = &mut report.bundle {
        *bundle = sanitize_text(bundle, homes, secrets);
    }
}

fn sanitize_value(value: &mut Value, homes: &[PathBuf], secrets: &[String]) {
    match value {
        Value::String(text) => *text = sanitize_text(text, homes, secrets),
        Value::Array(values) => {
            for value in values {
                sanitize_value(value, homes, secrets);
            }
        }
        Value::Object(values) => {
            for value in values.values_mut() {
                sanitize_value(value, homes, secrets);
            }
        }
        _ => {}
    }
}

fn sanitize_text(value: &str, homes: &[PathBuf], secrets: &[String]) -> String {
    let mut value = value.to_owned();
    // Secrets go first: one that contains the home path would stop matching
    // after the home path became `~`.
    for secret in secrets {
        value = value.replace(secret, "[redacted]");
    }
    // A root or one-letter HOME would rewrite unrelated path separators.
    for home in homes
        .iter()
        .filter_map(|path| path.to_str())
        .filter(|home| home.len() > 2)
    {
        value = value.replace(home, "~");
    }
    value
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_warn_on_agent_panes_and_on_total_panes_separately() {
        let server = |panes| ServerInfo {
            boot_id: String::new(),
            generation: String::new(),
            core_version: String::new(),
            pid: 1,
            sessions: 1,
            windows: 1,
            panes,
            clients: 0,
        };
        assert_eq!(
            limits_check(Some(&server(200)), Some(64)).status,
            Status::Ok
        );
        let agents = limits_check(Some(&server(200)), Some(65));
        assert_eq!(agents.status, Status::Warn);
        assert!(agents.summary.contains("agent"), "{}", agents.summary);
        assert_eq!(
            limits_check(Some(&server(4097)), Some(0)).status,
            Status::Warn
        );
        assert_eq!(limits_check(None, None).status, Status::Ok);
    }

    #[test]
    fn parses_server_ps_output() {
        assert_eq!(
            parse_server_ps(" 20480  1.5  01:02:03\n").unwrap(),
            ServerProcess {
                rss_kib: 20_480,
                cpu_percent: 1.5,
                elapsed: "01:02:03".into(),
            }
        );
        assert!(parse_server_ps("not a sample\n").is_err());
    }

    #[test]
    fn parses_only_related_agent_processes_without_returning_commands() {
        let output = " 1024 /x/masil-agent agent --socket /tmp/core.sock ui\n\
                       2048 /x/masil-agent --socket /tmp/core.sock serve --core x\n\
                       4096 /x/masil-agent doctor --socket /tmp/core.sock\n\
                       8192 /x/masil-agent agent --socket /tmp/other.sock sidebar\n\
                       bad /x/masil-agent --socket /tmp/core.sock sidebar\n";
        assert_eq!(parse_agent_ps(output, "/tmp/core.sock"), (2, 3072));
    }

    #[test]
    fn protocol_mismatch_from_tmux_is_a_warning() {
        let socket = Path::new("/tmp/tmux-501/default");
        let error = "native command failed: protocol version mismatch (client 8, server 8)";
        assert_eq!(unreachable_check(socket, error, true).status, Status::Warn);
        assert_eq!(unreachable_check(socket, error, false).status, Status::Fail);
        assert_eq!(
            unreachable_check(socket, "connection refused", true).status,
            Status::Fail
        );
    }

    fn probe(format: Result<&str, &str>, environment: Result<&str, &str>) -> ObserverProbe {
        ObserverProbe {
            format: format.map(str::to_owned).map_err(str::to_owned),
            environment: environment.map(str::to_owned).map_err(str::to_owned),
        }
    }

    #[test]
    fn observer_default_without_a_live_path_warns() {
        let check = observer_check(probe(Ok("\n"), Err("unknown variable")));
        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.detail["configured"], false);
        assert_eq!(check.detail["state"], "not_started");
    }

    #[test]
    fn observer_off_by_choice_is_ok() {
        for value in ["MASIL_BRIDGE_SOCKET=off\n", "MASIL_BRIDGE_SOCKET=\n"] {
            let check = observer_check(probe(Ok("\n"), Ok(value)));
            assert_eq!(check.status, Status::Ok);
            assert_eq!(check.summary, "observer bridge is off");
            assert_eq!(check.detail["configured"], false);
        }
    }

    #[test]
    fn observer_prefers_the_live_format_path() {
        let check = observer_check(probe(
            Ok("/nonexistent/live.bridge\n"),
            Ok("MASIL_BRIDGE_SOCKET=/nonexistent/env.bridge\n"),
        ));
        assert_eq!(check.status, Status::Warn);
        assert_eq!(check.detail["path"], "/nonexistent/live.bridge");
        assert_eq!(check.detail["source"], "format");
        assert_eq!(check.detail["configured"], true);
        let stale = observer_check(probe(
            Ok("\n"),
            Ok("MASIL_BRIDGE_SOCKET=/nonexistent/env.bridge\n"),
        ));
        assert_eq!(stale.status, Status::Warn);
        assert_eq!(stale.detail["state"], "not_listening");
        assert_eq!(stale.detail["configured"], true);
        assert_eq!(stale.detail["path"], "/nonexistent/env.bridge");
        let fallback = observer_check(probe(
            Err("no format"),
            Ok("MASIL_BRIDGE_SOCKET=/nonexistent/env.bridge\n"),
        ));
        assert_eq!(fallback.detail["path"], "/nonexistent/env.bridge");
        assert_eq!(fallback.detail["source"], "environment");
    }

    #[test]
    fn secret_names_exclude_author_and_agent_socket() {
        for name in [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "SSH_AUTH_SOCK",
            "XAUTHORITY",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
        for name in [
            "AUTHORIZATION",
            "HTTP_AUTHORIZATION",
            "NPM_AUTH",
            "REGISTRY_AUTH_TOKEN",
            "X_AUTH_KEY",
            "AUTH_KEY",
            "DB_PASSWD",
            "SESSION_COOKIE",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn socket_match_is_exact() {
        let output = " 1024 /x/masil-agent --socket /tmp/m/default2 ui\n\
                       2048 /x/masil-agent --socket=/tmp/m/default2 ui\n\
                       4096 /x/masil-agent --socket /tmp/m/default ui\n\
                       512 /x/masil-agent --socket=/tmp/m/default serve\n\
                       256 /x/masil-agent --socket /tmp/mgr ui --compact --client c --core-native /tmp/m/default\n";
        assert_eq!(parse_agent_ps(output, "/tmp/m/default"), (3, 4864));
        assert!(!names_socket(
            "masil-agent ui /tmp/m/default",
            "/tmp/m/default"
        ));
    }

    #[test]
    fn secrets_are_replaced_before_the_home_path() {
        let homes = [PathBuf::from("/home/ochi")];
        let secrets = ["/home/ochi/key-material".to_string()];
        assert_eq!(
            sanitize_text(
                "at /home/ochi/key-material and /home/ochi/x",
                &homes,
                &secrets
            ),
            "at [redacted] and ~/x"
        );
    }

    #[test]
    fn selects_only_masil_agent_pids() {
        let output =
            "  101 zsh\n  202 masil-agent\n  303 masil\n  404 masil-agent\n bad masil-agent\n";
        assert_eq!(agent_pids(output), ["202", "404"]);
    }

    #[test]
    fn redacts_home_prefix() {
        assert_eq!(
            redact_home_path(
                Path::new("/home/example/.config/masil"),
                &[PathBuf::from("/home/example")]
            ),
            "~/.config/masil"
        );
        assert_eq!(
            redact_home_path(
                Path::new("/var/tmp/masil"),
                &[PathBuf::from("/home/example")]
            ),
            "/var/tmp/masil"
        );
    }

    #[test]
    fn counts_check_statuses() {
        let checks = [Status::Ok, Status::Warn, Status::Fail, Status::Skip]
            .into_iter()
            .map(|status| Check {
                id: "test",
                status,
                summary: String::new(),
                detail: json!({}),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            count_summary(&checks),
            Summary {
                ok: 1,
                warn: 1,
                fail: 1,
                skip: 1,
            }
        );
    }

    #[test]
    fn provider_diagnostics_keep_version_and_integration_readiness_unverified() {
        let provider = providers::find("claude").unwrap();
        let entry = provider_entry(
            provider,
            Some(Path::new("/usr/local/bin/claude")),
            Some("2.1.327 (Claude Code)"),
            None,
            true,
            None,
        );
        let support = &entry["support"];
        assert_eq!(support["verification"]["status"], "unverified");
        assert_eq!(support["verification"]["version_evidence"], "not_observed");
        assert_eq!(
            support["integration_readiness"]["installation"],
            "unverified"
        );
        assert!(
            support["integration_readiness"]["guidance"]
                .as_array()
                .is_some_and(|guidance| !guidance.is_empty())
        );
    }

    #[test]
    fn environment_reports_presence_not_addresses() {
        let vars = |name: &str| match name {
            "TERM" => Some("xterm-256color".to_owned()),
            "LANG" => Some("ko_KR.UTF-8".to_owned()),
            "SSH_CONNECTION" => Some("10.0.0.1 52000 10.0.0.2 22".to_owned()),
            "TMUX" => Some("/tmp/masil-501/default,1,0".to_owned()),
            _ => None,
        };
        let check = environment_check(&vars, None, None);
        let detail = check.detail.to_string();
        assert_eq!(check.detail["term"], "xterm-256color");
        assert_eq!(check.detail["locale"]["LANG"], "ko_KR.UTF-8");
        assert_eq!(check.detail["ssh"], true);
        assert_eq!(check.detail["nested"]["tmux_or_masil"], true);
        assert!(
            !detail.contains("10.0.0.1") && !detail.contains("/tmp/masil-501"),
            "{detail}"
        );
        // Run from a pane of the diagnosed server: not nested, and the
        // environment is the pane's.
        let pane = environment_check(&vars, Some(Path::new("/tmp/masil-501/default")), None);
        assert_eq!(pane.detail["source"], "masil_pane");
        assert_eq!(pane.detail["nested"]["tmux_or_masil"], false);
    }
}
