//! The coordinator: at most one long-lived masil-agent process per masil
//! server boot, for work that outlives a single command. Queries never start
//! it. Mutating commands start it through the server's `run-shell -b`, so it
//! is a server job: it receives SIGTERM when the server exits, does not keep
//! the server alive, and inherits none of the calling pane's environment.
//!
//! Identity is (canonical server socket, server boot, state directory). The
//! state directory belongs to the server (its global environment), so one
//! server has one coordinator whichever client asks.

use crate::ipc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Inbox writes reported to this process since it started.
static POKES: AtomicUsize = AtomicUsize::new(0);

/// Protocol and feature generation; a client replaces an older coordinator.
/// 3: features, `reload`, the screen watch, executable identity, and the
/// core guarded-action control RPC.
/// 4: the coordinator writes the prompt ledger markers; a client no longer
/// does, so it must not prompt through an older coordinator.
/// 5: a prompt may carry `submit: "two_step"` (cursor). An older coordinator
/// refuses it, so a client replaces that coordinator first.
/// 6: 512-slot CoordinatorEvent bus, unified local plugin hook dispatch
/// (`agent.state_changed`, `inbox.event`), and D-01 intelligence features.
pub(crate) const GENERATION: u64 = 6;

/// Bounded ring-buffer capacity for the coordinator internal event bus.
pub(crate) const EVENT_BUS_CAPACITY: usize = 512;

/// Default intelligence coordinator features enabled automatically when
/// entering managed agent workflows (`agent ui`, `sidebar`, `start`, `remote`)
/// unless explicitly disabled in `~/.config/masil/{checkpoints,audit,guard}.toml`.
pub(crate) const INTELLIGENCE_FEATURES: &[&str] =
    &["auto_turn_checkpoint", "audit", "collision", "guard"];

pub(crate) fn is_intelligence_feature(name: &str) -> bool {
    INTELLIGENCE_FEATURES.contains(&name)
}

/// Internal lifecycle events emitted by the coordinator and consumed by
/// Phase 1–3 subsystems and local plugin hooks.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CoordinatorEvent {
    TurnStarted {
        pane_id: String,
        run_id: String,
        provider: String,
        prompt_sha256: String,
        at_ms: u64,
    },
    TurnCompleted {
        pane_id: String,
        run_id: String,
        provider: String,
        checkpoint_id: Option<u64>,
        tree_oid: Option<String>,
        at_ms: u64,
    },
    StateChanged {
        pane_id: String,
        run_id: String,
        prev: String,
        next: String,
        at_ms: u64,
    },
    PromptBlocked {
        pane_id: String,
        run_id: String,
        prompt_digest: String,
        at_ms: u64,
    },
    WorktreeDirty {
        repo_key: String,
        worktree_id: String,
        changed_count: usize,
        at_ms: u64,
    },
}

/// One sequenced entry in [`CoordinatorEventBus`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct SequencedEvent {
    pub(crate) seq: u64,
    #[serde(flatten)]
    pub(crate) event: CoordinatorEvent,
}

/// 512-slot ring buffer + broadcast pub/sub bus shared across coordinator tasks.
pub(crate) struct CoordinatorEventBus {
    ring: Mutex<VecDeque<SequencedEvent>>,
    next_seq: AtomicU64,
    tx: tokio::sync::broadcast::Sender<SequencedEvent>,
}

impl Default for CoordinatorEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl CoordinatorEventBus {
    pub(crate) fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(EVENT_BUS_CAPACITY);
        Self {
            ring: Mutex::new(VecDeque::with_capacity(EVENT_BUS_CAPACITY)),
            next_seq: AtomicU64::new(0),
            tx,
        }
    }

    pub(crate) fn publish(&self, event: CoordinatorEvent) -> SequencedEvent {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let entry = SequencedEvent { seq, event };
        if let Ok(mut ring) = self.ring.lock() {
            if ring.len() >= EVENT_BUS_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(entry.clone());
        }
        let _ = self.tx.send(entry.clone());
        entry
    }

    pub(crate) fn latest_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst)
    }

    pub(crate) fn recent(&self, after_seq: u64, limit: usize) -> Vec<SequencedEvent> {
        let cap = limit.clamp(1, EVENT_BUS_CAPACITY);
        let Ok(ring) = self.ring.lock() else {
            return Vec::new();
        };
        ring.iter()
            .filter(|entry| entry.seq > after_seq)
            .take(cap)
            .cloned()
            .collect()
    }

    #[allow(dead_code)]
    pub(crate) fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SequencedEvent> {
        self.tx.subscribe()
    }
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
        .map(|base| base.join("masil"))
}

fn read_private_toml(path: &Path) -> Option<toml::Value> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o022 != 0
    {
        return None;
    }
    let mut text = String::new();
    file.take(64 * 1024).read_to_string(&mut text).ok()?;
    text.parse::<toml::Value>().ok()
}

/// Computes which default intelligence features are enabled under `config_dir`
/// (`~/.config/masil`). Each defaults to ON unless explicitly opted out.
fn default_intelligence_features_in(config_dir: Option<&Path>) -> Vec<&'static str> {
    let checkpoints_disabled = config_dir
        .and_then(|dir| read_private_toml(&dir.join("checkpoints.toml")))
        .and_then(|val| val.try_into::<crate::checkpoint::Settings>().ok())
        .is_some_and(|settings| settings.auto_turn_checkpoint_disabled());
    let audit_disabled = config_dir
        .and_then(|dir| read_private_toml(&dir.join("audit.toml")))
        .is_some_and(|val| val.get("enabled").and_then(toml::Value::as_bool) == Some(false));
    let guard_toml = config_dir.and_then(|dir| read_private_toml(&dir.join("guard.toml")));
    let collision_disabled = guard_toml.as_ref().is_some_and(|val| {
        val.get("collision")
            .and_then(|c| c.get("enabled"))
            .and_then(toml::Value::as_bool)
            == Some(false)
    });
    let guard_disabled = guard_toml.as_ref().is_some_and(|val| {
        let breaker_off = val
            .get("circuit_breaker")
            .and_then(|c| c.get("enabled"))
            .and_then(toml::Value::as_bool)
            == Some(false);
        let cache_off = val
            .get("cache_warmth")
            .and_then(|c| c.get("enabled"))
            .and_then(toml::Value::as_bool)
            == Some(false);
        breaker_off && cache_off
    });

    let mut features = Vec::with_capacity(INTELLIGENCE_FEATURES.len());
    if !checkpoints_disabled {
        features.push("auto_turn_checkpoint");
    }
    if !audit_disabled {
        features.push("audit");
    }
    if !collision_disabled {
        features.push("collision");
    }
    if !guard_disabled {
        features.push("guard");
    }
    features
}

/// D-01: Called on managed agent entrypoints (`agent ui`, `sidebar`, `start`,
/// `remote daemon`). Registers enabled default intelligence features in the
/// server's operation store and brings up/reloads the coordinator without
/// blocking the caller. Plain `masil` and read-only queries never call this.
pub(crate) fn ensure_default_intelligence_features(socket: &Path) {
    let Ok(server) = check_state(socket) else {
        return;
    };
    let canonical_socket = socket
        .canonicalize()
        .unwrap_or_else(|_| socket.to_path_buf());
    let cfg = config_base();
    let enabled = default_intelligence_features_in(cfg.as_deref());
    let now = now_ms();
    let changed = crate::managed::sync_coordinator_features(
        &canonical_socket,
        INTELLIGENCE_FEATURES,
        &enabled,
        now,
    )
    .unwrap_or(false);
    let has_any = crate::managed::coordinator_features(&server.state, &canonical_socket)
        .is_ok_and(|features| !features.is_empty());
    if has_any {
        spawn_detached(&canonical_socket);
        if changed {
            reload(&canonical_socket);
        }
    }
}

/// Fast non-spawning check: true when a Gen >= 6 coordinator is currently
/// running and watching panes for `socket` (so callers like `remote/daemon.rs`
/// avoid duplicate local plugin hook dispatch).
pub(crate) fn is_watching(socket: &Path) -> bool {
    let Ok(state) = crate::managed::state_base() else {
        return false;
    };
    let Ok(paths) = paths(socket, &state) else {
        return false;
    };
    let Ok(info) = request(&paths.listen, "hello", Duration::from_millis(80)) else {
        return false;
    };
    if info["generation"].as_u64().unwrap_or(0) < 6 {
        return false;
    }
    info["features"].as_array().is_some_and(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .any(|f| f == "inbox" || is_intelligence_feature(f))
    })
}

/// Best-effort fire-and-forget event publication to a running coordinator.
/// Never starts a coordinator and ignores failures.
pub(crate) fn publish_event(socket: &Path, event: &CoordinatorEvent) {
    let Ok(state) = crate::managed::state_base() else {
        return;
    };
    let Ok(paths) = paths(socket, &state) else {
        return;
    };
    let Ok(mut stream) = StdUnixStream::connect(&paths.listen) else {
        return;
    };
    let timeout = Some(Duration::from_millis(50));
    if stream.set_write_timeout(timeout).is_err() || stream.set_read_timeout(timeout).is_err() {
        return;
    }
    let Ok(params) = serde_json::to_value(event) else {
        return;
    };
    let body =
        json!({"v": 1, "id": "evt", "method": "publish_event", "params": params}).to_string();
    let _ = stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()));
}
const REQUEST_FRAME: usize = 8 * 1024;
const ACTION_REQUEST_FRAME: usize = 64 * 1024;
const RESPONSE_FRAME: usize = 64 * 1024;
/// An `endpoint_call` answer: an endpoint's list fits.
pub(crate) const LINK_FRAME: usize = 1024 * 1024 + 8 * 1024;
const CLIENT_LIMIT: usize = 32;
const DEADLINE: Duration = Duration::from_secs(3);
const DEFAULT_IDLE: Duration = Duration::from_secs(600);
const DEFAULT_WATCH: Duration = Duration::from_secs(2);
/// The server option the status line shows the unseen inbox count from.
pub(crate) const BADGE_OPTION: &str = "@masil-inbox-unseen";
/// The summary key that carries the same count to a core that accepts
/// summaries, in place of the option.
pub(crate) const BADGE_SUMMARY: &str = "inbox";
/// How long the one-shot badge clear waits for a running core action.
const BADGE_CLEAR_WAIT: Duration = Duration::from_secs(5);
/// The features the running coordinator serves, for session autosave to
/// bring one back after it ends; unset when there are none.
const WANTED_OPTION: &str = "@masil-coordinator-wanted";
const BOOT_OPTION: &str = "@masil-coordinator-boot";
/// Features, the executable and the store are checked this often.
const SUPERVISE_EVERY: Duration = Duration::from_secs(30);
const HELLO_TIMEOUT: Duration = Duration::from_millis(500);
const SPAWN_WAIT: Duration = Duration::from_secs(2);
const LOCK_RETRY: Duration = Duration::from_secs(1);
const NUDGE_WAIT: Duration = Duration::from_secs(1);
const LOG_LIMIT: u64 = 1 << 20;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// A core launch waits briefly for its child status, then may still need a
/// native metadata registration and verdict poll.  This intentionally exceeds
/// the event wait by a visible margin so the CLI does not abandon a live
/// registration first.
const LAUNCH_ACTION_TIMEOUT: Duration =
    Duration::from_secs(crate::managed::core_action::LAUNCH_EVENT_TIMEOUT_SECS + 9);
const OUTPUT_LIMIT: u64 = 256 * 1024;
/// How long a notification test may take: the hook's 5 s, its stop, and
/// the other routes alongside.
const TEST_WAIT: Duration = Duration::from_secs(12);
/// The environment kept from the job; everything else is dropped, since the
/// server's job environment is that of the client that started the server.
const ENV_ALLOW: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TMPDIR",
    "TZ",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "SSH_AUTH_SOCK",
];

// ------------------------------------------------------------- paths & server

pub(crate) struct Paths {
    /// The canonical server socket.
    pub(crate) server: PathBuf,
    pub(crate) lock: PathBuf,
    pub(crate) listen: PathBuf,
    pub(crate) log: PathBuf,
}

pub(crate) fn digest16(socket: &Path) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(socket.as_os_str().as_bytes())[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sun_path_limit() -> usize {
    // SAFETY: a zeroed sockaddr_un is a valid value of the type.
    let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_path.len()
}

/// Why a coordinator for this server could not listen, found without
/// starting one: a socket path that does not fit, or a server directory that
/// is not private. Callers that start it without waiting (D1) report this.
pub(crate) fn listen_problem(socket: &Path) -> Option<String> {
    let state = crate::managed::state_base().ok()?;
    let paths = match paths(socket, &state) {
        Ok(paths) => paths,
        Err(error) => return Some(error),
    };
    crate::ipc::private_parent(&paths.listen, "coordinator")
        .err()
        .map(|error| format!("{error}; see {}", paths.log.display()))
}

pub(crate) fn paths(socket: &Path, state: &Path) -> Result<Paths, String> {
    let server = socket
        .canonicalize()
        .map_err(|error| format!("server_unreachable: native socket: {error}"))?;
    let name = digest16(&server);
    let directory = server
        .parent()
        .ok_or("server_unreachable: native socket has no directory")?;
    let listen = directory.join(format!(".agentd-{name}.sock"));
    // The path and its terminating NUL must fit sun_path.
    if listen.as_os_str().len() >= sun_path_limit() {
        return Err(format!(
            "coordinator_socket_path_too_long: {} does not fit a Unix socket address",
            listen.display()
        ));
    }
    let agentd = state.join("masil/agentd");
    Ok(Paths {
        lock: agentd.join(format!("{name}.lock")),
        log: agentd.join(format!("{name}.log")),
        listen,
        server,
    })
}

#[derive(Debug)]
pub(crate) struct ServerInfo {
    pub(crate) pid: libc::pid_t,
    pub(crate) boot: String,
    pub(crate) state: PathBuf,
}

/// Runs one native command with a time limit and returns standard output.
pub(crate) fn masil(socket: &Path, args: &[&str]) -> Result<String, String> {
    let binary = crate::native_ui::native_executable()?;
    let child = Command::new(binary)
        .arg("-u")
        .arg("-S")
        .arg(socket)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("server_unreachable: cannot run masil: {error}"))?;
    let captured =
        crate::process::capture_child(child, Some(COMMAND_TIMEOUT), OUTPUT_LIMIT as usize)
            .map_err(|error| match error {
                crate::process::CaptureError::Timeout => {
                    "server_unreachable: masil did not answer".to_owned()
                }
                crate::process::CaptureError::Io(error) => error.to_string(),
            })?;
    let out = crate::process::into_string_lossy(captured.stdout);
    let err = crate::process::into_string_lossy(captured.stderr);
    if captured.status.success() {
        Ok(out)
    } else {
        Err(format!(
            "server_unreachable: {}",
            err.lines().next().unwrap_or("masil command failed").trim()
        ))
    }
}

/// The server's pid, boot and state directory. The state directory comes
/// from the server's global environment with the same rule as the
/// operation store: absolute XDG_STATE_HOME, else HOME/.local/state.
pub(crate) fn server_info(socket: &Path) -> Result<ServerInfo, String> {
    let text = masil(
        socket,
        &[
            "display-message",
            "-p",
            "#{pid} #{masil_core_boot_id}",
            ";",
            "show-environment",
            "-g",
        ],
    )?;
    let (first, environment) = text.split_once('\n').unwrap_or((text.as_str(), ""));
    let (pid, boot) = first
        .split_once(' ')
        .ok_or("server_unreachable: unexpected server identity")?;
    server_info_from(pid, boot, environment)
}

/// `server_info` from what a native command already printed: the server's
/// pid and boot, and the text of `show-environment -g`. The caller reads them
/// again for every action; nothing here is remembered.
pub(crate) fn server_info_from(
    pid: &str,
    boot: &str,
    environment: &str,
) -> Result<ServerInfo, String> {
    let pid: libc::pid_t = pid
        .parse()
        .map_err(|_| "server_unreachable: unexpected server pid")?;
    if boot.is_empty() {
        return Err("server_unreachable: the server has no boot id".into());
    }
    let state = state_of(environment.lines())
        .ok_or("server_unreachable: the server has no absolute XDG_STATE_HOME or HOME")?;
    Ok(ServerInfo {
        pid,
        boot: boot.to_owned(),
        state,
    })
}

/// The state directory an environment of `NAME=value` entries gives:
/// absolute XDG_STATE_HOME, else HOME/.local/state. The first entry of a
/// name counts, as getenv reads it.
fn state_of<'a>(entries: impl IntoIterator<Item = &'a str>) -> Option<PathBuf> {
    let mut xdg = None;
    let mut home = None;
    for entry in entries {
        if let Some(value) = entry.strip_prefix("XDG_STATE_HOME=") {
            xdg.get_or_insert_with(|| PathBuf::from(value));
        } else if let Some(value) = entry.strip_prefix("HOME=") {
            home.get_or_insert_with(|| PathBuf::from(value));
        }
    }
    xdg.filter(|path| path.is_absolute()).or_else(|| {
        home.filter(|path| path.is_absolute())
            .map(|home| home.join(".local/state"))
    })
}

/// `path` with its symlinks resolved. A tail that does not exist yet is
/// kept as written below its deepest existing directory. None for a
/// relative path or one with `..`.
pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        if let Ok(found) = existing.canonicalize() {
            return Some(
                missing
                    .iter()
                    .rev()
                    .fold(found, |path, part| path.join(part)),
            );
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// The state directory an entry point that acts for the server (`rpc`,
/// `open-native`, `receive`) must use, canonical; None when no server
/// answers. Any pane can change the server's global environment, so the
/// server's directory counts only when the server process's own start
/// environment gives the same one and it passes `adoptable`.
pub(crate) fn entry_state(socket: &Path) -> Result<Option<PathBuf>, String> {
    let server = match server_info(socket) {
        Ok(server) => server,
        Err(error) if no_server(socket, &error) => return Ok(None),
        // A server that answers badly is not taken as absent: that would
        // fall back to this process's own directory.
        Err(error) => return Err(error),
    };
    let theirs = canonical(&server.state);
    let own = crate::managed::state_base()
        .ok()
        .and_then(|own| canonical(&own));
    if own.is_some() && own == theirs {
        return Ok(own);
    }
    let refuse = |reason: String| {
        format!(
            "coordinator_state_mismatch: the server uses {} and this endpoint cannot take it ({reason}); set the endpoint binary to a wrapper that exports XDG_STATE_HOME={}",
            server.state.display(),
            server.state.display()
        )
    };
    let started = crate::process::environment(server.pid)
        .and_then(|entries| state_of(entries.iter().map(String::as_str)))
        .and_then(|path| canonical(&path));
    let Some(theirs) = theirs.filter(|theirs| started.as_ref() == Some(theirs)) else {
        return Err(refuse(match &started {
            Some(started) => format!(
                "the server process started with {}; its global environment was changed since",
                started.display()
            ),
            None => "the server process's start environment cannot be read".into(),
        }));
    };
    adoptable(socket, server.pid, &theirs).map_err(refuse)?;
    Ok(Some(theirs))
}

/// Whether a native command failed because no server listens on `socket`.
fn no_server(socket: &Path, error: &str) -> bool {
    !socket.exists()
        || ["no server running on", "error connecting to"]
            .iter()
            .any(|text| error.contains(text))
}

/// Checks a server's state directory before this process takes it: the
/// server runs as this user with a private socket directory, the directory
/// (or its deepest existing parent) is this user's, and masil's directory
/// in it is not writable by others.
fn adoptable(socket: &Path, pid: libc::pid_t, state: &Path) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions.
    let euid = unsafe { libc::geteuid() };
    if crate::process::owner(pid) != Some(euid) {
        return Err("the server runs as another user".into());
    }
    let socket = socket
        .canonicalize()
        .map_err(|_| "the server socket is unavailable".to_string())?;
    ipc::private_parent(&socket, "server")
        .map_err(|_| "the server socket is not in a private directory of yours".to_string())?;
    state_checks(state, euid)
}

fn state_checks(state: &Path, euid: u32) -> Result<(), String> {
    if !state.is_absolute() {
        return Err("the state directory is not absolute".into());
    }
    let owned = state
        .ancestors()
        .find_map(|directory| fs::metadata(directory).ok())
        .is_some_and(|metadata| metadata.is_dir() && metadata.uid() == euid);
    if !owned {
        return Err(format!("{} is not a directory of yours", state.display()));
    }
    let masil = state.join("masil");
    match fs::symlink_metadata(&masil) {
        Ok(metadata)
            if metadata.is_dir() && metadata.uid() == euid && metadata.mode() & 0o022 == 0 => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => {
            return Err(format!(
                "{} is not a directory of yours that only you can write",
                masil.display()
            ));
        }
    }
    Ok(())
}

/// For an entry point that acts for the server: takes the server's state
/// directory (`entry_state`) as XDG_STATE_HOME, for this process and its
/// children. Callers run it before any other thread or a runtime starts.
/// Returns the directory in use, None when no server answers.
pub(crate) fn adopt_server_state(socket: &Path) -> Result<Option<PathBuf>, String> {
    let state = entry_state(socket)?;
    let own = crate::managed::state_base()
        .ok()
        .and_then(|own| canonical(&own));
    if let Some(state) = &state
        && own.as_ref() != Some(state)
    {
        // SAFETY: no other thread exists; the native command's readers
        // were joined.
        unsafe { std::env::set_var("XDG_STATE_HOME", state) };
    }
    Ok(state)
}

fn private_directory(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let metadata = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{} is not a directory you own", path.display()));
    }
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------- lock

fn open_lock(path: &Path, create: bool) -> Result<Option<File>, String> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if !create && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("coordinator lock: {error}")),
    };
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("coordinator lock is not a private owner file".into());
    }
    Ok(Some(file))
}

fn try_flock(file: &File) -> Result<bool, String> {
    // SAFETY: flock on a valid descriptor.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(false)
    } else {
        Err(format!("coordinator lock: {error}"))
    }
}

/// Whether the open file is still the one at `path`; a lock on a replaced
/// file protects nothing.
fn same_file(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

/// Takes the lock, retrying for `wait` while another process holds it.
fn acquire(path: &Path, wait: Duration) -> Result<Option<File>, String> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(file) = open_lock(path, true)?
            && try_flock(&file)?
            && same_file(&file, path)
        {
            return Ok(Some(file));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether some process holds the lock now.
fn lock_held(path: &Path) -> Result<bool, String> {
    let Some(file) = open_lock(path, false)? else {
        return Ok(false);
    };
    // Taking it for a moment proves nobody holds it; dropping releases it.
    Ok(!try_flock(&file)?)
}

fn holder(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

// -------------------------------------------------------------------- client

fn request(listen: &Path, method: &str, timeout: Duration) -> Result<Value, String> {
    request_with(listen, method, Value::Null, timeout, RESPONSE_FRAME)
}

fn request_with(
    listen: &Path,
    method: &str,
    params: Value,
    timeout: Duration,
    frame: usize,
) -> Result<Value, String> {
    let mut stream = StdUnixStream::connect(listen)
        .map_err(|error| format!("coordinator_unavailable: {error}"))?;
    if let Err(error) = stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
    {
        // macOS refuses the setters once the peer has closed. A busy
        // coordinator closes after a reply that is still buffered, so read it
        // without blocking before calling the coordinator unavailable.
        let unavailable = format!("coordinator_unavailable: {error}");
        if stream.set_nonblocking(true).is_err() {
            return Err(unavailable);
        }
        return match read_reply(&mut stream, frame) {
            Err(error) if error.starts_with("coordinator_unavailable") => Err(unavailable),
            reply => reply,
        };
    }
    let mut message = json!({"v": 1, "id": "cli", "method": method});
    if !params.is_null() {
        message["params"] = params;
    }
    let body = serde_json::to_vec(&message).map_err(|error| error.to_string())?;
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(&body))
        .map_err(|error| format!("coordinator_unavailable: {error}"))?;
    read_reply(&mut stream, frame)
}

/// Reads one reply frame and turns it into the request's result.
fn read_reply(stream: &mut StdUnixStream, frame: usize) -> Result<Value, String> {
    let mut header = [0; 4];
    stream
        .read_exact(&mut header)
        .map_err(|error| format!("coordinator_unavailable: {error}"))?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > frame {
        return Err("coordinator_unavailable: invalid response frame".into());
    }
    let mut body = vec![0; length];
    stream
        .read_exact(&mut body)
        .map_err(|error| format!("coordinator_unavailable: {error}"))?;
    let response: Value =
        serde_json::from_slice(&body).map_err(|_| "coordinator_unavailable: invalid response")?;
    if response["ok"] == true {
        Ok(response["value"].clone())
    } else {
        let code = response["error"]["code"]
            .as_str()
            .unwrap_or("coordinator_error");
        let message = response["error"]["message"]
            .as_str()
            .unwrap_or("request failed");
        Err(coordinator_error_text(code, message))
    }
}

/// A coordinator action already includes its classified error in its message.
/// Preserve that native-facing text instead of producing e.g.
/// `cwd_rejected: cwd_rejected: ...` at the control-socket boundary.
fn coordinator_error_text(code: &str, message: &str) -> String {
    if message
        .strip_prefix(code)
        .is_some_and(|suffix| suffix.starts_with(':'))
    {
        message.to_owned()
    } else {
        format!("{code}: {message}")
    }
}

/// A control request that never completed its write cannot have reached the
/// coordinator. Once the full request was written, only a reply failure is
/// uncertain: the coordinator might already have dispatched the core action.
enum ActionRequestError {
    Cancelled(String),
    NotSent(String),
    ReplyLost(String),
    Coordinator(String),
}

fn action_request_failure(error: ActionRequestError) -> String {
    match error {
        ActionRequestError::Cancelled(error) => error,
        ActionRequestError::NotSent(error) => {
            format!("bridge_unavailable: coordinator action request was not sent: {error}")
        }
        ActionRequestError::ReplyLost(error) => {
            format!("outcome_unknown: coordinator action reply lost: {error}")
        }
        ActionRequestError::Coordinator(error) => error,
    }
}

fn action_control_request(
    listen: &Path,
    params: Value,
    timeout: Duration,
    before_write: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<Value, ActionRequestError> {
    let mut stream = StdUnixStream::connect(listen).map_err(|error| {
        ActionRequestError::NotSent(format!("coordinator_unavailable: {error}"))
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| {
            ActionRequestError::NotSent(format!("coordinator_unavailable: {error}"))
        })?;
    let message = json!({"v": 1, "id": "cli", "method": "action", "params": params});
    let body = serde_json::to_vec(&message)
        .map_err(|error| ActionRequestError::NotSent(format!("invalid_action: {error}")))?;
    if let Some(check) = before_write {
        check().map_err(ActionRequestError::Cancelled)?;
    }
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(&body))
        .map_err(|error| {
            ActionRequestError::NotSent(format!("coordinator_unavailable: {error}"))
        })?;
    let mut header = [0; 4];
    stream.read_exact(&mut header).map_err(|error| {
        ActionRequestError::ReplyLost(format!("coordinator_unavailable: {error}"))
    })?;
    let length = u32::from_be_bytes(header) as usize;
    if length == 0 || length > RESPONSE_FRAME {
        return Err(ActionRequestError::ReplyLost(
            "coordinator_unavailable: invalid response frame".into(),
        ));
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).map_err(|error| {
        ActionRequestError::ReplyLost(format!("coordinator_unavailable: {error}"))
    })?;
    let response: Value = serde_json::from_slice(&body).map_err(|_| {
        ActionRequestError::ReplyLost("coordinator_unavailable: invalid response".into())
    })?;
    if response["ok"] == true {
        Ok(response["value"].clone())
    } else {
        let code = response["error"]["code"]
            .as_str()
            .unwrap_or("coordinator_error");
        let message = response["error"]["message"]
            .as_str()
            .unwrap_or("request failed");
        Err(ActionRequestError::Coordinator(coordinator_error_text(
            code, message,
        )))
    }
}

/// `agent notify test`: the coordinator, started if needed, sends a test
/// through each route and reports how each went.
pub(crate) fn notify_test(socket: &Path) -> Result<Value, String> {
    ensure(socket)?;
    let server = server_info(socket)?;
    let paths = paths(socket, &server.state)?;
    request(
        &paths.listen,
        "notify_test",
        TEST_WAIT + Duration::from_secs(2),
    )
}

/// A read through this server's link to an endpoint (P8b). Never starts a
/// coordinator: with none running, or no link up, the caller makes its own
/// call (`not_connected`).
pub(crate) fn endpoint_call(
    socket: &Path,
    endpoint: &str,
    key: &str,
    request: &Value,
) -> Result<Value, String> {
    // Anything short of the endpoint's own answer means: call it yourself.
    let not_connected = |error: String| format!("not_connected: {error}");
    let state = crate::managed::state_base().map_err(not_connected)?;
    let paths = paths(socket, &state).map_err(not_connected)?;
    if !paths.listen.exists() {
        return Err("not_connected: no coordinator".into());
    }
    let params = json!({"endpoint": endpoint, "key": key, "request": request});
    let reply = request_with(
        &paths.listen,
        "endpoint_call",
        params,
        crate::managed::links::CALL_DEADLINE + Duration::from_secs(1),
        LINK_FRAME,
    )
    .map_err(not_connected)?;
    match (reply.get("value"), reply["error"].as_str()) {
        (_, Some(error)) => Err(error.to_owned()),
        (Some(value), None) => Ok(value.clone()),
        (None, None) => Err("not_connected: an answer without a value".into()),
    }
}

/// How long `agent list` and `agent get` give the coordinator, in all.
const QUERY_TIMEOUT: Duration = Duration::from_millis(300);

/// What the running coordinator answers to `agent list` or `agent get`: the
/// text to print. None for anything else (no coordinator, no live watch, a
/// refusal, a slow or malformed answer), and the caller runs the query
/// itself. It starts nothing and spawns nothing.
pub(crate) fn query(socket: &Path, kind: &str, target: Option<&str>) -> Option<String> {
    let started = Instant::now();
    let params = crate::managed::query::request_params(kind, target)?;
    query_with(socket, params, started)
}

/// As `query`, for `agent list --client-view`: the list under a client's
/// saved view (as stored) rather than the server's. An older coordinator
/// does not know the kind and refuses it.
pub(crate) fn query_view(socket: &Path, view: &str) -> Option<String> {
    let started = Instant::now();
    let mut params = crate::managed::query::request_params("list_view", None)?;
    params["view"] = json!(view);
    query_with(socket, params, started)
}

fn query_with(socket: &Path, params: Value, started: Instant) -> Option<String> {
    let state = crate::managed::state_base().ok()?;
    let listen = paths(socket, &state).ok()?.listen;
    let value = query_request_within(&listen, params, started + QUERY_TIMEOUT)?;
    value["text"].as_str().map(str::to_owned)
}

/// One `query` request that must be answered before `deadline`.
fn query_request_within(listen: &Path, params: Value, deadline: Instant) -> Option<Value> {
    // A zero timeout is an error and none is forever: time up is a refusal.
    let left = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    };
    let body =
        serde_json::to_vec(&json!({"v": 1, "id": "cli", "method": "query", "params": params}))
            .ok()?;
    // The coordinator refuses a larger request (a client view with many
    // workspaces): the local path answers without the round trip.
    if body.len() > REQUEST_FRAME {
        return None;
    }
    let mut stream = StdUnixStream::connect(listen).ok()?;
    // Both set while the peer is surely connected: on macOS a socket whose
    // peer has gone refuses a timeout.
    stream.set_write_timeout(Some(left()?)).ok()?;
    stream.set_read_timeout(Some(left()?)).ok()?;
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(&body))
        .ok()?;
    let mut header = [0; 4];
    let mut have = 0;
    let mut body: Vec<u8> = Vec::new();
    // The deadline covers the whole answer: each read gets what time is
    // left, when the socket takes the new timeout.
    loop {
        let remaining = left()?;
        let _ = stream.set_read_timeout(Some(remaining));
        let wanted = if have < 4 {
            &mut header[have..]
        } else {
            &mut body[have - 4..]
        };
        match stream.read(wanted) {
            Ok(0) | Err(_) => return None,
            Ok(count) => have += count,
        }
        if have == 4 && body.is_empty() {
            let length = u32::from_be_bytes(header) as usize;
            if length == 0 || length > crate::managed::query::FRAME {
                return None;
            }
            body = vec![0; length];
        }
        if have >= 4 && have - 4 == body.len() && !body.is_empty() {
            break;
        }
    }
    let mut response: Value = serde_json::from_slice(&body).ok()?;
    (response["ok"] == true).then(|| response["value"].take())
}

fn check_action_frame(params: &Value) -> Result<(), String> {
    let body =
        serde_json::to_vec(&json!({"v": 1, "id": "cli", "method": "action", "params": params}))
            .map_err(|error| format!("invalid_action: {error}"))?;
    if body.len() > ACTION_REQUEST_FRAME {
        return Err("invalid_action: action request exceeds 64 KiB".into());
    }
    Ok(())
}

/// The read limit of an action that is not a launch or a focus.
pub(crate) const ACTION_READ_LIMIT: Duration =
    COMMAND_TIMEOUT.saturating_add(Duration::from_secs(2));

/// Sends one guarded-action request through the coordinator. Once a core
/// path was selected, a missing bridge is reported here rather than falling
/// back to native. A coordinator that answers busy is asked again within the
/// process's busy budget (`busy_budget`).
pub(crate) fn action(socket: &Path, params: Value) -> Result<Value, String> {
    action_within(socket, params, busy_budget(), Duration::MAX)
}

/// As `action`, but a busy answer is final and the read is cut to `cap`. For
/// a caller that plans its request again before it sends another, as an
/// interrupt does, and keeps the time itself.
pub(crate) fn action_once(socket: &Path, params: Value, cap: Duration) -> Result<Value, String> {
    action_within(socket, params, Duration::ZERO, cap)
}

fn action_within(
    socket: &Path,
    params: Value,
    budget: Duration,
    cap: Duration,
) -> Result<Value, String> {
    check_action_frame(&params)?;
    let (_, server) = ensure_checked(socket, true)?;
    action_on_running_coordinator(socket, &server, params, budget, cap)
}

/// As `action`, for a caller that read the server's identity and
/// environment with its own native command (`server_info_from`), so this
/// call runs none. The info is for this call only.
pub(crate) fn action_known(
    socket: &Path,
    params: Value,
    server: ServerInfo,
) -> Result<Value, String> {
    check_action_frame(&params)?;
    let server = check_server_state(server)?;
    ensure_server(socket, &server, true)?;
    action_on_running_coordinator(socket, &server, params, busy_budget(), Duration::MAX)
}

/// Sends an action after a caller has already ensured the coordinator.
/// `start` uses this after its pre-flock ensure so coordinator startup never
/// occupies the name-uniqueness lock.
pub(crate) fn action_after_ensure(socket: &Path, params: Value) -> Result<Value, String> {
    check_action_frame(&params)?;
    let server = check_state(socket)?;
    action_on_running_coordinator(socket, &server, params, busy_budget(), Duration::MAX)
}

/// As `action_after_ensure`, with a cancellation/identity check immediately
/// before every actual request attempt. A busy refusal had no effect, so a
/// retry checks again; once a request is sent, its receipt is still awaited.
pub(crate) fn action_after_ensure_checked(
    socket: &Path,
    params: Value,
    before_send: impl Fn() -> Result<(), String>,
) -> Result<Value, String> {
    check_action_frame(&params)?;
    let server = check_state(socket)?;
    action_on_running_coordinator_checked(
        socket,
        &server,
        params,
        busy_budget(),
        Duration::MAX,
        Some(&before_send),
    )
}

/// A prompt the coordinator submits in two steps (paste, then Enter).
fn two_step_prompt(params: &Value) -> bool {
    params["operation"] == "prompt" && params["submit"] == "two_step"
}

/// How long the CLI reads for the answer to an action.
fn action_read_limit(params: &Value) -> Duration {
    match params["operation"].as_str() {
        Some("launch") => LAUNCH_ACTION_TIMEOUT,
        // The answer, then up to the event wait for the output phases.
        Some("focus") => {
            COMMAND_TIMEOUT
                + Duration::from_secs(2)
                + crate::managed::core_action::FOCUS_EVENT_TIMEOUT
        }
        // A two-step prompt also waits for the provider to draw the paste
        // and settle, then sends the Enter.
        _ if two_step_prompt(params) => {
            ACTION_READ_LIMIT.saturating_add(crate::managed::core_action::TWO_STEP_READ_EXTRA)
        }
        _ => ACTION_READ_LIMIT,
    }
}

/// What must be left of the busy budget to send an action again. A resend is
/// cut to the budget left, and a two-step prompt cut below its whole read
/// limit reports a lost reply while the coordinator still delivers. So it is
/// sent again only if the whole limit fits; otherwise the busy answer is final.
fn busy_room(params: &Value, limit: Duration) -> Duration {
    if two_step_prompt(params) {
        limit
    } else {
        BUSY_ANSWER_WINDOW
    }
}

fn action_on_running_coordinator(
    socket: &Path,
    server: &ServerInfo,
    params: Value,
    budget: Duration,
    cap: Duration,
) -> Result<Value, String> {
    let paths = paths(socket, &server.state)?;
    send_action(&paths.listen, params, budget, cap)
}

fn action_on_running_coordinator_checked(
    socket: &Path,
    server: &ServerInfo,
    params: Value,
    budget: Duration,
    cap: Duration,
    before_send: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<Value, String> {
    let paths = paths(socket, &server.state)?;
    send_action_checked(&paths.listen, params, budget, cap, before_send)
}

/// Sends an action to the coordinator listening at `listen`, and sends it
/// again while the coordinator answers busy and the room rule allows it.
fn send_action(
    listen: &Path,
    params: Value,
    budget: Duration,
    cap: Duration,
) -> Result<Value, String> {
    send_action_checked(listen, params, budget, cap, None)
}

fn send_action_checked(
    listen: &Path,
    params: Value,
    budget: Duration,
    cap: Duration,
    before_send: Option<&dyn Fn() -> Result<(), String>>,
) -> Result<Value, String> {
    let timeout = action_read_limit(&params).min(cap);
    send_retrying_busy(budget, busy_room(&params, timeout), timeout, |limit| {
        if let Some(check) = before_send {
            check()?;
        }
        action_control_request(listen, params.clone(), limit, before_send)
            .map_err(action_request_failure)
    })
}

// ------------------------------------------------------------- busy retries

/// What `execute` answers when it could not start before its pre-dispatch
/// wait ran out. Nothing was sent, so the same request may be sent again.
const COORDINATOR_BUSY: &str = crate::managed::core_action::COORDINATOR_BUSY;
const BUSY_FIRST_DELAY: Duration = Duration::from_millis(100);
const BUSY_LAST_DELAY: Duration = Duration::from_millis(500);
/// A request is sent again only if the coordinator can still refuse it again
/// before the budget ends: its wait, plus time for the answer to travel.
const BUSY_ANSWER_WINDOW: Duration =
    crate::managed::core_action::PRE_DISPATCH_WAIT.saturating_add(Duration::from_millis(500));

/// Where this process was entered. It decides whether a busy coordinator is
/// asked again. Only the entry points that must not wait name themselves
/// (`Rpc`, `Api`, `Ui`); a process that never calls `enter` has the budget of
/// `LocalCli`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    /// A person's `masil-agent agent ...` command. Also any process that
    /// never named its entry point: scheduled actions inside the coordinator,
    /// `layout`, `worktree`.
    LocalCli,
    /// `agent rpc`. It answers busy in its envelope; the endpoint's caller
    /// sends a new call.
    Rpc,
    /// A verb run for the extension API or MCP (`MASIL_API_CALL`).
    Api,
    /// The managed screen and its sidebar, from `agent ui|sidebar` or the
    /// top-level `--socket S ui|sidebar`.
    Ui,
}

impl Entry {
    /// The entry point of the `agent` command `command`.
    pub(crate) fn of(command: &str, api_call: bool) -> Self {
        match command {
            "rpc" => Self::Rpc,
            "ui" | "sidebar" => Self::Ui,
            _ if api_call => Self::Api,
            _ => Self::LocalCli,
        }
    }

    /// How long, from its first attempt, this entry point keeps sending a
    /// request the coordinator refuses as busy. The local CLI gets the launch
    /// limit, the longest it waits for any one answer already.
    pub(crate) const fn busy_budget(self) -> Duration {
        match self {
            Self::LocalCli => LAUNCH_ACTION_TIMEOUT,
            Self::Rpc | Self::Api | Self::Ui => Duration::ZERO,
        }
    }
}

static ENTRY: OnceLock<Entry> = OnceLock::new();

/// Records how this process was entered. Only the first call counts.
pub(crate) fn enter(entry: Entry) {
    let _ = ENTRY.set(entry);
}

/// The busy budget of this process: that of the local CLI, unless `enter`
/// named an entry point that does not retry.
pub(crate) fn busy_budget() -> Duration {
    budget_of(ENTRY.get().copied())
}

fn budget_of(entry: Option<Entry>) -> Duration {
    entry.unwrap_or(Entry::LocalCli).busy_budget()
}

/// The pause before sending again after the `refusals`th busy answer: 100 ms,
/// doubled each time up to 500 ms.
fn busy_delay(refusals: u32) -> Duration {
    BUSY_FIRST_DELAY
        .saturating_mul(1 << refusals.saturating_sub(1).min(3))
        .min(BUSY_LAST_DELAY)
}

/// The busy answers one request has had, and the time left to try again in.
pub(crate) struct BusyRetry {
    started: Instant,
    budget: Duration,
    /// What must be left of the budget to send again.
    room: Duration,
    refusals: u32,
}

impl BusyRetry {
    /// Counts from now. A zero budget never sends again. A request is sent
    /// again while the budget leaves room for the coordinator's next busy
    /// answer.
    pub(crate) fn new(budget: Duration) -> Self {
        Self::with_room(budget, BUSY_ANSWER_WINDOW)
    }

    /// As `new`, with the budget `room` that must be left to send again. A
    /// caller that never cuts its read limit gives the whole limit, so a
    /// request it sent is never given up on before the coordinator is done
    /// with it.
    pub(crate) fn with_room(budget: Duration, room: Duration) -> Self {
        Self {
            started: Instant::now(),
            budget,
            room,
            refusals: 0,
        }
    }

    /// The read limit for the next attempt. The first attempt and any attempt
    /// without a budget keep their usual limit. One sent again after a busy
    /// answer is cut to the budget that is left.
    pub(crate) fn limit(&self, usual: Duration) -> Duration {
        self.limit_at(usual, self.started.elapsed())
    }

    fn limit_at(&self, usual: Duration, elapsed: Duration) -> Duration {
        if self.budget.is_zero() || self.refusals == 0 {
            usual
        } else {
            usual.min(self.budget.saturating_sub(elapsed))
        }
    }

    /// As `limit`, for a caller that spends time between `wait_after` and the
    /// send (an interrupt plans again). None when what is left no longer
    /// holds another busy answer, and the request should not be sent.
    pub(crate) fn limit_with_room(&self, usual: Duration) -> Option<Duration> {
        self.limit_with_room_at(usual, self.started.elapsed())
    }

    fn limit_with_room_at(&self, usual: Duration, elapsed: Duration) -> Option<Duration> {
        let limit = self.limit_at(usual, elapsed);
        (self.budget.is_zero() || self.refusals == 0 || limit >= self.room).then_some(limit)
    }

    /// The pause before sending again after `error`. None when `error` is
    /// final: it is not the busy answer, there is no budget, or the budget
    /// no longer leaves room for another answer.
    pub(crate) fn wait_after(&mut self, error: &str) -> Option<Duration> {
        self.wait_at(error, self.started.elapsed())
    }

    fn wait_at(&mut self, error: &str, elapsed: Duration) -> Option<Duration> {
        if self.budget.is_zero() || error != COORDINATOR_BUSY {
            return None;
        }
        self.refusals = self.refusals.saturating_add(1);
        let wait = busy_delay(self.refusals);
        let left = self.budget.checked_sub(elapsed.checked_add(wait)?)?;
        (left >= self.room).then_some(wait)
    }

    /// The error to report once no further attempt is made. With a budget, a
    /// busy answer says the request was not delivered and had no effect.
    pub(crate) fn last(&self, error: String) -> String {
        self.last_at(error, self.started.elapsed())
    }

    fn last_at(&self, error: String, elapsed: Duration) -> String {
        if self.budget.is_zero() || error != COORDINATOR_BUSY {
            return error;
        }
        format!(
            "coordinator_busy: another action held the coordinator for {} s; the request was not delivered and had no effect",
            elapsed.as_secs()
        )
    }
}

/// Sends with `send`, which is given the read limit for the attempt, and
/// sends again after a pause while the coordinator answers busy and `budget`
/// leaves `room` after the pause. Every attempt starts from the same request.
fn send_retrying_busy(
    budget: Duration,
    room: Duration,
    usual: Duration,
    mut send: impl FnMut(Duration) -> Result<Value, String>,
) -> Result<Value, String> {
    let mut busy = BusyRetry::with_room(budget, room);
    loop {
        let error = match send(busy.limit(usual)) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        match busy.wait_after(&error) {
            Some(wait) => std::thread::sleep(wait),
            None => return Err(busy.last(error)),
        }
    }
}

/// The running coordinator's resident extensions; None if none runs.
pub(crate) fn extensions_status(socket: &Path) -> Option<Value> {
    let state = crate::managed::state_base().ok()?;
    let paths = paths(socket, &state).ok()?;
    request(&paths.listen, "extensions_status", HELLO_TIMEOUT).ok()
}

/// What the running coordinator's links are doing; None if none runs.
pub(crate) fn links_status(socket: &Path) -> Option<Value> {
    let state = crate::managed::state_base().ok()?;
    let paths = paths(socket, &state).ok()?;
    request(&paths.listen, "links_status", HELLO_TIMEOUT).ok()
}

fn hello(listen: &Path) -> Option<Value> {
    request(listen, "hello", HELLO_TIMEOUT).ok()
}

enum Probe {
    Answer(Value),
    /// A live coordinator replied with an error, such as being busy.
    Busy,
    /// No reply: nothing accepted the connection, or the reply did not come.
    Silent,
}

fn probe(listen: &Path, timeout: Duration) -> Probe {
    match request(listen, "hello", timeout) {
        Ok(value) => Probe::Answer(value),
        Err(error) if !error.starts_with("coordinator_unavailable") => Probe::Busy,
        Err(_) => Probe::Silent,
    }
}

fn wait_unlocked(lock: &Path, limit: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + limit;
    while lock_held(lock)? {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(true)
}

fn signal_holder(lock: &Path, signal: libc::c_int) -> bool {
    let Some(pid) = holder(lock)
        .and_then(|record| record["pid"].as_i64())
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pid| *pid > 1)
    else {
        return false;
    };
    // SAFETY: kill with a positive pid of a process recorded by this user.
    unsafe { libc::kill(pid, signal) == 0 }
}

fn current(value: &Value, server: &ServerInfo) -> bool {
    value["boot"] == server.boot.as_str()
        && value["server_pid"].as_i64() == Some(i64::from(server.pid))
        // One started under another state directory of the server is
        // replaced. Canonical, so one directory written two ways matches.
        && value["state_dir"]
            .as_str()
            .and_then(|state| canonical(Path::new(state)))
            == canonical(&server.state)
        && value["generation"]
            .as_u64()
            .is_some_and(|g| g >= GENERATION)
        && value["action_protocol"].as_u64() == Some(crate::managed::core_action::ACTION_PROTOCOL)
        && exe_unchanged(&value["exe"])
}

/// The executable this process runs, as a path and the file's identity, so
/// a rebuilt binary is noticed and its coordinator replaced.
pub(crate) fn exe_identity() -> Value {
    let Ok(path) = std::env::current_exe().and_then(|path| path.canonicalize()) else {
        return Value::Null;
    };
    match fs::metadata(&path) {
        Ok(metadata) => json!({
            "path": path,
            "dev": metadata.dev(),
            "ino": metadata.ino(),
            "size": metadata.size(),
            "mtime_ns": metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128,
        }),
        Err(_) => Value::Null,
    }
}

/// Whether the file a coordinator recorded as its executable is still the
/// same file. A replacement starts a new coordinator for every server so its
/// code and its core action protocol move together.
pub(crate) fn exe_unchanged(recorded: &Value) -> bool {
    let Some(path) = recorded["path"].as_str() else {
        return false;
    };
    fs::metadata(path).is_ok_and(|metadata| {
        recorded["dev"].as_u64() == Some(metadata.dev())
            && recorded["ino"].as_u64() == Some(metadata.ino())
            && recorded["size"].as_u64() == Some(metadata.size())
            && recorded["mtime_ns"].as_i64().map(i128::from)
                == Some(metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128)
    })
}

/// Reports the coordinator for `socket` without starting, stopping or
/// replacing anything.
pub(crate) fn status(socket: &Path) -> Result<Value, String> {
    let server = server_info(socket)?;
    let paths = match paths(socket, &server.state) {
        Ok(paths) => paths,
        Err(error) if error.starts_with("coordinator_socket_path_too_long") => {
            return Ok(json!({"state": "socket_path_too_long", "detail": error}));
        }
        Err(error) => return Err(error),
    };
    let features =
        crate::managed::coordinator_features(&server.state, &paths.server).unwrap_or_default();
    let mut report = match request(&paths.listen, "status", HELLO_TIMEOUT) {
        Ok(value) if current(&value, &server) => json!({"state": "running", "coordinator": value}),
        Ok(value) => json!({"state": "stale", "coordinator": value}),
        Err(_) if lock_held(&paths.lock)? => {
            json!({"state": "unresponsive", "holder": holder(&paths.lock)})
        }
        Err(_) if !features.is_empty() => json!({"state": "enabled_but_not_running"}),
        Err(_) => json!({"state": "not_running"}),
    };
    report["server_boot"] = json!(server.boot);
    report["state_dir"] = json!(server.state);
    report["features"] = json!(features);
    report["socket"] = json!(paths.listen);
    Ok(report)
}

/// The server, if this process uses its state directory; a command with
/// another one would act on a store the server never reads.
pub(crate) fn check_state(socket: &Path) -> Result<ServerInfo, String> {
    check_server_state(server_info(socket)?)
}

/// `check_state` for a server whose info the caller already has.
fn check_server_state(server: ServerInfo) -> Result<ServerInfo, String> {
    let own = crate::managed::state_base()?;
    // Canonical even before the directory exists: an endpoint that took the
    // server's directory holds it as /private/tmp/... where the server's
    // environment says /tmp/....
    let resolve = |path: &Path| path.canonicalize().ok().or_else(|| canonical(path));
    let same_state = match (resolve(&own), resolve(&server.state)) {
        (Some(own), Some(theirs)) => own == theirs,
        _ => own == server.state,
    };
    if !same_state {
        return Err(format!(
            "coordinator_state_mismatch: this command uses {} but the server uses {}; run it with the server's XDG_STATE_HOME and HOME",
            own.display(),
            server.state.display()
        ));
    }
    Ok(server)
}

/// Starts the coordinator for `socket` unless a current one answers. Only
/// mutating commands call this. A coordinator of an earlier server boot or
/// an older generation is stopped and replaced; a stuck one is nudged to
/// rebind its socket, then terminated.
pub(crate) fn ensure(socket: &Path) -> Result<Value, String> {
    ensure_with_autosave(socket, true)
}

fn ensure_with_autosave(socket: &Path, start_autosave: bool) -> Result<Value, String> {
    ensure_checked(socket, start_autosave).map(|(value, _)| value)
}

/// `ensure` plus the server info it checked, so a caller that goes on to
/// send a request does not run `check_state` a second time.
fn ensure_checked(socket: &Path, start_autosave: bool) -> Result<(Value, ServerInfo), String> {
    let server = check_state(socket)?;
    let value = ensure_server(socket, &server, start_autosave)?;
    Ok((value, server))
}

fn ensure_server(
    socket: &Path,
    server: &ServerInfo,
    start_autosave: bool,
) -> Result<Value, String> {
    add_boot_setting_warn(socket, &server.state, start_autosave);
    let paths = paths(socket, &server.state)?;
    private_directory(
        paths
            .lock
            .parent()
            .ok_or("coordinator lock has no directory")?,
    )?;
    match hello(&paths.listen) {
        Some(value) if current(&value, server) => return Ok(value),
        Some(_) => {
            let _ = request(&paths.listen, "stop", HELLO_TIMEOUT);
            if !wait_unlocked(&paths.lock, SPAWN_WAIT)? {
                signal_holder(&paths.lock, libc::SIGTERM);
                wait_unlocked(&paths.lock, SPAWN_WAIT)?;
            }
        }
        None if lock_held(&paths.lock)? => {
            // A holder that has not recorded its boot is still starting.
            if holder(&paths.lock).is_none_or(|record| record.get("boot").is_none()) {
                let deadline = Instant::now() + SPAWN_WAIT + COMMAND_TIMEOUT;
                while Instant::now() < deadline {
                    if let Some(value) = hello(&paths.listen).filter(|v| current(v, server)) {
                        return Ok(value);
                    }
                    // A coordinator that died during start leaves nothing to wait for.
                    if !lock_held(&paths.lock)? {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let same_boot =
                holder(&paths.lock).is_some_and(|record| record["boot"] == server.boot.as_str());
            if same_boot && signal_holder(&paths.lock, libc::SIGUSR1) {
                // The holder rebinds a socket that was removed under it.
                let deadline = Instant::now() + NUDGE_WAIT;
                while Instant::now() < deadline {
                    if let Some(value) = hello(&paths.listen).filter(|v| current(v, server)) {
                        return Ok(value);
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            match probe(&paths.listen, COMMAND_TIMEOUT) {
                Probe::Answer(value) if current(&value, server) => return Ok(value),
                // Alive but busy: never terminate a working process.
                Probe::Busy => {
                    return Err("coordinator_unavailable: the coordinator is busy; retry".into());
                }
                _ => {}
            }
            signal_holder(&paths.lock, libc::SIGTERM);
            wait_unlocked(&paths.lock, SPAWN_WAIT)?;
        }
        None => {}
    }
    // One spawner at a time: callers that arrive together wait here and
    // find the coordinator the first one started.
    let mut spawn_lock = paths.lock.as_os_str().to_owned();
    spawn_lock.push(".spawn");
    let _spawning = acquire(Path::new(&spawn_lock), SPAWN_WAIT + LOCK_RETRY)?;
    if let Some(value) = hello(&paths.listen).filter(|v| current(v, server)) {
        return Ok(value);
    }
    spawn(socket, &paths, server)?;
    let deadline = Instant::now() + SPAWN_WAIT;
    loop {
        if let Some(value) = hello(&paths.listen).filter(|v| current(v, server)) {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "coordinator_unavailable: the coordinator did not start; see {}",
                paths.log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn idle_seconds() -> u64 {
    std::env::var("MASIL_AGENTD_IDLE_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| (1..=3600).contains(seconds))
        .unwrap_or(0)
}

/// The quiet watch tick in milliseconds; 0 keeps the default. For tests.
fn watch_ms() -> u64 {
    std::env::var("MASIL_AGENTD_WATCH_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| (100..=60_000).contains(ms))
        .unwrap_or(0)
}

fn spawn(socket: &Path, paths: &Paths, server: &ServerInfo) -> Result<(), String> {
    let agent = std::env::current_exe()
        .map(|path| {
            // Linux names a replaced executable "<path> (deleted)"; the new
            // one at the same path is the one to start.
            match path
                .to_str()
                .and_then(|text| text.strip_suffix(" (deleted)"))
            {
                Some(text) => PathBuf::from(text),
                None => path,
            }
        })
        .and_then(|path| path.canonicalize())
        .map_err(|error| format!("locating masil-agent: {error}"))?;
    let text = |path: &Path, what: &str| -> Result<String, String> {
        let text = path
            .to_str()
            .ok_or_else(|| format!("invalid_argument: the {what} path is not UTF-8"))?;
        // tmux ends a command at an argument that ends in ';'.
        if text.ends_with(';') {
            return Err(format!("invalid_argument: the {what} path ends in ';'"));
        }
        Ok(text.to_owned())
    };
    let agent = text(&agent, "masil-agent")?;
    let server_socket = text(&paths.server, "server socket")?;
    let state = text(&server.state, "state")?;
    let idle = idle_seconds().to_string();
    let watch = watch_ms().to_string();
    // Values arrive as run-shell arguments, which tmux substitutes without
    // expanding them again; q/s quotes each for the shell. A missing binary
    // exits 0, because a non-zero job status is printed into the pane.
    let script = "[ -x #{q/s:1} ] || exit 0; exec #{q/s:1} agentd --socket #{q/s:2} --state-dir #{q/s:3} --idle-seconds #{q/s:4} --watch-ms #{q/s:5} </dev/null >/dev/null 2>&1";
    masil(
        socket,
        &[
            "run-shell",
            "-b",
            script,
            &agent,
            &server_socket,
            &state,
            &idle,
            &watch,
        ],
    )
    .map(drop)
}

/// Starts the coordinator without waiting, unless one answers or holds the
/// lock (starting or stuck). For commands that must not wait on it.
pub(crate) fn spawn_detached(socket: &Path) {
    let Ok(server) = check_state(socket) else {
        return;
    };
    add_boot_setting_warn(socket, &server.state, true);
    let Ok(paths) = paths(socket, &server.state) else {
        return;
    };
    if hello(&paths.listen).is_some() || lock_held(&paths.lock).unwrap_or(true) {
        return;
    }
    if paths
        .lock
        .parent()
        .is_some_and(|directory| private_directory(directory).is_ok())
    {
        let _ = spawn(socket, &paths, &server);
    }
}

/// Updates the boot marker, then asks a running coordinator to read its
/// features and detection manifests again. Never starts one.
pub(crate) fn reload(socket: &Path) {
    let Ok(server) = check_state(socket) else {
        return;
    };
    sync_boot_setting_warn(socket, &server.state);
    if let Ok(paths) = paths(socket, &server.state) {
        let _ = request(&paths.listen, "reload", HELLO_TIMEOUT);
    }
}

fn sync_boot_setting_warn(socket: &Path, state: &Path) {
    if let Err(error) = sync_boot_setting(socket, state, true, true) {
        eprintln!("masil-agent: could not update {BOOT_OPTION}: {error}");
    }
}

/// Coordinator side: stderr is /dev/null here, so a failure goes to the log.
fn sync_boot_setting_logged(socket: &Path, state: &Path, log_path: &Path) {
    if let Err(error) = sync_boot_setting(socket, state, true, true) {
        log(
            log_path,
            &format!("could not update {BOOT_OPTION}: {error}"),
        );
    }
}

fn add_boot_setting_warn(socket: &Path, state: &Path, start_autosave: bool) {
    if let Err(error) = sync_boot_setting(socket, state, false, start_autosave) {
        eprintln!("masil-agent: could not update {BOOT_OPTION}: {error}");
    }
}

/// Reconciles this socket's marker entry with its features. Start and revive
/// paths never remove an entry, while feature changes do. Callers that are
/// not themselves autosave also launch a saver when features are enabled.
fn sync_boot_setting(
    socket: &Path,
    state: &Path,
    remove_when_disabled: bool,
    start_autosave: bool,
) -> Result<(), String> {
    let socket = socket
        .canonicalize()
        .map_err(|error| format!("server_unreachable: native socket: {error}"))?;
    let socket_text = socket
        .to_str()
        .ok_or("invalid_argument: the server socket path is not UTF-8")?;
    let enabled = !crate::managed::coordinator_features(state, &socket)?.is_empty();
    if !enabled && !remove_when_disabled {
        return Ok(());
    }
    let mut errors = Vec::new();
    let mut marker = None;
    match crate::ui::settings::store::settings_path() {
        Some(path) => match crate::ui::settings::store::update_socket_marker(
            &path,
            BOOT_OPTION,
            socket_text,
            enabled,
        ) {
            Ok(value) => marker = Some(value),
            Err(error) => {
                errors.push(error);
            }
        },
        None => errors.push("no configuration directory".to_owned()),
    }
    let marker = match marker {
        Some(marker) => Some(marker),
        None => match masil(
            &socket,
            &["display-message", "-p", "#{@masil-coordinator-boot}"],
        ) {
            Ok(current) => {
                let current = current.trim_end_matches(['\r', '\n']);
                let current = (!current.is_empty()).then_some(current);
                // The live value is not pruned: it goes with this server.
                match crate::ui::settings::store::changed_socket_marker(
                    current,
                    socket_text,
                    enabled,
                    |_| true,
                ) {
                    Ok(value) => {
                        let changed = value.as_deref() != current;
                        Some((value, changed))
                    }
                    Err(error) => {
                        errors.push(error);
                        None
                    }
                }
            }
            Err(error) => {
                errors.push(error);
                None
            }
        },
    };
    let marker_changed = marker.as_ref().is_some_and(|(_, changed)| *changed);
    if let Some((marker, true)) = marker {
        let live = match marker {
            Some(value) => masil(&socket, &["set-option", "-gq", BOOT_OPTION, value.as_str()]),
            None => masil(&socket, &["set-option", "-gqu", BOOT_OPTION]),
        };
        if let Err(error) = live {
            errors.push(error);
        }
    }
    if start_autosave
        && enabled
        && marker_changed
        && let Err(error) = crate::session::start_autosave(socket_text)
    {
        errors.push(format!("could not start session autosave: {error}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Tells a running coordinator that the inbox changed. Never starts one,
/// waits at most 50 ms and ignores every failure.
pub(crate) fn poke(socket: &Path) {
    signal(socket, "poke");
}

/// Tells a running coordinator that events were read, so only its badge
/// count can have changed. As `poke`, never starts one.
pub(crate) fn recount(socket: &Path) {
    signal(socket, "recount");
}

fn signal(socket: &Path, method: &str) {
    let Ok(state) = crate::managed::state_base() else {
        return;
    };
    let Ok(paths) = paths(socket, &state) else {
        return;
    };
    let Ok(mut stream) = StdUnixStream::connect(&paths.listen) else {
        return;
    };
    let timeout = Some(Duration::from_millis(50));
    if stream.set_write_timeout(timeout).is_err() || stream.set_read_timeout(timeout).is_err() {
        return;
    }
    let body = json!({"v": 1, "id": method, "method": method}).to_string();
    let _ = stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()));
}

/// Stops a running coordinator for `socket`; reports `not_running` if none.
pub(crate) fn stop(socket: &Path) -> Result<Value, String> {
    let server = server_info(socket)?;
    let paths = paths(socket, &server.state)?;
    if request(&paths.listen, "stop", HELLO_TIMEOUT).is_err() && !lock_held(&paths.lock)? {
        return Ok(json!({"state": "not_running"}));
    }
    if !wait_unlocked(&paths.lock, SPAWN_WAIT)? {
        signal_holder(&paths.lock, libc::SIGTERM);
        if !wait_unlocked(&paths.lock, SPAWN_WAIT)? {
            return Err("coordinator_unavailable: the coordinator did not stop".into());
        }
    }
    Ok(json!({"state": "stopped"}))
}

/// For autosave while the inbox is on: brings back a coordinator that ended
/// or runs a replaced executable. A current one costs one hello and no
/// process; a store that a newer masil-agent upgraded starts nothing.
pub(crate) fn revive(socket: &Path) {
    let Ok(state) = crate::managed::state_base() else {
        return;
    };
    let Ok(paths) = paths(socket, &state) else {
        return;
    };
    let answering = hello(&paths.listen).is_some_and(|value| {
        value["generation"]
            .as_u64()
            .is_some_and(|generation| generation >= GENERATION)
            && value["action_protocol"].as_u64()
                == Some(crate::managed::core_action::ACTION_PROTOCOL)
            && exe_unchanged(&value["exe"])
    });
    if !answering {
        restart_if_enabled(socket);
    }
}

/// Starts the coordinator after a server (re)start when a feature that needs
/// it is switched on. Called by session autosave; creates nothing and
/// starts nothing otherwise.
pub(crate) fn restart_if_enabled(socket: &Path) {
    // Autosave runs in the server's environment, so its own state directory
    // is the server's; no masil process starts unless a feature is on.
    let enabled = crate::managed::state_base()
        .and_then(|base| crate::managed::coordinator_features(&base, socket))
        .is_ok_and(|features| !features.is_empty());
    if enabled {
        let _ = ensure_with_autosave(socket, false);
    }
}

// -------------------------------------------------------------------- server

struct Options {
    socket: PathBuf,
    state: PathBuf,
    idle: Duration,
    watch: Duration,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut socket = None;
    let mut state = None;
    let mut idle = 0u64;
    let mut watch = 0u64;
    let mut index = 0;
    while index < args.len() {
        let value = args.get(index + 1).ok_or("missing value")?;
        match args[index].as_str() {
            "--socket" => socket = Some(PathBuf::from(value)),
            "--state-dir" => state = Some(PathBuf::from(value)),
            "--idle-seconds" => idle = value.parse().map_err(|_| "invalid idle seconds")?,
            "--watch-ms" => watch = value.parse().map_err(|_| "invalid watch interval")?,
            _ => {
                return Err(
                    "usage: masil-agent agentd --socket S --state-dir DIR --idle-seconds N [--watch-ms N]"
                        .into(),
                );
            }
        }
        index += 2;
    }
    let socket = socket
        .filter(|path| path.is_absolute())
        .ok_or("--socket must be absolute")?;
    let state = state
        .filter(|path| path.is_absolute())
        .ok_or("--state-dir must be absolute")?;
    let idle = if (1..=3600).contains(&idle) {
        Duration::from_secs(idle)
    } else {
        DEFAULT_IDLE
    };
    let watch = if (100..=60_000).contains(&watch) {
        Duration::from_millis(watch)
    } else {
        DEFAULT_WATCH
    };
    Ok(Options {
        socket,
        state,
        idle,
        watch,
    })
}

fn log(path: &Path, message: &str) {
    if fs::metadata(path).is_ok_and(|metadata| metadata.len() > LOG_LIMIT) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = fs::rename(path, PathBuf::from(old));
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
    {
        let _ = writeln!(file, "{} pid {} {message}", now_ms(), std::process::id());
    }
}

/// Keeps only the allowed environment. Runs before any thread exists.
fn rebuild_environment() {
    let drop: Vec<_> = std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| {
            let text = name.to_string_lossy();
            !ENV_ALLOW.contains(&text.as_ref()) && !text.starts_with("LC_")
        })
        .collect();
    for name in drop {
        // SAFETY: called before the runtime or any other thread starts.
        unsafe { std::env::remove_var(name) };
    }
    let _ = std::env::set_current_dir("/");
}

fn raise_file_limit() -> usize {
    // SAFETY: getrlimit/setrlimit with a valid struct.
    unsafe {
        let mut limit: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return CLIENT_LIMIT;
        }
        let wanted = limit.rlim_max.min(4096);
        if limit.rlim_cur < wanted {
            let raised = libc::rlimit {
                rlim_cur: wanted,
                rlim_max: limit.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                limit.rlim_cur = wanted;
            }
        }
        (limit.rlim_cur as usize)
            .saturating_sub(32)
            .clamp(1, CLIENT_LIMIT)
    }
}

/// The coordinator process. Every path ends with status 0: a non-zero
/// run-shell job status is printed into the user's pane.
pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    // Signals that arrive before the runtime handles them are ignored rather
    // than killing the process; the parent watch covers a server that exits
    // in that window.
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGUSR1] {
        // SAFETY: installing SIG_IGN has no preconditions.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
    let Ok(options) = parse(args) else {
        return Ok(0);
    };
    let Ok(paths) = paths(&options.socket, &options.state) else {
        return Ok(0);
    };
    if paths
        .lock
        .parent()
        .is_none_or(|directory| private_directory(directory).is_err())
    {
        return Ok(0);
    }
    let log_path = paths.log.clone();
    std::panic::set_hook(Box::new(move |info| {
        log(&log_path, &format!("panic: {info}"));
        // No resident extension outlives the process.
        crate::api::ext::sweep_on_panic();
        std::process::exit(0);
    }));
    rebuild_environment();
    let limit = raise_file_limit();
    if let Err(error) = serve(options, &paths, limit) {
        log(&paths.log, &error);
    }
    Ok(0)
}

fn serve(options: Options, paths: &Paths, limit: usize) -> Result<(), String> {
    let Some(lock) = acquire(&paths.lock, LOCK_RETRY)? else {
        return Ok(());
    };
    // The record names this process from the moment it holds the lock, so no
    // caller signals a previous holder's pid, which may have been reused.
    let started = now_ms();
    write_starting(&lock, started)?;
    let result = serve_locked(&options, paths, limit, &lock, started);
    clear_record(&lock);
    drop(lock);
    result
}

fn serve_locked(
    options: &Options,
    paths: &Paths,
    limit: usize,
    lock: &File,
    started: u64,
) -> Result<(), String> {
    let server = server_info(&options.socket)?;
    if server.state != options.state {
        return Err(format!(
            "the server's state directory is now {}, not {}",
            server.state.display(),
            options.state.display()
        ));
    }
    // SAFETY: getppid has no preconditions.
    if unsafe { libc::getppid() } != server.pid {
        return Err("not started by the server's run-shell; exiting".into());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let result = runtime.block_on(async {
        let mut signals = Signals::new()?;
        watch_parent(server.pid)?;
        let (listener, guard) = bind(&paths.listen)?;
        let action_locks = Arc::new(crate::managed::core_action::PaneActionLocks::default());
        let actions = Arc::new(crate::managed::core_action::CoordinatorActions::new(
            options.socket.clone(),
            action_locks.clone(),
        ));
        let shared = Arc::new(Shared {
            identity: json!({
                "generation": GENERATION,
                "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
                "pid": std::process::id(),
                "server_pid": server.pid,
                "boot": server.boot,
                "state_dir": options.state,
                "detection_dir": crate::detection::override_directory(),
                "started_ms": started,
                "exe": exe_identity(),
            }),
            features: std::sync::Mutex::new(Vec::new()),
            control: Arc::new(crate::managed::resident::WatchControl {
                action_locks,
                actions: Some(actions.clone()),
                ..Default::default()
            }),
            actions,
            reload: tokio::sync::Notify::new(),
            stop: Arc::new(tokio::sync::Notify::new()),
            last_active: Arc::new(std::sync::Mutex::new(Instant::now())),
            watch: std::sync::Mutex::new(None),
            scheduler: std::sync::Mutex::new(None),
            schedule_wake: Arc::new(tokio::sync::Notify::new()),
            links: Arc::default(),
            residents: Arc::default(),
            query: Arc::new(crate::managed::query::Service::new(
                options.socket.clone(),
                options.state.clone(),
                exe_identity(),
                crate::detection::override_directory(),
                {
                    let path = paths.log.clone();
                    Arc::new(move |message: &str| log(&path, message))
                },
            )),
        });
        shared.actions.start().await;
        shared.query.reload().await;
        // The record carries `boot` only once startup is done. A caller that
        // sees `boot` assumes the accept loop is about to answer, and does not
        // wait for a coordinator that is still starting.
        write_record(lock, &server, started)?;
        let supervisor = tokio::spawn(supervise(
            shared.clone(),
            options.socket.clone(),
            options.state.clone(),
            options.watch,
            paths.log.clone(),
        ));
        let result = accept_loop(
            listener,
            guard,
            &paths.listen,
            &shared,
            &mut signals,
            options.idle,
            limit,
            &paths.log,
        )
        .await;
        supervisor.abort();
        shared.actions.stop().await;
        stop_scheduler(&shared);
        shared.links.stop();
        // Its last act settles what came from the endpoints.
        shared.links.stopped(DEADLINE).await;
        // Each extension gets TERM, and KILL 2 s later.
        shared.residents.stop();
        shared.residents.stopped(DEADLINE).await;
        // A pass that wrote a tracked state also writes its inbox event:
        // let it finish rather than drop it half way.
        shared.control.stopping.store(true, Ordering::SeqCst);
        shared.control.wake.notify_one();
        let watch = shared.watch.lock().ok().and_then(|mut watch| watch.take());
        if let Some(watch) = watch {
            let _ = tokio::time::timeout(DEADLINE, watch).await;
        }
        result
    });
    // Dropping the runtime waits for blocking jobs. The caller holds the lock
    // until this returns, so cap the wait.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// What the accept loop, the clients and the supervisor share.
struct Shared {
    identity: Value,
    features: std::sync::Mutex<Vec<String>>,
    control: Arc<crate::managed::resident::WatchControl>,
    /// The single core-ledger connection and its ordered action dispatcher.
    actions: Arc<crate::managed::core_action::CoordinatorActions>,
    /// Wakes the supervisor to read the features again.
    reload: tokio::sync::Notify,
    stop: Arc<tokio::sync::Notify>,
    last_active: Arc<std::sync::Mutex<Instant>>,
    /// The running screen watch, awaited when the process ends.
    watch: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The scheduler thread's stop flag, while one runs.
    scheduler: std::sync::Mutex<Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>>,
    /// Wakes the scheduler to read the schedules again.
    schedule_wake: Arc<tokio::sync::Notify>,
    /// Connections to endpoints (P8b).
    links: Arc<crate::managed::links::Links>,
    /// Resident extensions (P9).
    residents: Arc<crate::api::ext::Residents>,
    /// Answers `agent list` and `agent get` from a snapshot.
    query: Arc<crate::managed::query::Service>,
}

impl Shared {
    fn identity(&self) -> Value {
        let mut identity = self.identity.clone();
        identity["features"] = json!(self.features());
        identity["action_bridge"] = self.actions.status();
        identity
    }

    fn features(&self) -> Vec<String> {
        self.features
            .lock()
            .map(|features| features.clone())
            .unwrap_or_default()
    }
}

/// Keeps the work in step with the store's features: the screen watch runs
/// while the inbox is on or an `--answers` run lives. Also ends the process when its executable was
/// replaced, so the next start runs the new one.
async fn supervise(
    shared: Arc<Shared>,
    socket: PathBuf,
    state: PathBuf,
    watch: Duration,
    log_path: PathBuf,
) {
    let mut announced: Option<Vec<String>> = None;
    loop {
        let mut features_changed = false;
        let (socket_for_read, state_for_read) = (socket.clone(), state.clone());
        // A failed read keeps the last list.
        if let Ok(Ok(features)) = tokio::task::spawn_blocking(move || {
            crate::managed::coordinator_features(&state_for_read, &socket_for_read)
        })
        .await
            && let Ok(mut current) = shared.features.lock()
            && *current != features
        {
            if features.is_empty()
                && let Ok(mut last) = shared.last_active.lock()
            {
                // Idle time counts from the moment the last feature went.
                *last = Instant::now();
            }
            *current = features;
            features_changed = true;
        }
        if features_changed {
            let (socket_for_sync, state_for_sync) = (socket.clone(), state.clone());
            let sync_log = log_path.clone();
            let _ = tokio::task::spawn_blocking(move || {
                sync_boot_setting_logged(&socket_for_sync, &state_for_sync, &sync_log)
            })
            .await;
        }
        // The inbox, intelligence features, and `--answers` runs need the panes watched.
        let current_features = shared.features();
        let has_full_watch_feature = current_features
            .iter()
            .any(|feature| feature == "inbox" || is_intelligence_feature(feature));
        let wanted =
            has_full_watch_feature || current_features.iter().any(|feature| feature == "answers");
        // Without inbox or intelligence features, only the panes of `--answers` runs need the
        // watch. Set before a watch starts, so its first pass already knows.
        let answers_only =
            current_features.iter().any(|feature| feature == "answers") && !has_full_watch_feature;
        shared.control.auto_turn_checkpoint.store(
            current_features
                .iter()
                .any(|feature| feature == "auto_turn_checkpoint"),
            Ordering::SeqCst,
        );
        shared.control.audit_enabled.store(
            current_features.iter().any(|feature| feature == "audit"),
            Ordering::SeqCst,
        );
        shared.control.collision_enabled.store(
            current_features
                .iter()
                .any(|feature| feature == "collision"),
            Ordering::SeqCst,
        );
        shared.control.guard_enabled.store(
            current_features.iter().any(|feature| feature == "guard"),
            Ordering::SeqCst,
        );
        if shared
            .control
            .answers_only
            .swap(answers_only, Ordering::SeqCst)
            != answers_only
        {
            shared.control.wake.notify_one();
        }
        let stopped = match shared.watch.lock() {
            Ok(mut watcher) => {
                if wanted
                    && watcher
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                {
                    match crate::managed::Manager::resident(
                        socket.clone(),
                        watch,
                        shared.control.action_locks.clone(),
                    ) {
                        Ok(manager) => {
                            let path = log_path.clone();
                            *watcher = Some(tokio::spawn(crate::managed::resident::watch(
                                manager,
                                shared.control.clone(),
                                watch,
                                move |message: &str| log(&path, message),
                                shared.stop.clone(),
                            )));
                        }
                        Err(error) => log(&log_path, &format!("watch: {error}")),
                    }
                    None
                } else if wanted {
                    None
                } else {
                    watcher.take()
                }
            }
            Err(_) => None,
        };
        let features = shared.features();
        if announced.as_ref() != Some(&features) {
            let (socket, list) = (socket.clone(), features.join(","));
            let written = tokio::task::spawn_blocking(move || {
                if list.is_empty() {
                    masil(&socket, &["set-option", "-gqu", WANTED_OPTION])
                } else {
                    masil(&socket, &["set-option", "-gq", WANTED_OPTION, &list])
                }
            })
            .await;
            if matches!(written, Ok(Ok(_))) {
                announced = Some(features.clone());
            }
        }
        if features.iter().any(|feature| feature == "schedules") {
            start_scheduler(&shared, &socket, &log_path);
        } else {
            stop_scheduler(&shared);
        }
        if features.iter().any(|feature| feature == "remote") {
            let control = shared.control.clone();
            let poke: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                control.poked.store(true, Ordering::SeqCst);
                control.wake.notify_one();
            });
            let path = log_path.clone();
            let logger: Arc<dyn Fn(&str) + Send + Sync> =
                Arc::new(move |message: &str| log(&path, message));
            shared.links.start(socket.clone(), poke, logger);
            shared.links.wake();
        } else {
            shared.links.stop();
        }
        if features.iter().any(|feature| feature == "extensions") {
            let path = log_path.clone();
            let logger: Arc<dyn Fn(&str) + Send + Sync> =
                Arc::new(move |message: &str| log(&path, message));
            shared
                .residents
                .start(socket.clone(), shared.control.inbox_changed.clone(), logger);
            shared.residents.wake();
        } else {
            shared.residents.stop();
        }
        if let Some(handle) = stopped {
            handle.abort();
            // A badge write in flight lands before the clear below.
            let _ = handle.await;
            // The aborted watch could not clear its attention marks.
            if let Ok(manager) = crate::managed::Manager::new(socket.clone(), None) {
                crate::managed::resident::clear_all_marks(|args: Vec<String>| {
                    let manager = &manager;
                    async move {
                        let words: Vec<&str> = args.iter().map(String::as_str).collect();
                        manager.command(&words).await
                    }
                })
                .await;
            }
            // The inbox went off: no badge for it. A core that takes
            // summaries holds it as one, and the option stays unwritten. This
            // clear is not retried, so it waits for a running action to
            // release the connection. With no connection the core's cache is
            // already empty.
            let summary = match crate::managed::Manager::new(socket.clone(), None) {
                Ok(manager) => manager.summary_capable().await.unwrap_or(false),
                Err(_) => false,
            };
            if summary {
                let _ = shared
                    .actions
                    .publish_summary_within(BADGE_SUMMARY, None, BADGE_CLEAR_WAIT)
                    .await;
            } else {
                let socket = socket.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    masil(&socket, &["set-option", "-gqu", BADGE_OPTION])
                })
                .await;
            }
        }
        if !exe_unchanged(&shared.identity["exe"]) {
            log(&log_path, "the masil-agent executable changed; exiting");
            shared.stop.notify_one();
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(SUPERVISE_EVERY) => {}
            _ = shared.reload.notified() => {
                shared.control.reload.store(true, Ordering::SeqCst);
                shared.control.wake.notify_one();
                shared.schedule_wake.notify_one();
                shared.links.wake();
                shared.residents.wake();
                // The query engine reloads with the watch's.
                shared.query.reload().await;
            }
        }
    }
}

/// Starts the scheduler thread unless one runs.
fn start_scheduler(shared: &Arc<Shared>, socket: &Path, log_path: &Path) {
    let Ok(mut slot) = shared.scheduler.lock() else {
        return;
    };
    if slot
        .as_ref()
        .is_some_and(|(_, thread)| !thread.is_finished())
    {
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let control = shared.control.clone();
    let poke: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        control.poked.store(true, Ordering::SeqCst);
        control.wake.notify_one();
    });
    let path = log_path.to_owned();
    let logger: Arc<dyn Fn(&str) + Send + Sync> =
        Arc::new(move |message: &str| log(&path, message));
    let started = shared.identity["started_ms"].as_u64().unwrap_or(0);
    let (socket, wake, flag) = (
        socket.to_owned(),
        shared.schedule_wake.clone(),
        stop.clone(),
    );
    match std::thread::Builder::new()
        .name("scheduler".into())
        .spawn(move || crate::managed::schedules::serve(socket, started, wake, flag, poke, logger))
    {
        Ok(thread) => *slot = Some((stop, thread)),
        Err(error) => log(log_path, &format!("scheduler: {error}")),
    }
}

/// Asks the scheduler thread to return; actions it started run on.
fn stop_scheduler(shared: &Shared) {
    if let Ok(mut slot) = shared.scheduler.lock()
        && let Some((stop, _)) = slot.take()
    {
        stop.store(true, Ordering::SeqCst);
        shared.schedule_wake.notify_one();
    }
}

fn write_starting(lock: &File, started: u64) -> Result<(), String> {
    let record =
        json!({"pid": std::process::id(), "started_ms": started, "generation": GENERATION});
    let mut file = lock;
    file.set_len(0)
        .and_then(|()| file.write_all(record.to_string().as_bytes()))
        .map_err(|error| format!("coordinator lock record: {error}"))
}

fn clear_record(lock: &File) {
    let _ = lock.set_len(0);
}

fn write_record(lock: &File, server: &ServerInfo, started: u64) -> Result<(), String> {
    let record = json!({
        "pid": std::process::id(),
        "server_pid": server.pid,
        "boot": server.boot,
        "started_ms": started,
        "generation": GENERATION,
    });
    let mut file = lock;
    file.set_len(0)
        .and_then(|()| file.write_all(record.to_string().as_bytes()))
        .map_err(|error| format!("coordinator lock record: {error}"))
}

/// Binds the coordinator socket, replacing a leftover file only when nothing
/// answers on it. The caller holds the lock.
fn bind(path: &Path) -> Result<(std::os::unix::net::UnixListener, ipc::SocketGuard), String> {
    if fs::symlink_metadata(path).is_ok() {
        if StdUnixStream::connect(path).is_ok() {
            return Err("another process answers on the coordinator socket".into());
        }
        fs::remove_file(path).map_err(|error| format!("coordinator socket: {error}"))?;
    }
    ipc::bind_private_socket(path, "coordinator")
}

struct Signals {
    term: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    rebind: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> Result<Self, String> {
        use tokio::signal::unix::{SignalKind, signal};
        let make = |kind| signal(kind).map_err(|error| error.to_string());
        Ok(Self {
            term: make(SignalKind::terminate())?,
            interrupt: make(SignalKind::interrupt())?,
            hangup: make(SignalKind::hangup())?,
            rebind: make(SignalKind::user_defined1())?,
        })
    }
}

/// Sends this process SIGTERM when the server process exits, including a
/// kill -9 that skips the server's own SIGTERM to its jobs.
#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn watch_parent(server: libc::pid_t) -> Result<(), String> {
    // SAFETY: kqueue/kevent with valid arguments; the descriptor moves into
    // the thread that owns it.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let mut change: libc::kevent = unsafe { std::mem::zeroed() };
    change.ident = server as libc::uintptr_t;
    change.filter = libc::EVFILT_PROC;
    change.flags = libc::EV_ADD | libc::EV_ONESHOT;
    change.fflags = libc::NOTE_EXIT;
    let registered =
        unsafe { libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    // Registered first, then checked: a server that exited before
    // registration fails with ESRCH or is no longer the parent.
    if registered != 0 || unsafe { libc::getppid() } != server {
        unsafe { libc::close(queue) };
        return Err("the server exited during startup".into());
    }
    std::thread::Builder::new()
        .name("parent-watch".into())
        .spawn(move || {
            let mut event: libc::kevent = unsafe { std::mem::zeroed() };
            loop {
                let count = unsafe {
                    libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null())
                };
                if count > 0 {
                    break;
                }
                if count < 0
                    && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                {
                    break;
                }
            }
            unsafe {
                libc::kill(libc::getpid(), libc::SIGTERM);
            }
        })
        .map(drop)
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
fn watch_parent(server: libc::pid_t) -> Result<(), String> {
    // SAFETY: prctl with valid arguments; checked again after setting, since
    // the parent may already have exited.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) } != 0
        || unsafe { libc::getppid() } != server
    {
        return Err("the server exited during startup".into());
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "linux"
)))]
fn watch_parent(_server: libc::pid_t) -> Result<(), String> {
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    guard: ipc::SocketGuard,
    path: &Path,
    shared: &Arc<Shared>,
    signals: &mut Signals,
    idle: Duration,
    limit: usize,
    log_path: &Path,
) -> Result<(), String> {
    let mut listener =
        tokio::net::UnixListener::from_std(listener).map_err(|error| error.to_string())?;
    let mut guard = Some(guard);
    let clients = Arc::new(AtomicUsize::new(0));
    // Clients that asked for more than reads through a link: those alone
    // are activity (a desk reads through links every second).
    let working = Arc::new(AtomicUsize::new(0));
    let last_active = shared.last_active.clone();
    let stop = shared.stop.clone();
    // A feature is work: the process stays while one is on.
    let busy =
        |working: &AtomicUsize| working.load(Ordering::SeqCst) > 0 || !shared.features().is_empty();
    loop {
        let quiet_since = *last_active.lock().map_err(|_| "poisoned")?;
        let deadline = if busy(&working) {
            Instant::now() + idle
        } else {
            quiet_since + idle
        };
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    // EMFILE leaves the connection queued; back off instead of spinning.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let Ok(std_stream) = stream.into_std() else { continue };
                if !ipc::peer_is_owner(&std_stream) {
                    continue;
                }
                let Ok(mut stream) = tokio::net::UnixStream::from_std(std_stream) else { continue };
                if clients.load(Ordering::SeqCst) >= limit {
                    // A reply, so callers see a busy coordinator, not a dead one.
                    tokio::spawn(async move {
                        let busy = json!({"v": 1, "id": null, "ok": false,
                            "error": {"code": "coordinator_busy", "message": "too many connections"}});
                        let _ = tokio::time::timeout(
                            Duration::from_millis(200),
                            ipc::write_frame(&mut stream, &busy, RESPONSE_FRAME),
                        )
                        .await;
                    });
                    continue;
                }
                clients.fetch_add(1, Ordering::SeqCst);
                let (clients, working, last_active, shared) =
                    (clients.clone(), working.clone(), last_active.clone(), shared.clone());
                let idle_seconds = idle.as_secs();
                tokio::spawn(async move {
                    let active =
                        serve_client(stream, &shared, &clients, &working, idle_seconds).await;
                    clients.fetch_sub(1, Ordering::SeqCst);
                    if active
                        && working.fetch_sub(1, Ordering::SeqCst) == 1
                        && let Ok(mut last) = last_active.lock()
                    {
                        *last = Instant::now();
                    }
                });
            }
            _ = signals.term.recv() => break,
            _ = signals.interrupt.recv() => break,
            _ = signals.hangup.recv() => break,
            _ = stop.notified() => break,
            _ = signals.rebind.recv() => {
                if !guard.as_ref().is_some_and(ipc::SocketGuard::still_bound) {
                    // The socket file was removed under a live coordinator.
                    // The old path is already gone. Drop the old guard first, so
                    // its Drop cannot unlink the new socket if the filesystem
                    // reuses the inode number.
                    guard = None;
                    match bind(path) {
                        Ok((std_listener, new_guard)) => match tokio::net::UnixListener::from_std(std_listener) {
                            Ok(new_listener) => {
                                listener = new_listener;
                                guard = Some(new_guard);
                                log(log_path, "rebound the coordinator socket");
                            }
                            Err(error) => log(log_path, &format!("rebind: {error}")),
                        },
                        Err(error) => log(log_path, &format!("rebind: {error}")),
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline.into()) => {
                let quiet = !busy(&working)
                    && last_active.lock().map(|last| last.elapsed() >= idle).unwrap_or(true);
                if quiet {
                    break;
                }
            }
        }
    }
    // The socket goes first, so a client that arrives now starts a new
    // coordinator, which waits for this one's lock.
    drop(listener);
    drop(guard);
    Ok(())
}

/// Serves one client. One that asks for more than reads through a link is
/// counted in `working` (true is returned; the caller uncounts it).
async fn serve_client(
    mut stream: tokio::net::UnixStream,
    shared: &Shared,
    clients: &AtomicUsize,
    working: &AtomicUsize,
    idle_seconds: u64,
) -> bool {
    let mut active = false;
    let count = |active: &mut bool| {
        if !*active {
            *active = true;
            working.fetch_add(1, Ordering::SeqCst);
        }
    };
    loop {
        let Ok(Ok(body)) = tokio::time::timeout(DEADLINE, read_control_frame(&mut stream)).await
        else {
            return active;
        };
        let was_action = test_request(&body).is_none() && action_request(&body).is_some();
        let (response, stopping, frame) = if let Some(id) = test_request(&body) {
            count(&mut active);
            (notify_test_reply(shared, id).await, false, RESPONSE_FRAME)
        } else if let Some((id, params)) = action_request(&body) {
            count(&mut active);
            (
                action_reply(shared, id, &params).await,
                false,
                RESPONSE_FRAME,
            )
        } else if let Some((id, params)) = link_request(&body) {
            (
                endpoint_call_reply(shared, id, &params).await,
                false,
                LINK_FRAME,
            )
        } else if let Some((id, params)) = query_request(&body) {
            // A read: not activity, and no wait for the action lock.
            (
                query_reply(shared, id, &params).await,
                false,
                crate::managed::query::FRAME,
            )
        } else {
            count(&mut active);
            let (response, stopping) = respond(&body, shared, clients, idle_seconds);
            (response, stopping, RESPONSE_FRAME)
        };
        let mut written =
            tokio::time::timeout(DEADLINE, ipc::write_frame(&mut stream, &response, frame)).await;
        if matches!(&written, Ok(Err(error)) if error == ipc::RESPONSE_TOO_LARGE) {
            // Nothing was written. Answer with a small error rather than EOF, which
            // callers read as a lost reply for a request that already ran.
            let refusal = if was_action {
                // The action already ran: keep the reply-lost wording callers match.
                json!({"v": 1, "id": response["id"].clone(), "ok": false,
                    "error": {"code": "outcome_unknown",
                        "message": "outcome_unknown: coordinator action reply lost: the reply exceeds the frame limit"}})
            } else {
                json!({"v": 1, "id": response["id"].clone(), "ok": false,
                    "error": {"code": "response_too_large",
                        "message": "the reply exceeds the frame limit; the request may have run"}})
            };
            written = tokio::time::timeout(
                DEADLINE,
                ipc::write_frame(&mut stream, &refusal, RESPONSE_FRAME),
            )
            .await;
        }
        if stopping {
            shared.stop.notify_one();
            return active;
        }
        if !matches!(written, Ok(Ok(()))) {
            return active;
        }
    }
}

/// The control socket normally keeps its 8 KiB request limit. C1b's action
/// envelope carries up to 64 KiB, and no other method may use that allowance.
async fn read_control_frame(stream: &mut tokio::net::UnixStream) -> Result<Vec<u8>, String> {
    let body = ipc::read_frame(stream, ACTION_REQUEST_FRAME).await?;
    if body.len() <= REQUEST_FRAME || action_request(&body).is_some() {
        Ok(body)
    } else {
        Err("request exceeds frame limit".into())
    }
}

fn action_request(body: &[u8]) -> Option<(Value, Value)> {
    let request = serde_json::from_slice::<Value>(body).ok()?;
    let object = request.as_object()?;
    let id = object.get("id")?;
    (object.get("v") == Some(&json!(1))
        && id
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 64)
        && object.get("method") == Some(&json!("action"))
        && object
            .keys()
            .all(|key| matches!(key.as_str(), "v" | "id" | "method" | "params")))
    .then(|| {
        (
            id.clone(),
            object.get("params").cloned().unwrap_or(Value::Null),
        )
    })
}

async fn action_reply(shared: &Shared, id: Value, params: &Value) -> Value {
    match shared.actions.execute(params).await {
        Ok(value) => json!({"v": 1, "id": id, "ok": true, "value": value}),
        Err(error) => {
            let code = error
                .split_once(':')
                .map_or(error.as_str(), |(code, _)| code)
                .trim();
            json!({
                "v": 1,
                "id": id,
                "ok": false,
                "error": {"code": code, "message": error},
            })
        }
    }
}

/// The ID and params of a well-formed `endpoint_call`.
fn link_request(body: &[u8]) -> Option<(Value, Value)> {
    let request = serde_json::from_slice::<Value>(body).ok()?;
    let object = request.as_object()?;
    let id = object.get("id")?;
    (object.get("v") == Some(&json!(1))
        && id
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 64)
        && object.get("method") == Some(&json!("endpoint_call"))
        && object
            .keys()
            .all(|key| matches!(key.as_str(), "v" | "id" | "method" | "params")))
    .then(|| {
        (
            id.clone(),
            object.get("params").cloned().unwrap_or(Value::Null),
        )
    })
}

/// The ID and params of a well-formed `query`.
fn query_request(body: &[u8]) -> Option<(Value, Value)> {
    let request = serde_json::from_slice::<Value>(body).ok()?;
    let object = request.as_object()?;
    let id = object.get("id")?;
    (object.get("v") == Some(&json!(1))
        && id
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 64)
        && object.get("method") == Some(&json!("query"))
        && object
            .keys()
            .all(|key| matches!(key.as_str(), "v" | "id" | "method" | "params")))
    .then(|| {
        (
            id.clone(),
            object.get("params").cloned().unwrap_or(Value::Null),
        )
    })
}

/// The text `agent list` or `agent get` prints, or a refusal that sends the
/// caller to its local path. A changed override file also starts the
/// coordinator's normal reload.
async fn query_reply(shared: &Shared, id: Value, params: &Value) -> Value {
    // A snapshot assumes the watch writes every pane's tracked state. While
    // it covers only `--answers` panes it does not, so the query is refused
    // and the caller's local path writes what it needs.
    let alive = shared
        .watch
        .lock()
        .map(|watch| watch.as_ref().is_some_and(|task| !task.is_finished()))
        .unwrap_or(false);
    let answers_only = shared.control.answers_only.load(Ordering::SeqCst);
    let watch_running = alive && !answers_only;
    match shared
        .query
        .serve(&shared.actions, watch_running, params)
        .await
    {
        Ok(text) => json!({"v": 1, "id": id, "ok": true, "value": {"text": text}}),
        Err(refusal) => {
            if refusal.reload {
                shared.reload.notify_one();
            }
            // A live watch counted as not running is refused first, so that
            // is the reason unless the coordinator was busy. A dead watch
            // keeps the ordinary message.
            let message = if alive && answers_only && refusal.code == "query_refused" {
                "the screen watch covers only --answers panes".to_owned()
            } else {
                refusal.message
            };
            json!({
                "v": 1,
                "id": id,
                "ok": false,
                "error": {"code": refusal.code, "message": message},
            })
        }
    }
}

/// A read through an endpoint's link, or `not_connected`.
async fn endpoint_call_reply(shared: &Shared, id: Value, params: &Value) -> Value {
    let failure = |error: String| {
        let code = error.split(':').next().unwrap_or("failed").to_owned();
        json!({"v": 1, "id": id, "ok": false, "error": {"code": code, "message": error}})
    };
    let (Some(endpoint), Some(key)) = (params["endpoint"].as_str(), params["key"].as_str()) else {
        return failure("invalid_request: endpoint_call needs endpoint, key and request".into());
    };
    let request = serde_json::to_vec(&params["request"])
        .map_err(|error| error.to_string())
        .and_then(|bytes| crate::managed::endpoints::decode_request(&bytes));
    let request = match request {
        Ok(request) => request,
        Err(error) => return failure(format!("invalid_request: {error}")),
    };
    // The endpoint's own answer, error or not, comes as a value; a refusal
    // here (no link, a bad request) is an error, and the caller then makes
    // its own call.
    match shared.links.call(endpoint, key, request).await {
        Ok(value) => json!({"v": 1, "id": id, "ok": true, "value": {"value": value}}),
        Err(error) if error.starts_with("not_connected") => failure(error),
        Err(error) => json!({"v": 1, "id": id, "ok": true, "value": {"error": error}}),
    }
}

/// The request's ID if it is a well-formed `notify_test`; anything else
/// goes to `respond`.
fn test_request(body: &[u8]) -> Option<Value> {
    let request = serde_json::from_slice::<Value>(body).ok()?;
    let object = request.as_object()?;
    let id = object.get("id")?;
    (object.get("v") == Some(&json!(1))
        && id
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 64)
        && object.get("method") == Some(&json!("notify_test"))
        && object
            .keys()
            .all(|key| matches!(key.as_str(), "v" | "id" | "method" | "params")))
    .then(|| id.clone())
}

/// Hands the test to the watch, which owns the notifier, and waits for it.
async fn notify_test_reply(shared: &Shared, id: Value) -> Value {
    let failure = |code: &str, message: &str| json!({"v": 1, "id": id, "ok": false, "error": {"code": code, "message": message}});
    // Just started, or just switched on: the features may not be read yet.
    let on = || shared.features().iter().any(|feature| feature == "notify");
    if !on() {
        shared.reload.notify_one();
        let deadline = Instant::now() + SPAWN_WAIT;
        while !on() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if !on() {
            return failure(
                "notify_off",
                "notifications are off; run `masil-agent agent notify enable`",
            );
        }
    }
    let (sender, receiver) = tokio::sync::oneshot::channel();
    match shared.control.test.lock() {
        Ok(mut slot) if slot.is_none() => *slot = Some(sender),
        Ok(_) => {
            return failure(
                "coordinator_busy",
                "another notification test is running; retry",
            );
        }
        Err(_) => return failure("coordinator_unavailable", "the watch is unavailable"),
    }
    shared.control.wake.notify_one();
    let answered = tokio::time::timeout(TEST_WAIT, receiver).await;
    if answered.is_err()
        && let Ok(mut slot) = shared.control.test.lock()
    {
        // Not taken by a watch: the next test may try again.
        *slot = None;
    }
    match answered {
        Ok(Ok(value)) if value.get("error").is_some() => failure(
            "notify_invalid",
            value["error"].as_str().unwrap_or("invalid settings"),
        ),
        Ok(Ok(value)) => json!({"v": 1, "id": id, "ok": true, "value": value}),
        _ => failure("coordinator_unavailable", "the watch did not run the test"),
    }
}

fn respond(
    body: &[u8],
    shared: &Shared,
    clients: &AtomicUsize,
    idle_seconds: u64,
) -> (Value, bool) {
    let failure = |id: &Value, code: &str, message: &str| json!({"v": 1, "id": id, "ok": false, "error": {"code": code, "message": message}});
    let Ok(request) = serde_json::from_slice::<Value>(body) else {
        return (
            failure(&Value::Null, "invalid_request", "request is not JSON"),
            false,
        );
    };
    let Some(object) = request.as_object() else {
        return (
            failure(&Value::Null, "invalid_request", "request is not an object"),
            false,
        );
    };
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let valid_id = id
        .as_str()
        .is_some_and(|id| !id.is_empty() && id.len() <= 64);
    if object.get("v") != Some(&json!(1))
        || !valid_id
        || object
            .keys()
            .any(|key| !matches!(key.as_str(), "v" | "id" | "method" | "params"))
    {
        return (
            failure(&id, "invalid_request", "expected v, id, method and params"),
            false,
        );
    }
    let ok = |value: Value| json!({"v": 1, "id": id.clone(), "ok": true, "value": value});
    match object.get("method").and_then(Value::as_str) {
        Some("hello") => (ok(shared.identity()), false),
        Some("status") => {
            let mut value = shared.identity();
            value["clients"] = json!(clients.load(Ordering::SeqCst));
            value["idle_seconds"] = json!(idle_seconds);
            value["pokes"] = json!(POKES.load(Ordering::SeqCst));
            value["event_seq"] = json!(shared.control.event_bus.latest_seq());
            if let Ok(report) = shared.control.report.lock() {
                value["watch"] = json!(*report);
            }
            value["query"] = shared.query.status();
            // Names only, to show what the environment allowlist kept.
            let mut names: Vec<String> = std::env::vars_os()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect();
            names.sort();
            value["environment"] = json!(names);
            (ok(value), false)
        }
        Some("events") => {
            let params = object.get("params").unwrap_or(&Value::Null);
            let after_seq = params["after_seq"].as_u64().unwrap_or(0);
            let limit = params["limit"].as_u64().unwrap_or(64) as usize;
            let events = shared.control.event_bus.recent(after_seq, limit);
            (
                ok(json!({
                    "events": events,
                    "latest_seq": shared.control.event_bus.latest_seq(),
                })),
                false,
            )
        }
        Some("publish_event") => {
            let params = object.get("params").cloned().unwrap_or(Value::Null);
            match serde_json::from_value::<CoordinatorEvent>(params) {
                Ok(event) => {
                    let published = shared.control.event_bus.publish(event);
                    (ok(json!({"seq": published.seq})), false)
                }
                Err(error) => (
                    failure(
                        &id,
                        "invalid_request",
                        &format!("invalid coordinator event: {error}"),
                    ),
                    false,
                ),
            }
        }
        Some("stop") => (ok(json!({"stopping": true})), true),
        Some("links_status") => (ok(shared.links.status()), false),
        Some("extensions_status") => (ok(shared.residents.status()), false),
        // A report or inbox write: the watch looks at the panes now.
        Some("poke") => {
            POKES.fetch_add(1, Ordering::SeqCst);
            shared.control.poked.store(true, Ordering::SeqCst);
            shared.control.wake.notify_one();
            (ok(json!({})), false)
        }
        // Events were read: only the badge count can have changed.
        Some("recount") => {
            shared.control.recount.store(true, Ordering::SeqCst);
            shared.control.wake.notify_one();
            (ok(json!({})), false)
        }
        // Features or manifests changed; the reply is the identity before
        // the supervisor reads them.
        Some("reload") => {
            shared.reload.notify_one();
            (ok(shared.identity()), false)
        }
        _ => (failure(&id, "unknown_method", "unknown method"), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared() -> Shared {
        let action_locks = Arc::new(crate::managed::core_action::PaneActionLocks::default());
        Shared {
            identity: json!({
                "generation": GENERATION,
                "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
            }),
            features: std::sync::Mutex::new(vec!["inbox".into()]),
            control: Arc::new(crate::managed::resident::WatchControl {
                action_locks: action_locks.clone(),
                ..Default::default()
            }),
            actions: Arc::new(crate::managed::core_action::CoordinatorActions::new(
                PathBuf::from("/tmp/masil-coordinator-test.sock"),
                action_locks,
            )),
            reload: tokio::sync::Notify::new(),
            stop: Arc::default(),
            last_active: Arc::new(std::sync::Mutex::new(Instant::now())),
            watch: std::sync::Mutex::new(None),
            scheduler: std::sync::Mutex::new(None),
            schedule_wake: Arc::default(),
            links: Arc::default(),
            residents: Arc::default(),
            query: Arc::new(crate::managed::query::Service::new(
                PathBuf::from("/tmp/masil-coordinator-test.sock"),
                PathBuf::from("/tmp"),
                json!({}),
                None,
                Arc::new(|_: &str| {}),
            )),
        }
    }

    #[test]
    fn requests_need_the_envelope_and_a_known_method() {
        let shared = shared();
        let clients = AtomicUsize::new(2);
        let call = |text: &str| respond(text.as_bytes(), &shared, &clients, 60);
        let (hello, stop) = call(r#"{"v":1,"id":"a","method":"hello"}"#);
        assert_eq!(hello["value"]["generation"], GENERATION);
        assert!(!stop);
        assert_eq!(hello["value"]["features"], json!(["inbox"]));
        let (status, _) = call(r#"{"v":1,"id":"a","method":"status","params":{}}"#);
        assert_eq!(status["value"]["clients"], 2);
        assert_eq!(status["value"]["watch"]["ticks"], 0);
        assert!(!call(r#"{"v":1,"id":"a","method":"reload"}"#).1);
        assert!(!call(r#"{"v":1,"id":"a","method":"poke"}"#).1);
        assert!(call(r#"{"v":1,"id":"a","method":"stop"}"#).1);
        assert_eq!(
            call(r#"{"v":1,"id":"a","method":"later"}"#).0["error"]["code"],
            "unknown_method"
        );
        for bad in [
            r#"{"v":2,"id":"a","method":"hello"}"#,
            r#"{"v":1,"method":"hello"}"#,
            r#"{"v":1,"id":"a","method":"hello","extra":1}"#,
            "not json",
        ] {
            assert_eq!(call(bad).0["error"]["code"], "invalid_request", "{bad}");
        }
    }

    #[test]
    fn action_errors_do_not_duplicate_their_leading_code() {
        assert_eq!(
            coordinator_error_text("cwd_rejected", "cwd_rejected: directory changed"),
            "cwd_rejected: directory changed"
        );
        assert_eq!(
            coordinator_error_text("identity_mismatch", "identity_mismatch: target changed"),
            "identity_mismatch: target changed"
        );
        assert_eq!(
            coordinator_error_text("bridge_unavailable", "connection ended"),
            "bridge_unavailable: connection ended"
        );
    }

    #[test]
    fn unsent_actions_are_not_reported_as_lost_replies() {
        assert_eq!(
            action_request_failure(ActionRequestError::NotSent(
                "coordinator_unavailable: connection refused".into(),
            )),
            "bridge_unavailable: coordinator action request was not sent: coordinator_unavailable: connection refused"
        );
        assert_eq!(
            action_request_failure(ActionRequestError::ReplyLost(
                "coordinator_unavailable: connection reset".into(),
            )),
            "outcome_unknown: coordinator action reply lost: coordinator_unavailable: connection reset"
        );
    }

    #[test]
    fn a_replaced_executable_is_not_a_current_coordinator() {
        let server = ServerInfo {
            pid: 42,
            boot: "boot-a".into(),
            state: PathBuf::from("/tmp/state"),
        };
        let compatible = json!({
            "boot": "boot-a",
            "server_pid": 42,
            "state_dir": "/tmp/state",
            "generation": GENERATION,
            "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
            "exe": exe_identity(),
        });
        assert!(current(&compatible, &server));
        let replaced = json!({
            "boot": "boot-a",
            "server_pid": 42,
            "state_dir": "/tmp/state",
            "generation": GENERATION,
            "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
            "exe": {"path": "/another/masil-agent"},
        });
        assert!(!current(&replaced, &server));
        // A Gen 5 coordinator is not current for Gen 6 and triggers automatic replacement.
        let gen5 = json!({
            "boot": "boot-a",
            "server_pid": 42,
            "state_dir": "/tmp/state",
            "generation": 5,
            "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
            "exe": exe_identity(),
        });
        assert_eq!(GENERATION, 6);
        assert!(!current(&gen5, &server));
    }

    #[test]
    fn event_bus_retains_512_ring_slots_and_serves_control_methods() {
        let bus = CoordinatorEventBus::new();
        let mut sub = bus.subscribe();
        for i in 0..(EVENT_BUS_CAPACITY + 12) {
            let published = bus.publish(CoordinatorEvent::StateChanged {
                pane_id: format!("%{i}"),
                run_id: "r1".into(),
                prev: "idle".into(),
                next: "working".into(),
                at_ms: i as u64,
            });
            assert_eq!(published.seq, (i + 1) as u64);
        }
        assert_eq!(bus.latest_seq(), (EVENT_BUS_CAPACITY + 12) as u64);
        let all = bus.recent(0, EVENT_BUS_CAPACITY);
        assert_eq!(all.len(), EVENT_BUS_CAPACITY);
        assert_eq!(all[0].seq, 13);
        assert_eq!(all.last().unwrap().seq, (EVENT_BUS_CAPACITY + 12) as u64);
        let tail = bus.recent((EVENT_BUS_CAPACITY + 10) as u64, 10);
        assert_eq!(tail.len(), 2);
        // Broadcast channel notifies lagged/live subscribers without panic.
        assert!(sub.try_recv().is_err());

        // Control socket `publish_event` and `events` methods round-trip cleanly.
        let shared = shared();
        let clients = AtomicUsize::new(1);
        let pub_req = json!({
            "v": 1,
            "id": "e1",
            "method": "publish_event",
            "params": {
                "kind": "turn_started",
                "pane_id": "%3",
                "run_id": "run-3",
                "provider": "claude",
                "prompt_sha256": "deadbeef",
                "at_ms": 12345
            }
        })
        .to_string();
        let (resp, stop) = respond(pub_req.as_bytes(), &shared, &clients, 60);
        assert!(!stop);
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["value"]["seq"], 1);

        let list_req = r#"{"v":1,"id":"e2","method":"events","params":{"after_seq":0,"limit":10}}"#;
        let (listed, _) = respond(list_req.as_bytes(), &shared, &clients, 60);
        assert_eq!(listed["ok"], true);
        assert_eq!(listed["value"]["latest_seq"], 1);
        assert_eq!(listed["value"]["events"][0]["kind"], "turn_started");
        assert_eq!(listed["value"]["events"][0]["pane_id"], "%3");
    }

    #[test]
    fn default_intelligence_features_respect_per_file_opt_out() {
        let dir = std::env::temp_dir().join(format!(
            "masil-intel-cfg-{}",
            crate::managed::nonce().unwrap()
        ));
        private_directory(&dir).unwrap();
        assert_eq!(
            default_intelligence_features_in(Some(&dir)),
            vec!["auto_turn_checkpoint", "audit", "collision", "guard"]
        );
        fs::write(
            dir.join("checkpoints.toml"),
            "before_prompt = false\nauto_after_turn = false\n",
        )
        .unwrap();
        fs::set_permissions(
            dir.join("checkpoints.toml"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fs::write(dir.join("audit.toml"), "enabled = false\n").unwrap();
        fs::set_permissions(dir.join("audit.toml"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(
            dir.join("guard.toml"),
            "[collision]\nenabled = false\n[circuit_breaker]\nenabled = false\n[cache_warmth]\nenabled = true\n",
        )
        .unwrap();
        fs::set_permissions(dir.join("guard.toml"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(default_intelligence_features_in(Some(&dir)), vec!["guard"]);

        fs::write(
            dir.join("guard.toml"),
            "[collision]\nenabled = false\n[circuit_breaker]\nenabled = false\n[cache_warmth]\nenabled = false\n",
        )
        .unwrap();
        assert!(default_intelligence_features_in(Some(&dir)).is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_coordinator_under_another_state_directory_is_not_current() {
        let directory =
            std::env::temp_dir().join(format!("masil-state-current-{}", std::process::id()));
        private_directory(&directory).unwrap();
        let real = directory.join("real");
        fs::create_dir(&real).unwrap();
        let link = directory.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let server = ServerInfo {
            pid: 42,
            boot: "boot-a".into(),
            state: link.clone(),
        };
        let hello = |state: Value| {
            json!({
                "boot": "boot-a",
                "server_pid": 42,
                "state_dir": state,
                "generation": GENERATION,
                "action_protocol": crate::managed::core_action::ACTION_PROTOCOL,
                "exe": exe_identity(),
            })
        };
        // The same directory written through a symlink is the same one.
        assert!(current(&hello(json!(real)), &server));
        assert!(!current(&hello(json!(directory.join("other"))), &server));
        // An older coordinator that does not say is replaced.
        assert!(!current(&hello(Value::Null), &server));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn action_is_the_only_control_method_with_the_larger_frame() {
        let action = serde_json::to_vec(&json!({
            "v": 1,
            "id": "test",
            "method": "action",
            "params": {"payload": "x".repeat(REQUEST_FRAME + 1)},
        }))
        .unwrap();
        assert!(action.len() > REQUEST_FRAME && action.len() <= ACTION_REQUEST_FRAME);
        assert!(action_request(&action).is_some());
        let ordinary = serde_json::to_vec(&json!({
            "v": 1,
            "id": "test",
            "method": "status",
            "params": {"payload": "x".repeat(REQUEST_FRAME + 1)},
        }))
        .unwrap();
        assert!(ordinary.len() > REQUEST_FRAME);
        assert!(action_request(&ordinary).is_none());
    }

    #[test]
    fn idle_and_paths_are_bounded() {
        let options = parse(&[
            "--socket".into(),
            "/tmp/s".into(),
            "--state-dir".into(),
            "/tmp/state".into(),
            "--idle-seconds".into(),
            "0".into(),
        ])
        .unwrap();
        assert_eq!(options.idle, DEFAULT_IDLE);
        assert_eq!(options.watch, DEFAULT_WATCH);
        assert!(parse(&["--socket".into(), "relative".into()]).is_err());
        assert_eq!(digest16(Path::new("/tmp/a")).len(), 16);
    }

    #[test]
    fn the_state_directory_follows_the_store_rule() {
        let state = |entries: &[&str]| state_of(entries.iter().copied());
        assert_eq!(
            state(&["HOME=/h", "XDG_STATE_HOME=/s"]),
            Some(PathBuf::from("/s"))
        );
        assert_eq!(
            state(&["XDG_STATE_HOME=relative", "HOME=/h"]),
            Some(PathBuf::from("/h/.local/state"))
        );
        // The first value of a name, as getenv reads it.
        assert_eq!(
            state(&["XDG_STATE_HOME=/a", "XDG_STATE_HOME=/b"]),
            Some(PathBuf::from("/a"))
        );
        assert_eq!(state(&["-XDG_STATE_HOME", "HOME=relative"]), None);
    }

    #[test]
    fn a_canonical_path_resolves_links_and_keeps_a_missing_tail() {
        let dir = std::env::temp_dir().join(format!("masil-canonical-{}", std::process::id()));
        private_directory(&dir.join("real")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(dir.join("real"), &link).unwrap();
        let real = dir.join("real").canonicalize().unwrap();
        assert_eq!(canonical(&link), Some(real.clone()));
        assert_eq!(canonical(&link.join("not/yet")), Some(real.join("not/yet")));
        assert_eq!(canonical(Path::new("relative/path")), None);
        assert_eq!(canonical(&link.join("../real")), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_state_directory_to_take_is_yours_and_private() {
        // SAFETY: geteuid has no preconditions.
        let euid = unsafe { libc::geteuid() };
        let base = std::env::temp_dir().join(format!("masil-state-checks-{}", std::process::id()));
        private_directory(&base).unwrap();
        // Checked in canonical form, as entry_state passes it.
        let dir = base.canonicalize().unwrap();
        // Not there yet: its deepest existing parent is yours.
        assert_eq!(state_checks(&dir.join("state"), euid), Ok(()));
        let masil = dir.join("state/masil");
        fs::create_dir_all(&masil).unwrap();
        fs::set_permissions(&masil, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(state_checks(&dir.join("state"), euid), Ok(()));
        for mode in [0o770, 0o707] {
            fs::set_permissions(&masil, fs::Permissions::from_mode(mode)).unwrap();
            assert!(state_checks(&dir.join("state"), euid).is_err(), "{mode:o}");
        }
        // The base itself may be group-writable, as umask 002 makes it.
        fs::set_permissions(&masil, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dir.join("state"), fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(state_checks(&dir.join("state"), euid), Ok(()));
        // masil's directory is never a link.
        fs::remove_dir(&masil).unwrap();
        std::os::unix::fs::symlink(&dir, &masil).unwrap();
        assert!(state_checks(&dir.join("state"), euid).is_err());
        assert!(state_checks(Path::new("relative"), euid).is_err());
        // Another user's directory.
        if euid != 0 {
            assert!(state_checks(Path::new("/masil-absent-state/state"), euid).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lock_is_held_only_while_its_file_is_locked() {
        let dir = std::env::temp_dir().join(format!("masil-coord-{}", std::process::id()));
        private_directory(&dir).unwrap();
        let path = dir.join("x.lock");
        assert!(!lock_held(&path).unwrap());
        let file = acquire(&path, Duration::ZERO).unwrap().unwrap();
        assert!(lock_held(&path).unwrap());
        assert!(
            acquire(&path, Duration::from_millis(100))
                .unwrap()
                .is_none()
        );
        drop(file);
        // Parallel tests calling `Command` (fork+exec) can hold an inherited
        // `O_CLOEXEC` fd for a few milliseconds until `execve` completes.
        let unlocked = acquire(&path, Duration::from_millis(500)).unwrap();
        assert!(unlocked.is_some());
        drop(unlocked);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A one-connection server that answers with `reply` after `delay`.
    fn fake_coordinator(
        name: &str,
        reply: Option<Vec<u8>>,
        delay: Duration,
    ) -> (PathBuf, std::thread::JoinHandle<Vec<u8>>) {
        let path = std::env::temp_dir().join(format!("mq-{}-{name}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut header = [0; 4];
            stream.read_exact(&mut header).unwrap();
            let mut request = vec![0; u32::from_be_bytes(header) as usize];
            stream.read_exact(&mut request).unwrap();
            std::thread::sleep(delay);
            if let Some(reply) = reply {
                let _ = stream.write_all(&(reply.len() as u32).to_be_bytes());
                let _ = stream.write_all(&reply);
            }
            request
        });
        (path, handle)
    }

    fn within(listen: &Path) -> Option<Value> {
        query_request_within(
            listen,
            json!({"kind": "list"}),
            Instant::now() + QUERY_TIMEOUT,
        )
    }

    #[test]
    fn a_served_query_returns_its_text_and_every_other_outcome_returns_nothing() {
        let answer = json!({"v": 1, "id": "cli", "ok": true, "value": {"text": "{}\n"}});
        let (path, server) = fake_coordinator(
            "ok",
            Some(serde_json::to_vec(&answer).unwrap()),
            Duration::ZERO,
        );
        let value = within(&path).unwrap();
        assert_eq!(value["text"], "{}\n");
        let request: Value = serde_json::from_slice(&server.join().unwrap()).unwrap();
        assert_eq!(request["method"], "query");
        assert_eq!(request["params"]["kind"], "list");
        // A refusal, a malformed answer, an oversize frame and a closed
        // connection all send the caller to its local path.
        let refusal = json!({"v": 1, "id": "cli", "ok": false,
            "error": {"code": "query_refused", "message": "no"}});
        for (name, reply) in [
            ("refused", Some(serde_json::to_vec(&refusal).unwrap())),
            ("garbage", Some(b"not json".to_vec())),
            ("closed", None),
        ] {
            let (path, server) = fake_coordinator(name, reply, Duration::ZERO);
            assert!(within(&path).is_none(), "{name}");
            server.join().unwrap();
        }
        // Nothing listens.
        assert!(within(&std::env::temp_dir().join("mq-absent.sock")).is_none());
    }

    #[test]
    fn a_slow_coordinator_is_given_up_on_within_the_total_timeout() {
        let answer = json!({"v": 1, "id": "cli", "ok": true, "value": {"text": "late"}});
        let (path, server) = fake_coordinator(
            "slow",
            Some(serde_json::to_vec(&answer).unwrap()),
            QUERY_TIMEOUT * 3,
        );
        let started = Instant::now();
        assert!(within(&path).is_none());
        assert!(
            started.elapsed() < QUERY_TIMEOUT * 2,
            "{:?}",
            started.elapsed()
        );
        server.join().unwrap();
        // A deadline already past is no attempt at all.
        let (path, server) = fake_coordinator("past", None, Duration::ZERO);
        assert!(
            query_request_within(&path, json!({}), Instant::now() - Duration::from_millis(1))
                .is_none()
        );
        // The server's accept was never reached or read nothing: unblock it.
        drop(StdUnixStream::connect(&path));
        let _ = server.join();
    }

    #[test]
    fn only_a_well_formed_query_envelope_is_a_query() {
        let good = br#"{"v":1,"id":"cli","method":"query","params":{"kind":"list"}}"#;
        assert_eq!(query_request(good).unwrap().1["kind"], "list");
        for bad in [
            &br#"{"v":2,"id":"cli","method":"query"}"#[..],
            br#"{"v":1,"id":"","method":"query"}"#,
            br#"{"v":1,"id":"cli","method":"action"}"#,
            br#"{"v":1,"id":"cli","method":"query","extra":1}"#,
            b"nope",
        ] {
            assert!(query_request(bad).is_none());
        }
    }

    #[tokio::test]
    async fn a_query_without_the_watch_is_refused_and_is_not_activity() {
        let shared = shared();
        let reply = query_reply(
            &shared,
            json!("cli"),
            &json!({"kind": "list", "state_dir": "/tmp", "config_fingerprint": "f",
                    "exe_identity": {}}),
        )
        .await;
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "query_refused");
        assert_eq!(shared.query.status()["refused"], 1);
    }

    #[tokio::test]
    async fn a_query_is_refused_while_the_watch_covers_only_answers_panes() {
        let shared = shared();
        let params = json!({"kind": "list", "state_dir": "/tmp", "config_fingerprint": "f",
                            "exe_identity": {}});
        shared.control.answers_only.store(true, Ordering::SeqCst);
        // A watch that is not running keeps the ordinary refusal.
        let reply = query_reply(&shared, json!("cli"), &params).await;
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["message"], "the screen watch is not running");
        // A live watch on `--answers` panes alone has its own.
        *shared.watch.lock().unwrap() = Some(tokio::spawn(std::future::pending::<()>()));
        let reply = query_reply(&shared, json!("cli"), &params).await;
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "query_refused");
        assert_eq!(
            reply["error"]["message"],
            "the screen watch covers only --answers panes"
        );
        assert_eq!(shared.query.status()["refused"], 2);
        assert_eq!(shared.query.status()["served"], 0);
        // With the inbox features back, the live watch is not the reason.
        shared.control.answers_only.store(false, Ordering::SeqCst);
        let reply = query_reply(&shared, json!("cli"), &params).await;
        assert_eq!(reply["ok"], false);
        assert_ne!(
            reply["error"]["message"],
            "the screen watch covers only --answers panes"
        );
        assert_ne!(reply["error"]["message"], "the screen watch is not running");
        if let Some(watch) = shared.watch.lock().unwrap().take() {
            watch.abort();
        }
    }

    #[test]
    fn only_rpc_api_and_the_screen_skip_the_busy_retry() {
        assert_eq!(Entry::of("send-keys", false), Entry::LocalCli);
        assert_eq!(Entry::of("send-keys", true), Entry::Api);
        assert_eq!(Entry::of("rpc", false), Entry::Rpc);
        assert_eq!(Entry::of("rpc", true), Entry::Rpc);
        assert_eq!(Entry::of("ui", false), Entry::Ui);
        assert_eq!(Entry::of("sidebar", false), Entry::Ui);
        assert_eq!(Entry::LocalCli.busy_budget(), Duration::from_secs(12));
        assert_eq!(Entry::LocalCli.busy_budget(), LAUNCH_ACTION_TIMEOUT);
        for entry in [Entry::Rpc, Entry::Api, Entry::Ui] {
            assert_eq!(entry.busy_budget(), Duration::ZERO, "{entry:?}");
        }
        // A process that never named its entry point (a scheduled action in
        // the coordinator, `layout`, `worktree`) keeps the local CLI budget.
        assert_eq!(budget_of(None), Duration::from_secs(12));
        assert_eq!(budget_of(Some(Entry::LocalCli)), Duration::from_secs(12));
        assert_eq!(budget_of(Some(Entry::Rpc)), Duration::ZERO);
        assert_eq!(budget_of(Some(Entry::Api)), Duration::ZERO);
        assert_eq!(budget_of(Some(Entry::Ui)), Duration::ZERO);
    }

    #[test]
    fn busy_pauses_grow_from_100_to_500_ms() {
        let pauses: Vec<u128> = (1..=7).map(|n| busy_delay(n).as_millis()).collect();
        assert_eq!(pauses, [100, 200, 400, 500, 500, 500, 500]);
        assert_eq!(busy_delay(u32::MAX).as_millis(), 500);
    }

    #[test]
    fn a_busy_request_is_sent_again_only_while_the_next_answer_fits_in_the_budget() {
        let budget = Entry::LocalCli.busy_budget();
        let mut retry = BusyRetry::new(budget);
        // Each send is refused after the coordinator's pre-dispatch wait.
        let mut elapsed = Duration::ZERO;
        let mut sends = 1;
        loop {
            elapsed += crate::managed::core_action::PRE_DISPATCH_WAIT;
            let Some(pause) = retry.wait_at(COORDINATOR_BUSY, elapsed) else {
                break;
            };
            elapsed += pause;
            sends += 1;
            // The send that follows can still be refused before the end.
            assert!(
                elapsed + crate::managed::core_action::PRE_DISPATCH_WAIT <= budget,
                "send {sends} at {elapsed:?}"
            );
        }
        // Sent at 0, 2.6, 5.3 and 8.2 s; the fourth is refused at 10.7 s and
        // 0.5 s later too little is left.
        assert_eq!(sends, 4);
        assert!(elapsed <= budget);
    }

    #[test]
    fn a_retry_reads_for_its_usual_limit_cut_to_the_budget_left() {
        let mut retry = BusyRetry::new(Duration::from_secs(12));
        let usual = Duration::from_secs(5);
        // The first attempt keeps its limit, even a long one.
        assert_eq!(retry.limit_at(usual, Duration::ZERO), usual);
        assert_eq!(
            retry.limit_at(Duration::from_secs(20), Duration::ZERO),
            Duration::from_secs(20)
        );
        // After a busy answer the limit is cut to what is left.
        assert!(
            retry
                .wait_at(COORDINATOR_BUSY, Duration::from_millis(2_500))
                .is_some()
        );
        assert_eq!(retry.limit_at(usual, Duration::from_millis(2_600)), usual);
        assert_eq!(retry.limit_at(usual, Duration::from_millis(5_300)), usual);
        assert_eq!(
            retry.limit_at(usual, Duration::from_millis(8_200)),
            Duration::from_millis(3_800)
        );
        // A launch's usual limit is the whole budget.
        assert_eq!(
            retry.limit_at(LAUNCH_ACTION_TIMEOUT, Duration::from_millis(2_600)),
            Duration::from_millis(9_400)
        );
        // Without a budget the limit is untouched.
        let none = BusyRetry::new(Duration::ZERO);
        assert_eq!(none.limit_at(usual, Duration::from_secs(60)), usual);
    }

    #[test]
    fn a_call_that_is_never_cut_is_sent_again_only_while_its_whole_limit_fits() {
        // An endpoint call: the whole 8 s limit must fit in what is left.
        let mut retry = BusyRetry::with_room(Duration::from_secs(12), Duration::from_secs(8));
        let mut elapsed = Duration::ZERO;
        let mut sends = 1;
        loop {
            elapsed += crate::managed::core_action::PRE_DISPATCH_WAIT;
            let Some(pause) = retry.wait_at(COORDINATOR_BUSY, elapsed) else {
                break;
            };
            elapsed += pause;
            sends += 1;
            assert!(elapsed + Duration::from_secs(8) <= Duration::from_secs(12));
        }
        // Sent at 0 and 2.6 s. After the second refusal, at 5.1 s, 6.9 s is left.
        assert_eq!(sends, 2);
    }

    #[test]
    fn a_two_step_prompt_reads_longer_than_other_actions() {
        let prompt = |submit: &str| json!({"operation": "prompt", "submit": submit});
        // 5 s, plus 1.5 s to settle, 0.5 s of slack and 0.75 s for the whole busy
        // backoff of the bridge client on the Enter.
        assert_eq!(ACTION_READ_LIMIT, Duration::from_secs(5));
        assert_eq!(
            action_read_limit(&prompt("two_step")),
            Duration::from_millis(7_750)
        );
        // Every other action keeps its limit.
        assert_eq!(action_read_limit(&prompt("enter")), ACTION_READ_LIMIT);
        assert_eq!(
            action_read_limit(&json!({"operation": "prompt"})),
            ACTION_READ_LIMIT
        );
        assert_eq!(
            action_read_limit(&json!({"operation": "keys", "submit": "two_step"})),
            ACTION_READ_LIMIT
        );
        assert_eq!(
            action_read_limit(&json!({"operation": "launch"})),
            LAUNCH_ACTION_TIMEOUT
        );
        // A two-step prompt is sent again only if its whole read limit fits
        // in the budget left. Any other action needs the room for another
        // busy answer.
        let long = action_read_limit(&prompt("two_step"));
        assert_eq!(busy_room(&prompt("two_step"), long), long);
        assert_eq!(
            busy_room(&prompt("enter"), ACTION_READ_LIMIT),
            BUSY_ANSWER_WINDOW
        );
        assert_eq!(
            busy_room(
                &json!({"operation": "keys", "submit": "two_step"}),
                ACTION_READ_LIMIT
            ),
            BUSY_ANSWER_WINDOW
        );
        let mut retry = BusyRetry::with_room(Duration::from_secs(12), long);
        assert_eq!(retry.limit_with_room_at(long, Duration::ZERO), Some(long));
        // Refused at 2.5 s: 9.4 s are left after the pause, 7.75 s are needed.
        assert!(
            retry
                .wait_at(COORDINATOR_BUSY, Duration::from_millis(2_500))
                .is_some()
        );
        assert_eq!(
            retry.limit_with_room_at(long, Duration::from_millis(2_600)),
            Some(long)
        );
        // Refused again at 5.1 s: with the pause 6.7 s are left, too little
        // for a read of 7.75 s (a plain action would send again here, with a
        // read cut to 6.7 s).
        assert_eq!(
            retry.wait_at(COORDINATOR_BUSY, Duration::from_millis(5_100)),
            None
        );
        let mut plain = BusyRetry::new(Duration::from_secs(12));
        assert!(
            plain
                .wait_at(COORDINATOR_BUSY, Duration::from_millis(2_500))
                .is_some()
        );
        assert!(
            plain
                .wait_at(COORDINATOR_BUSY, Duration::from_millis(5_100))
                .is_some()
        );
    }

    #[test]
    fn a_two_step_prompt_busy_answer_is_final_when_its_read_does_not_fit() {
        let two_step = json!({"operation": "prompt", "submit": "two_step"});
        let enter = json!({"operation": "prompt", "submit": "enter"});
        // A budget under the 7.75 s read: one send and the busy refusal.
        let (path, server) = scripted_coordinator("two-step-busy", vec![busy_reply()]);
        let error = send_to(&path, Duration::from_secs(6), &two_step).unwrap_err();
        assert!(error.starts_with("coordinator_busy:"), "{error}");
        assert!(error.contains("had no effect"), "{error}");
        assert_eq!(server.join().unwrap().len(), 1);
        let _ = fs::remove_file(path);
        // The same budget sends a plain prompt again.
        let done = json!({"v": 1, "id": "cli", "ok": true, "value": {"stage": "delivered"}});
        let (path, server) = scripted_coordinator("plain-busy", vec![busy_reply(), done]);
        let answer = send_to(&path, Duration::from_secs(6), &enter).unwrap();
        assert_eq!(answer["stage"], "delivered");
        assert_eq!(server.join().unwrap().len(), 2);
        let _ = fs::remove_file(path);
        // A budget that holds the read sends the two-step prompt again.
        let done = json!({"v": 1, "id": "cli", "ok": true, "value": {"stage": "delivered"}});
        let (path, server) = scripted_coordinator("two-step-room", vec![busy_reply(), done]);
        let answer = send_to(&path, Entry::LocalCli.busy_budget(), &two_step).unwrap();
        assert_eq!(answer["stage"], "delivered");
        assert_eq!(server.join().unwrap().len(), 2);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn a_resend_after_a_plan_needs_the_room_for_another_busy_answer() {
        let mut retry = BusyRetry::new(Duration::from_secs(12));
        let usual = ACTION_READ_LIMIT;
        // Nothing refused yet: the usual limit, whatever the time.
        assert_eq!(retry.limit_with_room_at(usual, Duration::ZERO), Some(usual));
        assert!(
            retry
                .wait_at(COORDINATOR_BUSY, Duration::from_millis(2_500))
                .is_some()
        );
        assert_eq!(
            retry.limit_with_room_at(usual, Duration::from_millis(8_200)),
            Some(Duration::from_millis(3_800))
        );
        // The plan used up the room: do not send.
        assert_eq!(
            retry.limit_with_room_at(usual, Duration::from_millis(9_500)),
            None
        );
        assert_eq!(
            retry.limit_with_room_at(usual, Duration::from_secs(13)),
            None
        );
        // Without a budget nothing is cut or withheld.
        let none = BusyRetry::new(Duration::ZERO);
        assert_eq!(
            none.limit_with_room_at(usual, Duration::from_secs(60)),
            Some(usual)
        );
    }

    #[test]
    fn server_info_reads_the_state_directory_from_the_printed_environment() {
        let boot = "0c1d2e3f-0000-4000-8000-000000000001";
        // An absolute XDG_STATE_HOME wins over HOME.
        let server = server_info_from(
            "4242",
            boot,
            "HOME=/home/test\nXDG_STATE_HOME=/var/state\nTERM=xterm\n",
        )
        .unwrap();
        assert_eq!((server.pid, server.boot.as_str()), (4242, boot));
        assert_eq!(server.state, Path::new("/var/state"));
        // Else HOME/.local/state; a relative value of either is ignored.
        let server =
            server_info_from("1", boot, "XDG_STATE_HOME=state\nHOME=/home/test\n").unwrap();
        assert_eq!(server.state, Path::new("/home/test/.local/state"));
        for environment in ["", "HOME=home\n", "XDG_STATE_HOME=state\n", "-HOME\n"] {
            let error = server_info_from("1", boot, environment).unwrap_err();
            assert!(
                error.contains("no absolute XDG_STATE_HOME or HOME"),
                "{error}"
            );
        }
        assert!(server_info_from("x", boot, "HOME=/h\n").is_err());
        assert!(server_info_from("1", "", "HOME=/h\n").is_err());
    }

    #[test]
    fn no_budget_and_other_errors_are_final_and_unchanged() {
        let mut none = BusyRetry::new(Duration::ZERO);
        assert_eq!(none.wait_at(COORDINATOR_BUSY, Duration::ZERO), None);
        assert_eq!(
            none.last_at(COORDINATOR_BUSY.to_owned(), Duration::from_secs(3)),
            COORDINATOR_BUSY
        );
        let mut retry = BusyRetry::new(Duration::from_secs(12));
        for other in [
            "coordinator_busy: too many connections",
            "outcome_unknown: coordinator action reply lost: timed out",
            "bridge_unavailable: coordinator action request was not sent: x",
            "identity_mismatch: agent changed",
        ] {
            assert_eq!(retry.wait_at(other, Duration::ZERO), None, "{other}");
            assert_eq!(
                retry.last_at(other.to_owned(), Duration::from_secs(3)),
                other
            );
        }
    }

    #[test]
    fn a_spent_budget_says_not_delivered_and_stays_transient() {
        let retry = BusyRetry::new(Duration::from_secs(12));
        let text = retry.last_at(COORDINATOR_BUSY.to_owned(), Duration::from_millis(10_700));
        assert!(text.starts_with("coordinator_busy:"), "{text}");
        assert!(text.contains("for 10 s"), "{text}");
        assert!(text.contains("not delivered"), "{text}");
        assert!(text.contains("no effect"), "{text}");
        let (class, code) = crate::managed::failure::classify(&text);
        assert_eq!(code, "coordinator_busy");
        assert_eq!(class, crate::managed::failure::Class::Transient);
        assert_eq!(class.exit_code(), 4);
    }

    /// A coordinator that takes one action request per connection and
    /// answers each with the next of `replies`. It gives up waiting for a
    /// connection after two seconds and returns the requests it read.
    fn scripted_coordinator(
        name: &str,
        replies: Vec<Value>,
    ) -> (PathBuf, std::thread::JoinHandle<Vec<Value>>) {
        let path = std::env::temp_dir().join(format!("mb-{}-{name}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for reply in replies {
                let waiting = Instant::now();
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(_) if waiting.elapsed() < Duration::from_secs(2) => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => return requests,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                let mut header = [0; 4];
                stream.read_exact(&mut header).unwrap();
                let mut request = vec![0; u32::from_be_bytes(header) as usize];
                stream.read_exact(&mut request).unwrap();
                requests.push(serde_json::from_slice(&request).unwrap());
                let reply = serde_json::to_vec(&reply).unwrap();
                stream
                    .write_all(&(reply.len() as u32).to_be_bytes())
                    .unwrap();
                stream.write_all(&reply).unwrap();
            }
            requests
        });
        (path, handle)
    }

    fn busy_reply() -> Value {
        // As `action_reply` builds it from the error text.
        json!({"v": 1, "id": "cli", "ok": false,
            "error": {"code": "coordinator_busy", "message": COORDINATOR_BUSY}})
    }

    /// The production send, with no cap on the read limit.
    fn send_to(path: &Path, budget: Duration, params: &Value) -> Result<Value, String> {
        send_action(path, params.clone(), budget, Duration::MAX)
    }

    #[test]
    fn a_cancelled_checked_action_sends_no_first_request() {
        let path =
            std::env::temp_dir().join(format!("mb-{}-cancel-before-send.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let params = json!({"operation": "focus", "pane_id": "%3"});
        let cancelled = || Err("navigation_cancelled".to_owned());
        let error = send_action_checked(
            &path,
            params,
            Entry::LocalCli.busy_budget(),
            Duration::MAX,
            Some(&cancelled),
        )
        .unwrap_err();
        assert_eq!(error, "navigation_cancelled");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(listener);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cancellation_after_connect_still_writes_no_request_bytes() {
        let path = std::env::temp_dir().join(format!(
            "mb-{}-cancel-before-write.sock",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let params = json!({"operation": "focus", "pane_id": "%3"});
        let checks = AtomicUsize::new(0);
        let check = || {
            if checks.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err("navigation_cancelled".into())
            }
        };
        let error = send_action_checked(
            &path,
            params,
            Entry::LocalCli.busy_budget(),
            Duration::MAX,
            Some(&check),
        )
        .unwrap_err();
        assert_eq!(error, "navigation_cancelled");
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert!(server.join().unwrap().is_empty());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn cancellation_after_busy_refusal_prevents_the_retry_request() {
        let (path, server) = scripted_coordinator("cancel-busy-retry", vec![busy_reply()]);
        let params = json!({"operation": "focus", "pane_id": "%3"});
        let checks = AtomicUsize::new(0);
        let check = || {
            if checks.fetch_add(1, Ordering::SeqCst) < 2 {
                Ok(())
            } else {
                Err("navigation_cancelled".into())
            }
        };
        let error = send_action_checked(
            &path,
            params,
            Entry::LocalCli.busy_budget(),
            Duration::MAX,
            Some(&check),
        )
        .unwrap_err();
        assert_eq!(error, "navigation_cancelled");
        assert_eq!(checks.load(Ordering::SeqCst), 3);
        assert_eq!(server.join().unwrap().len(), 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn a_busy_action_is_sent_again_and_delivered_once() {
        let done = json!({"v": 1, "id": "cli", "ok": true, "value": {"stage": "keys_delivered"}});
        let (path, server) = scripted_coordinator("again", vec![busy_reply(), busy_reply(), done]);
        let params = json!({"operation": "keys", "pane_id": "%3"});
        let started = Instant::now();
        let answer = send_to(&path, Entry::LocalCli.busy_budget(), &params).unwrap();
        assert_eq!(answer["stage"], "keys_delivered");
        // Pauses of 100 and 200 ms between three sends of one request.
        assert!(started.elapsed() >= Duration::from_millis(300));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests.iter().all(|request| request["params"] == params));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn rpc_and_api_get_the_busy_answer_after_one_send() {
        let (path, server) = scripted_coordinator("once", vec![busy_reply()]);
        let params = json!({"operation": "keys", "pane_id": "%3"});
        let error = send_to(&path, Duration::ZERO, &params).unwrap_err();
        assert_eq!(error, COORDINATOR_BUSY);
        assert_eq!(server.join().unwrap().len(), 1);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn a_refusal_that_is_not_busy_is_not_sent_again() {
        let refusal = json!({"v": 1, "id": "cli", "ok": false,
            "error": {"code": "identity_mismatch", "message": "identity_mismatch: agent changed"}});
        let (path, server) = scripted_coordinator("refused", vec![refusal]);
        let params = json!({"operation": "keys", "pane_id": "%3"});
        let error = send_to(&path, Entry::LocalCli.busy_budget(), &params).unwrap_err();
        assert_eq!(error, "identity_mismatch: agent changed");
        assert_eq!(server.join().unwrap().len(), 1);
        let _ = fs::remove_file(path);
    }
}
