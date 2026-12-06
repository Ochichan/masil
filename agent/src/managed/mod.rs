//! Native agent management. Nothing runs until a management command or view is opened.
pub(crate) mod answer;
pub(crate) mod changes;
mod cli;
mod commands;
pub(crate) mod composer_drafts;
pub(crate) mod core_action;
pub(crate) mod desk_state;
mod dictation;
mod durable;
pub(crate) mod endpoints;
mod evidence;
pub(crate) mod failure;
pub(crate) mod find;
pub(crate) mod fleet;
pub(crate) mod inbox;
mod integration;
pub(crate) mod links;
pub(crate) mod location;
pub(crate) mod navigation_history;
mod notifications;
mod observe;
mod operations;
mod prompt;
pub(crate) mod query;
pub(crate) mod queue;
mod remote_cli;
pub(crate) mod resident;
pub(crate) mod schedules;
mod store;
pub(crate) mod stream;
pub(crate) mod tokens;
pub(crate) mod transfer;
mod view;
pub(crate) mod workspace_groups;

use crate::{detection::Engine, native_ui, observation::now_ms, provider_support, providers};
pub(crate) use cli::run;
use evidence::Evidence;
pub(crate) use operations::{
    ArenaRacerRecord, ArenaRecord, CacheWarmthRecord, CircuitBreakerRecord,
    CollisionSnapshotRecord, DvrTurnRecord, FocusHeldEventRecord, FocusShieldRecord, NotifyEvent,
    PermissionAuditRecord, PermissionPolicyRecord, Store, Through, TurnAuditRecord,
    private_directory,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
pub(crate) use store::validate_private_metadata;
pub(crate) use view::{
    CLIENT_FLAG, load_desk_state, load_navigation_history, load_workspace_groups, save_desk_state,
    save_navigation_history, save_workspace_groups,
};

const META: &str = "@masil-managed-agent";
const TRACKED: &str = "@masil-managed-observation";
const EVIDENCE: &str = "@masil-agent-run-evidence";
const STORE_OPTION: &str = "@masil-operation-store";
const FORMAT: &str = "#{q:pane_id}\t#{q:window_id}\t#{q:session_name}\t#{q:pane_pid}\t#{q:pane_dead}\t#{q:masil_core_boot_id}\t#{q:masil_pty_generation}\t#{q:pane_current_command}\t#{q:pane_current_path}\t#{q:pane_title}\t#{q:pane_tty}\t#{q:@masil-managed-agent}\t#{q:@masil-managed-observation}\t#{q:masil_foreground_pgid}\t#{q:pane_output_generation}\t#{q:masil_osc_progress}\t#{q:@masil-agent-run-evidence}\t#{q:@masil-agent-epoch}\t#{q:pane_last_output_time}\t#{q:@masil-columns}";
const CAPTURE_BATCH_SIZE: usize = 12;
const MAX_PS_TTY_ARGUMENT: usize = 4096;
const TRACKED_REJECTED: &str = "masil-agent-stale";
/// How long a reported state overrides the screen.
const REPORT_FRESH_MS: u64 = 30_000;
/// The longest a hook-begun turn holds without its end (`TurnHold`).
const TURN_HOLD_MAX_MS: u64 = 2 * 60 * 60 * 1000;
/// A held turn whose idle-looking screen printed nothing for this long has
/// ended without telling masil (an interrupt or a lost `Stop`).
const TURN_QUIET_SECONDS: u64 = 20;
/// The bottom non-empty lines of a held turn's screen that may redraw while
/// the provider waits: the composer, its footer and a status block above it.
const HELD_CHROME_LINES: usize = 16;
/// How often a waiting provider may redraw such lines, in output events a
/// second. A spinner or streamed text prints more often than this.
const HELD_REDRAWS_PER_SECOND: u64 = 5;
/// A held turn's screen is not recorded as idle-looking this soon after the
/// turn began: the provider has not drawn its spinner yet.
const HELD_LOOK_AFTER_MS: u64 = 2_000;
/// Output this soon after an idle report still belongs to the turn it ended.
const IDLE_SETTLE_MS: u64 = 3_000;
/// Agent panes per server that agent management handles. Shells and other
/// panes that are no agent do not count: screen capture and judgment run only
/// for agent panes.
pub(crate) const MAX_AGENT_PANES: usize = 64;
/// Panes per server an inventory reads, agents or not. It matches the
/// workspace snapshot's pane bound.
pub(crate) const MAX_INVENTORY_PANES: usize = 4096;
const TOO_MANY_AGENTS: &str =
    "too_many_agents: agent management supports at most 64 agent panes per server";
const TRACKED_LOST: &str = "identity_mismatch: agent run changed before the action";
/// A report that lost its guard to a concurrent write; the caller may read
/// the agent again and retry.
pub(super) const REPORT_REJECTED: &str = "identity_mismatch: agent state changed before the report";
/// A report from a callback older than one already recorded.
pub(super) const REPORT_STALE: &str = "report sequence did not advance";

/// The action path is fixed for one native core boot. A core that advertises
/// actions must never fall back to the native guarded path after the bridge
/// becomes unavailable: doing so could repeat an unknown effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionPath {
    CoreLedger,
    NativeGuard,
}

impl ActionPath {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::CoreLedger => "core_ledger",
            Self::NativeGuard => "native_guard",
        }
    }
}

#[derive(Default)]
struct ActionPathCache {
    by_boot: HashMap<String, ActionPath>,
}

impl ActionPathCache {
    fn get(&self, boot: &str) -> Option<ActionPath> {
        self.by_boot.get(boot).copied()
    }

    fn path(&mut self, boot: &str, advertised: &str) -> Result<ActionPath, String> {
        if let Some(path) = self.by_boot.get(boot) {
            return Ok(*path);
        }
        let path = match advertised {
            "1" => ActionPath::CoreLedger,
            "" | "0" => ActionPath::NativeGuard,
            _ => return Err("invalid native core action capability".into()),
        };
        self.by_boot.insert(boot.to_owned(), path);
        Ok(path)
    }
}

/// Whether a boot's core takes status summaries. It is fixed per boot like the
/// action path, and a core can advertise actions without it, so the two are
/// read separately.
#[derive(Default)]
struct SummaryCache {
    by_boot: HashMap<String, bool>,
}

impl SummaryCache {
    fn get(&self, boot: &str) -> Option<bool> {
        self.by_boot.get(boot).copied()
    }

    fn capable(&mut self, boot: &str, advertised: &str) -> Result<bool, String> {
        if let Some(capable) = self.by_boot.get(boot) {
            return Ok(*capable);
        }
        let capable = match advertised {
            "1" => true,
            "" | "0" => false,
            _ => return Err("invalid native core summary capability".into()),
        };
        self.by_boot.insert(boot.to_owned(), capable);
        Ok(capable)
    }
}

static SUMMARY_PATHS: OnceLock<Mutex<SummaryCache>> = OnceLock::new();

/// Reads whether the boot behind `native` takes status summaries. A core
/// without the format expands it to an empty string, which is "no".
pub(crate) async fn summary_capable_of(native: &native_ui::Context) -> Result<bool, String> {
    let output = native
        .tmux(
            [
                "display-message",
                "-p",
                "#{masil_core_boot_id}\t#{masil_core_summary}",
            ]
            .map(OsString::from),
            None,
        )
        .await
        .map_err(server_unreachable)?;
    let value = String::from_utf8(output.stdout).map_err(|_| "native response is not UTF-8")?;
    let value = value.strip_suffix('\n').unwrap_or(&value);
    let (boot, advertised) = value
        .split_once('\t')
        .ok_or("invalid native core summary capability")?;
    let boot = valid_boot(boot)?.to_owned();
    let cache = SUMMARY_PATHS.get_or_init(|| Mutex::new(SummaryCache::default()));
    if let Some(capable) = cache
        .lock()
        .map_err(|_| "core summary cache unavailable")?
        .get(&boot)
    {
        return Ok(capable);
    }
    if advertised.chars().any(char::is_control) {
        return Err("invalid native core summary capability".into());
    }
    cache
        .lock()
        .map_err(|_| "core summary cache unavailable")?
        .capable(&boot, advertised)
}

static ACTION_PATHS: OnceLock<Mutex<ActionPathCache>> = OnceLock::new();

/// Reads the action path for the boot behind `native`. The cache is keyed
/// by boot, so every caller (the Manager and the native UI) sees one choice
/// per boot.
pub(crate) async fn action_path_of(native: &native_ui::Context) -> Result<ActionPath, String> {
    // One native command reads the boot and the advertised capability.
    let output = native
        .tmux(
            [
                "display-message",
                "-p",
                "#{masil_core_boot_id}\t#{masil_core_actions}",
            ]
            .map(OsString::from),
            None,
        )
        .await
        .map_err(server_unreachable)?;
    let value = String::from_utf8(output.stdout).map_err(|_| "native response is not UTF-8")?;
    let value = value.strip_suffix('\n').unwrap_or(&value);
    let (boot, advertised) = value
        .split_once('\t')
        .ok_or("invalid native core action capability")?;
    let boot = valid_boot(boot)?.to_owned();
    action_path_for(&boot, advertised)
}

/// The path chosen for `boot`, from the cache or from what the core
/// advertised.
fn action_path_for(boot: &str, advertised: &str) -> Result<ActionPath, String> {
    let cache = ACTION_PATHS.get_or_init(|| Mutex::new(ActionPathCache::default()));
    if let Some(path) = cache
        .lock()
        .map_err(|_| "core action path cache unavailable")?
        .get(boot)
    {
        return Ok(path);
    }
    if advertised.chars().any(char::is_control) {
        return Err("invalid native core action capability".into());
    }
    cache
        .lock()
        .map_err(|_| "core action path cache unavailable")?
        .path(boot, advertised)
}

/// What one native command tells a core-path action: the action path, and
/// what the operation store and the coordinator call would each read again
/// with a command of their own. It is read for every action and never kept;
/// the environment in particular is only resolved on the core path
/// (`server`), so a server without an absolute HOME still runs native-path
/// commands.
pub(crate) struct ActionContext {
    pub(crate) path: ActionPath,
    boot: String,
    pid: String,
    /// The operation store instance the server records; empty before one
    /// was recorded.
    pub(crate) recorded_store: String,
    /// The text of `show-environment -g`.
    environment: String,
}

impl ActionContext {
    /// The server's identity and state directory, for `coordinator::action_known`.
    pub(crate) fn server(&self) -> Result<crate::coordinator::ServerInfo, String> {
        crate::coordinator::server_info_from(&self.pid, &self.boot, &self.environment)
    }
}

/// The action path, the server pid, the recorded operation store instance
/// and the server's global environment, in one native command.
pub(crate) async fn action_context_of(
    native: &native_ui::Context,
) -> Result<ActionContext, String> {
    let format =
        format!("#{{masil_core_boot_id}}\t#{{masil_core_actions}}\t#{{pid}}\t#{{{STORE_OPTION}}}");
    let output = native
        .tmux(
            [
                "display-message",
                "-p",
                format.as_str(),
                ";",
                "show-environment",
                "-g",
            ]
            .map(OsString::from),
            None,
        )
        .await
        .map_err(server_unreachable)?;
    parse_action_context(&output.stdout)
}

/// The context from the command's output. The first line is decoded
/// strictly. The environment is read lossily, so a global variable that is
/// not UTF-8 cannot fail a native-path command that never looks at it; on
/// the core path only the HOME and XDG_STATE_HOME lines matter.
fn parse_action_context(output: &[u8]) -> Result<ActionContext, String> {
    let (first, environment) = match output.iter().position(|byte| *byte == b'\n') {
        Some(end) => (&output[..end], &output[end + 1..]),
        None => (output, &[][..]),
    };
    let first = std::str::from_utf8(first).map_err(|_| "native response is not UTF-8")?;
    let environment = String::from_utf8_lossy(environment);
    let mut fields = first.splitn(4, '\t');
    let (Some(boot), Some(advertised), Some(pid), Some(recorded)) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err("invalid native core action capability".into());
    };
    let boot = valid_boot(boot)?.to_owned();
    Ok(ActionContext {
        path: action_path_for(&boot, advertised)?,
        boot,
        pid: pid.to_owned(),
        recorded_store: recorded.to_owned(),
        environment: environment.into_owned(),
    })
}

pub(super) fn server_unreachable(error: String) -> String {
    if [
        "starting native command:",
        "native command has no",
        "writing native command:",
        "closing native command input:",
        "native command timed out",
        "waiting for native command:",
        "reading native command:",
    ]
    .iter()
    .any(|prefix| error.starts_with(prefix))
    {
        format!("server_unreachable: {error}")
    } else {
        error
    }
}

/// A guarded group that never started, or that tmux refused, ran nothing;
/// any later transport error leaves part of the group possibly applied.
fn group_error(error: String) -> String {
    if error.starts_with("starting native command:")
        || error.starts_with("native command failed:")
        || error.starts_with("native command exited with exit status")
    {
        server_unreachable(error)
    } else {
        format!("outcome_unknown: {error}")
    }
}

struct CaptureRequest {
    pane: String,
    identity: String,
    guard: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Guarded {
    Applied,
    Rejected,
}

struct PreparedLaunch {
    provider: &'static providers::Provider,
    cwd: PathBuf,
    /// The directory's identity when it was checked; `exec-managed` runs
    /// the provider only in that same directory (docs/managed-agents.md).
    cwd_identity: (u64, u64),
    argv: Vec<String>,
    args: Vec<String>,
    /// `--answers`: exec-managed decides the listening options in the pane.
    answers: bool,
    /// Start chose its effect path before acquiring the name-uniqueness lock.
    core_path: bool,
    /// The masil worktree the directory is in; its start takes a lease.
    worktree: Option<crate::worktree::Found>,
    /// Phase 3A (D-11): OS micro-sandbox profile applied in `exec-managed`.
    sandbox: crate::sandbox::SandboxProfile,
}

enum PreparedEvidence {
    Cached(Arc<Evidence>),
    Screen(String),
}

fn store_cached_evidence(
    cache: &mut HashMap<String, (String, Arc<Evidence>)>,
    pane: String,
    key: String,
    evidence: Arc<Evidence>,
) {
    if cache.contains_key(&pane) || cache.len() < 64 {
        cache.insert(pane, (key, evidence));
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    name: String,
    provider: String,
    boot: String,
    generation: String,
    run: String,
    argv: Vec<String>,
    session: Option<String>,
    report: Option<Report>,
    #[serde(default)]
    last_sequence: u64,
    #[serde(default)]
    foreground_group: i32,
    #[serde(default)]
    original_args: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    sequence: u64,
    state: String,
    at: u64,
}

/// Evidence about one run, kept outside `@masil-managed-agent` so binaries
/// that predate it still decode the agent metadata. Unknown fields are
/// ignored for the same reason.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RunEvidence {
    run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    integration: Option<IntegrationSeen>,
    /// Origin of the metadata report with the same sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    report: Option<ReportSource>,
    /// A start asked for masil's answer channel (`AnswerProfile::channel`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer_channel: Option<String>,
    /// What the start's check found: `ready` or `unavailable`. Only a
    /// ready channel is observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer_channel_state: Option<String>,
    /// The SHA-256 of the run's token (tokens.rs); hooks must show it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    /// When the provider last said a turn was interrupted (an OpenCode
    /// abort error, a Kimi or MastraCode `Interrupt` hook).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interrupted_at: Option<u64>,
    /// What the first session report said of `start --session`:
    /// `verified` (the same session) or `mismatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<String>,
    /// Requests the provider's hooks raised that still wait for the person,
    /// oldest first. Kept by `integration::tally_changes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requests: Vec<OpenRequest>,
    /// Claude subagents still running at the run's last `Stop`, from its
    /// `background_tasks`.
    #[serde(default, skip_serializing_if = "is_zero")]
    subagents: u32,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

/// One request a provider hook raised that no hook has answered yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OpenRequest {
    /// The inbox key: `request:<id>` when the provider named the request,
    /// else a per-callback key (`integration::names_request`).
    key: String,
    /// `approval_requested` or `question_asked`.
    kind: String,
    at: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ReportSource {
    sequence: u64,
    source: String,
    /// `provider_api`: the coordinator that holds the run's connection. Its
    /// report holds while that process lives, not for a fixed time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observer: Option<Observer>,
    /// `provider_api`: the pane's output generation when it was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
    /// `provider_api`: the connection was open when it was written.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    live: bool,
    /// `provider_api`: pending permissions and questions of the pane's server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    permissions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    questions: Option<u32>,
    /// A callback's event (such as `Stop` or `session.error`): what an
    /// interrupt's outcome is judged by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<String>,
    /// A hook-begun turn: the report holds until the turn ends, not for
    /// `REPORT_FRESH_MS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hold: Option<TurnHold>,
}

/// A turn a provider hook said began (Claude's `UserPromptSubmit`). The
/// provider's screen may look idle while it streams, so the report holds
/// until `TurnReport::End`, a turn-end marker other than the one on screen
/// when the turn began, a quiet or settled idle-looking screen, or
/// `TURN_HOLD_MAX_MS`. A visible blocker still wins while it shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TurnHold {
    /// The digest of the turn-end marker on screen when the turn began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    marker: Option<String>,
    /// The last look that found the screen idle-looking but not quiet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle: Option<IdleLook>,
}

/// A held turn's idle-looking screen as one look read it. A status block
/// that redraws every second keeps the pane printing, so its output time
/// never shows the screen quiet. Two looks that read the same `stable_part`
/// one to two times `TURN_QUIET_SECONDS` apart, with few output events
/// between them, show that the provider waits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct IdleLook {
    stable: String,
    /// The pane's output generation at the look.
    generation: u64,
    at: u64,
}

impl TurnHold {
    /// `settled`: `TurnHold::settled` of this look's screen.
    fn holds(
        &self,
        report: &Report,
        screen: &Evidence,
        last_output: Option<u64>,
        settled: bool,
    ) -> bool {
        let now = now_ms();
        if report.state != "working" || now.saturating_sub(report.at) > TURN_HOLD_MAX_MS {
            return false;
        }
        if screen
            .ends_turn()
            .is_some_and(|marker| Some(marker) != self.marker.as_deref())
        {
            return false;
        }
        // Text streaming or a spinner prints at least every second.
        let quiet = last_output
            .is_some_and(|at| (now / 1000).saturating_sub(at) >= TURN_QUIET_SECONDS)
            && now.saturating_sub(report.at) >= TURN_QUIET_SECONDS * 1000;
        !(screen.visible_idle() && (quiet || settled))
    }
}

impl TurnHold {
    /// Whether the idle-looking screen read now (`stable`, at the pane's
    /// output `generation`) is the one recorded one to two quiet times ago,
    /// and the pane printed no faster since than a waiting provider redraws
    /// its status. An older look proves nothing of the time between: the
    /// rate is an average, and a spinner may have run and gone.
    fn settled(&self, stable: Option<&str>, generation: u64, now: u64) -> bool {
        let (Some(look), Some(stable)) = (&self.idle, stable) else {
            return false;
        };
        let elapsed = now.saturating_sub(look.at);
        look.stable == stable
            && (TURN_QUIET_SECONDS * 1000..=TURN_QUIET_SECONDS * 2000).contains(&elapsed)
            && generation >= look.generation
            && (generation - look.generation).saturating_mul(1000)
                <= HELD_REDRAWS_PER_SECOND.saturating_mul(elapsed)
    }

    /// The look to record in place of the one kept, if this one should be.
    /// A look that reads another screen replaces the kept one only after
    /// half the quiet time, so text that streams under an idle-looking
    /// screen costs one write in that time and not one a look.
    fn next_look(
        &self,
        report: &Report,
        stable: Option<&str>,
        generation: u64,
        now: u64,
    ) -> Option<IdleLook> {
        let stable = stable?;
        if now.saturating_sub(report.at) < HELD_LOOK_AFTER_MS {
            return None;
        }
        let wait = match &self.idle {
            None => 0,
            Some(look) if look.stable != stable || generation < look.generation => {
                TURN_QUIET_SECONDS * 500
            }
            // The same screen, which printed too fast to have settled or
            // was read too long ago.
            Some(_) => TURN_QUIET_SECONDS * 1000,
        };
        let waited = self
            .idle
            .as_ref()
            .is_none_or(|look| now.saturating_sub(look.at) >= wait);
        waited.then(|| IdleLook {
            stable: stable.to_owned(),
            generation,
            at: now,
        })
    }
}

/// How many non-empty lines the screen has and what they read without the
/// last `HELD_CHROME_LINES`, as a digest. Streamed text adds a line or
/// scrolls the screen, which changes it; a status block that redraws in
/// place near the composer does not. The count covers a screen too short to
/// have lines above the left-out ones.
fn stable_part(screen: &str) -> String {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.is_empty())
        .collect();
    let kept = lines.len().saturating_sub(HELD_CHROME_LINES);
    let mut digest = core_action::digest(&format!("{}\n{}", lines.len(), lines[..kept].join("\n")));
    digest.truncate(16);
    digest
}

/// Whether a report with no hold and no observing coordinator still decides
/// the state. It does for `REPORT_FRESH_MS`. An idle one goes on doing so
/// while the pane has printed nothing since the turn ended and the screen
/// matches no rule: omp, pi and kimi have no rule for their waiting screen,
/// and a provider that started to work again would draw.
fn plain_report_holds(report: &Report, screen: &Evidence, last_output: Option<u64>) -> bool {
    if now_ms().saturating_sub(report.at) <= REPORT_FRESH_MS {
        return true;
    }
    report.state == "idle"
        && screen.unmatched()
        && last_output
            .is_some_and(|at| at.saturating_mul(1000) <= report.at.saturating_add(IDLE_SETTLE_MS))
}

/// Drops a held turn report; true when there was one.
fn end_turn_hold(metadata: &mut Metadata, evidence: &mut RunEvidence) -> bool {
    let held = metadata.report.as_ref().is_some_and(|report| {
        evidence
            .report
            .as_ref()
            .is_some_and(|source| source.sequence == report.sequence && source.hold.is_some())
    });
    if held {
        metadata.report = None;
        evidence.report = None;
    }
    held
}

/// What a provider hook said of a turn (`Manager::report_turn`).
pub(crate) enum TurnReport {
    Begin {
        marker: Option<String>,
    },
    /// `subagents`: how many subagents the provider said still run, when its
    /// event carried a list; `None` leaves the recorded count.
    End {
        subagents: Option<u32>,
    },
}

/// A process by its ID and start time, which together do not repeat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Observer {
    pub pid: i32,
    pub started: u64,
}

impl Observer {
    pub(crate) fn current() -> Option<Self> {
        let pid = std::process::id() as i32;
        crate::process::info(pid).map(|info| Self {
            pid,
            started: info.started,
        })
    }

    fn alive(&self) -> bool {
        crate::process::info(self.pid).is_some_and(|info| info.started == self.started)
    }
}

impl ReportSource {
    /// A `provider_api` report whose coordinator still runs.
    fn observed(&self) -> bool {
        self.source == REPORT_SOURCE_API && self.observer.is_some_and(|observer| observer.alive())
    }

    /// Whether this source's report still decides the state. A
    /// `provider_api` report holds while its coordinator runs and keeps the
    /// connection, and an idle one also while the screen stays as it was.
    fn holds(&self, state: &str, output_generation: u64) -> bool {
        self.observed()
            && (self.live || (state == "idle" && self.generation == Some(output_generation)))
    }
}

/// How `Metadata::session` was established for this run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    session: String,
    source: BindingSource,
    sequence: u64,
    at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<String>,
    /// The resume request that the first report contradicted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested: Option<String>,
    /// The latest different session reported without a switch event. It stays
    /// until an explicit switch: a child provider process started inside the
    /// pane inherits the run identity and can report its own session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conflict: Option<Contradiction>,
    /// Where the report that set or confirmed it came from (`ORIGIN_*`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
}

/// The callback came from the pane's provider process tree, and the run's
/// token matched.
const ORIGIN_TREE_TOKEN: &str = "provider_process_tree";
/// From the pane's provider process tree, in a run launched without a token.
const ORIGIN_TREE: &str = "provider_process_tree_without_token";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Contradiction {
    session: String,
    source: BindingSource,
    sequence: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    event: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BindingSource {
    /// `start --session`; the provider has not reported it.
    Requested,
    /// A provider hook carrying this run's identity reported it.
    NativeCallback,
    /// An OpenCode-family callback that declared frontend scope. The scope is
    /// a payload field, so it is not proof of what the TUI shows.
    FrontendCallback,
    /// `agent report --session` from a process holding this run's identity.
    RunReport,
}

impl BindingSource {
    fn label(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::NativeCallback => "native_callback",
            Self::FrontendCallback => "frontend_callback",
            Self::RunReport => "run_report",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Requested => 0,
            Self::RunReport => 1,
            Self::NativeCallback => 2,
            Self::FrontendCallback => 3,
        }
    }
}

/// Integration callbacks accepted during this run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct IntegrationSeen {
    lifecycle: bool,
    session: bool,
    sequence: u64,
    event: String,
    at: u64,
    /// A hook reported a prompt the provider is taking in (Claude
    /// `UserPromptSubmit`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prompt: bool,
}

/// Where a report came from. Only integration hooks are provider-native.
#[derive(Clone, Copy)]
pub(crate) enum ReportOrigin<'a> {
    Run,
    Callback {
        event: &'a str,
        frontend: bool,
        /// The provider announced a deliberate session change.
        switch: bool,
        /// `ORIGIN_*` when the process tree showed this pane's provider.
        origin: Option<&'static str>,
    },
}

/// What a session report did to the binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BindingOutcome {
    Established,
    Confirmed,
    Switched,
    /// The first report named another session than `start --session`.
    ReplacedRequest,
    /// A different session without a switch event. The bound session is kept
    /// and a lifecycle state in the same report is not applied.
    Contradicted,
}

impl BindingOutcome {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Established => "established",
            Self::Confirmed => "confirmed",
            Self::Switched => "switched",
            Self::ReplacedRequest => "replaced_request",
            Self::Contradicted => "contradicted",
        }
    }
}

/// Public view of the agent binding. No state claims that the TUI shows this
/// session; `reported` means a process holding this run's identity said so.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct BindingView {
    pub state: String,
    pub session_id: Option<String>,
    pub source: Option<String>,
    pub requested_session: Option<String>,
    pub conflicting_session: Option<String>,
    pub event: Option<String>,
    pub sequence: u64,
    pub observed_at_ms: u64,
    /// For a `reported` binding: where the report came from (`ORIGIN_*`).
    /// It says nothing about what the TUI shows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// For a run started with `--session`: `verified`, `mismatch`,
    /// `awaiting`, `awaiting_prompt` (OpenCode and Kilo report it with the
    /// first prompt) or `unconfirmed` (no report by the deadline or before
    /// the run ended). Only the first two are stored, so a late matching
    /// report still verifies it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
    /// While `awaiting`: when it becomes `unconfirmed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_deadline_ms: Option<u64>,
}

/// Evidence-based capability contract for one agent run. Values from an
/// endpoint that predates it are empty and mean unknown, not unsupported.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct CapabilityView {
    pub contract: u32,
    pub state_authority: String,
    pub session_identity: String,
    pub prompt_submit: String,
    pub provider_ack: bool,
    pub interrupt: String,
    pub approval_response: bool,
    pub question_response: bool,
    pub turn_identity: bool,
    pub resume: bool,
    pub integration: String,
    pub callbacks_seen: bool,
    pub lifecycle_seen: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Tracked {
    run: String,
    state: String,
    report_sequence: u64,
    revision: u64,
    seen: bool,
    #[serde(default)]
    returned_idle: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Agent {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub pane_id: String,
    pub window_id: String,
    pub workspace: String,
    pub cwd: String,
    pub boot: String,
    pub generation: String,
    pub run: String,
    pub process: String,
    pub state: String,
    pub session_id: Option<String>,
    pub evidence: Arc<Evidence>,
    pub seen: bool,
    pub revision: String,
    pub returned_idle: bool,
    #[serde(default)]
    pub endpoint_id: String,
    #[serde(default)]
    pub endpoint_label: String,
    #[serde(default)]
    pub endpoint_key: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default)]
    pub binding: BindingView,
    #[serde(default)]
    pub capabilities: CapabilityView,
    /// Pending permissions and questions while blocked, when the provider's
    /// own server or the run's hooks told; 0 otherwise.
    #[serde(default)]
    pub permission_count: u32,
    #[serde(default)]
    pub question_count: u32,
    /// Claude subagents still running at the run's last `Stop` that listed
    /// its background tasks; 0 for other providers, before such a `Stop`,
    /// and once the process is not running.
    #[serde(default)]
    pub subagent_count: u32,
    /// The foreground process group and its leader's start time: another
    /// process under a reused group ID has another epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_epoch: Option<String>,
    /// The pane's window is in column mode (`@masil-columns` is `1`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub columns: bool,
    #[serde(skip)]
    metadata: Option<Metadata>,
    #[serde(skip)]
    run_evidence: Option<RunEvidence>,
    #[serde(skip)]
    encoded: String,
    #[serde(skip)]
    foreground_command: String,
    #[serde(skip)]
    tracked: Tracked,
    #[serde(skip)]
    tracked_encoded: String,
    #[serde(skip)]
    pub(crate) foreground_group: i32,
    #[serde(skip)]
    output_generation: u64,
    #[serde(skip)]
    title: String,
    #[serde(skip)]
    progress: String,
}

pub(crate) struct Manager {
    pub native: native_ui::Context,
    engine: Engine,
    pub(crate) locations: location::Publisher,
    cache: Mutex<HashMap<String, (String, Arc<Evidence>)>>,
    /// Set only in the coordinator, whose Manager lives across ticks.
    resident: Option<resident::Resident>,
    /// How long `lock` waits for another operation; zero refuses at once.
    lock_wait: std::time::Duration,
    /// Set only for the coordinator's query Manager (`query.rs`).
    queries: Option<QueryState>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RestorePlacement {
    pub pane_id: String,
    pub pty_generation: String,
    pub restore_slot: String,
}

impl RestorePlacement {
    pub(crate) fn validate(&self) -> Result<(), String> {
        durable::validate_restore_placement(self)
    }
}

/// What the query Manager keeps beyond a CLI Manager: when each cached
/// screen was captured, so an old one is captured again, and the inventory
/// text its last pass used.
struct QueryState {
    max_screen_age: std::time::Duration,
    captured: Mutex<HashMap<String, std::time::Instant>>,
    inventory: Mutex<Option<String>>,
}

impl Manager {
    pub fn new(socket: PathBuf, client: Option<String>) -> Result<Self, String> {
        let socket = socket
            .canonicalize()
            .map_err(|e| format!("server_unreachable: native socket: {e}"))?;
        Ok(Self {
            native: native_ui::Context { socket, client },
            engine: Engine::load()?,
            locations: location::Publisher::default(),
            cache: Mutex::new(HashMap::new()),
            resident: None,
            lock_wait: std::time::Duration::ZERO,
            queries: None,
        })
    }

    /// The coordinator's Manager for `agent list` and `agent get` queries.
    /// It has no resident memory and only collects read-only; a cached
    /// screen older than `max_screen_age` is captured again even when its
    /// observation key is unchanged.
    pub(crate) fn for_queries(
        socket: PathBuf,
        engine: Engine,
        max_screen_age: std::time::Duration,
    ) -> Result<Self, String> {
        let socket = socket
            .canonicalize()
            .map_err(|e| format!("server_unreachable: native socket: {e}"))?;
        Ok(Self {
            native: native_ui::Context {
                socket,
                client: None,
            },
            engine,
            locations: location::Publisher::default(),
            cache: Mutex::new(HashMap::new()),
            resident: None,
            lock_wait: std::time::Duration::ZERO,
            queries: Some(QueryState {
                max_screen_age,
                captured: Mutex::new(HashMap::new()),
                inventory: Mutex::new(None),
            }),
        })
    }

    /// A Manager whose operations wait up to `limit` for the management
    /// lock. Only for work on a thread of its own (scheduled actions): the
    /// wait blocks the thread.
    pub(crate) fn waiting_for_lock(mut self, limit: std::time::Duration) -> Self {
        self.lock_wait = limit;
        self
    }

    pub fn reload(&mut self) -> Result<(), String> {
        self.engine = Engine::load()?;
        self.cache
            .get_mut()
            .map_err(|_| "detection cache unavailable")?
            .clear();
        Ok(())
    }

    pub async fn command(&self, args: &[&str]) -> Result<String, String> {
        let result = self
            .native
            .tmux(args.iter().map(OsString::from), None)
            .await
            .map_err(server_unreachable)?;
        String::from_utf8(result.stdout).map_err(|_| "native response is not UTF-8".into())
    }

    /// `command` for a pane listing, which may print up to
    /// `MAX_INVENTORY_PANES` rows.
    pub(crate) async fn listing(&self, args: &[&str]) -> Result<String, String> {
        let result = self
            .native
            .tmux_limited(
                args.iter().map(OsString::from),
                None,
                native_ui::MAX_LISTING_OUTPUT,
            )
            .await
            .map_err(server_unreachable)?;
        String::from_utf8(result.stdout).map_err(|_| "native response is not UTF-8".into())
    }

    /// `command` for an argument list built at run time.
    pub(super) async fn command_owned(&self, args: Vec<String>) -> Result<String, String> {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        self.command(&words).await
    }

    pub async fn boot(&self) -> Result<String, String> {
        let boot = self
            .command(&["display-message", "-p", "#{masil_core_boot_id}"])
            .await?;
        valid_boot(boot.trim()).map(str::to_owned)
    }

    /// Whether this boot accepts guarded actions through its core ledger.
    /// The format is read once for a boot so a disappearing bridge cannot
    /// turn a selected ledger path into a native guarded retry.
    pub(crate) async fn action_path(&self) -> Result<ActionPath, String> {
        action_path_of(&self.native).await
    }

    /// Whether this boot's core takes status summaries, cached per boot.
    pub(crate) async fn summary_capable(&self) -> Result<bool, String> {
        summary_capable_of(&self.native).await
    }

    /// The selected path and, when one runs, the coordinator's bridge state.
    /// This is read-only so `explain` can report a broken selected ledger
    /// without starting or replacing a coordinator.
    pub(crate) async fn action_path_report(&self) -> Result<Value, String> {
        let path = self.action_path().await?;
        if path == ActionPath::NativeGuard {
            return Ok(json!({"path": path.name(), "bridge": "not_required"}));
        }
        let socket = self.native.socket.clone();
        let report = tokio::task::spawn_blocking(move || crate::coordinator::status(&socket))
            .await
            .map_err(|error| format!("coordinator_unavailable: {error}"))??;
        let bridge = report["coordinator"]["action_bridge"].clone();
        Ok(json!({"path": path.name(), "bridge": bridge, "coordinator": report["state"]}))
    }

    /// The private core bridge endpoint paired with this native server's
    /// boot identity. An empty format value means the bridge is disabled.
    pub(super) async fn bridge_endpoint(&self) -> Result<Option<crate::bridge::Endpoint>, String> {
        let value = self
            .command(&[
                "display-message",
                "-p",
                "#{masil_core_boot_id}\t#{masil_bridge_socket}",
            ])
            .await?;
        let value = value.strip_suffix('\n').unwrap_or(&value);
        let (boot, path) = value
            .split_once('\t')
            .ok_or("invalid native bridge endpoint")?;
        if path.contains('\t') || path.chars().any(char::is_control) {
            return Err("invalid native bridge endpoint".into());
        }
        let boot = valid_boot(boot)?.to_owned();
        if path.is_empty() {
            return Ok(None);
        }
        Ok(Some(crate::bridge::Endpoint {
            path: PathBuf::from(path),
            core_boot_id: boot,
        }))
    }

    /// A bridge lifecycle change is only a hint. Clear the transient screen
    /// and resident memo so the next authoritative pass follows the same
    /// generation-change path as a normal poll.
    pub(super) fn invalidate_pane_observation(&self, pane: &str) {
        if let Ok(mut cache) = self.cache.lock() {
            cache.remove(pane);
        }
        if let Some(resident) = &self.resident {
            resident.forget(pane);
        }
    }

    async fn inventory(&self) -> Result<Vec<Vec<String>>, String> {
        self.inventory_text().await.map(|(records, _)| records)
    }

    /// Parses raw `list-panes -a -F FORMAT` output into distinct bounded pane records.
    pub(super) fn parse_inventory_text(output: &str) -> Result<(Vec<Vec<String>>, String), String> {
        let records = distinct_panes(records(output)?);
        bound_inventory(&records)?;
        Ok((records, output.to_owned()))
    }

    /// The inventory and the text of `list-panes` it was parsed from.
    async fn inventory_text(&self) -> Result<(Vec<Vec<String>>, String), String> {
        let output = self.listing(&["list-panes", "-a", "-F", FORMAT]).await?;
        Self::parse_inventory_text(&output)
    }

    async fn capture_cache_misses(
        &self,
        inventory: &[Vec<String>],
        identified: &HashMap<String, &'static providers::Provider>,
        target: Option<&str>,
    ) -> Result<HashMap<String, PreparedEvidence>, String> {
        let mut requests = Vec::new();
        let mut seen = HashSet::new();
        let live_panes: HashSet<_> = inventory.iter().map(|fields| fields[0].as_str()).collect();
        let mut cached_snapshot = {
            let mut cache = self
                .cache
                .lock()
                .map_err(|_| "detection cache unavailable")?;
            cache.retain(|pane, _| live_panes.contains(pane.as_str()));
            cache.clone()
        };
        // A query Manager captures a screen again once it is old, so evidence
        // never outlives `max_screen_age` on an unchanged observation key.
        let expired: HashSet<String> = match &self.queries {
            Some(queries) => {
                let mut captured = queries
                    .captured
                    .lock()
                    .map_err(|_| "detection cache unavailable")?;
                captured.retain(|pane, _| live_panes.contains(pane.as_str()));
                cached_snapshot
                    .keys()
                    .filter(|pane| {
                        captured
                            .get(pane.as_str())
                            .is_none_or(|at| at.elapsed() > queries.max_screen_age)
                    })
                    .cloned()
                    .collect()
            }
            None => HashSet::new(),
        };
        let mut prepared = HashMap::new();
        for fields in inventory {
            if fields[4] == "1"
                || !seen.insert(fields[0].clone())
                || target.is_some_and(|value| {
                    !selects_pane(value, fields, identified.get(&fields[0]).copied())
                })
            {
                continue;
            }
            let Some(provider) = identified.get(&fields[0]) else {
                continue;
            };
            let key = observation_key(fields, provider.id);
            if let Some((_, evidence)) = cached_snapshot
                .remove(&fields[0])
                .filter(|(candidate, _)| candidate == &key && !expired.contains(&fields[0]))
            {
                prepared.insert(fields[0].clone(), PreparedEvidence::Cached(evidence));
            } else {
                requests.push(CaptureRequest {
                    pane: fields[0].clone(),
                    identity: capture_identity(fields, provider.id),
                    guard: capture_guard(fields),
                });
            }
        }
        if requests.is_empty() {
            return Ok(prepared);
        }

        for chunk in requests.chunks(CAPTURE_BATCH_SIZE) {
            let batch = self.capture_batch(chunk).await;
            if let Ok(screens) = batch {
                prepared.extend(chunk.iter().zip(screens).map(|(request, screen)| {
                    (request.pane.clone(), PreparedEvidence::Screen(screen))
                }));
            } else {
                for request in chunk {
                    prepared.insert(
                        request.pane.clone(),
                        PreparedEvidence::Screen(self.read_pane(&request.pane, false).await?),
                    );
                }
            }
        }

        // Capture output is untrusted terminal data. Re-read run identity after
        // the batch. Output, title, and progress are allowed to advance while a
        // pane is captured; their old cache key simply misses on the next poll.
        let current = self.inventory().await?;
        validate_inventory(&current)?;
        let current_identified = identify_foregrounds(&current).await;
        let current_by_pane: HashMap<_, _> = current
            .iter()
            .filter_map(|fields| {
                current_identified
                    .get(&fields[0])
                    .map(|provider| (fields[0].as_str(), capture_identity(fields, provider.id)))
            })
            .collect();
        if requests
            .iter()
            .any(|request| current_by_pane.get(request.pane.as_str()) != Some(&request.identity))
        {
            return Err(
                "identity_mismatch: native pane identity changed during observation".into(),
            );
        }
        Ok(prepared)
    }

    async fn capture_batch(&self, requests: &[CaptureRequest]) -> Result<Vec<String>, String> {
        let batch_nonce = nonce()?;
        let mut frames = Vec::with_capacity(requests.len());
        let groups = requests
            .iter()
            .enumerate()
            .map(|(index, request)| {
                let begin = format!("masil-capture-{batch_nonce}-{index}-begin");
                let end = format!("masil-capture-{batch_nonce}-{index}-end");
                let rejected = format!("masil-capture-{batch_nonce}-{index}-rejected");
                frames.push((begin.clone(), end.clone(), rejected.clone()));
                (
                    request.pane.clone(),
                    request.guard.clone(),
                    vec![
                        vec!["display-message".into(), "-p".into(), begin],
                        vec![
                            "capture-pane".into(),
                            "-p".into(),
                            "-J".into(),
                            "-t".into(),
                            request.pane.clone(),
                        ],
                        vec!["display-message".into(), "-p".into(), end],
                    ],
                    rejected,
                )
            })
            .collect::<Vec<_>>();
        let output = self
            .native
            .guarded_groups(&groups)
            .await
            .map_err(server_unreachable)?;
        parse_capture_frames(&output.stdout, &frames)
            .ok_or_else(|| "native capture batch framing is ambiguous".into())
    }

    pub async fn list(&self) -> Result<Vec<Agent>, String> {
        self.collect(None).await
    }

    /// The resident pass and the exact raw pane scope it should watch. The
    /// scope comes from the same inventory as the returned agents, including
    /// marker-bearing panes whose current foreground cannot be identified.
    pub(super) async fn resident_list(
        &self,
    ) -> Result<(Vec<Agent>, HashSet<String>, Option<String>, bool), String> {
        self.collect_with_bridge_scope(None, false).await
    }

    /// A resident's narrow bridge pass also tells the caller whether its
    /// committed tracked change altered the inbox. The resident does not poke
    /// itself after such a write, so it must refresh its own projections.
    pub(super) async fn resident_collect_pane(
        &self,
        pane: &str,
    ) -> Result<(Vec<Agent>, bool), String> {
        self.collect_with_bridge_scope(Some(pane), false)
            .await
            .map(|(agents, _, _, inbox_changed)| (agents, inbox_changed))
    }

    /// The agents, with each changed tracked state written. A concurrent
    /// writer can win a pane's update; one more pass finds that change
    /// already written. A targeted call ignores lost writes of other panes.
    async fn collect(&self, target: Option<&str>) -> Result<Vec<Agent>, String> {
        self.collect_with_bridge_scope(target, false)
            .await
            .map(|(agents, _, _, _)| agents)
    }

    /// The agent as the action coordinator checks it before an effect, from
    /// the pane listing and the foreground judgment alone: no screen is
    /// captured, nothing is written. It has what `Expected::matches` and
    /// `preconditions` read (boot, generation, run, process, process epoch,
    /// registration and tracked text, foreground group) and what the effects
    /// name it by (provider, name, cwd, run evidence). `state`, `evidence`,
    /// `binding` and `capabilities` are placeholders for the screen's
    /// judgment, which the caller owns and no coordinator action reads.
    pub(crate) async fn get_identity(&self, target: &str) -> Result<Agent, String> {
        self.identity_read(target, &[], false)
            .await
            .map(|(agent, _)| agent)
    }

    /// `get_identity` for a prompt. The same native command also runs the
    /// commands in `after` (a flat list, each led by `;`) and prints the
    /// operation store instance the server records, which comes back for
    /// `operation_store_recorded`.
    pub(crate) async fn get_identity_recording(
        &self,
        target: &str,
        after: &[&str],
    ) -> Result<(Agent, String), String> {
        self.identity_read(target, after, true).await
    }

    async fn identity_read(
        &self,
        target: &str,
        after: &[&str],
        with_store: bool,
    ) -> Result<(Agent, String), String> {
        if target.starts_with('%') {
            crate::pane_id(target).map_err(|error| format!("unknown_target_syntax: {error}"))?;
        }
        let store_format = format!("#{{{STORE_OPTION}}}");
        let mut command = vec!["list-panes", "-a", "-F", FORMAT];
        command.extend_from_slice(after);
        if with_store {
            command.extend([";", "display-message", "-p", store_format.as_str()]);
        }
        let output = self.listing(&command).await.map_err(|error| {
            // The commands after the listing name the pane, which can be
            // gone by now.
            if !after.is_empty() && error.contains("can't find pane") {
                "target_absent: agent target not found".to_owned()
            } else {
                error
            }
        })?;
        let (listing, recorded) = if with_store {
            split_store_line(&output)?
        } else {
            (output.as_str(), "")
        };
        let inventory = distinct_panes(records(listing)?);
        bound_inventory(&inventory)?;
        validate_inventory(&inventory)?;
        let identified = identify_foregrounds(&inventory).await;
        bound_agent_panes(&inventory, &identified)?;
        let mut seen_panes = HashSet::new();
        let mut matches = Vec::new();
        for fields in &inventory {
            // A linked window can occur in more than one session.
            if !seen_panes.insert(fields[0].clone()) {
                continue;
            }
            let identified = identified.get(&fields[0]).copied();
            if !selects_pane(target, fields, identified) {
                continue;
            }
            let Some((provider, metadata)) = resolve_pane(fields, identified) else {
                continue;
            };
            let agent = identity_agent(fields, provider, metadata, identified)?;
            if agent.pane_id == target || agent.name == target {
                matches.push(agent);
            }
        }
        let mut matches = matches.into_iter();
        let agent = matches
            .next()
            .ok_or("target_absent: agent target not found")?;
        if matches.next().is_some() {
            return Err("unknown_target_syntax: ambiguous agent name; use a pane ID".into());
        }
        Ok((agent, recorded.to_owned()))
    }

    /// Every agent pane's identity for a workspace snapshot, from one listing:
    /// no screen capture and no writes. It is not bound by `MAX_AGENT_PANES`,
    /// so a snapshot keeps every reference, and it fails rather than return
    /// part of a server larger than `MAX_INVENTORY_PANES`. State and binding
    /// are not read; a caller needs only process, run and the registered
    /// native session.
    pub(crate) async fn native_identities(&self) -> Result<Vec<Agent>, String> {
        let output = self.listing(&["list-panes", "-a", "-F", FORMAT]).await?;
        let inventory = snapshot_inventory(&output)?;
        let identified = identify_foregrounds(&inventory).await;
        let mut agents = Vec::new();
        for fields in &inventory {
            let identified = identified.get(&fields[0]).copied();
            let Some((provider, metadata)) = resolve_pane(fields, identified) else {
                continue;
            };
            agents.push(identity_agent(fields, provider, metadata, identified)?);
        }
        Ok(agents)
    }

    /// Every agent as a read-only pass sees it (nothing is written), with
    /// the `list-panes` text that pass used. Only on a query Manager.
    pub(crate) async fn collect_snapshot(&self) -> Result<(Vec<Agent>, String), String> {
        let queries = self
            .queries
            .as_ref()
            .ok_or("query_unavailable: not a query manager")?;
        let agents = self.collect_with_bridge_scope(None, true).await?.0;
        let text = queries
            .inventory
            .lock()
            .map_err(|_| "detection cache unavailable")?
            .take()
            .ok_or("query_unavailable: no inventory text")?;
        Ok((agents, text))
    }

    /// Runs `collect` starting from an already-fetched `list-panes` snapshot.
    /// Returns `(agents, core_boot_id, multi_command)` where `multi_command` is
    /// true whenever any follow-up native command ran after that initial listing.
    pub(super) async fn collect_with_initial_inventory(
        &self,
        initial: (Vec<Vec<String>>, String),
    ) -> Result<(Vec<Agent>, Option<String>, bool), String> {
        let mut initial = Some(initial);
        let mut retried = false;
        loop {
            let result = self.collect_once(None, false, initial.take()).await;
            let lost = match &result {
                Ok((_, uncommitted, _, _, _, _)) => !uncommitted.is_empty(),
                Err(error) => error.starts_with("identity_mismatch"),
            };
            if lost && !retried {
                retried = true;
                continue;
            }
            return match result {
                Ok(_) if lost => Err(TRACKED_LOST.into()),
                result => result.map(|(agents, _, _, core_boot_id, _, had_secondary)| {
                    (agents, core_boot_id, retried || had_secondary)
                }),
            };
        }
    }

    async fn collect_with_bridge_scope(
        &self,
        target: Option<&str>,
        read_only: bool,
    ) -> Result<(Vec<Agent>, HashSet<String>, Option<String>, bool), String> {
        let mut retried = false;
        loop {
            let result = self.collect_once(target, read_only, None).await;
            let lost = match &result {
                Ok((agents, uncommitted, _, _, _, _)) => {
                    uncommitted.iter().any(|pane| match target {
                        None => true,
                        Some(target) => {
                            pane == target
                                || agents
                                    .iter()
                                    .any(|agent| &agent.pane_id == pane && agent.name == target)
                        }
                    })
                }
                Err(error) => error.starts_with("identity_mismatch"),
            };
            if lost && !retried {
                retried = true;
                continue;
            }
            return match result {
                Ok(_) if lost => Err(TRACKED_LOST.into()),
                result => result.map(
                    |(agents, _, bridge_scope, core_boot_id, inbox_changed, _)| {
                        (agents, bridge_scope, core_boot_id, inbox_changed)
                    },
                ),
            };
        }
    }

    /// One pass of `collect`; also returns the panes whose tracked write did
    /// not commit and whether any follow-up native command ran after listing.
    async fn collect_once(
        &self,
        target: Option<&str>,
        read_only: bool,
        initial: Option<(Vec<Vec<String>>, String)>,
    ) -> Result<
        (
            Vec<Agent>,
            Vec<String>,
            HashSet<String>,
            Option<String>,
            bool,
            bool,
        ),
        String,
    > {
        let (mut inventory, inventory_text) = match initial {
            Some(existing) => existing,
            None => self.inventory_text().await?,
        };
        validate_inventory(&inventory)?;
        if let Some(queries) = &self.queries {
            *queries
                .inventory
                .lock()
                .map_err(|_| "detection cache unavailable")? = Some(inventory_text);
        }
        let core_boot_id = inventory.first().map(|fields| fields[5].clone());
        // A coordinator that serves only `--answers` runs (the inbox is off)
        // leaves every other pane alone: not captured, not judged, no tracked
        // write, and not in the bridge scope below.
        if self
            .resident
            .as_ref()
            .is_some_and(resident::Resident::answers_only)
        {
            inventory.retain(|fields| answer::requested_in(fields));
        }
        let mut bridge_scope: HashSet<String> = inventory
            .iter()
            .filter(|fields| !fields[11].is_empty() || !fields[12].is_empty())
            .map(|fields| fields[0].clone())
            .collect();
        let identified = identify_foregrounds(&inventory).await;
        bound_agent_panes(&inventory, &identified)?;
        let mut prepared = self
            .capture_cache_misses(&inventory, &identified, target)
            .await?;
        let captured_any = prepared
            .values()
            .any(|item| matches!(item, PreparedEvidence::Screen(_)));
        // Whether some pane is in a column window, which a full pass needs
        // to settle `@masil-attention`. Read here because the loop below
        // consumes the inventory.
        let columns = inventory.iter().any(|fields| fields[19] == "1");
        let mut agents = Vec::new();
        let mut tracked_groups = Vec::new();
        let mut tracked_updates = Vec::new();
        // Held turns whose report this pass drops, applied to the returned
        // agents once their group commits.
        let mut dropped_holds = Vec::new();
        let mut inbox_effects: Vec<(String, Vec<inbox::Effect>)> = Vec::new();
        let mut epoch_groups: Vec<native_ui::GuardedGroup> = Vec::new();
        let mut seen_panes = HashSet::new();
        for fields in inventory {
            // A linked window can occur in more than one session.
            if !seen_panes.insert(fields[0].clone()) {
                continue;
            }
            if target
                .is_some_and(|t| !selects_pane(t, &fields, identified.get(&fields[0]).copied()))
            {
                continue;
            }
            let encoded = &fields[11];
            let dead = fields[4] == "1";
            let foreground_group = fields[13].parse::<i32>().unwrap_or(0);
            let identified = identified.get(&fields[0]).copied();
            let Some((provider, metadata)) = resolve_pane(&fields, identified) else {
                continue;
            };
            let foreground = identified.is_some_and(|p| p.id == provider.id);
            // The screen this pass captured, kept for a held turn's look.
            let mut fresh_screen = None;
            // A held turn's idle-looking screen to record (`TurnHold::next_look`).
            let mut idle_look = None;
            let mut evidence = if foreground {
                let key = observation_key(&fields, provider.id);
                match prepared
                    .remove(&fields[0])
                    .ok_or("native capture result is unavailable")?
                {
                    PreparedEvidence::Cached(evidence) => evidence,
                    PreparedEvidence::Screen(screen) => {
                        let evidence =
                            Arc::new(Evidence::from_value(self.engine.explain_with_progress(
                                provider.id,
                                &screen,
                                &fields[9],
                                &fields[15],
                            )));
                        let mut cache = self
                            .cache
                            .lock()
                            .map_err(|_| "detection cache unavailable")?;
                        store_cached_evidence(&mut cache, fields[0].clone(), key, evidence.clone());
                        if let Some(queries) = &self.queries
                            && let Ok(mut captured) = queries.captured.lock()
                        {
                            captured.insert(fields[0].clone(), std::time::Instant::now());
                        }
                        fresh_screen = Some(screen);
                        evidence
                    }
                }
            } else {
                Arc::new(Evidence::from_value(
                    json!({"state":"unknown", "source":"process", "reason": if dead {"process_exited"} else {"foreground_not_verified"}}),
                ))
            };
            let mut state = evidence.state().to_owned();
            let run_evidence = metadata
                .as_ref()
                .and_then(|m| decode::<RunEvidence>(&fields[16]).filter(|e| e.run == m.run));
            let output_generation = fields[14]
                .parse::<u64>()
                .map_err(|_| "invalid output generation")?;
            let mut report_authority = None;
            // A held turn this look found over: its report is dropped below,
            // so a later output does not bring the turn back.
            let mut hold_ended = false;
            let mut counts = (0, 0);
            if let Some(report) = metadata.as_ref().and_then(|m| m.report.as_ref())
                && foreground
                && match run_evidence
                    .as_ref()
                    .and_then(|e| e.report.as_ref())
                    .filter(|source| {
                        source.sequence == report.sequence && source.source == REPORT_SOURCE_API
                    }) {
                    Some(source) => {
                        let holds = source.holds(&report.state, output_generation);
                        if holds && report.state == "blocked" {
                            counts = (
                                source.permissions.unwrap_or(0),
                                source.questions.unwrap_or(0),
                            );
                        }
                        holds
                    }
                    None => match run_evidence
                        .as_ref()
                        .and_then(|e| e.report.as_ref())
                        .filter(|source| source.sequence == report.sequence)
                        .and_then(|source| source.hold.as_ref())
                    {
                        Some(hold) => {
                            // Only a screen captured in this pass is read: an
                            // unchanged pane is quiet by its output time.
                            let stable = fresh_screen
                                .as_deref()
                                .filter(|_| evidence.visible_idle())
                                .map(stable_part);
                            let now = now_ms();
                            let settled = hold.settled(stable.as_deref(), output_generation, now);
                            let holds =
                                hold.holds(report, &evidence, fields[18].parse().ok(), settled);
                            hold_ended = !holds;
                            if holds {
                                idle_look = hold.next_look(
                                    report,
                                    stable.as_deref(),
                                    output_generation,
                                    now,
                                );
                            }
                            holds
                        }
                        None => plain_report_holds(report, &evidence, fields[18].parse().ok()),
                    },
                }
            {
                // A visible blocker is stronger than a hook claiming idle/working.
                if !evidence.visible_blocker() || report.state == "blocked" {
                    state = report.state.clone();
                    evidence = run_report_evidence(evidence, report);
                    report_authority = Some(
                        run_evidence
                            .as_ref()
                            .and_then(|e| e.report.as_ref())
                            .filter(|source| source.sequence == report.sequence)
                            .map_or(REPORT_SOURCE_RUN, |source| source.source.as_str()),
                    );
                }
            }
            if dead {
                state = "exited".into();
            }
            let process_epoch = process_epoch(foreground_group);
            let previous = decode::<Tracked>(&fields[12]).unwrap_or_default();
            let (synthetic, epoch_record) = unmanaged_run(
                &format!(
                    "{}-{}-{}-{foreground_group}",
                    fields[5], fields[0], fields[6]
                ),
                process_epoch.as_deref(),
                &fields[17],
            );
            let epoch_record = epoch_record.filter(|_| metadata.is_none());
            let run = metadata
                .as_ref()
                .map(|m| m.run.clone())
                .unwrap_or(synthetic);
            if evidence.skip_state_update() && previous.run == run {
                state = previous.state.clone();
            }
            // Without a server that counts them, the requests the hooks left
            // open say what a blocked agent waits for.
            if state == "blocked"
                && counts == (0, 0)
                && let Some(run_evidence) = &run_evidence
            {
                counts = integration::request_counts(&run_evidence.requests);
            }
            let sequence = metadata
                .as_ref()
                .and_then(|m| m.report.as_ref())
                .map(|r| r.sequence)
                .unwrap_or(0);
            let changed = previous.run != run
                || previous.state != state
                || (state == "blocked" && previous.report_sequence != sequence);
            // The coordinator stands back where another writer judged the
            // same screen differently, so the two never trade writes.
            let changed = changed
                && (read_only
                    || self.resident.as_ref().is_none_or(|resident| {
                        resident.may_write(&fields[0], &fields[14], &fields[12], now_ms())
                    }));
            let write_tracked = changed && !read_only;
            let returned_idle = previous.run == run
                && state == "idle"
                && (previous.state == "working" || previous.returned_idle);
            let tracked = if changed {
                Tracked {
                    run: run.clone(),
                    state: state.clone(),
                    report_sequence: sequence,
                    revision: previous
                        .revision
                        .checked_add(1)
                        .ok_or("observation revision exhausted")?,
                    seen: false,
                    returned_idle,
                }
            } else {
                previous.clone()
            };
            if write_tracked {
                inbox_effects.push((
                    fields[0].clone(),
                    screen_effects(provider.id, &fields[0], &previous, &tracked, dead),
                ));
            }
            let revision = tracked.revision.to_string();
            let name = derived_name(&fields[0], provider, metadata.as_ref());
            let process = if dead {
                "exited"
            } else if foreground {
                "running"
            } else {
                "unknown"
            };
            let mut binding = binding_view(metadata.as_ref(), run_evidence.as_ref());
            (binding.resume, binding.resume_deadline_ms) = resume_view(
                provider.id,
                run_evidence.as_ref(),
                process == "exited",
                now_ms(),
            );
            let capabilities = capability_view(
                provider.id,
                prompt_submit_mode(&self.engine, provider.id),
                self.engine.has_manifest(provider.id),
                !self.engine.interrupt_keys(provider.id).is_empty(),
                run_evidence.as_ref(),
                process,
                report_authority,
                &binding,
            );
            // Subagents end with their parent, so only a running run keeps
            // the count from its last `Stop`.
            let subagent_count = if process == "running" {
                run_evidence.as_ref().map_or(0, |e| e.subagents)
            } else {
                0
            };
            let agent = Agent {
                id: name.clone(),
                name,
                provider: provider.id.into(),
                pane_id: fields[0].clone(),
                window_id: fields[1].clone(),
                workspace: fields[2].clone(),
                cwd: fields[8].clone(),
                boot: fields[5].clone(),
                generation: fields[6].clone(),
                run,
                process: process.into(),
                state,
                session_id: metadata.as_ref().and_then(|m| m.session.clone()),
                evidence,
                seen: tracked.seen,
                revision,
                returned_idle: tracked.returned_idle,
                endpoint_id: String::new(),
                endpoint_label: String::new(),
                endpoint_key: String::new(),
                stale: false,
                binding,
                capabilities,
                metadata,
                run_evidence,
                encoded: encoded.clone(),
                foreground_command: fields[7].clone(),
                tracked,
                tracked_encoded: fields[12].clone(),
                process_epoch,
                columns: fields[19] == "1",
                foreground_group,
                output_generation,
                permission_count: counts.0,
                question_count: counts.1,
                subagent_count,
                title: fields[9].clone(),
                progress: fields[15].clone(),
            };
            let epoch_write = epoch_record.map(|record| Self::option(&agent, EPOCH, record));
            let mut hold_write = Vec::new();
            let mut hold_guard = None;
            if let (true, Some(mut metadata), Some(mut evidence)) = (
                hold_ended,
                agent.metadata.clone(),
                agent.run_evidence.clone(),
            ) && !read_only
                && self.resident.as_ref().is_none_or(|resident| {
                    resident.may_write(&fields[0], &fields[14], &fields[12], now_ms())
                })
                && end_turn_hold(&mut metadata, &mut evidence)
            {
                // The group below holds only while the evidence is the text
                // this pass read, so a request a hook recorded meanwhile is
                // not overwritten. A refused group is tried again next pass.
                hold_guard = evidence_unchanged(
                    Some(fields[16].as_str())
                        .filter(|raw| raw.bytes().all(|byte| byte.is_ascii_hexdigit())),
                );
                let encoded = encode(&metadata)?;
                hold_write.push(Self::option(&agent, META, encoded.clone()));
                hold_write.push(Self::option(&agent, EVIDENCE, encode(&evidence)?));
                dropped_holds.push((agents.len(), metadata, encoded, evidence));
            } else if let (Some(look), Some(mut evidence)) = (idle_look, agent.run_evidence.clone())
                && !read_only
                && self.resident.as_ref().is_none_or(|resident| {
                    resident.may_write(&fields[0], &fields[14], &fields[12], now_ms())
                })
                && let Some(hold) = evidence
                    .report
                    .as_mut()
                    .and_then(|source| source.hold.as_mut())
            {
                // Guarded like the write above. The returned agent keeps the
                // evidence this pass read; the next pass reads the look.
                hold.idle = Some(look);
                hold_guard = evidence_unchanged(
                    Some(fields[16].as_str())
                        .filter(|raw| raw.bytes().all(|byte| byte.is_ascii_hexdigit())),
                );
                hold_write.push(Self::option(&agent, EVIDENCE, encode(&evidence)?));
            }
            if write_tracked || !hold_write.is_empty() {
                let encoded = encode(&agent.tracked)?;
                tracked_groups.push((
                    agent.pane_id.clone(),
                    match hold_guard {
                        Some(unchanged) => and(&[identity_guard(&agent), unchanged]),
                        None => identity_guard(&agent),
                    },
                    std::iter::once(Self::option(&agent, TRACKED, encoded.clone()))
                        .chain(hold_write)
                        .chain(epoch_write)
                        .collect(),
                    // A group index: display-message runs strftime, which
                    // would eat the `%` of a pane ID.
                    format!("{TRACKED_REJECTED} {}", tracked_groups.len()),
                ));
                tracked_updates.push((agents.len(), encoded));
            } else if let Some(write) = epoch_write {
                // Its own small guard: a lost write is written next time.
                epoch_groups.push((
                    agent.pane_id.clone(),
                    and(&[
                        format!("#{{==:#{{masil_core_boot_id}},{}}}", agent.boot),
                        format!("#{{==:#{{masil_pty_generation}},{}}}", agent.generation),
                        format!("#{{==:#{{masil_foreground_pgid}},{foreground_group}}}"),
                    ]),
                    vec![write],
                    "masil-agent-epoch-stale".into(),
                ));
            }
            agents.push(agent);
        }
        let uncommitted = if read_only {
            Vec::new()
        } else {
            self.write_tracked_updates(&mut agents, &tracked_groups, &tracked_updates)
                .await?
        };
        for (index, metadata, encoded, evidence) in dropped_holds {
            let agent = &mut agents[index];
            if !uncommitted.contains(&agent.pane_id) {
                agent.metadata = Some(metadata);
                agent.encoded = encoded;
                agent.run_evidence = Some(evidence);
            }
        }
        if !read_only {
            self.write_epoch_records(&epoch_groups).await;
        }
        // Only the panes whose tracked revision committed: a lost CAS
        // records nothing, and the next poll sees that change again.
        let inbox_changed = if read_only {
            false
        } else {
            self.inbox_apply(
                inbox_effects
                    .into_iter()
                    .filter(|(pane, _)| !uncommitted.contains(pane))
                    .flat_map(|(_, effects)| effects)
                    .collect(),
            )
            .await
        };
        if !read_only && let Some(resident) = &self.resident {
            resident.remember(&agents, target.is_none());
            match target {
                None => {
                    resident
                        .sync_attention(columns, &agents, |args| self.command_owned(args))
                        .await;
                }
                Some(pane) => {
                    resident
                        .sync_pane_attention(pane, &agents, |args| self.command_owned(args))
                        .await;
                }
            }
        }
        bridge_scope.extend(
            agents
                .iter()
                .filter(|agent| agent.bridge_watchable())
                .map(|agent| agent.pane_id.clone()),
        );
        let location_write = !read_only && self.locations.publish(self, &agents).await;
        let had_secondary = captured_any
            || location_write
            || (!read_only && (!tracked_groups.is_empty() || !epoch_groups.is_empty()));
        Ok((
            agents,
            uncommitted,
            bridge_scope,
            core_boot_id,
            inbox_changed,
            had_secondary,
        ))
    }

    /// Records which process each unmanaged run is (`EPOCH`). Best effort:
    /// a record not written is written by the next poll.
    async fn write_epoch_records(&self, groups: &[native_ui::GuardedGroup]) {
        let mut start = 0;
        while start < groups.len() {
            let mut end = start;
            let mut bytes = 0;
            while end < groups.len() {
                let size = native_ui::guarded_group_script_bytes(&groups[end]);
                if end > start && bytes + size > native_ui::MAX_SCRIPT {
                    break;
                }
                bytes += size;
                end += 1;
            }
            if self
                .native
                .guarded_groups(&groups[start..end])
                .await
                .is_err()
            {
                return;
            }
            start = end;
        }
    }

    /// Writes each pane's tracked revision under its own guard and returns
    /// the panes whose write did not commit.
    async fn write_tracked_updates(
        &self,
        agents: &mut [Agent],
        groups: &[native_ui::GuardedGroup],
        updates: &[(usize, String)],
    ) -> Result<Vec<String>, String> {
        if groups.len() != updates.len() {
            return Err("invalid tracked update batch".into());
        }
        let sizes = groups
            .iter()
            .map(native_ui::guarded_group_script_bytes)
            .collect::<Vec<_>>();
        if sizes.iter().any(|size| *size > native_ui::MAX_SCRIPT) {
            return Err("native tracked update exceeds script limit".into());
        }

        // A core-ledger action owns this pane until its core response is
        // known. Recheck directly before writing: the pass may have built
        // its groups just before the action acquired the pane lock.
        if self
            .resident
            .as_ref()
            .is_some_and(|resident| groups.iter().any(|group| resident.action_locked(&group.0)))
        {
            let mut uncommitted = Vec::new();
            for index in 0..groups.len() {
                if self
                    .resident
                    .as_ref()
                    .is_some_and(|resident| resident.action_locked(&groups[index].0))
                {
                    uncommitted.push(groups[index].0.clone());
                    continue;
                }
                let output = self
                    .native
                    .guarded_groups(&groups[index..=index])
                    .await
                    .map_err(server_unreachable)?;
                let rejected =
                    rejected_groups(&String::from_utf8_lossy(&output.stdout), index..index + 1);
                if !rejected.is_empty() {
                    return Ok(uncommitted
                        .into_iter()
                        .chain(
                            rejected
                                .into_iter()
                                .map(|rejected| groups[rejected].0.clone()),
                        )
                        .chain((index + 1..groups.len()).map(|later| groups[later].0.clone()))
                        .collect());
                }
                let (agent, encoded) = &updates[index];
                agents[*agent].tracked_encoded = encoded.clone();
            }
            return Ok(uncommitted);
        }

        let mut start = 0;
        while start < groups.len() {
            let mut end = start;
            let mut bytes = 0;
            while end < groups.len() && bytes + sizes[end] <= native_ui::MAX_SCRIPT {
                bytes += sizes[end];
                end += 1;
            }
            let output = self
                .native
                .guarded_groups(&groups[start..end])
                .await
                .map_err(server_unreachable)?;
            let rejected = rejected_groups(&String::from_utf8_lossy(&output.stdout), start..end);
            if !rejected.is_empty() {
                // Groups after this batch were never sent.
                return Ok(rejected
                    .into_iter()
                    .chain(end..groups.len())
                    .map(|index| groups[index].0.clone())
                    .collect());
            }
            for (agent, encoded) in &updates[start..end] {
                agents[*agent].tracked_encoded = encoded.clone();
            }
            start = end;
        }
        Ok(Vec::new())
    }

    pub async fn get(&self, target: &str) -> Result<Agent, String> {
        if target.starts_with('%') {
            crate::pane_id(target).map_err(|error| format!("unknown_target_syntax: {error}"))?;
        }
        let mut matches = self
            .collect(Some(target))
            .await?
            .into_iter()
            .filter(|a| a.pane_id == target || a.name == target);
        let agent = matches
            .next()
            .ok_or("target_absent: agent target not found")?;
        if matches.next().is_some() {
            return Err("unknown_target_syntax: ambiguous agent name; use a pane ID".into());
        }
        Ok(agent)
    }

    pub async fn read_pane(&self, pane: &str, history: bool) -> Result<String, String> {
        crate::pane_id(pane)?;
        let mut args = vec!["capture-pane", "-p", "-J", "-t", pane];
        if history {
            args.extend(["-S", "-200"]);
        }
        self.command(&args).await
    }

    pub async fn read(&self, agent: &Agent, history: bool) -> Result<String, String> {
        let mut command = vec![
            "capture-pane".into(),
            "-p".into(),
            "-J".into(),
            "-t".into(),
            agent.pane_id.clone(),
        ];
        if history {
            command.extend(["-S".into(), "-200".into()]);
        }
        let output = self
            .native
            .guarded_script(
                &agent.pane_id,
                &run_guard(agent),
                &[command],
                "masil-agent-stale",
            )
            .await
            .map_err(server_unreachable)?;
        let text = String::from_utf8(output.stdout).map_err(|_| "native output is not UTF-8")?;
        if text.trim() == "masil-agent-stale" {
            return Err("identity_mismatch: agent run changed before reading".into());
        }
        Ok(text)
    }

    /// `guarded`, once more against a fresh read when only the tracked state
    /// moved. `build` makes the commands from the agent it is given.
    async fn guarded_same_run(
        &self,
        agent: &Agent,
        build: impl Fn(&Agent) -> Result<Vec<Vec<String>>, String>,
    ) -> Result<(), String> {
        let error = match self.guarded(agent, build(agent)?).await {
            Err(error) if error.starts_with("identity_mismatch:") => error,
            result => return result,
        };
        let Ok(fresh) = self.get(&agent.pane_id).await else {
            return Err(error);
        };
        if !same_run(agent, &fresh) {
            return Err(error);
        }
        self.guarded(&fresh, build(&fresh)?).await
    }

    async fn guarded(&self, agent: &Agent, commands: Vec<Vec<String>>) -> Result<(), String> {
        let guard = identity_guard(agent);
        let out = self
            .native
            .guarded_script(&agent.pane_id, &guard, &commands, "masil-agent-stale")
            .await
            .map_err(server_unreachable)?;
        if String::from_utf8_lossy(&out.stdout).contains("masil-agent-stale") {
            return Err("identity_mismatch: agent run changed before the action".into());
        }
        Ok(())
    }

    async fn guarded_input(
        &self,
        agent: &Agent,
        commands: Vec<Vec<String>>,
        retry: TrackedRetry,
    ) -> Result<(), String> {
        self.guarded_input_condition(agent, commands, None, retry)
            .await
    }

    async fn guarded_input_condition(
        &self,
        agent: &Agent,
        commands: Vec<Vec<String>>,
        condition: Option<&str>,
        retry: TrackedRetry,
    ) -> Result<(), String> {
        let rejected =
            || "identity_mismatch: agent foreground or run changed before input delivery".into();
        match self
            .guarded_input_outcome(agent, commands.clone(), condition)
            .await?
        {
            Guarded::Applied => return Ok(()),
            Guarded::Rejected if retry == TrackedRetry::SameRun => {}
            Guarded::Rejected => return Err(rejected()),
        }
        // `Rejected` proves nothing ran. The guard also covers the tracked
        // state, which the coordinator rewrites as the screen changes; when
        // only that moved, the agent is the same and one retry is safe.
        let Ok(fresh) = self.get(&agent.pane_id).await else {
            return Err(rejected());
        };
        if !same_run(agent, &fresh) {
            return Err(rejected());
        }
        match self
            .guarded_input_outcome(&fresh, commands, condition)
            .await?
        {
            Guarded::Applied => Ok(()),
            Guarded::Rejected => Err(rejected()),
        }
    }

    /// `Rejected` proves the guard failed before any command ran. An `Err`
    /// leaves the outcome open: part of the group may have run.
    /// Input that follows earlier input of the same operation (the second
    /// interrupt key): the same run (boot, pty, foreground group) suffices;
    /// metadata and tracked state may change in between (a hook's report).
    async fn guarded_followup_input(
        &self,
        agent: &Agent,
        commands: Vec<Vec<String>>,
        condition: &str,
    ) -> Result<Guarded, String> {
        let guard = and(&[
            format!("#{{==:#{{masil_core_boot_id}},{}}}", agent.boot),
            format!("#{{==:#{{masil_pty_generation}},{}}}", agent.generation),
            format!(
                "#{{==:#{{masil_foreground_pgid}},{}}}",
                agent.foreground_group
            ),
            "#{==:#{pane_dead},0}".into(),
            "#{==:#{pane_input_off},0}".into(),
            condition.into(),
        ]);
        let out = self
            .native
            .guarded_group(&agent.pane_id, &guard, &commands, "masil-agent-stale")
            .await
            .map_err(group_error)?;
        if String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == "masil-agent-stale")
        {
            return Ok(Guarded::Rejected);
        }
        Ok(Guarded::Applied)
    }

    async fn guarded_input_outcome(
        &self,
        agent: &Agent,
        commands: Vec<Vec<String>>,
        condition: Option<&str>,
    ) -> Result<Guarded, String> {
        if agent.foreground_command.is_empty()
            || !agent
                .foreground_command
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
        {
            return Err("cannot guard this foreground command".into());
        }
        let mut guards = vec![
            identity_guard(agent),
            "#{==:#{pane_dead},0}".into(),
            "#{==:#{pane_input_off},0}".into(),
            format!(
                "#{{==:#{{pane_current_command}},{}}}",
                agent.foreground_command
            ),
        ];
        if let Some(condition) = condition {
            guards.push(condition.into());
        }
        let guard = and(&guards);
        let out = self
            .native
            .guarded_group(&agent.pane_id, &guard, &commands, "masil-agent-stale")
            .await
            .map_err(group_error)?;
        if String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|line| line == "masil-agent-stale")
        {
            return Ok(Guarded::Rejected);
        }
        Ok(Guarded::Applied)
    }

    /// Read pane options exactly as a guard format sees them.
    async fn pane_values(&self, pane: &str, options: &[&str]) -> Result<Vec<String>, String> {
        crate::pane_id(pane)?;
        let format = options
            .iter()
            .map(|option| format!("#{{{option}}}"))
            .collect::<Vec<_>>()
            .join("\t");
        let output = self
            .command(&["display-message", "-p", "-t", pane, &format])
            .await
            .map_err(server_unreachable)?;
        let values: Vec<String> = output
            .strip_suffix('\n')
            .unwrap_or(&output)
            .split('\t')
            .map(str::to_owned)
            .collect();
        if values.len() != options.len() {
            return Err("invalid native option values".into());
        }
        Ok(values)
    }

    /// Set pane options only if each `(option, expected)` still holds. The
    /// values are hex or nonces, so they are literal inside the guard format.
    /// `false` means another writer changed one of them first.
    async fn compare_and_set(
        &self,
        pane: &str,
        expected: &[(&str, &str)],
        values: &[(&str, String)],
    ) -> Result<bool, String> {
        let guard = and(&expected
            .iter()
            .map(|(option, value)| format!("#{{==:#{{{option}}},{value}}}"))
            .collect::<Vec<_>>());
        let commands = values
            .iter()
            .map(|(option, value)| {
                vec![
                    "set-option".into(),
                    "-p".into(),
                    "-t".into(),
                    pane.into(),
                    (*option).into(),
                    value.clone(),
                ]
            })
            .collect::<Vec<_>>();
        let output = self
            .native
            .guarded_group(pane, &guard, &commands, "masil-agent-stale")
            .await
            .map_err(server_unreachable)?;
        Ok(!String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "masil-agent-stale"))
    }

    /// Open the operation store and check that it is the one this server
    /// used before. A deleted store is not silently replaced: its receipts
    /// are what prevents a repeated effect.
    async fn operation_store(&self) -> Result<operations::Store, String> {
        let recorded = self
            .command(&["show-options", "-gqv", STORE_OPTION])
            .await?
            .trim()
            .to_owned();
        self.operation_store_recorded(&recorded).await
    }

    /// As `operation_store`, with the server's recorded instance already read
    /// as part of another format query (saves one native command).
    async fn operation_store_recorded(&self, recorded: &str) -> Result<operations::Store, String> {
        let store = operations::Store::open(&self.native.socket)?;
        let instance = store.instance()?.to_string();
        if recorded.is_empty() {
            self.command(&["set-option", "-g", STORE_OPTION, &instance])
                .await?;
        } else if recorded != instance {
            return Err("store_replaced: the operation store for this server was deleted or replaced while the server kept running, so earlier receipts are gone; inspect the agents, then run `masil-agent agent operations adopt`".into());
        }
        let mut store = store;
        self.maintain(&mut store).await?;
        Ok(store)
    }

    /// The action path and what a core-path action reads with it, in one
    /// native command.
    pub(crate) async fn action_context(&self) -> Result<ActionContext, String> {
        action_context_of(&self.native).await
    }

    /// The session a resume would reopen. A conflicting binding is refused:
    /// it could be a child provider's session rather than this agent's.
    pub(crate) fn resume_session<'a>(&self, agent: &'a Agent) -> Result<&'a str, String> {
        if agent.binding.state == "conflict" {
            return Err(format!(
                "binding_conflict: native session binding is in conflict (bound {}, also reported {}); start a new agent with --session to choose the conversation",
                agent.binding.session_id.as_deref().unwrap_or("none"),
                agent
                    .binding
                    .conflicting_session
                    .as_deref()
                    .or(agent.binding.requested_session.as_deref())
                    .unwrap_or("unknown")
            ));
        }
        agent
            .session_id
            .as_deref()
            .ok_or_else(|| "unsupported_action: no native session reference was reported".into())
    }

    fn option(agent: &Agent, key: &str, value: String) -> Vec<String> {
        vec![
            "set-option".into(),
            "-p".into(),
            "-t".into(),
            agent.pane_id.clone(),
            key.into(),
            value,
        ]
    }

    pub async fn rename(&self, agent: &Agent, name: &str) -> Result<(), String> {
        let _lock = self.lock()?;
        self.unique_name(name, Some(&agent.pane_id)).await?;
        self.guarded_same_run(agent, |agent| {
            let mut metadata = agent.metadata.clone().unwrap_or_else(|| Metadata {
                provider: agent.provider.clone(),
                boot: agent.boot.clone(),
                generation: agent.generation.clone(),
                run: agent.run.clone(),
                foreground_group: agent.foreground_group,
                ..Metadata::default()
            });
            metadata.name = name.into();
            Ok(vec![Self::option(agent, META, encode(&metadata)?)])
        })
        .await
    }

    async fn unique_name(&self, name: &str, except: Option<&str>) -> Result<(), String> {
        if !valid_name(name) {
            return Err("invalid_argument: name must begin with a lowercase letter and use 1–32 lowercase letters, digits, '-' or '_'".into());
        }
        if self
            .list()
            .await?
            .iter()
            .any(|a| a.name == name && Some(a.pane_id.as_str()) != except)
        {
            return Err("name_in_use: agent name already exists".into());
        }
        Ok(())
    }

    pub async fn start(
        &self,
        name: &str,
        provider: &str,
        cwd: &Path,
        args: &[String],
        session: Option<&str>,
        split: Option<&str>,
    ) -> Result<Value, String> {
        self.start_with_operation(name, provider, cwd, args, session, split, None, false)
            .await
    }

    /// Checks that must pass before a launch is admitted. Callers hold the lock.
    async fn prepare_launch(
        &self,
        name: &str,
        provider: &str,
        cwd: &Path,
        args: &[String],
        session: Option<&str>,
        split: Option<&str>,
    ) -> Result<PreparedLaunch, String> {
        self.unique_name(name, None).await?;
        let provider =
            providers::find(provider).ok_or("unknown_provider: unknown agent provider")?;
        let cwd = cwd
            .canonicalize()
            .map_err(|e| format!("invalid_argument: working directory: {e}"))?;
        if !cwd.is_dir() {
            return Err("invalid_argument: working directory is not a directory".into());
        }
        validate_args(args)?;
        if let Some(target) = split {
            crate::pane_id(target).map_err(|error| format!("unknown_target_syntax: {error}"))?;
        }
        let mut argv = if let Some(session) = session {
            providers::resume(provider.id, session)?
        } else {
            vec![provider.command.into()]
        };
        argv.extend_from_slice(args);
        let executable = executable(&argv[0])?;
        argv[0] = executable.to_string_lossy().into_owned();
        // Codex's shared daemon runs every session with the first TUI's
        // environment, so hooks would name the wrong pane.
        if provider.id == "codex"
            && providers::codex_daemon_flag_applies(&argv[1..])
            && providers::codex_no_daemon(&executable)
        {
            argv.insert(1, "--no-daemon".into());
        }
        let cwd_identity = {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(&cwd)
                .map_err(|error| format!("invalid_argument: working directory: {error}"))?;
            (metadata.dev(), metadata.ino())
        };
        let worktree = crate::worktree::detect(&cwd)?;
        Ok(PreparedLaunch {
            cwd_identity,
            provider,
            cwd,
            argv,
            args: args.to_vec(),
            answers: false,
            core_path: false,
            worktree,
            sandbox: crate::sandbox::SandboxProfile::Worktree,
        })
    }

    /// Create the pane with `run` as its identity and register it.
    #[allow(clippy::too_many_arguments)]
    async fn launch(
        &self,
        prepared: PreparedLaunch,
        name: &str,
        ticket: &operations::Ticket,
        session: Option<&str>,
        split: Option<&str>,
        restore: Option<&RestorePlacement>,
        worktree: Option<(i64, &str)>,
    ) -> Result<Value, String> {
        let PreparedLaunch {
            provider,
            cwd,
            cwd_identity,
            argv,
            args,
            answers,
            core_path,
            worktree: _,
            sandbox,
        } = prepared;
        if restore.is_some() && !core_path {
            return Err(
                "unsupported_action: restoring into a reserved pane requires native core launch"
                    .into(),
            );
        }
        let run = ticket.ticket.as_str();
        let operation_key = ticket.key.as_str();
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let mut command: Vec<OsString> = if let Some(target) = split {
            vec![
                "split-window".into(),
                "-h".into(),
                "-t".into(),
                target.into(),
            ]
        } else {
            vec!["new-window".into(), "-n".into(), name.into()]
        };
        command.extend([
            "-d".into(),
            "-P".into(),
            "-F".into(),
            "#{pane_id}\t#{masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_pid}".into(),
            "-c".into(),
            format_literal_path(&cwd),
        ]);
        // Without a token (an unwritable state directory) the hooks are
        // checked by their process tree alone, as before tokens.
        let token = tokens::create(&self.native.socket, run).ok();
        let mut launch_env = Vec::new();
        if let Some((path, _)) = &token {
            launch_env.push((
                tokens::VARIABLE.to_owned(),
                path.to_string_lossy().into_owned(),
            ));
            command.extend([
                "-e".into(),
                format!("{}={}", tokens::VARIABLE, path.display()).into(),
            ]);
        }
        for (key, value) in [
            ("MASIL_AGENT_RUN", run.to_owned()),
            (
                "MASIL_AGENT_SOCKET",
                self.native.socket.to_string_lossy().into_owned(),
            ),
            ("MASIL_AGENT_BIN", executable.to_string_lossy().into_owned()),
            (
                LAUNCH_CWD,
                format!(
                    "{}:{}:{}",
                    cwd_identity.0,
                    cwd_identity.1,
                    cwd.to_string_lossy()
                ),
            ),
            (LAUNCH_SANDBOX, sandbox.as_str().to_owned()),
        ] {
            launch_env.push((key.to_owned(), value.clone()));
            command.extend(["-e".into(), format!("{key}={value}").into()]);
        }
        command.push("--".into());
        command.extend([
            executable.as_os_str().to_owned(),
            "agent".into(),
            "--socket".into(),
            self.native.socket.as_os_str().to_owned(),
            "exec-managed".into(),
        ]);
        // Only a provider with an answer profile is started with `--answers`.
        let profile = answers.then(|| answer::profile(provider.id)).flatten();
        if let Some(profile) = profile {
            command.push(profile.exec_flag.into());
        }
        command.extend(argv.iter().map(OsString::from));
        let mut launch_argv = vec![
            executable.to_string_lossy().into_owned(),
            "agent".into(),
            "--socket".into(),
            self.native.socket.to_string_lossy().into_owned(),
            "exec-managed".into(),
        ];
        if let Some(profile) = profile {
            launch_argv.push(profile.exec_flag.into());
        }
        launch_argv.extend(argv.iter().cloned());
        if core_path {
            let (mode, target) = if let Some(restore) = restore {
                ("pane", restore.pane_id.clone())
            } else if let Some(target) = split {
                ("split", target.to_owned())
            } else {
                let target = match self
                    .command(&["display-message", "-p", "#{session_id}"])
                    .await
                {
                    Ok(target) => target.trim().to_owned(),
                    Err(error) => {
                        tokens::remove(&self.native.socket, run);
                        return Err(error);
                    }
                };
                ("window", target)
            };
            let mut params = json!({
                "operation": "launch",
                "operation_key": operation_key,
                "operation_ticket": run,
                "name": name,
                "provider": provider.id,
                "run": run,
                "cwd": cwd,
                "cwd_dev": cwd_identity.0.to_string(),
                "cwd_ino": cwd_identity.1.to_string(),
                "argv": launch_argv,
                "provider_argv": argv,
                "env": launch_env.into_iter().map(|(key, value)| json!([key, value])).collect::<Vec<_>>(),
                "session": session,
                "args": args,
                "answers": answers,
                "token": token.as_ref().map(|(_, hash)| hash),
                "mode": mode,
                "target": target,
                "worktree": worktree.map(|(id, name)| json!({"id": id, "name": name})),
            });
            if let Some(restore) = restore {
                params["restore_slot"] = json!(&restore.restore_slot);
                params["expected_pty_generation"] = json!(&restore.pty_generation);
            }
            let socket = self.native.socket.clone();
            let launched = match tokio::task::spawn_blocking(move || {
                crate::coordinator::action_after_ensure(&socket, params)
            })
            .await
            {
                Ok(launched) => launched,
                // Tokio can report a join failure while the blocking action
                // is still unwinding or the runtime is ending. Treat that
                // exactly like a lost control reply: the durable record may
                // still need coordinator reconciliation.
                Err(error) => {
                    return Err(format!(
                        "outcome_unknown: coordinator action reply lost: {error}"
                    ));
                }
            };
            if let Err(error) = &launched
                && !matches!(failure::classify(error).0, failure::Class::Unknown)
            {
                // Keep a proven core-path refusal consistent with native
                // `tmux` launch failure. An unknown reply may still name a
                // live provider, whose hooks need this token while the
                // coordinator reconciles its dispatching receipt.
                tokens::remove(&self.native.socket, run);
            }
            return launched;
        }
        // The name, the directory, the environment values and the provider's
        // arguments are data: none of them may end the command.
        let command = command.into_iter().map(command_word_os);
        let result = match self.native.tmux(command, None).await {
            Ok(result) => result,
            Err(error) => {
                tokens::remove(&self.native.socket, run);
                return Err(server_unreachable(error));
            }
        };
        let token = token.map(|(_, hash)| hash);
        let (mut outcome, verdict) = self
            .finish_launch(
                result, provider, name, run, session, argv, args, answers, token,
            )
            .await
            .map_err(String::from)?;
        let pane = outcome["pane_id"].as_str().unwrap_or_default().to_owned();
        match self.launch_verdict(&pane, run, verdict).await {
            LaunchVerdict::Ok => {}
            LaunchVerdict::Rejected(reason) => {
                // The child kept its pane open to report; it never ran the
                // provider. It may not have exited yet, so no dead-pane guard.
                if let Err(error) = self.command(&["kill-pane", "-t", &pane]).await {
                    // Not `cwd_rejected`: the pane still holds the name, so
                    // the start is settled from the pane.
                    return Err(format!(
                        "the agent was not started ({reason}), but its pane {pane} could not be removed: {error}"
                    ));
                }
                return Err(format!("cwd_rejected: the agent was not started: {reason}"));
            }
            // Started, and already ended: the stage stays the start's.
            LaunchVerdict::Exited => outcome["process"] = json!("exited"),
            LaunchVerdict::Unanswered => outcome["cwd_check"] = json!("unanswered"),
        }
        outcome["path"] = json!("native_guard");
        Ok(outcome)
    }

    /// Kills `pane` only while it is still dead, so a pane respawned since
    /// it was read dead (a `pane-died` hook) keeps running.
    pub(super) async fn remove_dead_pane(&self, pane: &str) -> Result<String, String> {
        self.command(&[
            "if-shell",
            "-F",
            "-t",
            pane,
            "#{pane_dead}",
            &format!("kill-pane -t {pane}"),
        ])
        .await
    }

    /// A missing launch-status event needs the same last liveness check as a
    /// native unanswered cwd verdict. A dead remain-on-exit pane counts as
    /// exited; a live pane remains a valid registration target.
    pub(super) async fn launch_pane_alive(&self, pane: &str) -> Result<bool, String> {
        let value = self
            .command(&[
                "display-message",
                "-p",
                "-t",
                pane,
                "#{pane_id}\t#{pane_dead}",
            ])
            .await?;
        Ok(matches!(
            value.trim_end_matches('\n').split_once('\t'),
            Some((id, "0")) if id == pane
        ))
    }

    /// What the launched `exec-managed` found of its directory: read with
    /// the registration, then for up to 3 s more.
    pub(super) async fn launch_verdict(
        &self,
        pane: &str,
        run: &str,
        first: Option<String>,
    ) -> LaunchVerdict {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut seen = first;
        loop {
            if let Some(verdict) = seen.as_deref().and_then(|text| parse_verdict(text, run)) {
                return verdict;
            }
            if std::time::Instant::now() >= deadline {
                return LaunchVerdict::Unanswered;
            }
            // The child writes it within milliseconds of starting.
            tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            // `show-options -q` answers an absent pane with nothing; the
            // pane id says whether it is still there.
            let format = format!("#{{pane_id}}\t#{{{LAUNCH_VERDICT}}}");
            seen = match self
                .command(&["display-message", "-p", "-t", pane, &format])
                .await
            {
                Ok(text) => match text.trim_end_matches('\n').split_once('\t') {
                    Some((id, verdict)) if id == pane => Some(verdict.to_owned()),
                    // The provider started, and its pane already ended.
                    _ => return LaunchVerdict::Exited,
                },
                Err(_) => return LaunchVerdict::Unanswered,
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_launch(
        &self,
        result: native_ui::ProcessOutput,
        provider: &'static providers::Provider,
        name: &str,
        run: &str,
        session: Option<&str>,
        argv: Vec<String>,
        args: Vec<String>,
        answers: bool,
        token: Option<String>,
    ) -> Result<(Value, Option<String>), failure::AfterEffect> {
        let line = String::from_utf8(result.stdout)
            .map_err(|_| failure::AfterEffect::new("invalid launch result"))?;
        let fields: Vec<_> = line.trim().split('\t').collect();
        if fields.len() != 4 {
            return Err(failure::AfterEffect::new(
                "launch outcome unknown; inspect panes before retrying",
            ));
        }
        self.finish_launch_fields(
            fields[0], fields[1], fields[2], fields[3], provider, name, run, session, argv, args,
            answers, token,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn finish_launch_fields(
        &self,
        pane: &str,
        boot: &str,
        generation: &str,
        pid: &str,
        provider: &'static providers::Provider,
        name: &str,
        run: &str,
        session: Option<&str>,
        argv: Vec<String>,
        args: Vec<String>,
        answers: bool,
        token: Option<String>,
    ) -> Result<(Value, Option<String>), failure::AfterEffect> {
        let metadata = Metadata {
            name: name.into(),
            provider: provider.id.into(),
            boot: boot.into(),
            generation: generation.into(),
            run: run.into(),
            argv,
            session: session.map(str::to_owned),
            report: None,
            last_sequence: 0,
            foreground_group: pid
                .parse()
                .map_err(|_| failure::AfterEffect::new("invalid launch process identity"))?,
            original_args: args,
        };
        let encoded = encode(&metadata).map_err(failure::AfterEffect::new)?;
        let mut registration = vec!["set-option", "-p", "-t", pane, META, &encoded];
        let binding = session.map(|session| Binding {
            session: session.into(),
            source: BindingSource::Requested,
            sequence: 0,
            at: now_ms(),
            event: None,
            requested: None,
            conflict: None,
            origin: None,
        });
        let evidence = if binding.is_some() || answers || token.is_some() {
            Some(
                encode(&RunEvidence {
                    run: run.into(),
                    binding,
                    answer_channel: answers
                        .then(|| {
                            answer::profile(provider.id).map(|profile| profile.channel.to_owned())
                        })
                        .flatten(),
                    token,
                    ..RunEvidence::default()
                })
                .map_err(failure::AfterEffect::new)?,
            )
        } else {
            None
        };
        if let Some(evidence) = &evidence {
            registration.extend([";", "set-option", "-p", "-t", pane, EVIDENCE, evidence]);
        }
        // The child's verdict on its directory, usually written already.
        registration.extend([";", "show-options", "-pqv", "-t", pane, LAUNCH_VERDICT]);
        let verdict = self.command(&registration).await.map_err(|e| {
            failure::AfterEffect::new(format!(
                "pane {} was launched, but registration failed: {e}; do not blindly retry",
                pane
            ))
        })?;
        Ok((
            json!({"stage":"process_started","pane_id":pane,"run":run,"name":name,"provider":provider.id,"native_session_requested":session,"native_session_verified":false,"provider_accepted":false}),
            Some(verdict),
        ))
    }

    /// Marks the agent's attention seen, and its inbox events read as far as
    /// `through`: what the caller displayed, or what existed when it read
    /// the agent.
    pub async fn acknowledge(&self, agent: &Agent, through: Through) -> Result<(), String> {
        if agent.state != "blocked" && !agent.returned_idle {
            return Err("unsupported_action: agent has no observed attention request".into());
        }
        let mut tracked = agent.tracked.clone();
        tracked.seen = true;
        self.guarded(agent, vec![Self::option(agent, TRACKED, encode(&tracked)?)])
            .await?;
        self.inbox_apply(vec![inbox::Effect::AckRun {
            run: agent.run.clone(),
            through,
        }])
        .await;
        Ok(())
    }

    /// Marks many agents' attention seen in one native command, so all
    /// clients redraw once. An agent that changed meanwhile is left alone.
    /// Their inbox events are read by the caller's fence. Returns how many
    /// were marked.
    pub(crate) async fn acknowledge_many(&self, agents: &[Agent]) -> Result<usize, String> {
        let mut agents: Vec<Agent> = agents
            .iter()
            .filter(|agent| agent.state == "blocked" || agent.returned_idle)
            .cloned()
            .collect();
        let mut groups = Vec::new();
        let mut updates = Vec::new();
        for (index, agent) in agents.iter().enumerate() {
            let mut tracked = agent.tracked.clone();
            tracked.seen = true;
            let encoded = encode(&tracked)?;
            groups.push((
                agent.pane_id.clone(),
                identity_guard(agent),
                vec![Self::option(agent, TRACKED, encoded.clone())],
                format!("{TRACKED_REJECTED} {index}"),
            ));
            updates.push((index, encoded));
        }
        if groups.is_empty() {
            return Ok(0);
        }
        let uncommitted = self
            .write_tracked_updates(&mut agents, &groups, &updates)
            .await?;
        Ok(groups.len() - uncommitted.len())
    }

    /// Selects the agent's pane. The output phase is what the core reported
    /// after the selection, and `None` on the native path.
    pub async fn focus(&self, agent: &Agent) -> Result<Option<String>, String> {
        self.focus_from(agent, None).await
    }

    pub async fn focus_from(
        &self,
        agent: &Agent,
        origin: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.focus_from_inner(agent, origin, None).await
    }

    pub async fn focus_from_guarded(
        &self,
        agent: &Agent,
        origin: Option<&str>,
        guard: &native_ui::FocusGuard,
    ) -> Result<Option<String>, String> {
        guard.check()?;
        let current = self.get_identity(&agent.pane_id).await?;
        guard.check()?;
        if current.run != agent.run {
            return Err("identity_mismatch: agent run changed before focus".into());
        }
        self.focus_from_inner(agent, origin, Some(guard)).await
    }

    async fn focus_from_inner(
        &self,
        agent: &Agent,
        origin: Option<&str>,
        guard: Option<&native_ui::FocusGuard>,
    ) -> Result<Option<String>, String> {
        let result = match guard {
            Some(guard) => {
                self.native
                    .navigate_guarded(
                        &agent.boot,
                        &agent.pane_id,
                        &agent.generation,
                        origin,
                        &self.native.socket,
                        guard,
                    )
                    .await
            }
            None => {
                self.native
                    .navigate(
                        &agent.boot,
                        &agent.pane_id,
                        &agent.generation,
                        origin,
                        &self.native.socket,
                    )
                    .await
            }
        };
        result
            .map_err(|error| {
                if error == "navigation_cancelled" {
                    error
                } else if error.contains("identity") || error.contains("stale") {
                    format!("identity_mismatch: {error}")
                } else {
                    server_unreachable(error)
                }
            })
            .map(|navigation| navigation.output)
    }

    /// `retry` decides what a tracked-state change between the caller's read
    /// and delivery means: the CLI's explicit keys go to the same run, while
    /// a remote caller's keys answer the state it saw and are refused.
    pub async fn keys(
        &self,
        agent: &Agent,
        keys: &[String],
        retry: TrackedRetry,
    ) -> Result<Value, String> {
        validate_args(keys)?;
        if agent.process != "running" {
            return Err("identity_mismatch: agent is not verified in the foreground".into());
        }
        if self.action_path().await? == ActionPath::CoreLedger {
            let socket = self.native.socket.clone();
            let params = json!({
                "operation": "keys",
                "pane_id": agent.pane_id,
                "expected": core_action::expected(agent),
                "keys": keys,
                "retry": match retry {
                    TrackedRetry::Never => "never",
                    TrackedRetry::SameRun => "same_run",
                },
            });
            return tokio::task::spawn_blocking(move || {
                crate::coordinator::action(&socket, params)
            })
            .await
            .map_err(|error| format!("coordinator_unavailable: {error}"))?;
        }
        let mut args = vec![
            "send-keys".into(),
            "-t".into(),
            agent.pane_id.clone(),
            "--".into(),
        ];
        args.extend_from_slice(keys);
        self.guarded_input(agent, vec![args], retry).await?;
        Ok(json!({
            "stage":"keys_delivered",
            "pane_id":agent.pane_id,
            "run":agent.run,
            "provider_accepted":false,
            "path":"native_guard",
        }))
    }

    pub async fn draft(&self, agent: &Agent, text: &str) -> Result<Value, String> {
        if text.is_empty() || text.len() > 32_768 || text.contains('\0') {
            return Err("invalid_argument: draft must contain 1–32768 bytes without NUL".into());
        }
        // Buffer preparation cannot type into a shell or answer an approval prompt.
        self.native
            .tmux(
                ["load-buffer", "-b", "masil-agent-draft", "-"]
                    .iter()
                    .map(OsString::from),
                Some(text.as_bytes().to_vec()),
            )
            .await
            .map_err(server_unreachable)?;
        Ok(
            json!({"stage":"draft_prepared","buffer":"masil-agent-draft","pane_id":agent.pane_id,"run":agent.run,"submitted":false}),
        )
    }

    pub async fn report(
        &self,
        pane: &str,
        run: &str,
        sequence: u64,
        state: &str,
        session: Option<&str>,
    ) -> Result<ReportResult, String> {
        let agent = self.get(pane).await?;
        if agent.run != run {
            return Err("identity_mismatch: stale agent report".into());
        }
        self.report_snapshot(&agent, sequence, state, session, ReportOrigin::Run)
            .await
    }

    pub(crate) async fn report_snapshot(
        &self,
        agent: &Agent,
        sequence: u64,
        state: &str,
        session: Option<&str>,
        origin: ReportOrigin<'_>,
    ) -> Result<ReportResult, String> {
        if !["idle", "working", "blocked", "unknown"].contains(&state) {
            return Err("invalid_argument: invalid agent state".into());
        }
        self.report_inner(agent, sequence, Some(state), session, origin)
            .await
    }

    pub(crate) async fn report_identity_snapshot(
        &self,
        agent: &Agent,
        sequence: u64,
        session: &str,
        origin: ReportOrigin<'_>,
    ) -> Result<ReportResult, String> {
        self.report_inner(agent, sequence, None, Some(session), origin)
            .await
    }

    async fn report_inner(
        &self,
        agent: &Agent,
        sequence: u64,
        state: Option<&str>,
        session: Option<&str>,
        origin: ReportOrigin<'_>,
    ) -> Result<ReportResult, String> {
        let mut metadata = agent.metadata.clone().ok_or("agent is not managed")?;
        if metadata.run != agent.run || agent.process != "running" {
            return Err("identity_mismatch: stale agent report".into());
        }
        // The coordinator numbers its reports by when it writes them; a
        // callback that started before that still binds its session. The
        // META guard proves `agent`'s copy of this pair current at write time.
        let observed = metadata.report.as_ref().is_some_and(|report| {
            agent
                .run_evidence
                .as_ref()
                .and_then(|e| e.report.as_ref())
                .is_some_and(|source| source.sequence == report.sequence && source.observed())
        });
        if sequence <= metadata.last_sequence
            || (!observed
                && metadata
                    .report
                    .as_ref()
                    .is_some_and(|r| sequence <= r.sequence))
        {
            return Err(REPORT_STALE.into());
        }
        // The base of the write is read here, not taken from `agent`: a hook
        // that recorded a request since `agent` was read must not lose it to
        // this write, which holds only while the evidence is still the text
        // read now.
        let (mut evidence, raw) = self.evidence_now(&metadata.run, &agent.pane_id).await?;
        let now = now_ms();
        let mut binding = None;
        let mut registry_note = false;
        if let Some(session) = session {
            if session.is_empty() || session.len() > 512 || session.chars().any(char::is_control) {
                return Err("invalid session reference".into());
            }
            // Read before apply_binding replaces the request with a binding.
            let was_requested = session_is_requested(&metadata, &evidence);
            let outcome =
                apply_binding(&mut metadata, &mut evidence, session, sequence, now, origin);
            registry_note = notes_session(outcome, was_requested);
            binding = Some(outcome);
        }
        metadata.last_sequence = sequence;
        // A cleared or resumed session starts no turn of the held one.
        if matches!(origin, ReportOrigin::Callback { switch: true, .. }) && state.is_none() {
            end_turn_hold(&mut metadata, &mut evidence);
        }
        // State from a report that named another session is not this run's.
        let state = state.filter(|_| binding != Some(BindingOutcome::Contradicted));
        // While the coordinator reads the provider's own server, that server
        // decides the state; a callback still binds the session.
        let state = state.filter(|_| {
            !evidence
                .report
                .as_ref()
                .filter(|source| {
                    metadata
                        .report
                        .as_ref()
                        .is_some_and(|r| r.sequence == source.sequence)
                })
                .is_some_and(ReportSource::observed)
        });
        if let Some(state) = state {
            if state == "idle"
                && matches!(
                    origin,
                    ReportOrigin::Callback {
                        event: "session.error" | "Interrupt",
                        ..
                    }
                )
            {
                evidence.interrupted_at = Some(now);
            }
            metadata.report = Some(Report {
                sequence,
                state: state.into(),
                at: now,
            });
            evidence.report = Some(ReportSource {
                sequence,
                source: match origin {
                    ReportOrigin::Run => REPORT_SOURCE_RUN,
                    ReportOrigin::Callback { .. } => REPORT_SOURCE_CALLBACK,
                }
                .into(),
                observer: None,
                generation: None,
                live: false,
                permissions: None,
                questions: None,
                event: match origin {
                    ReportOrigin::Callback { event, .. } => Some(event.chars().take(64).collect()),
                    ReportOrigin::Run => None,
                },
                hold: None,
            });
        }
        if let ReportOrigin::Callback { event, .. } = origin {
            let seen = evidence.integration.get_or_insert_with(Default::default);
            seen.lifecycle |= state.is_some();
            seen.session |= session.is_some();
            seen.sequence = sequence;
            seen.event = bounded_event(event).unwrap_or_default();
            seen.at = now;
        }
        let outcome = self
            .guarded_input_outcome(
                agent,
                vec![
                    Self::option(agent, META, encode(&metadata)?),
                    Self::option(agent, EVIDENCE, encode(&evidence)?),
                ],
                evidence_unchanged(raw.as_deref()).as_deref(),
            )
            .await?;
        if matches!(outcome, Guarded::Rejected) {
            return Err(REPORT_REJECTED.into());
        }
        // A report changes state without output; a watching coordinator
        // looks again now rather than at its next full pass.
        if self.resident.is_none() {
            crate::coordinator::poke(&self.native.socket);
        }
        if registry_note && let Some(session) = session {
            self.record_worktree_session(agent, session).await;
        }
        Ok(ReportResult {
            binding,
            state_applied: state.is_some(),
        })
    }

    /// Notes a run's new session in the worktree registry when the run is in
    /// a masil worktree. Best effort. Any other run costs the lstat walk of
    /// `worktree::detect` and opens no registry.
    async fn record_worktree_session(&self, agent: &Agent, session: &str) {
        let cwd = Path::new(&agent.cwd);
        if !cwd.is_absolute() {
            return;
        }
        let Ok(Some(found)) = crate::worktree::detect(cwd) else {
            return;
        };
        // The lease was written with this text (`worktree::begin`).
        let Some(socket) = self.native.socket.to_str().map(str::to_owned) else {
            return;
        };
        let (boot, run, session) = (agent.boot.clone(), agent.run.clone(), session.to_owned());
        let _ = tokio::task::spawn_blocking(move || {
            crate::worktree::record_session(&found, &socket, &boot, &run, &session);
        })
        .await;
    }

    /// A provider hook's turn report (`TurnReport`). `Begin` writes a held
    /// `working` report; `End` drops a held report so the screen decides
    /// again (an idle report would outrank a turn the screen shows running).
    /// Either also drops the open requests, in the same write.
    pub(crate) async fn report_turn(
        &self,
        agent: &Agent,
        sequence: u64,
        report: &TurnReport,
    ) -> Result<(), String> {
        let mut metadata = agent.metadata.clone().ok_or("agent is not managed")?;
        if metadata.run != agent.run || agent.process != "running" {
            return Err("identity_mismatch: stale agent report".into());
        }
        if sequence <= metadata.last_sequence
            || metadata
                .report
                .as_ref()
                .is_some_and(|r| sequence <= r.sequence)
        {
            return Err(REPORT_STALE.into());
        }
        let mut evidence = agent
            .run_evidence
            .clone()
            .filter(|e| e.run == metadata.run)
            .unwrap_or_else(|| RunEvidence {
                run: metadata.run.clone(),
                ..RunEvidence::default()
            });
        // The provider's own server decides while the coordinator reads it.
        if evidence
            .report
            .as_ref()
            .filter(|source| {
                metadata
                    .report
                    .as_ref()
                    .is_some_and(|r| r.sequence == source.sequence)
            })
            .is_some_and(ReportSource::observed)
        {
            return Ok(());
        }
        // The write is guarded on META and TRACKED only. Both turn events
        // clear every open request, so a request another hook recorded while
        // this report was in flight is cleared with the others. Keeping the
        // requests newer than the turn event is an open design question.
        match report {
            TurnReport::Begin { marker } => {
                metadata.report = Some(Report {
                    sequence,
                    state: "working".into(),
                    at: now_ms(),
                });
                evidence.report = Some(ReportSource {
                    sequence,
                    source: REPORT_SOURCE_CALLBACK.into(),
                    observer: None,
                    generation: None,
                    live: false,
                    permissions: None,
                    questions: None,
                    event: Some("UserPromptSubmit".into()),
                    hold: Some(TurnHold {
                        marker: marker.clone(),
                        idle: None,
                    }),
                });
                integration::clear_open_requests(&mut evidence.requests);
            }
            TurnReport::End { subagents } => {
                let held = end_turn_hold(&mut metadata, &mut evidence);
                // Nothing open outlives the turn, held report or not.
                let cleared = integration::clear_open_requests(&mut evidence.requests);
                let counted = match subagents {
                    Some(count) if *count != evidence.subagents => {
                        evidence.subagents = *count;
                        true
                    }
                    _ => false,
                };
                if !held && !cleared && !counted {
                    return Ok(());
                }
            }
        }
        metadata.last_sequence = sequence;
        let outcome = self
            .guarded_input_outcome(
                agent,
                vec![
                    Self::option(agent, META, encode(&metadata)?),
                    Self::option(agent, EVIDENCE, encode(&evidence)?),
                ],
                None,
            )
            .await?;
        if matches!(outcome, Guarded::Rejected) {
            return Err(REPORT_REJECTED.into());
        }
        if self.resident.is_none() {
            crate::coordinator::poke(&self.native.socket);
        }
        Ok(())
    }

    /// The run's evidence as the pane holds it now, with the encoded text it
    /// was decoded from. A guard that compares the option with that text
    /// (`evidence_unchanged`) holds only until another writer changes it.
    /// Evidence that does not decode reads as a default record. When the text
    /// is not hex it cannot go into a guard, so no text is returned and the
    /// writer writes under the identity guard alone, which rewrites the option.
    async fn evidence_now(
        &self,
        run: &str,
        pane: &str,
    ) -> Result<(RunEvidence, Option<String>), String> {
        let raw = self
            .pane_values(pane, &[EVIDENCE])
            .await?
            .pop()
            .unwrap_or_default();
        let hex = raw.bytes().all(|byte| byte.is_ascii_hexdigit());
        let evidence = decode::<RunEvidence>(&raw)
            .filter(|evidence| evidence.run == run)
            .unwrap_or_else(|| RunEvidence {
                run: run.to_owned(),
                ..RunEvidence::default()
            });
        Ok((evidence, hex.then_some(raw)))
    }

    /// Sets the run's open-request list (`RunEvidence::requests`) to what
    /// `next` makes of the list the pane holds now. The write holds only
    /// while the evidence is still the text read here, so two hooks never
    /// overwrite each other. `REPORT_REJECTED` means another writer got in
    /// first: read the agent again and retry. Ok(false): nothing changed.
    async fn record_requests(
        &self,
        agent: &Agent,
        next: impl FnOnce(&[OpenRequest]) -> Vec<OpenRequest>,
    ) -> Result<bool, String> {
        if agent.metadata.is_none() || agent.process != "running" {
            return Err("identity_mismatch: stale agent report".into());
        }
        let (mut evidence, raw) = self.evidence_now(&agent.run, &agent.pane_id).await?;
        // Without the text there is nothing to compare; this writer needs it.
        let Some(raw) = raw else {
            return Err("invalid_argument: run evidence is not encoded".into());
        };
        let requests = next(&evidence.requests);
        if requests == evidence.requests {
            return Ok(false);
        }
        evidence.requests = requests;
        let outcome = self
            .guarded_input_outcome(
                agent,
                vec![Self::option(agent, EVIDENCE, encode(&evidence)?)],
                Some(&format!("#{{==:#{{{EVIDENCE}}},{raw}}}")),
            )
            .await?;
        if matches!(outcome, Guarded::Rejected) {
            return Err(REPORT_REJECTED.into());
        }
        if self.resident.is_none() {
            crate::coordinator::poke(&self.native.socket);
        }
        Ok(true)
    }

    /// The coordinator's report from the provider's own server
    /// (`observe.rs`). Written only when something a reader uses differs from
    /// what the pane holds; Ok(false) when nothing changed. Without
    /// `generation` the report never holds: the screen decides again.
    pub(super) async fn report_api(
        &self,
        agent: &mut Agent,
        api: observe::ApiState,
        observer: Observer,
        generation: Option<u64>,
    ) -> Result<bool, String> {
        let mut metadata = agent.metadata.clone().ok_or("agent is not managed")?;
        if metadata.run != agent.run || agent.process != "running" {
            return Err("identity_mismatch: stale agent report".into());
        }
        let evidence = agent
            .run_evidence
            .clone()
            .filter(|e| e.run == metadata.run)
            .unwrap_or_else(|| RunEvidence {
                run: metadata.run.clone(),
                ..RunEvidence::default()
            });
        let source = ReportSource {
            sequence: 0,
            source: REPORT_SOURCE_API.into(),
            observer: Some(observer),
            generation,
            live: api.live,
            permissions: Some(api.permissions),
            questions: Some(api.questions),
            event: None,
            hold: None,
        };
        let unchanged = metadata
            .report
            .as_ref()
            .zip(evidence.report.as_ref())
            .is_some_and(|(report, current)| {
                current.sequence == report.sequence
                    && report.state == api.state
                    && ReportSource {
                        sequence: 0,
                        ..current.clone()
                    } == source
            });
        if unchanged {
            return Ok(false);
        }
        // The copy above only decides whether to write. The write builds on
        // the evidence the pane holds now, so a request a hook recorded since
        // is kept, and holds only while that text is unchanged.
        let (mut evidence, raw) = self.evidence_now(&metadata.run, &agent.pane_id).await?;
        // Callbacks number reports by their start time in nanoseconds.
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        // `last_sequence` stays the callbacks' own: an earlier-started
        // callback arriving after this write still binds its session.
        let sequence = now_ns
            .max(metadata.last_sequence + 1)
            .max(metadata.report.as_ref().map_or(0, |r| r.sequence + 1));
        metadata.report = Some(Report {
            sequence,
            state: api.state.into(),
            at: now_ms(),
        });
        evidence.report = Some(ReportSource { sequence, ..source });
        let encoded = encode(&metadata)?;
        let outcome = self
            .guarded_input_outcome(
                agent,
                vec![
                    Self::option(agent, META, encoded.clone()),
                    Self::option(agent, EVIDENCE, encode(&evidence)?),
                ],
                evidence_unchanged(raw.as_deref()).as_deref(),
            )
            .await?;
        if matches!(outcome, Guarded::Rejected) {
            return Err(REPORT_REJECTED.into());
        }
        // The caller's copy is what the pane holds now, so its next write
        // passes the guard.
        agent.metadata = Some(metadata);
        agent.run_evidence = Some(evidence);
        agent.encoded = encoded;
        Ok(true)
    }

    /// Records once per run that its prompt hook works (capability
    /// `provider_ack`). Best effort. The write holds only while the evidence
    /// is the text read here; a write another hook beat is tried again on a
    /// fresh read, twice.
    pub(super) async fn note_prompt_hook(&self, agent: &Agent) {
        // Most prompts find the mark already set: no read for those.
        if agent
            .run_evidence
            .as_ref()
            .filter(|e| e.run == agent.run)
            .and_then(|e| e.integration.as_ref())
            .is_some_and(|seen| seen.prompt)
        {
            return;
        }
        let mut agent = agent.clone();
        for attempt in 0..3 {
            let Ok((mut evidence, raw)) = self.evidence_now(&agent.run, &agent.pane_id).await
            else {
                return;
            };
            let seen = evidence.integration.get_or_insert_with(Default::default);
            if seen.prompt {
                return;
            }
            seen.prompt = true;
            let Ok(encoded) = encode(&evidence) else {
                return;
            };
            match self
                .guarded_input_outcome(
                    &agent,
                    vec![Self::option(&agent, EVIDENCE, encoded)],
                    evidence_unchanged(raw.as_deref()).as_deref(),
                )
                .await
            {
                Ok(Guarded::Rejected) if attempt < 2 => {}
                _ => return,
            }
            // The guard also covers the metadata and tracked state.
            match self.get(&agent.pane_id).await {
                Ok(fresh) if fresh.run == agent.run && fresh.process == "running" => agent = fresh,
                _ => return,
            }
        }
    }

    pub async fn close(&self, agent: &Agent) -> Result<(), String> {
        match self.close_with_operation(agent, None).await {
            // A report written meanwhile (a hook, the coordinator) changes
            // what the guard compares: once more, for the same run only.
            Err(error) if error.starts_with("rejected_before_effect") => {
                let again = self.get(&agent.pane_id).await?;
                if again.run != agent.run
                    || again.generation != agent.generation
                    || again.state != agent.state
                {
                    return Err(error);
                }
                self.close_with_operation(&again, None).await.map(|_| ())
            }
            result => result.map(|_| ()),
        }
    }

    fn lock(&self) -> Result<std::fs::File, String> {
        use std::os::unix::fs::MetadataExt;
        let parent = self.native.socket.parent().ok_or("socket has no parent")?;
        let name = self
            .native
            .socket
            .file_name()
            .ok_or("socket has no filename")?
            .to_string_lossy();
        let path = parent.join(format!(".{name}.managed.lock"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| format!("agent management lock: {e}"))?;
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err("agent lock must be a private owner file".into());
        }
        let deadline = std::time::Instant::now() + self.lock_wait;
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::time::Instant::now() >= deadline {
                return Err(LOCK_BUSY.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Ok(file)
    }

    /// As `lock`, waiting up to `limit` for another operation to finish, so
    /// an interrupt is not refused just because a prompt is being delivered.
    async fn lock_within(&self, limit: std::time::Duration) -> Result<std::fs::File, String> {
        let deadline = std::time::Instant::now() + limit;
        loop {
            match self.lock() {
                Err(error) if error == LOCK_BUSY && std::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                result => return result,
            }
        }
    }
}

/// Indexes of the guarded tracked groups in `batch` that printed their
/// rejection marker. An unreadable marker counts the whole batch.
fn rejected_groups(stdout: &str, batch: std::ops::Range<usize>) -> Vec<usize> {
    let mut rejected = Vec::new();
    for marker in stdout
        .lines()
        .filter_map(|line| line.strip_prefix(TRACKED_REJECTED))
    {
        match marker
            .strip_prefix(' ')
            .and_then(|index| index.parse().ok())
        {
            Some(index) if batch.contains(&index) => rejected.push(index),
            _ => return batch.collect(),
        }
    }
    rejected
}

/// Inbox effects of one tracked change seen on screen: the run's open
/// requests resolve when it leaves `blocked` or ends, and a new `blocked`
/// or a return to idle is an event.
fn screen_effects(
    provider: &str,
    pane: &str,
    previous: &Tracked,
    tracked: &Tracked,
    dead: bool,
) -> Vec<inbox::Effect> {
    let mut effects = Vec::new();
    let run = tracked.run.clone();
    if !previous.run.is_empty() && previous.run != run {
        effects.push(inbox::Effect::ResolveRun {
            run: previous.run.clone(),
            kinds: inbox::ALL,
            resolution: "run_ended",
        });
    } else if previous.state == "blocked" && tracked.state != "blocked" {
        effects.push(inbox::Effect::ResolveRun {
            run: run.clone(),
            kinds: inbox::WAITING,
            resolution: "left_blocked",
        });
    }
    // A new turn answers the last one's end: the person is at the agent.
    if previous.run == run && previous.state != "working" && tracked.state == "working" {
        effects.push(inbox::Effect::ResolveRun {
            run: run.clone(),
            kinds: inbox::TURN_ENDS,
            resolution: "next_turn",
        });
    }
    let event = |kind: &'static str| inbox::Effect::Event {
        source: "screen".into(),
        source_ref: format!("{run}:{}", tracked.revision),
        provider: provider.into(),
        pane: pane.into(),
        run: run.clone(),
        revision: i64::try_from(tracked.revision).ok(),
        kind,
        native_ref: None,
        summary: None,
    };
    if dead || tracked.state == "exited" {
        effects.push(inbox::Effect::ResolveRun {
            run: run.clone(),
            kinds: inbox::ALL,
            resolution: "run_ended",
        });
    } else if tracked.state == "blocked" {
        effects.push(event("blocked"));
    } else if tracked.returned_idle && tracked.state == "idle" {
        effects.push(event("returned_idle"));
    }
    effects
}

const LOCK_BUSY: &str = "lock_busy: another agent management operation is in progress";

/// Status of the durable operation store for a server socket, without
/// creating it. `None` when no management command has used one yet.
pub(crate) fn operation_store_status(socket: &Path) -> Result<Option<Value>, String> {
    operations::Store::inspect(socket)
}

/// Every verb the agent CLI has (the extension API classifies each).
#[cfg(test)]
pub(crate) fn verb_names() -> Vec<&'static str> {
    commands::VERBS.iter().map(|verb| verb.name).collect()
}

/// This server's inbox events after a point (extension API subscriptions).
pub(crate) fn inbox_since(
    socket: &Path,
    after: Option<i64>,
) -> Result<Option<(Vec<Value>, i64)>, String> {
    operations::Store::inbox_since(socket, after)
}

/// The state directory this process uses for operation stores, from its own
/// environment: absolute XDG_STATE_HOME, else HOME/.local/state.
pub(crate) fn state_base() -> Result<std::path::PathBuf, String> {
    operations::state_base()
}

/// Resident extensions as stored for this server (P9), read without
/// creating anything; none without a store.
pub(crate) fn extension_rows(socket: &Path) -> Result<Vec<Value>, String> {
    Ok(operations::Store::extensions_readonly(socket)?
        .into_iter()
        .map(|row| {
            json!({
                "name": row.name,
                "enabled": row.enabled,
                "state": row.state,
                "restarts": row.restarts,
                "window_ms": row.window_ms,
                "changed_ms": row.changed_ms,
            })
        })
        .collect())
}

pub(crate) fn extension_set(
    socket: &Path,
    name: &str,
    enabled: bool,
    limit: i64,
) -> Result<(), String> {
    operations::Store::open(socket)?.extension_set(name, enabled, limit, now_ms())
}

pub(crate) fn extension_state(
    socket: &Path,
    name: &str,
    state: &str,
    restarts: i64,
    window_ms: i64,
) -> Result<(), String> {
    operations::Store::open(socket)?.extension_state(name, state, restarts, window_ms, now_ms())
}

/// Coordinator features switched on for `socket` in the stores under `base`.
pub(crate) fn coordinator_features(base: &Path, socket: &Path) -> Result<Vec<String>, String> {
    operations::Store::enabled_features(base, socket)
}

/// Synchronizes a set of coordinator feature flags for `socket` in its
/// operation store. Returns true if any feature row was added or removed.
pub(crate) fn sync_coordinator_features(
    socket: &Path,
    all: &[&str],
    enabled: &[&str],
    now: u64,
) -> Result<bool, String> {
    let mut store = operations::Store::open(socket)?;
    let mut changed = false;
    for &feature in all {
        if enabled.contains(&feature) {
            if store.enable_coordinator_feature(feature, now)? {
                changed = true;
            }
        } else if store.disable_coordinator_feature(feature)? {
            changed = true;
        }
    }
    Ok(changed)
}

impl Agent {
    /// A pane with either durable management marker needs an explicit bridge
    /// screen scope. This mirrors the resident signature's META/TRACKED
    /// condition without treating ordinary provider-looking panes as managed.
    pub(super) fn bridge_watchable(&self) -> bool {
        self.metadata.is_some() || !self.tracked_encoded.is_empty()
    }

    /// The desk's binding label. Rows from an endpoint without run evidence
    /// keep the configured-but-unverified wording.
    pub(crate) fn binding_label(&self) -> &'static str {
        match self.binding.state.as_str() {
            "reported" if self.binding.origin.is_some() => "managed_reported_origin",
            "reported" => "managed_reported",
            "requested" => "managed_requested",
            "conflict" => "managed_conflict",
            "none" => "managed_none",
            _ => "explicit_unverified",
        }
    }

    /// Whether the attention filter lists this agent: the projection's
    /// `attention.pending && attention.available`.
    pub(super) fn needs_attention(&self) -> bool {
        self.state == "blocked" || self.returned_idle
    }

    #[cfg(test)]
    pub fn projection(&self) -> Value {
        let blocked = self.state == "blocked";
        // Counts come from the provider's own server or the requests its hooks
        // left open; without them a blocked agent is one pending item of an
        // unknown kind.
        let (permissions, questions) = if blocked {
            (self.permission_count, self.question_count)
        } else {
            (0, 0)
        };
        let attention = match (blocked, permissions, questions) {
            (true, 1.., _) => "approval",
            (true, 0, 1..) => "question",
            (true, ..) => "needs_input",
            (false, ..) if self.returned_idle => "returned_idle",
            _ => "none",
        };
        let pending = u8::from(
            (blocked && permissions == 0 && questions == 0) || (!blocked && self.returned_idle),
        );
        let mut projection = json!({"id":self.id,"source_id":self.provider,"session_id":self.session_id.as_deref().unwrap_or("unverified"),"pane_id":self.pane_id,
            "native":{"exists":self.process=="running","activity":if ["idle","working","blocked"].contains(&self.state.as_str()){self.state.as_str()}else{"unknown"},"attention":attention,"permission_count":permissions,"question_count":questions,"pending_count":pending,"freshness":"fresh","observed_at_ms":now_ms()},
            "core":{"process":self.process,"pty_generation":self.generation,"freshness":"fresh"},"binding":self.binding_label(),"frontend_verified":false,
            "attention":{"revision":self.revision,"acknowledged":self.seen,"pending":self.state=="blocked"||self.returned_idle,"available":self.state=="blocked"||self.returned_idle},
            "capabilities":{"read":true,"input":false,"approval":false,"completion":false,"child_aggregation":false}});
        if !self.endpoint_label.is_empty() {
            projection["source_id"] = json!(format!("{} / {}", self.endpoint_label, self.provider));
        }
        if self.stale {
            projection["native"]["freshness"] = json!("stale");
            projection["core"]["freshness"] = json!("stale");
            projection["core"]["process"] = json!("unknown");
        }
        if self.columns {
            projection["columns"] = json!(true);
        }
        projection
    }
}

/// Static contract for a provider before any run supplies evidence.
fn provider_contract(engine: &Engine, id: &str) -> Result<Value, String> {
    let provider = providers::find(id).ok_or("unknown_provider: unknown agent provider")?;
    let declarations = provider_declarations(Some(engine), provider.id);
    let integration = declarations.integration;
    let resume = declarations.resume;
    Ok(json!({
        "provider": provider.id,
        "command": provider.command,
        "aliases": provider.aliases,
        "contract": 2,
        "detection": if engine.has_manifest(provider.id) { "screen_manifest" } else { "none" },
        "resume": resume,
        "integration": integration,
        "state_authority": match integration {
            Some("full_lifecycle") => "native_callback_when_reported",
            _ if engine.has_manifest(provider.id) => "screen_detection",
            _ => "process_only",
        },
        "session_binding": match (provider.id, integration, resume) {
            ("opencode" | "kilo", Some(_), _) => "frontend_callback",
            (_, Some(_), _) => "native_callback",
            (_, None, true) => "requested_only",
            _ => "none",
        },
        "prompt_submit": prompt_submit_mode(engine, provider.id),
        "provider_ack": false,
        "interrupt": if engine.interrupt_keys(provider.id).is_empty() { "unverified" } else { "measured_keys" },
        "approval_response": false,
        "question_response": false,
        "turn_identity": false,
        "support": provider_support::report(provider.id, declarations, None),
    }))
}

/// Static declarations for provider inventory and diagnostics. The integration
/// value comes from the same target table that accepts and exports callbacks.
pub(crate) fn provider_declarations<'a>(
    engine: Option<&'a Engine>,
    provider: &'a str,
) -> provider_support::Declarations<'a> {
    provider_support::Declarations {
        detection: match engine {
            Some(engine) if engine.has_manifest(provider) => "screen_manifest",
            Some(_) => "none",
            None => "unknown",
        },
        prompt: engine
            .map(|engine| prompt_submit_mode(engine, provider))
            .unwrap_or("unknown"),
        interrupt: match engine {
            Some(engine) if !engine.interrupt_keys(provider).is_empty() => "measured_keys",
            Some(_) => "unverified",
            None => "unknown",
        },
        resume: providers::resume(provider, "example").is_ok(),
        answers: answer::profile(provider).is_some(),
        integration: integration::target_capability(provider),
    }
}

/// `exec-managed` reads the directory it must run in from this variable
/// (`<dev>:<ino>:<path>`) and writes its verdict to this pane option.
pub(super) const LAUNCH_CWD: &str = "MASIL_AGENT_CWD";
pub(super) const LAUNCH_SANDBOX: &str = "MASIL_AGENT_SANDBOX";
pub(super) const LAUNCH_VERDICT: &str = "@masil-agent-launch";
pub(crate) const SANDBOX_OPTION: &str = "@masil-sandbox";

pub(super) enum LaunchVerdict {
    Ok,
    Rejected(String),
    /// The pane ended before a verdict was read, usually because the
    /// provider ran and ended.
    Exited,
    Unanswered,
}

/// `<run> ok` or `<run> cwd_rejected <reason>` of this run.
fn parse_verdict(text: &str, run: &str) -> Option<LaunchVerdict> {
    let rest = text.trim().strip_prefix(run)?.strip_prefix(' ')?;
    if rest == "ok" {
        return Some(LaunchVerdict::Ok);
    }
    rest.strip_prefix("cwd_rejected")
        .map(|reason| LaunchVerdict::Rejected(reason.trim().to_owned()))
}

const REPORT_SOURCE_RUN: &str = "run_report";
const REPORT_SOURCE_CALLBACK: &str = "native_callback";
/// The coordinator read the state from the provider's own server.
const REPORT_SOURCE_API: &str = "provider_api";

/// Result of one accepted report.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReportResult {
    pub binding: Option<BindingOutcome>,
    pub state_applied: bool,
}

fn bounded_event(event: &str) -> Option<String> {
    (!event.is_empty() && event.len() <= 64 && !event.chars().any(char::is_control))
        .then(|| event.to_owned())
}

/// Record who reported `session` for this run. The first report may replace a
/// resume request (kept visible as a conflict). Afterwards only a switch event
/// changes the session; any other different session is recorded as a conflict
/// and the bound session stays, because a child provider process in the pane
/// holds the same run identity.
fn apply_binding(
    metadata: &mut Metadata,
    evidence: &mut RunEvidence,
    session: &str,
    sequence: u64,
    now: u64,
    origin: ReportOrigin<'_>,
) -> BindingOutcome {
    let (source, event, switch, origin) = match origin {
        ReportOrigin::Run => (BindingSource::RunReport, None, false, None),
        ReportOrigin::Callback {
            event,
            frontend,
            switch,
            origin,
        } => (
            if frontend {
                BindingSource::FrontendCallback
            } else {
                BindingSource::NativeCallback
            },
            bounded_event(event),
            switch,
            origin.map(str::to_owned),
        ),
    };
    let fresh = |requested: Option<String>| Binding {
        session: session.into(),
        source,
        sequence,
        at: now,
        event: event.clone(),
        requested,
        conflict: None,
        origin: origin.clone(),
    };
    let current = metadata.session.clone();
    // Evidence only describes the session it was recorded for.
    let bound = evidence
        .binding
        .take()
        .filter(|binding| current.as_deref() == Some(binding.session.as_str()));
    let (binding, outcome) = match (current.as_deref(), bound) {
        (None, _) => (fresh(None), BindingOutcome::Established),
        (Some(current), Some(mut binding)) if current == session => {
            if binding.source == BindingSource::Requested {
                evidence.resume = Some("verified".into());
                // A report confirms the request; the conflict record stays.
                let conflict = binding.conflict.take();
                (
                    Binding {
                        conflict,
                        ..fresh(None)
                    },
                    BindingOutcome::Confirmed,
                )
            } else {
                if source.rank() > binding.source.rank() {
                    binding.source = source;
                    binding.sequence = sequence;
                    binding.at = now;
                    binding.event = event.clone();
                    binding.origin = origin.clone();
                }
                (binding, BindingOutcome::Confirmed)
            }
        }
        (Some(current), None) if current == session => (fresh(None), BindingOutcome::Confirmed),
        (
            Some(current),
            Some(Binding {
                source: BindingSource::Requested,
                conflict: None,
                ..
            }),
        ) => {
            evidence.resume = Some("mismatch".into());
            (fresh(Some(current.into())), BindingOutcome::ReplacedRequest)
        }
        (Some(_), _) if switch => (fresh(None), BindingOutcome::Switched),
        (Some(current), bound) => {
            let mut binding = bound.unwrap_or_else(|| Binding {
                session: current.into(),
                source: BindingSource::RunReport,
                sequence: 0,
                at: 0,
                event: None,
                requested: None,
                conflict: None,
                origin: None,
            });
            binding.conflict = Some(Contradiction {
                session: session.into(),
                source,
                sequence,
                event,
            });
            evidence.binding = Some(binding);
            return BindingOutcome::Contradicted;
        }
    };
    metadata.session = Some(binding.session.clone());
    evidence.binding = Some(binding);
    outcome
}

/// Whether the run still holds the session it was started with, unreported.
fn session_is_requested(metadata: &Metadata, evidence: &RunEvidence) -> bool {
    evidence.binding.as_ref().is_some_and(|binding| {
        binding.source == BindingSource::Requested
            && metadata.session.as_deref() == Some(binding.session.as_str())
    })
}

/// Whether a binding outcome is a session the worktree registry should
/// hear of. A confirmation counts only when it confirms the session the run
/// was started with: the registry has not seen it yet, and every later
/// confirmation repeats it.
fn notes_session(outcome: BindingOutcome, was_requested: bool) -> bool {
    match outcome {
        BindingOutcome::Established
        | BindingOutcome::Switched
        | BindingOutcome::ReplacedRequest => true,
        BindingOutcome::Confirmed => was_requested,
        BindingOutcome::Contradicted => false,
    }
}

/// How long a resumed run has to report the session it was asked for.
const RESUME_DEADLINE_MS: u64 = 120_000;

/// Whether a run started with `--session` reported that session, and the
/// deadline while it has not. `ended`: the process exited (a stopped run,
/// or one not verified yet, has not).
fn resume_view(
    provider: &str,
    evidence: Option<&RunEvidence>,
    ended: bool,
    now: u64,
) -> (Option<String>, Option<u64>) {
    let Some(evidence) = evidence else {
        return (None, None);
    };
    if let Some(verdict) = &evidence.resume {
        return (Some(verdict.clone()), None);
    }
    let Some(requested) = evidence
        .binding
        .as_ref()
        .filter(|binding| binding.source == BindingSource::Requested)
    else {
        return (None, None);
    };
    let deadline = requested.at.saturating_add(RESUME_DEADLINE_MS);
    match (ended, provider) {
        (true, _) => (Some("unconfirmed".into()), None),
        (false, "opencode" | "kilo") => (Some("awaiting_prompt".into()), None),
        (false, _) if now >= deadline => (Some("unconfirmed".into()), None),
        (false, _) => (Some("awaiting".into()), Some(deadline)),
    }
}

fn binding_view(metadata: Option<&Metadata>, evidence: Option<&RunEvidence>) -> BindingView {
    let Some(session) = metadata.and_then(|m| m.session.clone()) else {
        return BindingView {
            state: "none".into(),
            ..BindingView::default()
        };
    };
    let Some(binding) = evidence
        .and_then(|e| e.binding.as_ref())
        .filter(|binding| binding.session == session)
    else {
        // Written by a binary that predates run evidence: origin unknown.
        return BindingView {
            state: "unverified".into(),
            session_id: Some(session),
            ..BindingView::default()
        };
    };
    let state = if binding.requested.is_some() || binding.conflict.is_some() {
        "conflict"
    } else if binding.source == BindingSource::Requested {
        "requested"
    } else {
        "reported"
    };
    BindingView {
        state: state.into(),
        session_id: Some(session),
        source: (binding.sequence > 0 || binding.source == BindingSource::Requested)
            .then(|| binding.source.label().into()),
        requested_session: binding.requested.clone(),
        conflicting_session: binding.conflict.as_ref().map(|c| c.session.clone()),
        event: binding.event.clone(),
        sequence: binding.sequence,
        observed_at_ms: binding.at,
        origin: binding.origin.clone().filter(|_| state == "reported"),
        resume: None,
        resume_deadline_ms: None,
    }
}

/// How `agent prompt` can reach this provider: `guarded_paste`;
/// `two_step_paste` when the provider drops an Enter sent with a paste, so
/// the core path pastes, waits for the screen to settle and presses Enter as
/// a second guarded step (`prompt::SubmitPlan::TwoStep`; a server without the
/// core ledger refuses it with `prompt_unsupported`);
/// `needs_integration` when only an installed lifecycle integration can show
/// it waiting; `needs_idle_evidence` when nothing can (prompt refuses until
/// something reports idle).
fn prompt_submit_mode(engine: &Engine, provider: &str) -> &'static str {
    if prompt::submit_plan(provider) == prompt::SubmitPlan::TwoStep {
        "two_step_paste"
    } else if engine.has_idle_rule(provider) || matches!(provider, "opencode" | "kilo") {
        "guarded_paste"
    } else if integration::target_capability(provider) == Some("full_lifecycle") {
        "needs_integration"
    } else {
        "needs_idle_evidence"
    }
}

#[allow(clippy::too_many_arguments)]
fn capability_view(
    provider: &str,
    prompt_mode: &str,
    has_manifest: bool,
    measured_interrupt: bool,
    evidence: Option<&RunEvidence>,
    process: &str,
    report_authority: Option<&str>,
    binding: &BindingView,
) -> CapabilityView {
    let running = process == "running";
    let seen = evidence.and_then(|e| e.integration.as_ref());
    let state_authority = match report_authority {
        _ if !running => "process_only",
        Some(source) => source,
        None if has_manifest => "screen_detection",
        None => "process_only",
    };
    let session_identity = match (&binding.source, &binding.session_id) {
        (Some(source), _) => source.as_str(),
        (None, Some(_)) => "unverified",
        (None, None) => "none",
    };
    // `agent start --answers`: masil may answer through the provider's own
    // server once it has checked it (docs/agent-answers.md).
    let answers = running
        && answer::profile(provider).is_some_and(|profile| {
            evidence.and_then(|evidence| evidence.answer_channel.as_deref())
                == Some(profile.channel)
        });
    // Prompt acceptance and its turn: a coordinator that observes the
    // `--answers` server (and has not lost it); Claude's prompt hook
    // reports them. Whether its report decides the state right now (the
    // pane may just have drawn) does not matter here.
    let observed = evidence
        .and_then(|evidence| evidence.report.as_ref())
        .is_some_and(|source| {
            source.source == REPORT_SOURCE_API && source.generation.is_some() && source.observed()
        });
    // An observed server reports a prompt only for a provider whose prompt
    // text masil can match (`prompt::accept_digest`); Kilo's cannot yet.
    let digest = prompt::accept_digest(provider, "").is_some();
    let prompts = running
        && ((answers && observed && digest)
            || (provider == "claude" && seen.is_some_and(|seen| seen.prompt)));
    CapabilityView {
        contract: 2,
        state_authority: state_authority.into(),
        session_identity: session_identity.into(),
        prompt_submit: match prompt_mode {
            _ if !running => "unavailable",
            "needs_integration" if seen.is_some_and(|seen| seen.lifecycle) => "guarded_paste",
            mode => mode,
        }
        .into(),
        provider_ack: prompts,
        interrupt: match (running, measured_interrupt) {
            (true, true) => "measured_keys",
            (true, false) => "unverified",
            (false, _) => "unavailable",
        }
        .into(),
        approval_response: answers,
        question_response: answers,
        turn_identity: prompts,
        resume: binding.session_id.is_some()
            && binding.state != "conflict"
            && providers::resume(provider, "example").is_ok(),
        integration: integration::target_capability(provider)
            .unwrap_or("none")
            .into(),
        callbacks_seen: seen.is_some(),
        lifecycle_seen: seen.is_some_and(|seen| seen.lifecycle),
    }
}

fn run_report_evidence(evidence: Arc<Evidence>, report: &Report) -> Arc<Evidence> {
    Arc::new(Evidence::report_overlay(
        &evidence,
        &report.state,
        report.sequence,
        report.at,
    ))
}

/// tmux expands formats in a `-c` directory; doubling `#` keeps it literal.
fn format_literal_path(path: &Path) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let mut bytes = Vec::with_capacity(path.as_os_str().len());
    for &byte in path.as_os_str().as_bytes() {
        bytes.push(byte);
        if byte == b'#' {
            bytes.push(b'#');
        }
    }
    OsString::from_vec(bytes)
}

/// `session::command_word` for an argument that may not be UTF-8: tmux ends
/// a command at an argument that ends in ';' and reads a final "\;" as a
/// literal ';'.
fn command_word_os(arg: OsString) -> OsString {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    if !arg.as_bytes().ends_with(b";") {
        return arg;
    }
    let mut bytes = arg.into_vec();
    bytes.pop();
    bytes.extend_from_slice(b"\\;");
    OsString::from_vec(bytes)
}

pub(crate) fn valid_boot(boot: &str) -> Result<&str, String> {
    if boot.len() != 36
        || !boot.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err("invalid native server identity".into());
    }
    Ok(boot)
}

fn valid_name(name: &str) -> bool {
    name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn and(guards: &[String]) -> String {
    guards
        .iter()
        .rev()
        .cloned()
        .reduce(|tail, head| format!("#{{&&:{head},{tail}}}"))
        .unwrap_or_else(|| "0".into())
}

/// Whether input refused only because the tracked state moved may be sent
/// again to the same run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackedRetry {
    /// Refuse: the input answers the state the caller saw.
    Never,
    /// Send once more when the agent is still the same run.
    SameRun,
}

/// The same agent run in the same pane: what the identity guard checks,
/// apart from the tracked state that observation keeps rewriting.
fn same_run(before: &Agent, after: &Agent) -> bool {
    before.pane_id == after.pane_id
        && before.boot == after.boot
        && before.generation == after.generation
        && before.run == after.run
        && before.encoded == after.encoded
        && before.foreground_group == after.foreground_group
        && before.process_epoch == after.process_epoch
        && after.process == "running"
}

/// The run alone: boot, pty generation and foreground group, without the
/// metadata and tracked state that observation rewrites.
fn run_guard(agent: &Agent) -> String {
    and(&[
        format!("#{{==:#{{masil_core_boot_id}},{}}}", agent.boot),
        format!("#{{==:#{{masil_pty_generation}},{}}}", agent.generation),
        format!(
            "#{{==:#{{masil_foreground_pgid}},{}}}",
            if agent.foreground_group > 0 {
                agent.foreground_group.to_string()
            } else {
                String::new()
            }
        ),
    ])
}

/// A guard condition: the run evidence option still holds `raw`. `None`
/// when there is no text to compare (see `Manager::evidence_now`).
///
/// The condition carries the whole evidence text a second time. An option
/// value is at most 16384 hex characters (`encode` refuses more than 8192
/// bytes), so a write of META and EVIDENCE under the identity guard (META and
/// TRACKED) plus this condition can in the worst legal case hold five such
/// values, about 80 KiB, against `MAX_SCRIPT` of 64 KiB. That worst case does
/// not fit and `source_script` would refuse it. Real records are far smaller:
/// the largest the tests build (`run_evidence_stays_within_the_option_limit`)
/// encodes to about 9300 characters, so five such values are about 45 KiB and fit.
fn evidence_unchanged(raw: Option<&str>) -> Option<String> {
    raw.map(|raw| format!("#{{==:#{{{EVIDENCE}}},{raw}}}"))
}

fn identity_guard(agent: &Agent) -> String {
    and(&[
        format!("#{{==:#{{masil_core_boot_id}},{}}}", agent.boot),
        format!("#{{==:#{{masil_pty_generation}},{}}}", agent.generation),
        format!("#{{==:#{{{META}}},{}}}", agent.encoded),
        format!("#{{==:#{{{TRACKED}}},{}}}", agent.tracked_encoded),
        format!(
            "#{{==:#{{masil_foreground_pgid}},{}}}",
            if agent.foreground_group > 0 {
                agent.foreground_group.to_string()
            } else {
                String::new()
            }
        ),
    ])
}

fn validate_args(args: &[String]) -> Result<(), String> {
    if args.len() > 64
        || args.iter().map(String::len).sum::<usize>() > 8192
        || args.iter().any(|a| a.chars().any(char::is_control))
    {
        return Err(
            "invalid_argument: arguments exceed bounds or contain control characters".into(),
        );
    }
    Ok(())
}

fn executable(command: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|p| p.join(command))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or_else(|| format!("agent executable is not installed: {command}"))
}

pub(crate) fn nonce() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| e.to_string())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn encode<T: Serialize>(value: &T) -> Result<String, String> {
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    if bytes.len() > 8192 {
        return Err("agent metadata exceeds limit".into());
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn decode<T: for<'a> Deserialize<'a>>(value: &str) -> Option<T> {
    if value.len() > 16384 || !value.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|p| {
            std::str::from_utf8(p)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
        })
        .collect();
    serde_json::from_slice(&bytes?).ok()
}

/// Decode tmux's `q:` escaping without interpreting any text as shell code.
/// `list-panes -a` format for [`pane_runs`].
pub(crate) const PANE_RUNS: &str = "#{q:pane_id}\t#{q:masil_core_boot_id}\t#{q:pane_dead}\t#{q:@masil-managed-agent}\t#{q:pane_current_path}";

/// One pane as worktree checks see it.
pub(crate) struct PaneRun {
    pub(crate) pane: String,
    pub(crate) boot: String,
    pub(crate) dead: bool,
    /// The managed run in this pane, if masil started an agent there.
    pub(crate) run: Option<String>,
    /// The native session that run has bound, if any.
    pub(crate) session: Option<String>,
    pub(crate) path: String,
}

pub(crate) fn pane_runs(output: &str) -> Result<Vec<PaneRun>, String> {
    records(output)?
        .into_iter()
        .map(|fields| match fields.as_slice() {
            [pane, boot, dead, meta, path] => {
                let meta = decode::<Metadata>(meta);
                Ok(PaneRun {
                    pane: pane.clone(),
                    boot: boot.clone(),
                    dead: dead == "1",
                    session: meta.as_ref().and_then(|meta| meta.session.clone()),
                    run: meta.map(|meta| meta.run),
                    path: path.clone(),
                })
            }
            _ => Err("invalid pane record".to_owned()),
        })
        .collect()
}

fn records(text: &str) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut value = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => value.push(chars.next().ok_or("truncated native escaping")?),
            '\t' => row.push(std::mem::take(&mut value)),
            '\n' => {
                row.push(std::mem::take(&mut value));
                rows.push(std::mem::take(&mut row));
            }
            _ => value.push(ch),
        }
    }
    if !value.is_empty() || !row.is_empty() {
        return Err("truncated native inventory".into());
    }
    Ok(rows)
}

/// The distinct, validated pane rows of a snapshot listing.
fn snapshot_inventory(output: &str) -> Result<Vec<Vec<String>>, String> {
    let inventory = distinct_panes(records(output)?);
    bound_inventory(&inventory)?;
    validate_inventory(&inventory)?;
    Ok(inventory)
}

/// Refuses a listing of more distinct panes than an inventory reads.
fn bound_inventory(inventory: &[Vec<String>]) -> Result<(), String> {
    if inventory.len() > MAX_INVENTORY_PANES {
        return Err(format!(
            "too_many_panes: masil reads at most {MAX_INVENTORY_PANES} panes per server"
        ));
    }
    Ok(())
}

/// Panes of an inventory that are agents: a foreground provider or the
/// registration of one, as `resolve_pane` decides.
fn agent_pane_count(
    inventory: &[Vec<String>],
    identified: &HashMap<String, &'static providers::Provider>,
) -> usize {
    inventory
        .iter()
        .filter(|fields| resolve_pane(fields, identified.get(&fields[0]).copied()).is_some())
        .count()
}

/// Refuses a server with more agent panes than agent management handles.
fn bound_agent_panes(
    inventory: &[Vec<String>],
    identified: &HashMap<String, &'static providers::Provider>,
) -> Result<(), String> {
    if agent_pane_count(inventory, identified) > MAX_AGENT_PANES {
        return Err(TOO_MANY_AGENTS.into());
    }
    Ok(())
}

/// One row per pane ID: a linked window lists its panes once per session,
/// and the pane limit counts panes.
fn distinct_panes(rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
    let mut seen = HashSet::new();
    rows.into_iter()
        .filter(|fields| seen.insert(fields[0].clone()))
        .collect()
}

fn validate_inventory(inventory: &[Vec<String>]) -> Result<(), String> {
    for fields in inventory {
        if fields.len() != 20 || crate::pane_id(&fields[0]).is_err() {
            return Err("invalid native pane inventory".into());
        }
        if [&fields[11], &fields[12], &fields[16]]
            .iter()
            .any(|value| value.len() > 16384 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err("invalid agent metadata encoding".into());
        }
        if fields[5].len() != 36
            || !fields[5]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
            || fields[6].parse::<u64>().is_err()
        {
            return Err(
                "native core identity unavailable; rebuild and restart this masil server".into(),
            );
        }
    }
    Ok(())
}

/// A pane's registration when it belongs to this run of the pane.
fn valid_metadata(fields: &[String]) -> Option<Metadata> {
    let dead = fields[4] == "1";
    let foreground_group = fields[13].parse::<i32>().unwrap_or(0);
    decode::<Metadata>(&fields[11])
        .filter(|m| {
            m.boot == fields[5]
                && m.generation == fields[6]
                && valid_name(&m.name)
                && m.run.len() <= 128
                && !m.run.chars().any(char::is_control)
                && providers::find(&m.provider).is_some()
        })
        .filter(|m| dead || m.foreground_group == foreground_group)
}

/// The provider an inventory row is an agent of, and its registration when
/// that is for the same provider. None for a pane that is no agent.
fn resolve_pane(
    fields: &[String],
    identified: Option<&'static providers::Provider>,
) -> Option<(&'static providers::Provider, Option<Metadata>)> {
    let metadata = valid_metadata(fields);
    let provider =
        identified.or_else(|| metadata.as_ref().and_then(|m| providers::find(&m.provider)))?;
    let metadata = metadata.filter(|m| m.provider == provider.id);
    Some((provider, metadata))
}

/// An agent's name: its registered name, else the provider and pane number.
/// The listing, `get` and the capture filter all derive names here.
fn derived_name(pane: &str, provider: &providers::Provider, metadata: Option<&Metadata>) -> String {
    metadata.map_or_else(
        || format!("{}-{}", provider.id, pane.trim_start_matches('%')),
        |m| m.name.clone(),
    )
}

/// Whether a pane can be the target of `get`: a pane ID target selects by
/// ID, a name target by the name the listing would give the pane.
fn selects_pane(
    target: &str,
    fields: &[String],
    identified: Option<&'static providers::Provider>,
) -> bool {
    if target.starts_with('%') {
        return target == fields[0];
    }
    resolve_pane(fields, identified).is_some_and(|(provider, metadata)| {
        derived_name(&fields[0], provider, metadata.as_ref()) == target
    })
}

fn observation_key(fields: &[String], provider: &str) -> String {
    json!([
        fields[5], fields[6], fields[13], fields[14], provider, fields[7], fields[9], fields[15]
    ])
    .to_string()
}

fn capture_identity(fields: &[String], provider: &str) -> String {
    json!([fields[5], fields[6], fields[13], provider, fields[7]]).to_string()
}

fn capture_guard(fields: &[String]) -> String {
    and(&[
        format!("#{{==:#{{masil_core_boot_id}},{}}}", fields[5]),
        format!("#{{==:#{{masil_pty_generation}},{}}}", fields[6]),
        format!("#{{==:#{{masil_foreground_pgid}},{}}}", fields[13]),
    ])
}

fn parse_capture_frames(output: &[u8], frames: &[(String, String, String)]) -> Option<Vec<String>> {
    let mut cursor = 0;
    let mut screens = Vec::with_capacity(frames.len());
    for (begin, end, rejected) in frames {
        let begin = format!("{begin}\n");
        let rejected = format!("{rejected}\n");
        if output.get(cursor..)?.starts_with(rejected.as_bytes()) {
            return None;
        }
        if !output.get(cursor..)?.starts_with(begin.as_bytes()) {
            return None;
        }
        cursor += begin.len();
        let end = format!("{end}\n");
        let offset = output
            .get(cursor..)?
            .windows(end.len())
            .position(|window| window == end.as_bytes())?;
        let screen = std::str::from_utf8(output.get(cursor..cursor + offset)?).ok()?;
        screens.push(screen.to_owned());
        cursor += offset + end.len();
    }
    (cursor == output.len()).then_some(screens)
}

/// The pane option that records which process each recent unmanaged run
/// of the pane is: `{run} {group}:{leader start time}` entries joined by
/// `;`, the current one first. Binaries before 2026-10-04 neither read nor
/// write it.
const EPOCH: &str = "@masil-agent-epoch";
/// Runs remembered per pane: jobs a person switches between (Ctrl-Z, `fg`).
const EPOCH_RECORDS: usize = 4;

/// Splits the output of a pane listing followed by `display-message -p` of
/// the store option: the last line is the recorded instance (empty when the
/// server has none), the rest is the listing. A listing row has tabs and a
/// recorded instance does not, so output that lost its last line fails
/// instead of passing a row off as the instance.
fn split_store_line(output: &str) -> Result<(&str, &str), String> {
    let body = output
        .strip_suffix('\n')
        .ok_or("truncated native inventory")?;
    let (listing, recorded) = match body.rfind('\n') {
        Some(end) => body.split_at(end + 1),
        None => ("", body),
    };
    if recorded.contains('\t') {
        return Err("truncated native inventory".into());
    }
    Ok((listing, recorded))
}

/// The foreground group and when it started, so a reused group ID differs.
fn process_epoch(group: i32) -> Option<String> {
    (group > 1)
        .then(|| crate::process::info(group))
        .flatten()
        .map(|info| format!("{group}:{}", info.started))
}

/// An agent from its inventory row alone, as `get_identity` returns it. The
/// run, process and process epoch are judged as `collect_once` judges them;
/// what only the screen could tell is a placeholder.
fn identity_agent(
    fields: &[String],
    provider: &'static providers::Provider,
    metadata: Option<Metadata>,
    identified: Option<&'static providers::Provider>,
) -> Result<Agent, String> {
    let dead = fields[4] == "1";
    let foreground = identified.is_some_and(|p| p.id == provider.id);
    let foreground_group = fields[13].parse::<i32>().unwrap_or(0);
    let process_epoch = process_epoch(foreground_group);
    // The recorded epoch is part of the run of an agent masil did not start.
    let (synthetic, _) = unmanaged_run(
        &format!(
            "{}-{}-{}-{foreground_group}",
            fields[5], fields[0], fields[6]
        ),
        process_epoch.as_deref(),
        &fields[17],
    );
    let run = metadata
        .as_ref()
        .map(|m| m.run.clone())
        .unwrap_or(synthetic);
    let process = if dead {
        "exited"
    } else if foreground {
        "running"
    } else {
        "unknown"
    };
    let state = if dead { "exited" } else { "unknown" };
    let run_evidence = metadata
        .as_ref()
        .and_then(|m| decode::<RunEvidence>(&fields[16]).filter(|e| e.run == m.run));
    let output_generation = fields[14]
        .parse::<u64>()
        .map_err(|_| "invalid output generation")?;
    let tracked = decode::<Tracked>(&fields[12]).unwrap_or_default();
    let name = derived_name(&fields[0], provider, metadata.as_ref());
    Ok(Agent {
        id: name.clone(),
        name,
        provider: provider.id.into(),
        pane_id: fields[0].clone(),
        window_id: fields[1].clone(),
        workspace: fields[2].clone(),
        cwd: fields[8].clone(),
        boot: fields[5].clone(),
        generation: fields[6].clone(),
        run,
        process: process.into(),
        state: state.into(),
        session_id: metadata.as_ref().and_then(|m| m.session.clone()),
        evidence: Arc::new(Evidence::from_value(
            json!({"state": state, "source": "identity"}),
        )),
        seen: tracked.seen,
        revision: tracked.revision.to_string(),
        returned_idle: tracked.returned_idle,
        endpoint_id: String::new(),
        endpoint_label: String::new(),
        endpoint_key: String::new(),
        stale: false,
        binding: BindingView::default(),
        capabilities: CapabilityView::default(),
        metadata,
        run_evidence,
        encoded: fields[11].clone(),
        foreground_command: fields[7].clone(),
        tracked,
        tracked_encoded: fields[12].clone(),
        process_epoch,
        columns: fields[19] == "1",
        foreground_group,
        output_generation,
        permission_count: 0,
        question_count: 0,
        subagent_count: 0,
        title: fields[9].clone(),
        progress: fields[15].clone(),
    })
}

/// The run of an agent masil did not start, and the `EPOCH` value to write
/// when it differs. The name is `base` (`{boot}-{pane}-{generation}-{group}`,
/// as earlier binaries name it, so the two agree). Only when the recorded
/// process of that name is not the one leading the group now, because the
/// group ID was reused, does the run get the new leader's start time:
/// `{base}-{started}`. An unreadable start time keeps the recorded run.
fn unmanaged_run(base: &str, epoch: Option<&str>, recorded: &str) -> (String, Option<String>) {
    let entries = epoch_records(recorded).collect::<Vec<_>>();
    let mine = entries.iter().find(|(run, _)| run_of(base, run));
    let run = match (epoch, mine) {
        (_, None) => base.to_owned(),
        (None, Some((run, _))) => (*run).to_owned(),
        (Some(epoch), Some((run, recorded))) if epoch == *recorded => (*run).to_owned(),
        (Some(epoch), Some(_)) => {
            let started = epoch.split_once(':').map_or("0", |(_, started)| started);
            format!("{base}-{started}")
        }
    };
    let Some(epoch) = epoch else {
        return (run, None);
    };
    let record = std::iter::once(format!("{run} {epoch}"))
        .chain(
            entries
                .iter()
                .filter(|(other, _)| !run_of(base, other))
                .map(|(other, epoch)| format!("{other} {epoch}")),
        )
        .take(EPOCH_RECORDS)
        .collect::<Vec<_>>()
        .join(";");
    (run, (record != recorded).then_some(record))
}

/// The well-formed entries of an `EPOCH` value; anything else is ignored,
/// since any process on the server can set the option.
pub(super) fn epoch_records(recorded: &str) -> impl Iterator<Item = (&str, &str)> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    (recorded.len() <= 2048)
        .then_some(recorded)
        .into_iter()
        .flat_map(|recorded| recorded.split(';'))
        .filter_map(|entry| entry.split_once(' '))
        .filter(move |(run, epoch)| {
            run.len() <= 128
                && !run.is_empty()
                && !run.chars().any(|c| c.is_control() || c == ' ')
                && epoch
                    .split_once(':')
                    .is_some_and(|(group, started)| digits(group) && digits(started))
        })
}

/// Whether `run` is a run of the pane process group named by `base`: the
/// name itself, or it with a leader's start time.
fn run_of(base: &str, run: &str) -> bool {
    run == base
        || run
            .strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|started| {
                !started.is_empty() && started.bytes().all(|b| b.is_ascii_digit())
            })
}

/// A foreground process from its `ps` args: a runtime's script, or a
/// version-named executable's argv (`claude --resume ID` run from
/// `versions/2.1.289`).
fn identify_args(args: &str) -> Option<&'static providers::Provider> {
    providers::identify(args).or_else(|| {
        providers::split_process_args(args).and_then(|argv| providers::identify_process(&argv))
    })
}

async fn identify_foregrounds(
    inventory: &[Vec<String>],
) -> HashMap<String, &'static providers::Provider> {
    let mut identified = HashMap::new();
    let mut runtime = Vec::new();
    for fields in inventory {
        if fields[4] == "1" {
            continue;
        }
        let Ok(group) = fields[13].parse::<i32>() else {
            continue;
        };
        if group <= 0 {
            continue;
        }
        if let Some(provider) = providers::identify(&fields[7]) {
            identified.insert(fields[0].clone(), provider);
        } else if providers::is_runtime(&fields[7]) && valid_tty(&fields[10]) {
            runtime.push((&fields[0], &fields[10], &fields[7], group));
        }
    }
    if runtime.is_empty() {
        return identified;
    }

    for chunk in ps_chunks(runtime) {
        let tty_argument = chunk
            .ttys
            .iter()
            .map(|tty| tty.trim_start_matches("/dev/"))
            .collect::<Vec<_>>()
            .join(",");
        let tty_names = ps_tty_names(&chunk.entries);
        let columns = if tty_names.is_some() {
            "tdev=,pgid=,args="
        } else {
            "tty=,pgid=,args="
        };
        let batch = native_ui::run_process(
            std::ffi::OsStr::new("/bin/ps"),
            [
                OsString::from("-t"),
                OsString::from(&tty_argument),
                OsString::from("-o"),
                OsString::from(columns),
            ],
            None,
        )
        .await
        .ok()
        .and_then(|result| String::from_utf8(result.stdout).ok())
        .and_then(|text| parse_ps_inventory(&text, &chunk.entries, tty_names.as_ref()));

        if let Some(batch) = batch {
            for (pane, tty, _, group) in chunk.entries {
                if let Some(provider) =
                    batch.get(&(tty.trim_start_matches("/dev/").to_owned(), group))
                {
                    identified.insert(pane.clone(), *provider);
                }
            }
        } else {
            for (pane, tty, command, group) in chunk.entries {
                if let Some(provider) = identify_foreground(tty, command, group).await {
                    identified.insert(pane.clone(), provider);
                }
            }
        }
    }
    identified
}

/// Runtime-foreground panes to identify with one `ps` call, and the ttys that
/// call names.
struct PsChunk<'a> {
    entries: Vec<(&'a String, &'a String, &'a String, i32)>,
    ttys: Vec<&'a String>,
}

/// Groups panes so each `ps -t` argument stays within `MAX_PS_TTY_ARGUMENT`.
/// Panes on one tty share a chunk, so a chunk's listing is complete for each
/// tty it names. A server small enough for one argument gets one chunk.
fn ps_chunks<'a>(runtime: Vec<(&'a String, &'a String, &'a String, i32)>) -> Vec<PsChunk<'a>> {
    let mut chunks: Vec<PsChunk<'a>> = Vec::new();
    let mut argument_lengths: Vec<usize> = Vec::new();
    let mut chunk_of: HashMap<&'a str, usize> = HashMap::new();
    for entry in runtime {
        if let Some(&index) = chunk_of.get(entry.1.as_str()) {
            chunks[index].entries.push(entry);
            continue;
        }
        let length = entry.1.trim_start_matches("/dev/").len();
        let fits = argument_lengths
            .last()
            .is_some_and(|used| used + 1 + length <= MAX_PS_TTY_ARGUMENT);
        if !fits {
            chunks.push(PsChunk {
                entries: Vec::new(),
                ttys: Vec::new(),
            });
            argument_lengths.push(length);
        } else if let Some(used) = argument_lengths.last_mut() {
            *used += 1 + length;
        }
        let index = chunks.len() - 1;
        chunk_of.insert(entry.1.as_str(), index);
        chunks[index].ttys.push(entry.1);
        chunks[index].entries.push(entry);
    }
    chunks
}

// Darwin's symbolic tty formatting resolves each device name separately. Match
// the numeric device instead, without weakening the tty + process-group check.
#[cfg(target_os = "macos")]
fn ps_tty_names(expected: &[(&String, &String, &String, i32)]) -> Option<HashMap<String, String>> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let mut names = HashMap::new();
    let mut seen = HashSet::new();
    for (_, tty, _, _) in expected {
        if !seen.insert(tty.as_str()) {
            continue;
        }
        let metadata = std::fs::metadata(tty).ok()?;
        if !metadata.file_type().is_char_device() {
            return None;
        }
        let device = metadata.rdev() as libc::dev_t;
        let key = format!("{}/{}", libc::major(device), libc::minor(device));
        let name = tty.trim_start_matches("/dev/").to_owned();
        if names.insert(key, name).is_some() {
            // Ambiguous aliases use the original symbolic query.
            return None;
        }
    }
    Some(names)
}

#[cfg(not(target_os = "macos"))]
fn ps_tty_names(_: &[(&String, &String, &String, i32)]) -> Option<HashMap<String, String>> {
    None
}

fn parse_ps_inventory(
    text: &str,
    expected: &[(&String, &String, &String, i32)],
    tty_names: Option<&HashMap<String, String>>,
) -> Option<HashMap<(String, i32), &'static providers::Provider>> {
    let expected: HashSet<_> = expected
        .iter()
        .map(|(_, tty, _, group)| (tty.trim_start_matches("/dev/").to_owned(), *group))
        .collect();
    let requested_ttys: HashSet<_> = expected.iter().map(|(tty, _)| tty.as_str()).collect();
    let mut found = HashMap::new();
    for line in text.lines() {
        let (tty, rest) = line.trim().split_once(char::is_whitespace)?;
        let tty = match tty_names {
            Some(names) => names.get(tty)?.as_str(),
            None => tty,
        };
        let (group, args) = rest.trim_start().split_once(char::is_whitespace)?;
        let group = group.parse::<i32>().ok()?;
        let args = args.trim_start();
        if !requested_ttys.contains(tty) {
            return None;
        }
        let key = (tty.to_owned(), group);
        if expected.contains(&key)
            && let Some(provider) = identify_args(args)
        {
            found.entry(key).or_insert(provider);
        }
    }
    Some(found)
}

fn valid_tty(tty: &str) -> bool {
    tty.starts_with("/dev/")
        && tty.len() <= 128
        && tty
            .trim_start_matches("/dev/")
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
}

async fn identify_foreground(
    tty: &str,
    command: &str,
    group: i32,
) -> Option<&'static providers::Provider> {
    if group <= 0 {
        return None;
    }
    if let Some(provider) = providers::identify(command) {
        return Some(provider);
    }
    if !providers::is_runtime(command) {
        return None;
    }
    if !valid_tty(tty) {
        return None;
    }
    let result = native_ui::run_process(
        std::ffi::OsStr::new("/bin/ps"),
        [
            OsString::from("-t"),
            tty.trim_start_matches("/dev/").into(),
            "-o".into(),
            "pgid=,args=".into(),
        ],
        None,
    )
    .await
    .ok()?;
    let text = String::from_utf8(result.stdout).ok()?;
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            let (pgid, args) = line.split_once(char::is_whitespace)?;
            if pgid.parse::<i32>().ok()? != group {
                return None;
            }
            identify_args(args.trim())
        })
        .next()
}

#[cfg(test)]
mod tests {
    #[test]
    fn core_summary_capability_is_cached_by_boot() {
        let mut cache = SummaryCache::default();
        assert!(cache.capable("boot-a", "1").unwrap());
        assert!(cache.capable("boot-a", "0").unwrap());
        assert!(!cache.capable("boot-b", "").unwrap());
        assert!(!cache.capable("boot-c", "0").unwrap());
        assert!(SummaryCache::default().capable("boot-d", "other").is_err());
    }

    #[test]
    fn core_action_path_is_cached_by_boot() {
        let mut cache = ActionPathCache::default();
        assert_eq!(cache.path("boot-a", "1").unwrap(), ActionPath::CoreLedger);
        // A transient later format read cannot turn this boot into native.
        assert_eq!(cache.path("boot-a", "0").unwrap(), ActionPath::CoreLedger);
        assert_eq!(cache.path("boot-b", "").unwrap(), ActionPath::NativeGuard);
        assert!(ActionPathCache::default().path("boot-c", "other").is_err());
    }

    #[test]
    fn an_unmanaged_run_keeps_its_name_until_its_group_id_is_reused() {
        let base = "b1-%3-2-40";
        // First seen: the name earlier binaries use, and a record.
        assert_eq!(
            unmanaged_run(base, Some("40:17"), ""),
            (base.into(), Some("b1-%3-2-40 40:17".into()))
        );
        // The same leader: nothing to write.
        assert_eq!(
            unmanaged_run(base, Some("40:17"), "b1-%3-2-40 40:17"),
            (base.into(), None)
        );
        // Another process under the same group ID is another run.
        assert_eq!(
            unmanaged_run(base, Some("40:99"), "b1-%3-2-40 40:17"),
            ("b1-%3-2-40-99".into(), Some("b1-%3-2-40-99 40:99".into()))
        );
        assert_eq!(
            unmanaged_run(base, Some("40:99"), "b1-%3-2-40-99 40:99"),
            ("b1-%3-2-40-99".into(), None)
        );
        // An unreadable start time keeps the recorded run.
        assert_eq!(
            unmanaged_run(base, None, "b1-%3-2-40-99 40:99"),
            ("b1-%3-2-40-99".into(), None)
        );
        assert_eq!(unmanaged_run(base, None, ""), (base.into(), None));
        // Another group's run (400 is not 40) is kept behind this one: a
        // job brought back with `fg` is still its run.
        let both = "b1-%3-2-40 40:17;b1-%3-2-400-5 400:5";
        assert_eq!(
            unmanaged_run(base, Some("40:17"), "b1-%3-2-400-5 400:5"),
            (base.into(), Some(both.into()))
        );
        assert_eq!(
            unmanaged_run("b1-%3-2-400", Some("400:5"), both),
            (
                "b1-%3-2-400-5".into(),
                Some("b1-%3-2-400-5 400:5;b1-%3-2-40 40:17".into())
            )
        );
        // Malformed entries, or a name that is not this group's run with a
        // start time, are not taken.
        for forged in [
            format!("{base}-{} 40:17", "x".repeat(300)),
            format!("{base}-abc 40:17"),
            format!("{base}-12 40:x"),
        ] {
            assert_eq!(unmanaged_run(base, None, &forged).0, base);
        }
        let many = (0..6)
            .map(|index| format!("b1-%{index}-2-7 7:{index}"))
            .collect::<Vec<_>>()
            .join(";");
        let (_, record) = unmanaged_run(base, Some("40:17"), &many);
        assert_eq!(record.unwrap().split(';').count(), EPOCH_RECORDS);
    }

    #[test]
    fn a_new_turn_resolves_the_last_turn_end() {
        let tracked = |state: &str, revision| Tracked {
            run: "r1".into(),
            state: state.into(),
            report_sequence: 0,
            revision,
            seen: false,
            returned_idle: false,
        };
        let effects = screen_effects(
            "codex",
            "%1",
            &tracked("idle", 3),
            &tracked("working", 4),
            false,
        );
        assert!(effects.iter().any(|effect| matches!(effect,
            inbox::Effect::ResolveRun { run, kinds, resolution: "next_turn" }
                if run == "r1" && *kinds == inbox::TURN_ENDS)));
        // Working again after working is no new turn; another run is a run end.
        let again = screen_effects(
            "codex",
            "%1",
            &tracked("working", 4),
            &tracked("working", 5),
            false,
        );
        assert!(!again.iter().any(|effect| matches!(
            effect,
            inbox::Effect::ResolveRun {
                resolution: "next_turn",
                ..
            }
        )));
    }

    #[test]
    fn tracked_rejections_name_their_groups() {
        let stdout = format!("{TRACKED_REJECTED} 4\nother\n{TRACKED_REJECTED} 6\n");
        assert_eq!(rejected_groups(&stdout, 3..7), [4, 6]);
        assert!(rejected_groups("", 0..2).is_empty());
        for unreadable in [TRACKED_REJECTED.to_owned(), format!("{TRACKED_REJECTED} 9")] {
            assert_eq!(rejected_groups(&unreadable, 3..5), [3, 4]);
        }
    }

    use super::*;

    #[test]
    fn a_launch_verdict_belongs_to_its_run() {
        assert!(matches!(
            parse_verdict("r1 ok\n", "r1"),
            Some(LaunchVerdict::Ok)
        ));
        match parse_verdict("r1 cwd_rejected /x is gone", "r1") {
            Some(LaunchVerdict::Rejected(reason)) => assert_eq!(reason, "/x is gone"),
            _ => panic!("expected a rejection"),
        }
        assert!(parse_verdict("r2 ok", "r1").is_none());
        assert!(parse_verdict("r10 ok", "r1").is_none());
        assert!(parse_verdict("", "r1").is_none());
    }
    #[test]
    fn a_name_target_selects_the_pane_the_listing_names_that() {
        let codex = providers::find("codex");
        let boot = "00000000-0000-0000-0000-000000000000";
        let row = |pane: &str, metadata: Option<&Metadata>, group: &str| {
            let mut row = vec![String::new(); 20];
            row[0] = pane.into();
            row[5] = boot.into();
            row[6] = "1".into();
            row[11] = metadata.map(|m| encode(m).unwrap()).unwrap_or_default();
            row[13] = group.into();
            row
        };
        let registered = Metadata {
            name: "build".into(),
            provider: "codex".into(),
            boot: boot.into(),
            generation: "1".into(),
            run: "r1".into(),
            foreground_group: 7,
            ..Metadata::default()
        };
        let named = row("%3", Some(&registered), "7");
        // The registered name, by the screen's provider or the registration's.
        assert!(selects_pane("build", &named, codex));
        assert!(selects_pane("build", &named, None));
        assert!(!selects_pane("codex-3", &named, codex));
        // A pane ID selects by ID alone.
        assert!(selects_pane("%3", &named, codex));
        assert!(!selects_pane("%4", &named, codex));
        // A registration for another foreground group is not this run's, so
        // the pane has the provider-and-number name.
        let moved = row("%3", Some(&registered), "9");
        assert!(!selects_pane("build", &moved, codex));
        assert!(selects_pane("codex-3", &moved, codex));
        // An unmanaged pane the screen identified; one that is no agent.
        let plain = row("%5", None, "1");
        assert!(selects_pane("codex-5", &plain, codex));
        assert!(!selects_pane("codex-5", &plain, None));
        assert!(!selects_pane("build", &plain, codex));
        // The listing derives its names with the same function.
        let (provider, metadata) = resolve_pane(&named, codex).unwrap();
        assert_eq!(derived_name("%3", provider, metadata.as_ref()), "build");
        let (provider, metadata) = resolve_pane(&plain, codex).unwrap();
        assert_eq!(derived_name("%5", provider, metadata.as_ref()), "codex-5");
    }

    #[test]
    fn native_escaping_preserves_delimiters_and_never_executes() {
        assert_eq!(
            records("a\\\tb\t\\#\\{x\\}\tline\\\nb\n").unwrap(),
            vec![vec!["a\tb", "#{x}", "line\nb"]]
        );
        assert!(records("unfinished\\").is_err());
        assert!(records("unfinished").is_err());
    }

    #[test]
    fn pane_runs_carry_the_session_their_metadata_names() {
        let meta = |session: Option<&str>| {
            encode(&Metadata {
                run: "run-1".into(),
                session: session.map(str::to_owned),
                ..Metadata::default()
            })
            .unwrap()
        };
        let output = format!(
            "%1\tboot-a\t0\t{}\t/w/one\n%2\tboot-a\t1\t{}\t/w/two\n%3\tboot-a\t0\t\t/w/three\n",
            meta(Some("ses-1")),
            meta(None),
        );
        let panes = pane_runs(&output).unwrap();
        assert_eq!(panes.len(), 3);
        assert_eq!(panes[0].run.as_deref(), Some("run-1"));
        assert_eq!(panes[0].session.as_deref(), Some("ses-1"));
        assert!(!panes[0].dead);
        // A run that has not bound a session has none.
        assert_eq!(panes[1].run.as_deref(), Some("run-1"));
        assert_eq!(panes[1].session, None);
        assert!(panes[1].dead);
        // A pane with no registration has neither.
        assert_eq!(panes[2].run, None);
        assert_eq!(panes[2].session, None);
        assert_eq!(panes[2].path, "/w/three");
    }

    #[test]
    fn metadata_roundtrip_and_invalid_limits() {
        let m = Metadata {
            name: "agent".into(),
            ..Metadata::default()
        };
        assert_eq!(
            decode::<Metadata>(&encode(&m).unwrap()).unwrap().name,
            "agent"
        );
        assert!(decode::<Metadata>("a").is_none());
        assert!(!valid_name("a;kill-server"));
        assert!(validate_args(&["hello\nworld".into()]).is_err());
    }

    fn requested(session: &str) -> (Metadata, RunEvidence) {
        (
            Metadata {
                run: "r1".into(),
                session: Some(session.into()),
                ..Metadata::default()
            },
            RunEvidence {
                run: "r1".into(),
                binding: Some(Binding {
                    session: session.into(),
                    source: BindingSource::Requested,
                    sequence: 0,
                    at: 1,
                    event: None,
                    requested: None,
                    conflict: None,
                    origin: None,
                }),
                ..RunEvidence::default()
            },
        )
    }

    fn callback(event: &str) -> ReportOrigin<'_> {
        ReportOrigin::Callback {
            event,
            frontend: false,
            switch: false,
            origin: None,
        }
    }

    fn switch(event: &str) -> ReportOrigin<'_> {
        ReportOrigin::Callback {
            event,
            frontend: false,
            switch: true,
            origin: None,
        }
    }

    fn view(metadata: &Metadata, evidence: &RunEvidence) -> BindingView {
        binding_view(Some(metadata), Some(evidence))
    }

    #[test]
    fn a_confirming_callback_reports_a_requested_session() {
        let (mut metadata, mut evidence) = requested("ses-a");
        assert_eq!(view(&metadata, &evidence).state, "requested");
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            7,
            10,
            callback("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::Confirmed);
        let view = view(&metadata, &evidence);
        assert_eq!(view.state, "reported");
        assert_eq!(view.source.as_deref(), Some("native_callback"));
        assert_eq!(
            (view.sequence, view.event.as_deref()),
            (7, Some("SessionStart"))
        );
        assert_eq!(view.requested_session, None);
    }

    #[test]
    fn a_callback_from_the_provider_tree_shows_its_origin_while_reported() {
        let (mut metadata, mut evidence) = requested("ses-a");
        let tree = ReportOrigin::Callback {
            event: "SessionStart",
            frontend: false,
            switch: false,
            origin: Some(ORIGIN_TREE_TOKEN),
        };
        apply_binding(&mut metadata, &mut evidence, "ses-a", 7, 10, tree);
        assert_eq!(
            view(&metadata, &evidence).origin.as_deref(),
            Some("provider_process_tree")
        );
        // A later report of a lower rank keeps it.
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            8,
            11,
            ReportOrigin::Run,
        );
        assert_eq!(
            view(&metadata, &evidence).origin.as_deref(),
            Some("provider_process_tree")
        );
        // A contradiction is not `reported`: no origin is shown.
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-b",
            9,
            12,
            callback("SessionStart"),
        );
        let shown = view(&metadata, &evidence);
        assert_eq!((shown.state.as_str(), shown.origin), ("conflict", None));
        // A switch is decided by its own report: here, none.
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-c",
            10,
            13,
            switch("SessionStart"),
        );
        let shown = view(&metadata, &evidence);
        assert_eq!((shown.state.as_str(), shown.origin), ("reported", None));
    }

    #[test]
    fn only_the_first_confirmation_of_a_requested_session_is_noted_for_the_registry() {
        let (mut metadata, mut evidence) = requested("ses-a");
        assert!(session_is_requested(&metadata, &evidence));
        // The first report names the session the run was started with.
        let was_requested = session_is_requested(&metadata, &evidence);
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            1,
            10,
            callback("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::Confirmed);
        assert!(notes_session(outcome, was_requested));
        // Later reports of it repeat what the registry has.
        assert!(!session_is_requested(&metadata, &evidence));
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            2,
            11,
            callback("session.idle"),
        );
        assert_eq!(outcome, BindingOutcome::Confirmed);
        assert!(!notes_session(
            outcome,
            session_is_requested(&metadata, &evidence)
        ));

        // Another session than the request replaces it, and is noted.
        let (mut metadata, mut evidence) = requested("ses-a");
        let was_requested = session_is_requested(&metadata, &evidence);
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-b",
            1,
            10,
            callback("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::ReplacedRequest);
        assert!(notes_session(outcome, was_requested));

        // A run started without a request is noted when its session is first
        // bound or switched, and never for a contradiction.
        let mut metadata = Metadata::default();
        let mut evidence = RunEvidence::default();
        assert!(!session_is_requested(&metadata, &evidence));
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            1,
            10,
            ReportOrigin::Run,
        );
        assert!(notes_session(outcome, false));
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-x",
            2,
            11,
            ReportOrigin::Run,
        );
        assert_eq!(outcome, BindingOutcome::Contradicted);
        assert!(!notes_session(outcome, false));
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-c",
            3,
            12,
            switch("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::Switched);
        assert!(notes_session(outcome, false));
        // A request for another session is not this run's request.
        let (metadata, mut evidence) = requested("ses-a");
        evidence.binding.as_mut().unwrap().session = "other".into();
        assert!(!session_is_requested(&metadata, &evidence));
    }

    #[test]
    fn a_resume_is_verified_or_mismatched_by_the_first_report_and_otherwise_waits() {
        let (mut metadata, mut evidence) = requested("ses-a");
        // requested() records the request at 1 ms.
        assert_eq!(
            resume_view("codex", Some(&evidence), false, 2),
            (Some("awaiting".into()), Some(1 + RESUME_DEADLINE_MS))
        );
        assert_eq!(
            resume_view("codex", Some(&evidence), false, 1 + RESUME_DEADLINE_MS).0,
            Some("unconfirmed".into())
        );
        assert_eq!(
            resume_view("codex", Some(&evidence), true, 2).0,
            Some("unconfirmed".into())
        );
        assert_eq!(
            resume_view("opencode", Some(&evidence), false, 1 + RESUME_DEADLINE_MS).0,
            Some("awaiting_prompt".into())
        );
        // A report after the deadline still verifies it.
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            7,
            200_000,
            callback("SessionStart"),
        );
        assert_eq!(
            resume_view("codex", Some(&evidence), true, 300_000),
            (Some("verified".into()), None)
        );
        let (mut metadata, mut evidence) = requested("ses-a");
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-b",
            7,
            10,
            callback("SessionStart"),
        );
        assert_eq!(
            resume_view("codex", Some(&evidence), false, 11).0,
            Some("mismatch".into())
        );
        // A run started without `--session` has nothing to show.
        let mut metadata = Metadata::default();
        let mut evidence = RunEvidence::default();
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-a",
            7,
            10,
            callback("SessionStart"),
        );
        assert_eq!(
            resume_view("codex", Some(&evidence), false, 11),
            (None, None)
        );
    }

    #[test]
    fn the_first_report_replaces_a_request_and_stays_visible_as_a_conflict() {
        let (mut metadata, mut evidence) = requested("ses-a");
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-b",
            7,
            10,
            callback("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::ReplacedRequest);
        assert_eq!(metadata.session.as_deref(), Some("ses-b"));
        let current = view(&metadata, &evidence);
        assert_eq!(current.state, "conflict");
        assert_eq!(current.requested_session.as_deref(), Some("ses-a"));

        // An announced switch clears it; the new session is reported.
        let outcome = apply_binding(
            &mut metadata,
            &mut evidence,
            "ses-c",
            9,
            11,
            switch("SessionStart"),
        );
        assert_eq!(outcome, BindingOutcome::Switched);
        let current = view(&metadata, &evidence);
        assert_eq!(
            (current.state.as_str(), current.session_id.as_deref()),
            ("reported", Some("ses-c"))
        );
    }

    #[test]
    fn a_later_unannounced_session_is_a_sticky_conflict_that_keeps_the_binding() {
        let mut metadata = Metadata {
            run: "r1".into(),
            ..Metadata::default()
        };
        let mut evidence = RunEvidence {
            run: "r1".into(),
            ..RunEvidence::default()
        };
        assert_eq!(
            apply_binding(
                &mut metadata,
                &mut evidence,
                "parent",
                3,
                10,
                callback("SessionStart")
            ),
            BindingOutcome::Established
        );
        // A child provider in a tool call inherits the run identity.
        assert_eq!(
            apply_binding(
                &mut metadata,
                &mut evidence,
                "child",
                4,
                11,
                callback("SessionStart")
            ),
            BindingOutcome::Contradicted
        );
        assert_eq!(metadata.session.as_deref(), Some("parent"));
        let current = view(&metadata, &evidence);
        assert_eq!(current.state, "conflict");
        assert_eq!(current.conflicting_session.as_deref(), Some("child"));
        // Repeating the bound session does not clear the conflict.
        assert_eq!(
            apply_binding(
                &mut metadata,
                &mut evidence,
                "parent",
                5,
                12,
                callback("SessionStart")
            ),
            BindingOutcome::Confirmed
        );
        assert_eq!(view(&metadata, &evidence).state, "conflict");
        // Only an announced switch does.
        apply_binding(
            &mut metadata,
            &mut evidence,
            "resumed",
            6,
            13,
            switch("SessionStart"),
        );
        assert_eq!(view(&metadata, &evidence).state, "reported");
    }

    #[test]
    fn repeated_sessions_keep_the_strongest_evidence() {
        let mut metadata = Metadata::default();
        let mut evidence = RunEvidence::default();
        let frontend = ReportOrigin::Callback {
            event: "chat.message",
            frontend: true,
            switch: false,
            origin: None,
        };
        apply_binding(&mut metadata, &mut evidence, "root", 3, 10, frontend);
        apply_binding(
            &mut metadata,
            &mut evidence,
            "root",
            4,
            11,
            callback("session.idle"),
        );
        apply_binding(
            &mut metadata,
            &mut evidence,
            "root",
            5,
            12,
            ReportOrigin::Run,
        );
        let current = view(&metadata, &evidence);
        assert_eq!(current.source.as_deref(), Some("frontend_callback"));
        assert_eq!(current.sequence, 3);

        let mut metadata = Metadata::default();
        let mut evidence = RunEvidence::default();
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses",
            3,
            10,
            ReportOrigin::Run,
        );
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses",
            4,
            11,
            callback("SessionStart"),
        );
        assert_eq!(
            view(&metadata, &evidence).source.as_deref(),
            Some("native_callback")
        );
    }

    #[test]
    fn evidence_from_another_run_or_session_is_ignored() {
        assert_eq!(binding_view(None, None).state, "none");
        let legacy = Metadata {
            session: Some("old".into()),
            ..Metadata::default()
        };
        assert_eq!(binding_view(Some(&legacy), None).state, "unverified");
        let (metadata, mut evidence) = requested("ses-a");
        evidence.binding.as_mut().unwrap().session = "other".into();
        assert_eq!(view(&metadata, &evidence).state, "unverified");
        assert_eq!(bounded_event(&"x".repeat(65)), None);
        assert_eq!(bounded_event("bad\nevent"), None);
    }

    #[test]
    fn cursor_reports_the_two_step_paste_and_others_keep_their_mode() {
        let engine = Engine::load().unwrap();
        assert_eq!(prompt_submit_mode(&engine, "cursor"), "two_step_paste");
        assert_eq!(prompt_submit_mode(&engine, "opencode"), "guarded_paste");
        assert_eq!(prompt_submit_mode(&engine, "kilo"), "guarded_paste");
        let contract = provider_contract(&engine, "cursor").unwrap();
        assert_eq!(contract["prompt_submit"], "two_step_paste");
        let none = binding_view(None, None);
        let running = capability_view(
            "cursor",
            prompt_submit_mode(&engine, "cursor"),
            true,
            true,
            None,
            "running",
            None,
            &none,
        );
        assert_eq!(running.prompt_submit, "two_step_paste");
        let exited = capability_view(
            "cursor",
            prompt_submit_mode(&engine, "cursor"),
            true,
            true,
            None,
            "exited",
            None,
            &none,
        );
        assert_eq!(exited.prompt_submit, "unavailable");
    }

    #[test]
    fn capabilities_follow_evidence_not_provider_names() {
        let none = binding_view(None, None);
        let screen = capability_view(
            "claude",
            "guarded_paste",
            true,
            true,
            None,
            "running",
            None,
            &none,
        );
        assert_eq!(screen.state_authority, "screen_detection");
        assert_eq!(screen.session_identity, "none");
        assert_eq!(screen.integration, "native_session_only");
        assert!(!screen.callbacks_seen && !screen.resume && !screen.provider_ack);
        assert!(!screen.approval_response && !screen.turn_identity);

        let mut metadata = Metadata::default();
        let mut evidence = RunEvidence::default();
        apply_binding(
            &mut metadata,
            &mut evidence,
            "ses",
            2,
            10,
            callback("session_start"),
        );
        evidence.integration = Some(IntegrationSeen {
            lifecycle: true,
            session: true,
            sequence: 2,
            event: "agent_start".into(),
            at: 10,
            prompt: false,
        });
        let binding = view(&metadata, &evidence);
        let native = capability_view(
            "pi",
            "guarded_paste",
            true,
            false,
            Some(&evidence),
            "running",
            Some(REPORT_SOURCE_CALLBACK),
            &binding,
        );
        assert_eq!(native.state_authority, "native_callback");
        assert_eq!(native.session_identity, "native_callback");
        assert!(native.lifecycle_seen && native.callbacks_seen && native.resume);

        let exited = capability_view(
            "pi",
            "guarded_paste",
            true,
            false,
            Some(&evidence),
            "exited",
            None,
            &binding,
        );
        assert_eq!(exited.state_authority, "process_only");
        assert_eq!(exited.prompt_submit, "unavailable");
        assert_eq!(exited.interrupt, "unavailable");

        apply_binding(
            &mut metadata,
            &mut evidence,
            "child",
            3,
            11,
            callback("session_start"),
        );
        let conflict = view(&metadata, &evidence);
        assert!(
            !capability_view(
                "pi",
                "guarded_paste",
                true,
                false,
                Some(&evidence),
                "running",
                None,
                &conflict
            )
            .resume
        );
    }

    #[test]
    fn an_observed_server_reports_prompts_only_with_a_prompt_digest() {
        let none = binding_view(None, None);
        for (provider, channel, prompts) in [
            ("opencode", "opencode_port", true),
            ("kilo", "kilo_port", false),
        ] {
            let evidence = RunEvidence {
                answer_channel: Some(channel.into()),
                report: Some(ReportSource {
                    sequence: 1,
                    source: REPORT_SOURCE_API.into(),
                    observer: Observer::current(),
                    generation: Some(1),
                    live: true,
                    permissions: None,
                    questions: None,
                    event: None,
                    hold: None,
                }),
                ..RunEvidence::default()
            };
            let view = capability_view(
                provider,
                "guarded_paste",
                true,
                true,
                Some(&evidence),
                "running",
                Some(REPORT_SOURCE_API),
                &none,
            );
            assert!(
                view.approval_response && view.question_response,
                "{provider}"
            );
            assert_eq!(view.provider_ack, prompts, "{provider}");
            assert_eq!(view.turn_identity, prompts, "{provider}");
        }
    }

    #[test]
    fn the_evidence_guard_compares_the_option_with_the_text_read() {
        // Writers of the evidence name the text they built on, so a write
        // another hook got in before is refused (a lost open request).
        assert_eq!(
            evidence_unchanged(Some("0a1b")).as_deref(),
            Some("#{==:#{@masil-agent-run-evidence},0a1b}")
        );
        // An empty option reads as the empty text.
        assert_eq!(
            evidence_unchanged(Some("")).as_deref(),
            Some("#{==:#{@masil-agent-run-evidence},}")
        );
        // Text that cannot go into a guard leaves the identity guard alone.
        assert_eq!(evidence_unchanged(None), None);
        let both = and(&[
            "#{==:a,b}".into(),
            evidence_unchanged(Some("0a1b")).unwrap(),
        ]);
        assert_eq!(
            both,
            "#{&&:#{==:a,b},#{==:#{@masil-agent-run-evidence},0a1b}}"
        );
    }

    #[test]
    fn run_evidence_stays_within_the_option_limit() {
        let (mut metadata, mut evidence) = requested(&"s".repeat(512));
        apply_binding(
            &mut metadata,
            &mut evidence,
            &"t".repeat(512),
            9,
            10,
            callback(&"e".repeat(64)),
        );
        apply_binding(
            &mut metadata,
            &mut evidence,
            &"u".repeat(512),
            10,
            11,
            callback(&"e".repeat(64)),
        );
        evidence.integration = Some(IntegrationSeen {
            event: "e".repeat(64),
            ..IntegrationSeen::default()
        });
        evidence.report = Some(ReportSource {
            sequence: u64::MAX,
            source: REPORT_SOURCE_CALLBACK.into(),
            observer: None,
            generation: None,
            live: false,
            permissions: None,
            questions: None,
            event: Some("e".repeat(64)),
            hold: Some(TurnHold {
                marker: Some("0123456789abcdef".into()),
                idle: Some(IdleLook {
                    stable: "0123456789abcdef".into(),
                    generation: u64::MAX,
                    at: u64::MAX,
                }),
            }),
        });
        // The most requests, with the longest keys `integration` keeps.
        evidence.requests = (0..16)
            .map(|n| OpenRequest {
                key: format!("{n:02}{}", "k".repeat(78)),
                kind: "approval_requested".into(),
                at: u64::MAX,
            })
            .collect();
        evidence.subagents = u32::MAX;
        assert_eq!(
            decode::<RunEvidence>(&encode(&evidence).unwrap()),
            Some(evidence)
        );
    }

    #[test]
    fn open_requests_are_left_out_when_empty_and_default_when_absent() {
        let mut evidence = RunEvidence {
            run: "r".into(),
            ..RunEvidence::default()
        };
        // Evidence that has none reads and writes as it did before them.
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            json!({"run": "r"})
        );
        assert!(
            serde_json::from_value::<RunEvidence>(json!({"run": "r"}))
                .unwrap()
                .requests
                .is_empty()
        );
        evidence.requests = vec![OpenRequest {
            key: "request:a".into(),
            kind: "question_asked".into(),
            at: 3,
        }];
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            json!({"run": "r", "requests": [{"key": "request:a", "kind": "question_asked", "at": 3}]})
        );
    }

    #[test]
    fn running_subagents_are_left_out_when_zero_and_default_when_absent() {
        let mut evidence = RunEvidence {
            run: "r".into(),
            ..RunEvidence::default()
        };
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            json!({"run": "r"})
        );
        // Evidence written before the count reads as none running.
        assert_eq!(
            serde_json::from_value::<RunEvidence>(json!({"run": "r"}))
                .unwrap()
                .subagents,
            0
        );
        evidence.subagents = 2;
        assert_eq!(
            serde_json::to_value(&evidence).unwrap(),
            json!({"run": "r", "subagents": 2})
        );
        assert_eq!(
            decode::<RunEvidence>(&encode(&evidence).unwrap()),
            Some(evidence)
        );
    }

    #[test]
    fn counts_from_open_requests_set_the_attention_kind() {
        let blocked = |permissions: u32, questions: u32| -> Agent {
            serde_json::from_value(json!({
                "id": "c", "name": "c", "provider": "claude", "pane_id": "%1",
                "window_id": "@1", "workspace": "main", "cwd": "/tmp", "boot": "b",
                "generation": "1", "run": "r", "process": "running", "state": "blocked",
                "evidence": {"state": "blocked", "source": "screen"},
                "seen": false, "revision": "1", "returned_idle": false,
                "permission_count": permissions, "question_count": questions,
            }))
            .unwrap()
        };
        let attention = |agent: Agent| agent.projection()["native"]["attention"].clone();
        let open = |kind: &str| OpenRequest {
            key: format!("{kind}:r:1"),
            kind: kind.into(),
            at: 1,
        };
        let counts = super::integration::request_counts;
        let (permissions, questions) = counts(&[open("approval_requested")]);
        assert_eq!(attention(blocked(permissions, questions)), "approval");
        let (permissions, questions) = counts(&[open("question_asked")]);
        assert_eq!(attention(blocked(permissions, questions)), "question");
        // No open request: one pending item of an unknown kind, as before.
        let (permissions, questions) = counts(&[]);
        assert_eq!(attention(blocked(permissions, questions)), "needs_input");
    }

    #[test]
    fn a_held_turn_ends_on_a_new_marker_a_quiet_idle_screen_or_its_cap() {
        let now = now_ms();
        let report = |state: &str, at: u64| Report {
            sequence: 1,
            state: state.into(),
            at,
        };
        let screen = |idle: bool, marker: Option<&str>| {
            Evidence::from_value(json!({
                "state": if idle { "idle" } else { "working" },
                "visible_idle": idle,
                "ends_turn": marker.filter(|_| idle),
                "turn_end_marker": marker,
            }))
        };
        let hold = TurnHold {
            marker: Some("old".into()),
            idle: None,
        };
        let fresh = Some(now / 1000);
        // Streaming: the screen looks idle and still shows the old marker.
        assert!(hold.holds(
            &report("working", now),
            &screen(true, Some("old")),
            fresh,
            false
        ));
        assert!(hold.holds(&report("working", now), &screen(true, None), fresh, false));
        // The turn's own end marker.
        assert!(!hold.holds(
            &report("working", now),
            &screen(true, Some("new")),
            fresh,
            false
        ));
        // A marker under a working screen does not end it.
        assert!(hold.holds(
            &report("working", now),
            &screen(false, Some("new")),
            fresh,
            false
        ));
        // An idle-looking screen that printed nothing for the quiet time.
        let quiet = Some(now / 1000 - TURN_QUIET_SECONDS - 1);
        let begun = now - TURN_QUIET_SECONDS * 1000 - 1000;
        assert!(!hold.holds(&report("working", begun), &screen(true, None), quiet, false));
        // ... but not right after the turn began, nor under a working screen.
        assert!(hold.holds(&report("working", now), &screen(true, None), quiet, false));
        assert!(hold.holds(
            &report("working", begun),
            &screen(false, None),
            quiet,
            false
        ));
        // The cap, and a report that is not a running turn.
        let old = now - TURN_HOLD_MAX_MS - 1;
        assert!(!hold.holds(&report("working", old), &screen(false, None), fresh, false));
        assert!(!hold.holds(&report("idle", now), &screen(true, None), fresh, false));
        // No marker when the turn began: any marker ends it.
        let unmarked = TurnHold::default();
        assert!(!unmarked.holds(
            &report("working", now),
            &screen(true, Some("old")),
            fresh,
            false
        ));
    }

    #[test]
    fn a_held_turn_ends_on_a_screen_that_settled_under_a_redrawing_status_line() {
        let now = now_ms();
        let report = Report {
            sequence: 7,
            state: "working".into(),
            at: now - 60_000,
        };
        let screen = |idle: bool| {
            Evidence::from_value(json!({
                "state": if idle { "idle" } else { "working" },
                "visible_idle": idle,
            }))
        };
        let hold = TurnHold::default();
        // The pane printed this second, so the output time shows no quiet.
        let printing = Some(now / 1000);
        assert!(hold.holds(&report, &screen(true), printing, false));
        assert!(!hold.holds(&report, &screen(true), printing, true));
        assert!(hold.holds(&report, &screen(false), printing, true));

        // Measured 2026-11-17 on Claude Code 2.1.326: a status block above
        // the composer redraws about twice a second while Claude waits.
        let body: String = (0..30).map(|n| format!("  line {n}\n")).collect();
        let frame = |art: &str| {
            format!("{body}   {art}     HP ?????\n  status\n────\n❯\n────\n  auto mode on\n")
        };
        let quiet = TURN_QUIET_SECONDS * 1000;
        let at = report.at + HELD_LOOK_AFTER_MS;
        let first = stable_part(&frame("z Z"));
        assert_eq!(first, stable_part(&frame("z Z z")));
        // Nothing is recorded before the provider had time to draw.
        assert_eq!(hold.next_look(&report, Some(&first), 100, at - 1), None);
        let look = hold.next_look(&report, Some(&first), 100, at).unwrap();
        let held = TurnHold {
            marker: None,
            idle: Some(look.clone()),
        };
        // Two redraws a second for the quiet time: the provider waits.
        let redraws = 100 + 2 * TURN_QUIET_SECONDS;
        assert!(!held.settled(Some(&first), redraws, at + quiet - 1));
        assert!(held.settled(Some(&first), redraws, at + quiet));
        assert_eq!(
            held.next_look(&report, Some(&first), redraws, at + quiet - 1),
            None
        );
        // A spinner or streamed text prints faster: not settled, and the
        // time starts over.
        let busy = 100 + (HELD_REDRAWS_PER_SECOND + 1) * TURN_QUIET_SECONDS;
        assert!(!held.settled(Some(&first), busy, at + quiet));
        let again = held
            .next_look(&report, Some(&first), busy, at + quiet)
            .unwrap();
        assert_eq!((again.generation, again.at), (busy, at + quiet));
        // Streamed text adds a line above the status block, or scrolls a
        // full screen by one line.
        let grown = stable_part(&frame("z Z").replace("  line 29\n", "  line 29\n  line 30\n"));
        assert_ne!(grown, first);
        let scrolled = frame("z Z")
            .replace("  line 0\n", "")
            .replace("  line 29\n", "  line 29\n  line 30\n");
        assert_ne!(stable_part(&scrolled), first);
        // A screen shorter than the lines left out still shows a new line,
        // and a redraw in place still reads the same.
        let short = |art: &str, more: &str| format!("  ❯ hello\n{more}   {art}\n────\n❯\n────\n");
        assert_eq!(
            stable_part(&short("z Z", "")),
            stable_part(&short("Z z", ""))
        );
        assert_ne!(
            stable_part(&short("z Z", "")),
            stable_part(&short("z Z", "  one\n"))
        );
        assert!(!held.settled(Some(&grown), redraws, at + quiet));
        // The other screen replaces the kept look after half the quiet time.
        assert_eq!(
            held.next_look(&report, Some(&grown), 110, at + quiet / 2 - 1),
            None
        );
        let moved = held
            .next_look(&report, Some(&grown), 110, at + quiet / 2)
            .unwrap();
        assert_eq!(moved.stable, grown);
        // A look older than twice the quiet time proves nothing of the time
        // between; the next look starts over.
        let late = at + 2 * quiet + 1;
        assert!(held.settled(Some(&first), redraws, late - 1));
        assert!(!held.settled(Some(&first), redraws, late));
        assert_eq!(
            held.next_look(&report, Some(&first), redraws, late)
                .unwrap()
                .at,
            late
        );
        // A pane that started over, a screen not read, and no kept look.
        assert!(!held.settled(Some(&first), 99, at + quiet));
        assert!(!held.settled(None, redraws, at + quiet));
        assert!(!hold.settled(Some(&first), redraws, at + quiet));
        // The kept look survives the evidence's encoding.
        let encoded = serde_json::to_string(&held).unwrap();
        assert_eq!(serde_json::from_str::<TurnHold>(&encoded).unwrap(), held);
        assert_eq!(serde_json::to_string(&hold).unwrap(), "{}");
    }

    #[test]
    fn an_idle_report_holds_past_its_fresh_time_on_a_silent_unmatched_screen() {
        let now = now_ms();
        let at = now - REPORT_FRESH_MS - 60_000;
        let report = |state: &str, at: u64| Report {
            sequence: 1,
            state: state.into(),
            at,
        };
        // What the engine says of omp's waiting screen, which no rule reads.
        let waiting = "────────\n❯\n────────\n · DeepSeek · masil-t2-live/omp · $0.00\n";
        let unmatched = Evidence::from_value(Engine::load_bundled().explain("omp", waiting, ""));
        assert_eq!(unmatched.state(), "unknown");
        assert!(unmatched.unmatched());
        let silent = Some(at / 1000);
        // Measured 2026-11-17 on omp 18.12.2: nothing prints after the turn
        // ends, and no rule reads its waiting screen.
        assert!(plain_report_holds(&report("idle", at), &unmatched, silent));
        // The turn's last drawing may land just after the report.
        let settling = Some((at + IDLE_SETTLE_MS) / 1000);
        assert!(plain_report_holds(
            &report("idle", at),
            &unmatched,
            settling
        ));
        // Later output (a typed draft, a menu, a new turn) ends it.
        let later = Some((at + IDLE_SETTLE_MS) / 1000 + 1);
        assert!(!plain_report_holds(&report("idle", at), &unmatched, later));
        assert!(!plain_report_holds(&report("idle", at), &unmatched, None));
        // Only idle outlives the fresh time, and only where no rule matched.
        assert!(!plain_report_holds(
            &report("working", at),
            &unmatched,
            silent
        ));
        assert!(!plain_report_holds(
            &report("blocked", at),
            &unmatched,
            silent
        ));
        let menu = Evidence::from_value(json!({
            "state": "unknown",
            "matched_rule": {"id": "model_picker_menu"},
        }));
        assert!(!plain_report_holds(&report("idle", at), &menu, silent));
        // Any fresh report holds, as before.
        assert!(plain_report_holds(&report("working", now), &menu, None));
    }

    #[test]
    fn ending_a_turn_drops_only_a_held_report() {
        let mut metadata: Metadata = serde_json::from_value(json!({
            "name": "c", "provider": "claude", "boot": "b", "generation": "1",
            "run": "r", "argv": [], "session": null, "last_sequence": 5,
            "report": {"sequence": 5, "state": "working", "at": 1}
        }))
        .unwrap();
        let held = ReportSource {
            sequence: 5,
            source: REPORT_SOURCE_CALLBACK.into(),
            observer: None,
            generation: None,
            live: false,
            permissions: None,
            questions: None,
            event: Some("UserPromptSubmit".into()),
            hold: Some(TurnHold::default()),
        };
        let mut evidence = RunEvidence {
            run: "r".into(),
            report: Some(ReportSource {
                hold: None,
                ..held.clone()
            }),
            ..RunEvidence::default()
        };
        assert!(!end_turn_hold(&mut metadata, &mut evidence));
        assert!(metadata.report.is_some());
        evidence.report = Some(held);
        assert!(end_turn_hold(&mut metadata, &mut evidence));
        assert!(metadata.report.is_none() && evidence.report.is_none());
    }

    #[test]
    fn metadata_keeps_the_schema_older_binaries_decode() {
        let metadata = Metadata {
            name: "agent".into(),
            session: Some("ses".into()),
            ..Metadata::default()
        };
        let json = serde_json::to_value(&metadata).unwrap();
        let fields: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            fields,
            [
                "argv",
                "boot",
                "foreground_group",
                "generation",
                "last_sequence",
                "name",
                "original_args",
                "provider",
                "report",
                "run",
                "session"
            ]
        );
    }

    #[test]
    fn launch_directories_escape_tmux_formats() {
        assert_eq!(
            format_literal_path(Path::new("/w/#{session_name}/#(x)")),
            OsString::from("/w/##{session_name}/##(x)")
        );
        assert_eq!(
            format_literal_path(Path::new("/plain")),
            OsString::from("/plain")
        );
    }

    #[test]
    fn launch_words_cannot_end_the_command() {
        for (given, sent) in [("echo hi;", "echo hi\\;"), (";", "\\;"), ("a;b", "a;b")] {
            assert_eq!(command_word_os(given.into()), OsString::from(sent));
        }
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            command_word_os(OsString::from_vec(vec![0xff, b';'])),
            OsString::from_vec(vec![0xff, b'\\', b';'])
        );
    }

    #[test]
    fn capture_frames_preserve_multiline_unicode_and_reject_ambiguous_markers() {
        let frames = vec![
            (
                "fresh-0-begin".into(),
                "fresh-0-end".into(),
                "fresh-0-rejected".into(),
            ),
            (
                "fresh-1-begin".into(),
                "fresh-1-end".into(),
                "fresh-1-rejected".into(),
            ),
        ];
        let output = "fresh-0-begin\nfirst\n한국어\nold-separator-like-text\nfresh-0-end\nfresh-1-begin\nsecond\nline\nfresh-1-end\n".as_bytes();
        assert_eq!(
            parse_capture_frames(output, &frames).unwrap(),
            ["first\n한국어\nold-separator-like-text\n", "second\nline\n"]
        );

        let ambiguous = b"fresh-0-begin\ntext\nfresh-0-end\nforged\nfresh-0-end\nfresh-1-begin\nsecond\nfresh-1-end\n";
        assert!(parse_capture_frames(ambiguous, &frames).is_none());
        assert!(parse_capture_frames(b"fresh-0-rejected\n", &frames[..1]).is_none());
    }

    #[test]
    fn batched_ps_matches_only_requested_tty_and_group() {
        let pane = "%1".to_owned();
        let tty = "/dev/ttys001".to_owned();
        let command = "python3.12".to_owned();
        let expected = vec![(&pane, &tty, &command, 42)];
        let parsed = parse_ps_inventory(
            "ttys001  7 /bin/sh\nttys001  42 python3.12 /opt/hermes\n",
            &expected,
            None,
        )
        .unwrap();
        assert_eq!(
            parsed
                .get(&("ttys001".to_owned(), 42))
                .map(|provider| provider.id),
            Some("hermes")
        );
        assert!(
            parse_ps_inventory("ttys999 42 python3.12 /opt/hermes\n", &expected, None).is_none()
        );
    }

    #[test]
    fn numeric_ps_preserves_tty_and_foreground_group_matching() {
        let pane = "%1".to_owned();
        let tty = "/dev/ttys066".to_owned();
        let command = "node".to_owned();
        let expected = vec![(&pane, &tty, &command, 42)];
        let names = HashMap::from([("16/66".to_owned(), "ttys066".to_owned())]);
        let args = "node /opt/bin/codex.js";
        let parsed = parse_ps_inventory(
            &format!("16/66 7 {args}\n16/66 42 {args}\n"),
            &expected,
            Some(&names),
        )
        .unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[&("ttys066".to_owned(), 42)].id, "codex");
        for device in ["16/67", "17/66", "??", "-16/66", "16/-66", "16/66/0"] {
            assert!(
                parse_ps_inventory(&format!("{device} 42 {args}\n"), &expected, Some(&names))
                    .is_none()
            );
        }
        assert!(
            parse_ps_inventory(&format!("16/66 7 {args}\n"), &expected, Some(&names))
                .unwrap()
                .is_empty()
        );
        let foreign = HashMap::from([("16/66".to_owned(), "ttys999".to_owned())]);
        assert!(
            parse_ps_inventory(&format!("16/66 42 {args}\n"), &expected, Some(&foreign)).is_none()
        );
    }

    #[test]
    fn full_cache_replaces_existing_pane_without_evicting_other_snapshots() {
        let mut cache = (0..64)
            .map(|index| {
                (
                    format!("%{index}"),
                    (
                        format!("old-{index}"),
                        Arc::new(Evidence::from_value(json!({"pane":index}))),
                    ),
                )
            })
            .collect::<HashMap<_, _>>();
        let snapshot = cache.clone();
        store_cached_evidence(
            &mut cache,
            "%0".into(),
            "new".into(),
            Arc::new(Evidence::from_value(json!({"pane":0}))),
        );
        store_cached_evidence(
            &mut cache,
            "%64".into(),
            "new".into(),
            Arc::new(Evidence::from_value(json!({"pane":64}))),
        );

        assert_eq!(cache.len(), 64);
        assert_eq!(cache["%0"].0, "new");
        assert!(!cache.contains_key("%64"));
        assert_eq!(snapshot["%0"].0, "old-0");
        assert_eq!(snapshot["%63"].0, cache["%63"].0);
        assert!(Arc::ptr_eq(&snapshot["%63"].1, &cache["%63"].1));
    }

    #[test]
    fn agent_evidence_json_roundtrip_preserves_full_public_shape() {
        let evidence = json!({
            "state": "blocked",
            "source": "screen",
            "explanations": [
                {"rule": "question", "matched": true, "detail": "Proceed?"},
                {"rule": "approval", "matched": false, "detail": null}
            ],
            "visible_blocker": true
        });
        let agent = Agent {
            id: "codex-1".into(),
            name: "codex-1".into(),
            provider: "codex".into(),
            pane_id: "%1".into(),
            window_id: "@1".into(),
            workspace: "main".into(),
            cwd: "/tmp/project".into(),
            boot: "00000000-0000-0000-0000-000000000000".into(),
            generation: "1".into(),
            run: "run-1".into(),
            process: "running".into(),
            state: "blocked".into(),
            session_id: Some("session-1".into()),
            evidence: Arc::new(Evidence::from_value(evidence.clone())),
            seen: false,
            revision: "3".into(),
            returned_idle: false,
            endpoint_id: String::new(),
            endpoint_label: String::new(),
            endpoint_key: String::new(),
            stale: false,
            binding: BindingView::default(),
            capabilities: CapabilityView::default(),
            metadata: None,
            run_evidence: None,
            encoded: String::new(),
            foreground_command: String::new(),
            tracked: Tracked::default(),
            tracked_encoded: String::new(),
            foreground_group: 0,
            process_epoch: None,
            columns: false,
            output_generation: 0,
            permission_count: 0,
            question_count: 0,
            subagent_count: 0,
            title: String::new(),
            progress: String::new(),
        };

        let serialized = serde_json::to_value(&agent).unwrap();
        assert_eq!(serialized["evidence"], evidence);
        assert!(serialized.get("metadata").is_none());

        let decoded: Agent = serde_json::from_value(serialized.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded.evidence).unwrap(), evidence);
        assert_eq!(serde_json::to_value(decoded).unwrap(), serialized);
    }

    #[test]
    fn cached_evidence_survives_report_overlay_and_screen_refresh() {
        let original = Arc::new(Evidence::from_value(json!({
            "state": "blocked",
            "source": "screen",
            "explanations": [{"rule": "question", "detail": "Proceed?"}],
            "visible_blocker": true
        })));
        let mut cache = HashMap::new();
        store_cached_evidence(&mut cache, "%1".into(), "screen-1".into(), original.clone());

        let report = Report {
            sequence: 7,
            state: "blocked".into(),
            at: 1234,
        };
        let reported = run_report_evidence(cache["%1"].1.clone(), &report);
        store_cached_evidence(
            &mut cache,
            "%1".into(),
            "screen-2".into(),
            Arc::new(Evidence::from_value(json!({
                "state": "working",
                "source": "screen",
                "explanations": [{"rule": "activity", "detail": "Generating"}]
            }))),
        );

        let reported = serde_json::to_value(&reported).unwrap();
        assert_eq!(reported["source"], "run_report");
        assert_eq!(reported["screen"], serde_json::to_value(&original).unwrap());
        assert_eq!(
            serde_json::to_value(&original).unwrap()["explanations"],
            json!([{"rule": "question", "detail": "Proceed?"}])
        );
        assert_eq!(cache["%1"].0, "screen-2");
        assert_eq!(cache["%1"].1.state(), "working");
        assert_eq!(
            serde_json::to_value(&cache["%1"].1).unwrap()["explanations"][0]["detail"],
            "Generating"
        );
    }

    #[test]
    fn the_action_context_reads_path_pid_store_and_environment_from_one_output() {
        let boot = "0c1d2e3f-0000-4000-8000-0000000000a1";
        let text = format!("{boot}\t1\t4242\t77\nHOME=/home/test\nXDG_STATE_HOME=/var/state\n");
        let context = parse_action_context(text.as_bytes()).unwrap();
        assert_eq!(context.path, ActionPath::CoreLedger);
        assert_eq!(context.recorded_store, "77");
        let server = context.server().unwrap();
        assert_eq!((server.pid, server.boot.as_str()), (4242, boot));
        assert_eq!(server.state, std::path::Path::new("/var/state"));
    }

    #[test]
    fn a_native_path_server_without_an_absolute_home_still_has_a_context() {
        // The environment is only resolved when a core-path caller asks.
        let boot = "0c1d2e3f-0000-4000-8000-0000000000a2";
        let text = format!("{boot}\t0\t4242\t\nHOME=relative\nTERM=xterm\n");
        let context = parse_action_context(text.as_bytes()).unwrap();
        assert_eq!(context.path, ActionPath::NativeGuard);
        assert_eq!(context.recorded_store, "");
        assert!(context.server().is_err());
        // A core without the format prints nothing for the capability.
        let boot = "0c1d2e3f-0000-4000-8000-0000000000a3";
        let context = parse_action_context(format!("{boot}\t\t4242\t\n").as_bytes()).unwrap();
        assert_eq!(context.path, ActionPath::NativeGuard);
    }

    #[test]
    fn a_malformed_action_context_is_refused() {
        let boot = "0c1d2e3f-0000-4000-8000-0000000000a4";
        assert!(parse_action_context(format!("{boot}\t1\t4242\n").as_bytes()).is_err());
        assert!(parse_action_context(b"").is_err());
        assert!(parse_action_context(b"not-a-boot\t1\t4242\t\n").is_err());
    }

    #[test]
    fn a_non_utf8_global_environment_does_not_fail_a_native_path_context() {
        let boot = "0c1d2e3f-0000-4000-8000-0000000000a5";
        let mut output = format!("{boot}\t0\t4242\t\nTERM=xterm\n").into_bytes();
        output.extend_from_slice(b"LEGACY=caf\xe9\nHOME=/home/test\n");
        let context = parse_action_context(&output).unwrap();
        assert_eq!(context.path, ActionPath::NativeGuard);
        // The core path still reads its state directory from the same text.
        assert_eq!(
            context.server().unwrap().state,
            std::path::Path::new("/home/test/.local/state")
        );
        // The first line is not lossy: a boot that is not UTF-8 is refused.
        let mut first = b"\xff".to_vec();
        first.extend_from_slice(b"\t0\t4242\t\n");
        assert!(parse_action_context(&first).is_err());
    }

    #[test]
    fn the_store_line_is_split_off_the_listing() {
        let row = "%3\t@1\tmain\t10\t0\tboot\t2\tcodex\t/tmp\t\t\t\t\t0\t5\t\t\t\t0\t\n";
        // With a recorded instance.
        let output = format!("{row}{row}77\n");
        let (listing, recorded) = split_store_line(&output).unwrap();
        assert_eq!((listing, recorded), (format!("{row}{row}").as_str(), "77"));
        assert_eq!(records(listing).unwrap().len(), 2);
        // An unset option prints an empty line.
        let output = format!("{row}\n");
        assert_eq!(split_store_line(&output).unwrap(), (row, ""));
        // No panes.
        assert_eq!(split_store_line("77\n").unwrap(), ("", "77"));
        assert_eq!(split_store_line("\n").unwrap(), ("", ""));
    }

    #[test]
    fn a_listing_without_its_store_line_is_refused() {
        let row = "%3\t@1\tmain\t10\t0\tboot\t2\tcodex\t/tmp\t\t\t\t\t0\t5\t\t\t\t0\t\n";
        // Nothing printed, or an unterminated last line.
        assert!(split_store_line("").is_err());
        assert!(split_store_line("77").is_err());
        // The last row standing in for the store line: no empty line follows.
        let truncated = row.trim_end_matches('\n');
        assert!(split_store_line(&format!("{row}{truncated}\n")).is_err());
        assert!(split_store_line(row.trim_end_matches('\n')).is_err());
    }

    fn inventory_row(pane: &str, dead: bool) -> Vec<String> {
        let mut fields = vec![String::new(); 20];
        fields[0] = pane.into();
        fields[1] = "@1".into();
        fields[2] = "main".into();
        fields[3] = "10".into();
        fields[4] = if dead { "1" } else { "0" }.into();
        fields[5] = "0c1d2e3f-0000-4000-8000-0000000000b1".into();
        fields[6] = "2".into();
        fields[7] = "codex".into();
        fields[8] = "/tmp".into();
        fields[13] = "0".into();
        fields[14] = "5".into();
        fields
    }

    #[test]
    fn an_identity_agent_has_the_fields_the_coordinator_checks() {
        let codex = providers::find("codex").unwrap();
        let fields = inventory_row("%3", false);
        let agent = identity_agent(&fields, codex, None, Some(codex)).unwrap();
        assert_eq!(agent.pane_id, "%3");
        assert_eq!(agent.boot, fields[5]);
        assert_eq!(agent.generation, "2");
        assert_eq!(agent.process, "running");
        assert_eq!(agent.name, "codex-3");
        assert_eq!(agent.cwd, "/tmp");
        assert_eq!(agent.output_generation, 5);
        // An agent masil did not start is named by boot, pane, generation and group.
        assert_eq!(agent.run, format!("{}-%3-2-0", fields[5]));
        assert_eq!(agent.process_epoch, None);
        // The foreground is not the provider's, or the pane is dead.
        let unknown = identity_agent(&fields, codex, None, None).unwrap();
        assert_eq!(
            (unknown.process.as_str(), unknown.state.as_str()),
            ("unknown", "unknown")
        );
        let dead = identity_agent(&inventory_row("%3", true), codex, None, Some(codex)).unwrap();
        assert_eq!(
            (dead.process.as_str(), dead.state.as_str()),
            ("exited", "exited")
        );
        let mut bad = fields.clone();
        bad[14] = "x".into();
        assert!(identity_agent(&bad, codex, None, Some(codex)).is_err());
    }

    #[test]
    fn the_inventory_has_twenty_fields_and_ends_with_the_column_flag() {
        assert_eq!(FORMAT.split('\t').count(), 20);
        assert_eq!(FORMAT.split('\t').next_back(), Some("#{q:@masil-columns}"));
        let row = inventory_row("%3", false);
        assert!(validate_inventory(std::slice::from_ref(&row)).is_ok());
        let mut short = row.clone();
        short.pop();
        assert!(validate_inventory(&[short]).is_err());
        let mut long = row;
        long.push(String::new());
        assert!(validate_inventory(&[long]).is_err());
    }

    #[test]
    fn columns_come_from_field_nineteen_and_show_only_when_set() {
        let codex = providers::find("codex").unwrap();
        for (flag, expected) in [("1", true), ("", false), ("0", false), ("2", false)] {
            let mut fields = inventory_row("%3", false);
            fields[19] = flag.into();
            let agent = identity_agent(&fields, codex, None, Some(codex)).unwrap();
            assert_eq!(agent.columns, expected, "{flag:?}");
            let shown = expected.then_some(json!(true));
            let serialized = serde_json::to_value(&agent).unwrap();
            assert_eq!(serialized.get("columns"), shown.as_ref());
            assert_eq!(agent.projection().get("columns"), shown.as_ref());
            // The wire form without the key reads as not in a column window.
            let mut wire = serialized;
            wire.as_object_mut().unwrap().remove("columns");
            let decoded: Agent = serde_json::from_value(wire).unwrap();
            assert!(!decoded.columns);
        }
    }

    #[test]
    fn needing_attention_is_the_projection_attention_rule() {
        let codex = providers::find("codex").unwrap();
        for state in ["blocked", "idle", "working", "unknown", "exited"] {
            for returned_idle in [false, true] {
                let mut agent =
                    identity_agent(&inventory_row("%3", false), codex, None, Some(codex)).unwrap();
                agent.state = state.into();
                agent.returned_idle = returned_idle;
                let projection = agent.projection();
                let attention = &projection["attention"];
                assert_eq!(
                    agent.needs_attention(),
                    attention["pending"] == true && attention["available"] == true,
                    "{state} {returned_idle}"
                );
            }
        }
    }
}

#[cfg(test)]
mod snapshot_inventory_tests {
    use super::*;

    fn rows(count: usize) -> String {
        let boot = "00000000-0000-0000-0000-000000000001";
        (0..count)
            .map(|pane| {
                format!(
                    "%{pane}\t@{pane}\tmain\t1\t0\t{boot}\t1\tzsh\t/tmp\ttitle\t/dev/ttys{pane:03}\t\t\t0\t0\t\t\t\t0\t0\n"
                )
            })
            .collect()
    }

    #[test]
    fn inventory_reads_past_the_agent_bound_and_refuses_to_truncate() {
        let listing = rows(MAX_AGENT_PANES + 1);
        assert_eq!(
            Manager::parse_inventory_text(&listing).unwrap().0.len(),
            MAX_AGENT_PANES + 1
        );
        assert_eq!(
            snapshot_inventory(&listing).unwrap().len(),
            MAX_AGENT_PANES + 1
        );
        assert_eq!(
            snapshot_inventory(&rows(MAX_INVENTORY_PANES))
                .unwrap()
                .len(),
            MAX_INVENTORY_PANES
        );
        let error = snapshot_inventory(&rows(MAX_INVENTORY_PANES + 1)).unwrap_err();
        assert!(error.starts_with("too_many_panes:"), "{error}");
        assert!(Manager::parse_inventory_text(&rows(MAX_INVENTORY_PANES + 1)).is_err());
    }

    #[test]
    fn agent_bound_counts_agent_panes_only() {
        let inventory = snapshot_inventory(&rows(MAX_INVENTORY_PANES)).unwrap();
        let mut identified = HashMap::new();
        assert!(bound_agent_panes(&inventory, &identified).is_ok());
        let provider = providers::find("codex").unwrap();
        for fields in inventory.iter().take(MAX_AGENT_PANES) {
            identified.insert(fields[0].clone(), provider);
        }
        assert_eq!(agent_pane_count(&inventory, &identified), MAX_AGENT_PANES);
        assert!(bound_agent_panes(&inventory, &identified).is_ok());
        identified.insert(inventory[MAX_AGENT_PANES][0].clone(), provider);
        let error = bound_agent_panes(&inventory, &identified).unwrap_err();
        assert!(error.starts_with("too_many_agents:"), "{error}");
    }

    #[test]
    fn snapshot_inventory_counts_a_linked_pane_once() {
        let mut listing = rows(2);
        listing.push_str(&rows(1).replace("\tmain\t", "\tother\t"));
        assert_eq!(snapshot_inventory(&listing).unwrap().len(), 2);
    }

    #[test]
    fn ps_chunks_bound_each_argument_and_keep_a_tty_in_one_chunk() {
        let panes: Vec<String> = (0..1200).map(|n| format!("%{n}")).collect();
        let ttys: Vec<String> = (0..1200)
            .map(|n| format!("/dev/ttys{:03}", n % 1000))
            .collect();
        let command = "node".to_owned();
        let runtime = panes
            .iter()
            .zip(&ttys)
            .map(|(pane, tty)| (pane, tty, &command, 7))
            .collect::<Vec<_>>();
        let chunks = ps_chunks(runtime);
        assert!(chunks.len() > 1);
        let mut owner = HashMap::new();
        let mut entries = 0;
        for (index, chunk) in chunks.iter().enumerate() {
            let argument = chunk
                .ttys
                .iter()
                .map(|tty| tty.trim_start_matches("/dev/"))
                .collect::<Vec<_>>()
                .join(",");
            assert!(argument.len() <= MAX_PS_TTY_ARGUMENT);
            for (_, tty, _, _) in &chunk.entries {
                assert_eq!(*owner.entry(tty.as_str()).or_insert(index), index);
                assert!(chunk.ttys.contains(tty));
            }
            entries += chunk.entries.len();
        }
        assert_eq!(entries, 1200);

        let small = ps_chunks(vec![(&panes[0], &ttys[0], &command, 7)]);
        assert_eq!(small.len(), 1);
    }
}
