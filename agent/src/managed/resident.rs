//! The coordinator's view of agent panes between ticks. It does what
//! `agent list` does whenever a pane changes, so attention events reach the
//! inbox while no command or management window runs, and it resolves the
//! events of runs whose pane is gone.
//!
//! A quiet tick starts no process on macOS: output to a pane updates its
//! tty's mtime, so the tick compares those. A `list-panes` runs when one
//! changed and every few ticks for new panes; the full pass (detection,
//! capture, tracked writes) runs only when that listing, a report (poke) or
//! time can have changed a state. Linux updates a tty's times at most every
//! 8 s, so there every tick lists the panes.

use super::operations::{STORE_NEWER, Store};
use super::{Agent, Manager};
use crate::bridge::{self, Event, PaneReason};
use crate::observation::now_ms;
use serde::Serialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

/// Times in quiet ticks, so a test's short tick shortens them all. At the
/// default 2 s tick: stand back 60 s, a full pass at least every 60 s, busy
/// for 30 s after a change, a run ended after 30 s missing, the store
/// reopened every 30 s, the panes listed at least every 10 s.
#[derive(Clone, Copy, Debug)]
struct Timing {
    /// How long the coordinator stands back from a pane whose unchanged
    /// screen another writer judged differently.
    stand_back: u64,
    /// A full pass at least this often, as a safety net. The one change
    /// without output, a report expiring, gets its own pass.
    pass_every: u64,
    /// Busy for this long after any change: ticks run twice as often.
    hot: u64,
    /// A run missing from successful looks for this long has ended.
    ended_after: u64,
    /// The store connection is dropped this often, so a replaced store is
    /// noticed.
    reopen: u64,
    /// The panes are listed at least this often, for panes that are new and
    /// so not yet watched through their tty.
    list_every: u64,
}

impl Timing {
    fn new(tick: Duration) -> Self {
        let tick = tick.as_millis() as u64;
        Self {
            stand_back: 30 * tick,
            pass_every: 30 * tick,
            hot: 15 * tick,
            ended_after: 15 * tick,
            reopen: 15 * tick,
            list_every: 5 * tick,
        }
    }
}

/// One line per pane. Output counts only for panes that hold an agent or
/// did (META or TRACKED), so a busy shell or `tail -f` does not wake the
/// watch; a new agent shows up as a new command or foreground group.
/// A window entering or leaving column mode, or a pane moving between
/// windows, changes `@masil-columns` and so the line.
pub(crate) const SIGNATURE: &str = "#{pane_id} #{masil_core_boot_id} #{pane_dead} #{masil_pty_generation} #{masil_foreground_pgid} #{pane_current_command} #{@masil-columns} #{?#{||:#{@masil-managed-agent},#{@masil-managed-observation}},#{pane_output_generation} #{pane_tty},- -}";
/// Whether output shows in a tty's mtime promptly enough to skip listing.
const TTY_TIMES: bool = cfg!(target_os = "macos");
/// Core dirty notifications are leading-edge; one pass per 300 ms keeps
/// their bounded-latency target while coalescing a busy pane's burst.
const BRIDGE_EVENT_PASS_MS: u64 = 300;

fn tty_mtime(path: &str) -> Option<i128> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec()))
}

#[derive(Clone, Debug, Default, PartialEq)]
struct PaneMemo {
    output: u64,
    tracked: String,
    /// Since when this process stands back from the pane.
    since: Option<u64>,
}

/// The pane option that is `1` on the pane of an agent in a column window
/// that needs attention, so a status-line format can count those that are
/// off screen.
const ATTENTION: &str = "@masil-attention";
/// The panes with their mark, to read the marks as the server has them.
const MARKS_FORMAT: &str = "#{pane_id} #{@masil-attention}";

/// A `MARKS_FORMAT` listing: every pane that exists and those marked `1`.
#[derive(Debug, Default, PartialEq, Eq)]
struct PaneMarks {
    existing: HashSet<String>,
    marked: HashSet<String>,
}

/// The panes of a `MARKS_FORMAT` listing. A line without a valid pane ID is
/// ignored; any value but exactly `1` is no mark.
fn pane_marks(listing: &str) -> PaneMarks {
    let mut marks = PaneMarks::default();
    for line in listing.lines() {
        let (pane, value) = line.split_once(' ').unwrap_or((line, ""));
        if crate::pane_id(pane).is_err() {
            continue;
        }
        marks.existing.insert(pane.to_owned());
        if value == "1" {
            marks.marked.insert(pane.to_owned());
        }
    }
    marks
}

/// The tmux command that reads the marks.
fn marks_argv() -> Vec<String> {
    ["list-panes", "-a", "-F", MARKS_FORMAT]
        .map(String::from)
        .to_vec()
}

/// Clears every mark the server has, for a watch that was aborted and so
/// left its marks: only the coordinator's watch writes them. Best effort.
pub(crate) async fn clear_all_marks<R, Fut>(mut run: R)
where
    R: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let Ok(listing) = run(marks_argv()).await else {
        return;
    };
    for argv in clear_argv(&pane_marks(&listing).marked) {
        let _ = run(argv).await;
    }
}

/// The panes that should carry a mark: those of agents in a column window
/// that need attention, among the panes that `existing` lists.
fn wanted_marks(agents: &[Agent], existing: &HashSet<String>) -> HashSet<String> {
    agents
        .iter()
        .filter(|agent| agent.columns && agent.needs_attention())
        .filter(|agent| existing.contains(&agent.pane_id))
        .map(|agent| agent.pane_id.clone())
        .collect()
}

/// The mark writes of one pass.
#[derive(Debug, Default, PartialEq, Eq)]
struct AttentionChange {
    /// Panes to mark, sorted.
    set: Vec<String>,
    /// Panes to unmark, sorted.
    unset: Vec<String>,
}

fn sorted(panes: impl Iterator<Item = String>) -> Vec<String> {
    let mut panes: Vec<String> = panes.collect();
    panes.sort();
    panes
}

/// The writes that turn the marks `marked` into `wanted`. A full pass takes
/// `marked` from the server, so every pane it unmarks exists.
fn attention_change(marked: &HashSet<String>, wanted: &HashSet<String>) -> AttentionChange {
    AttentionChange {
        set: sorted(wanted.difference(marked).cloned()),
        unset: sorted(marked.difference(wanted).cloned()),
    }
}

/// The write of a single-pane pass: only `pane`'s own mark, and only when
/// its agent is in the pass. `marked` is what this resident remembers, since
/// a single-pane pass reads nothing; the next full pass corrects a
/// difference from the server.
fn pane_change(marked: &HashSet<String>, pane: &str, agents: &[Agent]) -> AttentionChange {
    let Some(agent) = agents.iter().find(|agent| agent.pane_id == pane) else {
        return AttentionChange::default();
    };
    let wanted = agent.columns && agent.needs_attention();
    let mut change = AttentionChange::default();
    match (wanted, marked.contains(pane)) {
        (true, false) => change.set.push(pane.to_owned()),
        (false, true) => change.unset.push(pane.to_owned()),
        _ => {}
    }
    change
}

/// The `;`-separated tmux commands that write a change; empty when there is
/// nothing to write.
fn attention_argv(change: &AttentionChange) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();
    let mut command = |words: &[&str]| {
        if !argv.is_empty() {
            argv.push(";".into());
        }
        argv.extend(words.iter().map(|word| (*word).to_owned()));
    };
    for pane in &change.set {
        command(&["set-option", "-p", "-t", pane, ATTENTION, "1"]);
    }
    for pane in &change.unset {
        command(&["set-option", "-pu", "-t", pane, ATTENTION]);
    }
    argv
}

/// The commands that clear exactly the marks in `marked`, for the end of
/// the watch: one per pane, since a pane closed since the last full pass
/// fails its command, and a failed command drops the rest of its list.
fn clear_argv(marked: &HashSet<String>) -> Vec<Vec<String>> {
    sorted(marked.iter().cloned())
        .into_iter()
        .map(|pane| {
            attention_argv(&AttentionChange {
                set: Vec::new(),
                unset: vec![pane],
            })
        })
        .collect()
}

/// State a long-lived Manager keeps across passes.
pub(crate) struct Resident {
    timing: Timing,
    panes: Mutex<HashMap<String, PaneMemo>>,
    /// The panes this resident believes carry `@masil-attention`. A full
    /// pass replaces it with what it read and wrote; a single-pane pass and
    /// the end of the watch use it as it stands. It also tells a full pass
    /// that marks remain to clear once no window is in column mode.
    attention: Mutex<HashSet<String>>,
    /// The operation store, opened once and reused.
    pub(super) store: Arc<Mutex<Option<Store>>>,
    /// An inbox write needs the coordinator's badge, extension, and route
    /// follow-up even when it happened outside the current screen pass.
    inbox_dirty: AtomicBool,
    /// The coordinator has no inbox and serves only `--answers` runs: a pass
    /// collects, judges, and records the panes of those runs alone.
    answers_only: AtomicBool,
    stood_back: AtomicUsize,
    /// The pane and time of the last stand-back, for `status`.
    last_stood_back: Mutex<Option<(String, u64)>>,
    /// Core-ledger actions hold this while their preconditions and effect are
    /// in flight, so this watch does not rewrite TRACKED under them.
    action_locks: Arc<super::core_action::PaneActionLocks>,
}

impl Resident {
    fn new(tick: Duration, action_locks: Arc<super::core_action::PaneActionLocks>) -> Self {
        Self {
            timing: Timing::new(tick),
            panes: Mutex::new(HashMap::new()),
            attention: Mutex::new(HashSet::new()),
            store: Arc::new(Mutex::new(None)),
            inbox_dirty: AtomicBool::new(false),
            answers_only: AtomicBool::new(false),
            stood_back: AtomicUsize::new(0),
            last_stood_back: Mutex::new(None),
            action_locks,
        }
    }

    /// Whether this process may write the pane's tracked state. It may not
    /// while another writer changed TRACKED under the same output, which
    /// means the two judge one screen differently (different manifests).
    pub(super) fn may_write(&self, pane: &str, output: &str, tracked: &str, now: u64) -> bool {
        if self.action_locks.is_locked(pane) {
            return false;
        }
        let Ok(output) = output.parse::<u64>() else {
            return true;
        };
        let Ok(mut panes) = self.panes.lock() else {
            return true;
        };
        let (allowed, stood_back) = decide(
            panes.get_mut(pane),
            output,
            tracked,
            now,
            self.timing.stand_back,
        );
        if stood_back {
            self.stood_back.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut last) = self.last_stood_back.lock() {
                *last = Some((pane.to_owned(), now));
            }
        }
        allowed
    }

    pub(super) fn action_locked(&self, pane: &str) -> bool {
        self.action_locks.is_locked(pane)
    }

    /// Records what each agent pane holds after a pass.
    pub(super) fn remember(&self, agents: &[Agent], full: bool) {
        let Ok(mut panes) = self.panes.lock() else {
            return;
        };
        for agent in agents {
            let memo = panes.entry(agent.pane_id.clone()).or_default();
            if memo.output != agent.output_generation {
                memo.since = None;
            }
            memo.output = agent.output_generation;
            memo.tracked.clone_from(&agent.tracked_encoded);
        }
        if full {
            let present: HashSet<&str> =
                agents.iter().map(|agent| agent.pane_id.as_str()).collect();
            panes.retain(|pane, _| present.contains(pane.as_str()));
        }
    }

    /// The panes this resident believes carry a mark; empty if the lock is
    /// poisoned.
    fn remembered(&self) -> HashSet<String> {
        self.attention
            .lock()
            .map(|marked| marked.clone())
            .unwrap_or_default()
    }

    fn remember_marks(&self, marked: HashSet<String>) {
        if let Ok(mut state) = self.attention.lock() {
            *state = marked;
        }
    }

    /// After a full pass, makes `@masil-attention` `1` exactly on the panes
    /// of agents in a column window that need attention.
    ///
    /// `columns` is whether some pane of the inventory is in a column
    /// window. A pass with neither that nor a remembered mark sends nothing,
    /// so with column mode unused it costs nothing. Otherwise it trusts no
    /// memory: it reads the marks from the server (one invocation), sends
    /// the sets and unsets that differ in one more (none when there is no
    /// difference), and remembers the wanted marks. That finds a mark an
    /// earlier resident left and one that `layout columns off` removed. A
    /// coordinator that serves only `--answers` runs leaves other panes
    /// alone.
    ///
    /// `run` sends one tmux invocation and returns its output. A failed read
    /// leaves the memory as it is, so the next full pass reads again. A
    /// failed write may have written part of the list, so the memory then
    /// holds every pane that may carry a mark (those read and those wanted):
    /// the next full pass reads and settles them even once no window is in
    /// column mode.
    pub(super) async fn sync_attention<R, Fut>(&self, columns: bool, agents: &[Agent], run: R)
    where
        R: Fn(Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        if self.answers_only() || (!columns && self.remembered().is_empty()) {
            return;
        }
        let Ok(listing) = run(marks_argv()).await else {
            return;
        };
        let PaneMarks { existing, marked } = pane_marks(&listing);
        let wanted = wanted_marks(agents, &existing);
        let argv = attention_argv(&attention_change(&marked, &wanted));
        let written = argv.is_empty() || run(argv).await.is_ok();
        self.remember_marks(if written { wanted } else { &marked | &wanted });
    }

    /// After a single-pane pass, settles the mark of `pane` alone, from the
    /// remembered marks. It reads nothing and leaves every other pane to the
    /// next full pass, which also corrects what the memory has wrong. It
    /// sends nothing when the pane's agent is not in the pass, or when the
    /// pane's mark already matches. A failed write changes nothing.
    pub(super) async fn sync_pane_attention<R, Fut>(&self, pane: &str, agents: &[Agent], run: R)
    where
        R: FnOnce(Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        if self.answers_only() {
            return;
        }
        let change = pane_change(&self.remembered(), pane, agents);
        let argv = attention_argv(&change);
        if argv.is_empty() || run(argv).await.is_err() {
            return;
        }
        if let Ok(mut marked) = self.attention.lock() {
            marked.extend(change.set);
            for pane in &change.unset {
                marked.remove(pane);
            }
        }
    }

    /// When the watch stops, or turns to answers-only and stops writing
    /// marks: clears the remembered marks, so none outlives what keeps it
    /// right. Best effort; errors are ignored.
    pub(super) async fn clear_attention<R, Fut>(&self, mut run: R)
    where
        R: FnMut(Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        for argv in clear_argv(&self.remembered()) {
            let _ = run(argv).await;
        }
        self.remember_marks(HashSet::new());
    }

    /// Drops the volatile memo for a bridge-notified PTY replacement or pane
    /// removal. The following native pass remains the authority for the new
    /// binding and tracked state.
    pub(super) fn forget(&self, pane: &str) {
        if let Ok(mut panes) = self.panes.lock() {
            panes.remove(pane);
        }
    }

    pub(super) fn mark_inbox_dirty(&self) {
        self.inbox_dirty.store(true, Ordering::SeqCst);
    }

    fn take_inbox_dirty(&self) -> bool {
        self.inbox_dirty.swap(false, Ordering::SeqCst)
    }

    fn set_answers_only(&self, on: bool) {
        self.answers_only.store(on, Ordering::SeqCst);
    }

    pub(super) fn answers_only(&self) -> bool {
        self.answers_only.load(Ordering::SeqCst)
    }
}

/// `(allowed, newly stood back)` for one pane.
fn decide(
    memo: Option<&mut PaneMemo>,
    output: u64,
    tracked: &str,
    now: u64,
    stand_back: u64,
) -> (bool, bool) {
    let Some(memo) = memo.filter(|memo| memo.output == output) else {
        return (true, false);
    };
    if let Some(since) = memo.since {
        if now.saturating_sub(since) < stand_back {
            return (false, false);
        }
        // The period is over: judge again, so a writer that still disagrees
        // starts another one. At most one write per period goes through.
        memo.since = None;
    }
    if memo.tracked != tracked {
        memo.since = Some(now);
        return (false, true);
    }
    (true, false)
}

/// What the watch reports through the coordinator's `status`.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct WatchReport {
    pub ticks: u64,
    pub passes: u64,
    pub last_tick_ms: u64,
    pub last_pass_ms: u64,
    pub stood_back: usize,
    /// The pane and time of the last stand-back.
    pub last_stood_back: Option<(String, u64)>,
    pub ended_runs: u64,
    /// `--answers` runs being observed.
    pub observed: usize,
    pub last_error: Option<String>,
    pub last_error_ms: u64,
}

/// Signals between the coordinator and its watch.
#[derive(Default)]
pub(crate) struct WatchControl {
    /// A report or inbox write happened (poke), or a reload was asked for.
    pub wake: Notify,
    /// Re-read detection manifests before the next pass.
    pub reload: AtomicBool,
    /// A report or inbox write happened: look at the panes.
    pub poked: AtomicBool,
    /// Events were read: count again for the badge.
    pub recount: AtomicBool,
    /// The coordinator is ending: finish the current pass and return.
    pub stopping: AtomicBool,
    /// The inbox is off and an `--answers` run keeps the watch: the watch
    /// covers the panes of `--answers` runs only. Set by the supervisor.
    pub answers_only: AtomicBool,
    /// `agent notify test` waits here for the routes' results.
    pub test: Mutex<Option<tokio::sync::oneshot::Sender<serde_json::Value>>>,
    pub report: Mutex<WatchReport>,
    /// The badge was counted after a pass or a poke: inbox events may have
    /// been written (resident extensions read them then).
    pub inbox_changed: Arc<Notify>,
    /// Per-pane action ownership shared with the core-ledger RPC.
    pub action_locks: Arc<super::core_action::PaneActionLocks>,
    /// The core connection the badge publishes through when the core takes
    /// summaries. None leaves the badge on its server option.
    pub actions: Option<Arc<super::core_action::CoordinatorActions>>,
    /// 512-slot coordinator internal event bus (Gen 6).
    pub event_bus: Arc<crate::coordinator::CoordinatorEventBus>,
    /// Whether post-turn automatic checkpoints are active (D-01).
    pub auto_turn_checkpoint: AtomicBool,
    /// Phase 1A: deterministic post-turn audit enabled (D-01, D-02).
    pub audit_enabled: AtomicBool,
    /// Phase 1B: cross-worktree collision radar enabled (D-01, D-04).
    pub collision_enabled: AtomicBool,
    /// Phase 1C: circuit breaker & cache warmth guard enabled (D-01, D-05, D-06).
    pub guard_enabled: AtomicBool,
    /// Timestamp (ms) of the last debounced collision scan (3s debounce).
    pub last_collision_scan_ms: std::sync::atomic::AtomicU64,
}

/// Consume both inbox-change sources every iteration. These must be separate
/// swaps so a pending recount cannot leave a resident-store write behind.
/// Returns whether anything changed and whether a recount was requested.
fn take_inbox_changes(control: &WatchControl, resident: Option<&Resident>) -> (bool, bool) {
    let recounted = control.recount.swap(false, Ordering::SeqCst);
    let resident_dirty = resident.is_some_and(Resident::take_inbox_dirty);
    (recounted || resident_dirty, recounted)
}

/// A bounded reconnect schedule for bridge setup failures. The resident
/// never reconnects a watch in place: after loss it returns to the native
/// polling path until this timer permits a fresh, fenced subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BridgeRetry {
    next_at: u64,
    delay: u64,
}

impl Default for BridgeRetry {
    fn default() -> Self {
        Self {
            next_at: 0,
            delay: 1_000,
        }
    }
}

impl BridgeRetry {
    fn due(self, now: u64) -> bool {
        now >= self.next_at
    }

    fn failed(&mut self, now: u64) {
        self.next_at = now.saturating_add(self.delay);
        self.delay = self.delay.saturating_mul(2).min(30_000);
    }

    fn unavailable(&mut self, now: u64, recheck_after: u64) {
        self.next_at = now.saturating_add(recheck_after);
        self.delay = 1_000;
    }

    fn succeeded(&mut self) {
        *self = Self::default();
    }
}

enum BridgeCommand {
    Resubscribe(HashSet<String>),
}

enum BridgeNotice {
    Ready { scope: HashSet<String> },
    Event(Event),
    Failed(String),
}

/// The resident-side state of the bridge. It owns only observation tasks;
/// all state changes still go through `Manager::list` and its guards.
#[derive(Default)]
struct BridgeState {
    task: Option<tokio::task::JoinHandle<()>>,
    command: Option<mpsc::UnboundedSender<BridgeCommand>>,
    /// Bumped whenever a supervisor starts or is stopped. Notices carry the
    /// generation of the supervisor that sent them, and older ones are dropped.
    generation: u64,
    scope: HashSet<String>,
    scope_known: bool,
    core_boot_id: Option<String>,
    bridge_off_boot_id: Option<String>,
    healthy: bool,
    healthy_since: Option<u64>,
    changed: bool,
    needs_full_pass: bool,
    dirty_panes: HashSet<String>,
    last_event_pass: Option<u64>,
    /// The last event pass failed: wait for the ordinary tick instead of the
    /// event-spacing clamp, while fresh notices stay limited by last_event_pass.
    event_failed: bool,
    lifecycle_changed: bool,
    retry: BridgeRetry,
}

impl BridgeState {
    fn can_start(&self, now: u64) -> bool {
        self.scope_known
            && !self.healthy
            && self.task.is_none()
            && !self.bridge_is_off()
            && self.retry.due(now)
    }

    fn bridge_is_off(&self) -> bool {
        self.core_boot_id
            .as_ref()
            .is_some_and(|boot| self.bridge_off_boot_id.as_ref() == Some(boot))
    }

    fn observe_boot(&mut self, boot: Option<String>) {
        if self.core_boot_id == boot {
            return;
        }
        self.core_boot_id = boot;
        self.bridge_off_boot_id = None;
        self.retry.next_at = 0;
        self.healthy = false;
        self.healthy_since = None;
        self.stop_task();
    }

    fn start(
        &mut self,
        endpoint: bridge::Endpoint,
        notices: mpsc::UnboundedSender<(u64, BridgeNotice)>,
        control: Arc<WatchControl>,
    ) {
        self.stop_task();
        let (command, commands) = mpsc::unbounded_channel();
        self.command = Some(command);
        let scope = self.scope.clone();
        let generation = self.generation;
        self.task = Some(tokio::spawn(bridge_supervisor(
            endpoint, scope, generation, commands, notices, control,
        )));
    }

    fn set_scope(&mut self, scope: HashSet<String>) {
        let changed = self.scope != scope;
        self.scope_known = true;
        if !changed {
            return;
        }
        self.scope = scope.clone();
        self.healthy = false;
        self.healthy_since = None;
        if self
            .command
            .as_ref()
            .is_some_and(|command| command.send(BridgeCommand::Resubscribe(scope)).is_err())
        {
            self.stop_task();
        }
    }

    fn failed(&mut self, now: u64) {
        self.stop_task();
        self.healthy = false;
        self.healthy_since = None;
        self.retry.failed(now);
    }

    fn disabled(&mut self, now: u64, recheck_after: u64) {
        self.stop_task();
        self.healthy = false;
        self.healthy_since = None;
        self.bridge_off_boot_id.clone_from(&self.core_boot_id);
        self.retry.unavailable(now, recheck_after);
    }

    fn ready(&mut self, now: u64) {
        self.healthy = true;
        self.healthy_since = Some(now);
        // A Ready may have been drained before an unrelated select branch
        // continued, so it needs the same persistent pass marker as an event.
        self.changed = true;
        self.needs_full_pass = true;
    }

    fn reset_retry_after_stable_watch(&mut self, now: u64, pass_every: u64) {
        if self
            .healthy_since
            .is_some_and(|since| now.saturating_sub(since) >= pass_every)
        {
            self.retry.succeeded();
            self.healthy_since = None;
        }
    }

    fn note_event(&mut self, event: &Event) {
        self.changed = true;
        if let Event::Pane {
            pane_id,
            reason: PaneReason::ScreenDirty,
        } = event
            && self.scope.contains(pane_id)
            && !self.needs_full_pass
        {
            self.dirty_panes.insert(pane_id.clone());
        } else {
            self.needs_full_pass = true;
        }
    }

    fn signature_changed(&mut self) {
        self.changed = true;
        self.needs_full_pass = true;
    }

    fn event_pass_due(&self, now: u64) -> bool {
        self.changed
            && self
                .last_event_pass
                .is_none_or(|last| now.saturating_sub(last) >= BRIDGE_EVENT_PASS_MS)
    }

    fn targeted_dirty_pane(&self) -> Option<String> {
        if !self.changed || self.needs_full_pass || self.dirty_panes.len() != 1 {
            return None;
        }
        self.dirty_panes.iter().next().cloned()
    }

    fn pass_started(&mut self, now: u64) {
        if self.changed {
            self.last_event_pass = Some(now);
        }
        self.event_failed = false;
    }

    /// Keep the dirty marker for a later normal tick or fresh notice, but do
    /// not use this failed pass to schedule another short event retry.
    fn pass_failed(&mut self) {
        self.event_failed = true;
    }

    fn pass_succeeded(&mut self) {
        self.event_failed = false;
        self.changed = false;
        self.needs_full_pass = false;
        self.dirty_panes.clear();
    }

    fn stop_task(&mut self) {
        self.generation += 1;
        self.command = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for BridgeState {
    fn drop(&mut self) {
        self.stop_task();
    }
}

/// The persistent change marker survives a select branch that handles an
/// observer or notifier update before the next pass decision.
fn healthy_pass_needed(
    changed: bool,
    event_due: bool,
    forced: bool,
    expired: bool,
    safety_due: bool,
    sweep_due: bool,
) -> bool {
    (changed && event_due) || forced || expired || safety_due || sweep_due
}

/// The bridge's leading-edge dirty signal is rate-limited by the preceding
/// event pass. Do not let the ordinary quiet tick turn that short spacing into
/// a one-to-two-second delay.
fn bridge_wait_interval(
    interval: Duration,
    healthy: bool,
    changed: bool,
    failed: bool,
    last_event_pass: Option<u64>,
    now: u64,
) -> Duration {
    if !healthy || !changed || failed {
        return interval;
    }
    let Some(last_event_pass) = last_event_pass else {
        return interval;
    };
    let remaining = BRIDGE_EVENT_PASS_MS.saturating_sub(now.saturating_sub(last_event_pass));
    interval.min(Duration::from_millis(remaining))
}

/// State which makes the historical fixed tick necessary even while the
/// bridge is connected. A busy or hot pass deliberately keeps its old polling
/// cadence; this only stretches genuinely quiet healthy time.
#[derive(Clone, Copy)]
struct HealthyBridgeWaitState {
    healthy: bool,
    busy: bool,
    hot_until: u64,
    retry: bool,
    inbox_dirty: bool,
    changed: bool,
    event_failed: bool,
    last_event_pass: Option<u64>,
    /// Upper bound for one healthy idle sleep.
    longest_wait: Duration,
}

/// Absolute millisecond deadlines for work that otherwise used to wait for
/// the next quiet tick. `None` means that optional work is not scheduled.
#[derive(Clone, Copy)]
struct HealthyBridgeDeadlines {
    periodic: u64,
    reopen: u64,
    list: u64,
    pass: u64,
    sweep: u64,
    report_expiry: Option<u64>,
    badge_retry: Option<u64>,
    report_retry: Option<u64>,
    report_accept: Option<u64>,
    prompt_expiry: Option<u64>,
    stable_watch: Option<u64>,
}

impl HealthyBridgeDeadlines {
    fn earliest(self) -> Option<u64> {
        [
            Some(self.periodic),
            Some(self.reopen),
            Some(self.list),
            Some(self.pass),
            Some(self.sweep),
            self.report_expiry,
            self.badge_retry,
            self.report_retry,
            self.report_accept,
            self.prompt_expiry,
            self.stable_watch,
        ]
        .into_iter()
        .flatten()
        .min()
    }
}

/// Chooses the next wait without turning a healthy, quiet coordinator back
/// into a fixed-tick poller. This runs after the current iteration's work, so
/// an ordinary deadline still in the past means its next time is unknown
/// (usually a failed attempt); use the historical tick instead of spinning.
fn healthy_bridge_wait_interval(
    interval: Duration,
    now: u64,
    state: HealthyBridgeWaitState,
    deadlines: HealthyBridgeDeadlines,
) -> Duration {
    let fallback = bridge_wait_interval(
        interval,
        state.healthy,
        state.changed,
        state.event_failed,
        state.last_event_pass,
        now,
    );
    if !state.healthy || state.busy || now < state.hot_until || state.retry || state.inbox_dirty {
        return fallback;
    }

    let event_at = if state.changed {
        if state.event_failed {
            return fallback;
        }
        let Some(last_event_pass) = state.last_event_pass else {
            return fallback;
        };
        Some(last_event_pass.saturating_add(BRIDGE_EVENT_PASS_MS))
    } else {
        None
    };
    // A coalesced bridge event is actionable now, unlike an ordinary timer
    // which has just failed to advance and must retain its tick retry.
    if event_at.is_some_and(|at| at <= now) {
        return Duration::ZERO;
    }

    let deadline = match (deadlines.earliest(), event_at) {
        (Some(left), Some(right)) => left.min(right),
        (Some(deadline), None) | (None, Some(deadline)) => deadline,
        // All permanent coordinator duties above are known. Keep the fixed
        // tick if that invariant ever changes rather than sleeping forever.
        (None, None) => return fallback,
    };
    if deadline <= now {
        return fallback;
    }
    // A wall clock stepped back would push every deadline away; never sleep
    // longer than the signature audit interval.
    Duration::from_millis(deadline - now).min(state.longest_wait)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PostPassInboxActions {
    count: bool,
    signal: bool,
    notify: bool,
}

/// A successful screen pass is the only producer that does not poke the
/// resident after changing its own inbox. Keep its three follow-up actions
/// together so a new attention event cannot leave a stale badge or extension.
fn post_pass_inbox_actions(pass_succeeded: bool, inbox_effects: bool) -> PostPassInboxActions {
    let changed = pass_succeeded && inbox_effects;
    PostPassInboxActions {
        count: changed,
        signal: changed,
        notify: changed,
    }
}

fn bridge_notice(
    notices: &mpsc::UnboundedSender<(u64, BridgeNotice)>,
    control: &WatchControl,
    generation: u64,
    notice: BridgeNotice,
) -> bool {
    let sent = notices.send((generation, notice)).is_ok();
    if sent {
        // The resident's wake path debounces (50 ms with a healthy bridge).
        control.wake.notify_one();
    }
    sent
}

async fn bridge_watches(
    endpoint: &bridge::Endpoint,
    scope: &HashSet<String>,
) -> Result<Vec<bridge::Watch>, bridge::Error> {
    let lifecycle = bridge::Client::connect(endpoint, "resident-lifecycle-hello")
        .await?
        .watch("resident-lifecycle-watch", Vec::new(), true)
        .await?;
    let mut watches = vec![lifecycle];
    let mut panes: Vec<_> = scope.iter().cloned().collect();
    panes.sort_unstable();
    for (index, shard) in panes.chunks(bridge::MAX_WATCH_PANES).enumerate() {
        let hello = format!("resident-scope-{index}-hello");
        let watch = format!("resident-scope-{index}-watch");
        watches.push(
            bridge::Client::connect(endpoint, &hello)
                .await?
                .watch(&watch, shard.to_vec(), false)
                .await?,
        );
    }
    Ok(watches)
}

enum BridgeSupervisorOutcome {
    Resubscribe(HashSet<String>),
    Failed(bridge::Error),
    Stopped,
}

/// Keeps all watch sockets for a resident together. Any stream loss invalidates
/// the complete bridge projection: continuing with only lifecycle or only a
/// subset of panes would hide a missed dirty/lifecycle transition.
async fn bridge_supervisor(
    endpoint: bridge::Endpoint,
    mut scope: HashSet<String>,
    generation: u64,
    mut commands: mpsc::UnboundedReceiver<BridgeCommand>,
    notices: mpsc::UnboundedSender<(u64, BridgeNotice)>,
    control: Arc<WatchControl>,
) {
    loop {
        let watches = match bridge_watches(&endpoint, &scope).await {
            Ok(watches) => watches,
            Err(error) => {
                bridge_notice(
                    &notices,
                    &control,
                    generation,
                    BridgeNotice::Failed(error.to_string()),
                );
                return;
            }
        };
        if !bridge_notice(
            &notices,
            &control,
            generation,
            BridgeNotice::Ready {
                scope: scope.clone(),
            },
        ) {
            return;
        }
        let (events, mut received) = mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        for mut watch in watches {
            let events = events.clone();
            tasks.spawn(async move {
                loop {
                    match watch.next().await {
                        Ok(event) => {
                            if events.send(Ok(event)).is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            let _ = events.send(Err(error));
                            return;
                        }
                    }
                }
            });
        }
        drop(events);
        let outcome = loop {
            tokio::select! {
                // A watch task sends its error and returns in one poll. Read the
                // channel first so the real cause wins over "task ended".
                biased;
                command = commands.recv() => match command {
                    Some(BridgeCommand::Resubscribe(scope)) => {
                        break BridgeSupervisorOutcome::Resubscribe(scope);
                    }
                    None => break BridgeSupervisorOutcome::Stopped,
                },
                event = received.recv() => match event {
                    Some(Ok(event)) => {
                        if matches!(event, Event::ServerExiting) {
                            break BridgeSupervisorOutcome::Failed(bridge::Error::Lost("server exiting".into()));
                        }
                        if !bridge_notice(&notices, &control, generation, BridgeNotice::Event(event)) {
                            break BridgeSupervisorOutcome::Stopped;
                        }
                    }
                    Some(Err(error)) => break BridgeSupervisorOutcome::Failed(error),
                    None => break BridgeSupervisorOutcome::Failed(bridge::Error::Lost("all bridge watch tasks ended".into())),
                },
                joined = tasks.join_next() => match joined {
                    Some(Ok(())) => break BridgeSupervisorOutcome::Failed(bridge::Error::Lost("bridge watch task ended".into())),
                    Some(Err(error)) => break BridgeSupervisorOutcome::Failed(bridge::Error::Lost(format!("bridge watch task failed: {error}"))),
                    None => break BridgeSupervisorOutcome::Failed(bridge::Error::Lost("all bridge watch tasks ended".into())),
                },
            }
        };
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        match outcome {
            BridgeSupervisorOutcome::Resubscribe(next) => scope = next,
            BridgeSupervisorOutcome::Failed(error) => {
                bridge_notice(
                    &notices,
                    &control,
                    generation,
                    BridgeNotice::Failed(error.to_string()),
                );
                return;
            }
            BridgeSupervisorOutcome::Stopped => return,
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct BridgeEventAction {
    lifecycle_changed: bool,
    invalidate_pane: Option<String>,
}

/// The bridge only says that a native object changed. It does not mutate an
/// agent projection; this describes which cache reset and pass are needed.
fn bridge_event_action(event: &Event) -> BridgeEventAction {
    match event {
        Event::Pane { pane_id, reason } => BridgeEventAction {
            lifecycle_changed: matches!(reason, PaneReason::Created | PaneReason::Removed),
            invalidate_pane: matches!(reason, PaneReason::PtyChanged | PaneReason::Removed)
                .then(|| pane_id.clone()),
        },
        // A launch status is consumed by the action coordinator. It does not
        // describe a new authoritative lifecycle transition for the resident
        // projection, so seeing it must not tear down the lifecycle watch.
        Event::Launch(_) => BridgeEventAction::default(),
        Event::WindowRemoved { .. } | Event::SessionRemoved { .. } => BridgeEventAction {
            lifecycle_changed: true,
            invalidate_pane: None,
        },
        Event::ServerExiting => BridgeEventAction::default(),
    }
}

impl Manager {
    /// The coordinator's Manager: it keeps per-pane memory and one store
    /// connection, and never pokes itself. `tick` is the quiet watch tick.
    pub(crate) fn resident(
        socket: std::path::PathBuf,
        tick: Duration,
        action_locks: Arc<super::core_action::PaneActionLocks>,
    ) -> Result<Self, String> {
        let mut manager = Self::new(socket, None)?;
        manager.resident = Some(Resident::new(tick, action_locks));
        Ok(manager)
    }

    pub(super) fn is_resident(&self) -> bool {
        self.resident.is_some()
    }

    /// Runs `work` on the resident store, opening it first if needed. None
    /// when the inbox is off or the store is missing.
    pub(super) async fn with_resident_store<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> Result<T, String> + Send + 'static,
    ) -> Result<Option<T>, String> {
        let Some(resident) = &self.resident else {
            return Ok(None);
        };
        let cached = resident.store.clone();
        let open = cached.lock().map(|store| store.is_some()).unwrap_or(false);
        let instance = if open {
            None
        } else {
            match self.inbox_instance().await {
                Some(instance) => Some(instance),
                None => return Ok(None),
            }
        };
        let socket = self.native.socket.clone();
        tokio::task::spawn_blocking(move || {
            let mut guard = cached.lock().map_err(|_| "resident store lock poisoned")?;
            if guard.is_none() {
                let Some(instance) = instance else {
                    return Ok(None);
                };
                *guard = Store::open_existing(&socket, &instance)?;
            }
            let Some(store) = guard.as_mut() else {
                return Ok(None);
            };
            let result = work(store);
            if result.is_err() {
                // Reopen next time; a replaced or broken file is not reused.
                *guard = None;
            }
            result.map(Some)
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

/// Lowercase SHA-256 hex of the bytes `list-panes -a -F SIGNATURE` prints,
/// which is also what the core's `format_digest` answers.
fn signature_digest(output: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(output.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Stores `digest` as the healthy path's previous digest and says whether it
/// differs from the one before.
fn note_digest(previous: &mut String, digest: String) -> bool {
    let changed = digest != *previous;
    *previous = digest;
    changed
}

/// The core's digest when it has one, else the hash of the listed output.
async fn digest_or_list(
    core: Option<String>,
    list: impl std::future::Future<Output = Result<String, String>>,
) -> Result<String, String> {
    match core {
        Some(digest) => Ok(digest),
        None => list.await.map(|output| signature_digest(&output)),
    }
}

/// The healthy-bridge signature as a digest. The core answers on the action
/// connection when it is free and capable; otherwise this tick lists panes.
pub(crate) async fn healthy_signature(
    actions: Option<&super::core_action::CoordinatorActions>,
    list: impl std::future::Future<Output = Result<String, String>>,
) -> Result<String, String> {
    let core = match actions {
        Some(actions) => actions
            .format_digest(SIGNATURE, None)
            .await
            .map(|answer| answer.digest),
        None => None,
    };
    digest_or_list(core, list).await
}

/// Watches the agent panes of the coordinator's server until `stopping` is
/// set or `stop` fires. `base` is the quiet tick; ticks run twice as often
/// while busy.
pub(crate) async fn watch(
    mut manager: Manager,
    control: Arc<WatchControl>,
    base: Duration,
    log: impl Fn(&str),
    stop: Arc<Notify>,
) {
    let timing = Timing::new(base);
    let mut errors = ErrorLog::default();
    let mut previous = String::new();
    // Healthy-bridge digests only; the unhealthy path keeps the raw `previous`.
    let mut previous_digest = String::new();
    let mut previous_panes = HashSet::new();
    let mut last_pass = 0_u64;
    let mut last_list = 0_u64;
    let mut ttys: HashMap<String, Option<i128>> = HashMap::new();
    let mut held = false;
    let mut retry = false;
    let mut expiry: Option<u64> = None;
    let mut last_sweep = 0_u64;
    let mut last_reopen = now_ms();
    let mut hot_until = 0;
    let mut busy = false;
    let mut absent: HashMap<String, u64> = HashMap::new();
    let mut stood_back = 0;
    let mut last_answers_only = false;
    let mut badge = Badge::read(&manager, control.actions.clone()).await;
    let mut first = true;
    // `--answers` OpenCode runs: their tasks read the servers, this loop
    // writes what they find (observe.rs).
    let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
    let mut observers = super::observe::Observers::new(base);
    let mut reports = Reports::default();
    let (bridge_notices, mut bridge_events) = mpsc::unbounded_channel();
    let mut bridge = BridgeState::default();
    let observer = super::Observer::current();
    let mut notifier = crate::notify::Notifier::new(manager.native.clone());
    let mut next_tick: Option<tokio::time::Instant> = None;
    let mut last_agent_states: HashMap<String, AgentWatchState> = HashMap::new();
    let mut turn_seqs: HashMap<String, u64> = HashMap::new();
    let mut states_seeded = false;
    let mut hook_inbox_seq: Option<i64> = None;
    loop {
        let interval = if busy || now_ms() < hot_until {
            (base / 2).max(Duration::from_millis(100))
        } else {
            base
        };
        // A badge value held back by the once-a-second limit is written as
        // soon as the second is over.
        let interval = badge
            .retry_in(now_ms())
            .map_or(interval, |retry| interval.min(retry));
        let interval = reports
            .retry_in(now_ms())
            .map_or(interval, |retry| interval.min(retry));
        let mut force_pass = first || retry;
        if process_bridge_notices(
            &mut bridge,
            &mut bridge_events,
            BridgeNoticeContext {
                manager: &manager,
                observers: &mut observers,
                reports: &mut reports,
                errors: &mut errors,
                log: &log,
                control: &control,
            },
            now_ms(),
        ) && !bridge.healthy
        {
            force_pass = true;
        }
        let now = now_ms();
        let interval = healthy_bridge_wait_interval(
            interval,
            now,
            HealthyBridgeWaitState {
                healthy: bridge.healthy,
                busy,
                hot_until,
                retry,
                inbox_dirty: manager
                    .resident
                    .as_ref()
                    .is_some_and(|resident| resident.inbox_dirty.load(Ordering::SeqCst)),
                changed: bridge.changed,
                event_failed: bridge.event_failed,
                last_event_pass: bridge.last_event_pass,
                longest_wait: Duration::from_millis(timing.list_every),
            },
            HealthyBridgeDeadlines {
                // The periodic badge reread also reloads notification
                // settings and claims any queued notification events.
                periodic: badge.reread_at.saturating_add(timing.ended_after),
                reopen: last_reopen.saturating_add(timing.reopen),
                list: last_list.saturating_add(timing.list_every),
                pass: last_pass.saturating_add(timing.pass_every),
                sweep: last_sweep.saturating_add(timing.ended_after),
                report_expiry: expiry,
                badge_retry: badge.retry_at(),
                report_retry: reports.retry_at(),
                report_accept: reports.accept_at(),
                prompt_expiry: reports.prompt_expiry_at(),
                stable_watch: bridge
                    .healthy_since
                    .map(|since| since.saturating_add(timing.pass_every)),
            },
        );
        if !first {
            // Updates are handled between ticks without moving the next one.
            let candidate = tokio::time::Instant::now() + interval;
            let deadline =
                next_tick.map_or(candidate, |at: tokio::time::Instant| at.min(candidate));
            let deadline = manager
                .locations
                .cache
                .next_deadline()
                .map(tokio::time::Instant::from_std)
                .map_or(deadline, |location| {
                    deadline.min(location.max(tokio::time::Instant::now() + Duration::from_secs(1)))
                });
            next_tick = Some(deadline);
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => {}
                _ = manager.locations.wake.notified() => {}
                _ = control.wake.notified() => {
                    // Several pokes in a burst make one pass. A healthy bridge
                    // already coalesces screen changes in the core and event
                    // passes keep their 300 ms spacing, so a short wait
                    // is enough there (B-13: an active pane within 500 ms).
                    let debounce = if bridge.healthy { 50 } else { 250 };
                    tokio::time::sleep(Duration::from_millis(debounce)).await;
                }
                Some(update) = received.recv() => {
                    if let Some(observer) = observer {
                        reports.apply(&manager, update, observer).await;
                    }
                    continue;
                }
                Some(outcome) = notifier.outcomes.recv() => {
                    if let Err(error) = record_outcome(&manager, outcome).await {
                        errors.note(&error, &log, &control);
                    }
                    continue;
                }
            }
            next_tick = None;
            if process_bridge_notices(
                &mut bridge,
                &mut bridge_events,
                BridgeNoticeContext {
                    manager: &manager,
                    observers: &mut observers,
                    reports: &mut reports,
                    errors: &mut errors,
                    log: &log,
                    control: &control,
                },
                now_ms(),
            ) && !bridge.healthy
            {
                force_pass = true;
            }
        }
        first = false;
        if control.stopping.load(Ordering::SeqCst) {
            bridge.stop_task();
            observers.stop();
            badge.clear(&manager).await;
            while let Ok(outcome) = notifier.outcomes.try_recv() {
                let _ = record_outcome(&manager, outcome).await;
            }
            // Marks nothing keeps right any more come off with the badge,
            // after the stored outcomes: the stop waits only so long.
            if let Some(resident) = &manager.resident {
                resident
                    .clear_attention(|args| manager.command_owned(args))
                    .await;
            }
            return;
        }
        let test = control.test.lock().ok().and_then(|mut slot| slot.take());
        if let Some(reply) = test {
            notify_test(&manager, &mut notifier, reply).await;
        }
        if let Some(observer) = observer {
            reports.flush(&manager, observer).await;
        }
        let answers_only = control.answers_only.load(Ordering::SeqCst);
        if let Some(resident) = &manager.resident {
            resident.set_answers_only(answers_only);
        }
        if manager.locations.cache.take_dirty() || manager.locations.cache.refresh_due() {
            // Display metadata gets its own identity-only pass. It must not
            // manufacture screen observations merely because Git completed.
            let _ = manager.refresh_location_titles().await;
        }
        if answers_only != last_answers_only {
            // The set of panes to watch changed: look at all of them again.
            last_answers_only = answers_only;
            force_pass = true;
            // Answers-only writes no marks, so the ones written stay wrong.
            if answers_only && let Some(resident) = &manager.resident {
                resident
                    .clear_attention(|args| manager.command_owned(args))
                    .await;
                // A new resident remembers no marks, so also clear the ones
                // an earlier resident left on the server.
                clear_all_marks(|args| manager.command_owned(args)).await;
            }
        }
        let poked = control.poked.swap(false, Ordering::SeqCst);
        let (inbox_changed, recounted) = take_inbox_changes(&control, manager.resident.as_ref());
        if recounted {
            badge.recount_requested();
        }
        force_pass |= poked;
        // `agent prompt` pokes once it has delivered.
        reports.accept(&manager, poked || inbox_changed).await;
        if control.reload.swap(false, Ordering::SeqCst) {
            if let Err(error) = manager.reload() {
                errors.note(&error, &log, &control);
            }
            notifier.reload();
            force_pass = true;
        }
        let started = now_ms();
        // Its own clock: passes count often while agents work, and the
        // shown value must still be read back now and then.
        let periodic = started.saturating_sub(badge.reread_at) >= timing.ended_after;
        if periodic {
            badge.reread_at = started;
            badge.reread(&manager).await;
            // An edited notify.toml applies within this period.
            notifier.recheck();
            if let Err(error) = notify(&manager, &mut notifier).await {
                errors.note(&error, &log, &control);
            }
        }
        if periodic
            || poked
            || inbox_changed
            || badge.retry_in(started).is_some_and(|retry| retry.is_zero())
        {
            badge.count(&manager, started).await;
            if poked || inbox_changed {
                control.inbox_changed.notify_one();
                if !periodic && let Err(error) = notify(&manager, &mut notifier).await {
                    errors.note(&error, &log, &control);
                }
            }
        }
        if started.saturating_sub(last_reopen) >= timing.reopen {
            if let Some(resident) = &manager.resident
                && let Ok(mut store) = resident.store.lock()
            {
                *store = None;
            }
            last_reopen = started;
        }
        bridge.reset_retry_after_stable_watch(started, timing.pass_every);
        if bridge.can_start(started) {
            match manager.bridge_endpoint().await {
                Ok(Some(endpoint)) => {
                    bridge.start(endpoint, bridge_notices.clone(), control.clone());
                }
                Ok(None) => bridge.disabled(started, timing.pass_every),
                Err(error) => {
                    bridge.failed(started);
                    errors.note(&format!("bridge endpoint: {error}"), &log, &control);
                }
            }
        }
        let expired = expiry.is_some_and(|at| started >= at);
        // The bridge carries pane output and lifecycle changes, but the
        // lightweight signature still catches a new foreground agent in an
        // unscoped pane. It is 5x less frequent than the old Linux path.
        let bridge_healthy = bridge.healthy;
        let signature_changed =
            if bridge_healthy && started.saturating_sub(last_list) >= timing.list_every {
                match healthy_signature(
                    control.actions.as_deref(),
                    manager.listing(&["list-panes", "-a", "-F", SIGNATURE]),
                )
                .await
                {
                    Ok(digest) => {
                        last_list = started;
                        note_digest(&mut previous_digest, digest)
                    }
                    Err(error) => {
                        errors.note(&error, &log, &control);
                        false
                    }
                }
            } else {
                false
            };
        if signature_changed {
            bridge.signature_changed();
        }
        let bridge_event_due = bridge.event_pass_due(started);
        let bridge_safety_due =
            bridge_healthy && started.saturating_sub(last_pass) >= timing.pass_every;
        let bridge_sweep_due =
            bridge_healthy && started.saturating_sub(last_sweep) >= timing.ended_after;
        let (changed, manageable, fallback_panes) = if bridge_healthy {
            if !healthy_pass_needed(
                bridge.changed,
                bridge_event_due,
                force_pass,
                expired,
                bridge_safety_due,
                bridge_sweep_due,
            ) {
                if let Ok(mut report) = control.report.lock() {
                    report.ticks += 1;
                    report.last_tick_ms = started;
                }
                continue;
            }
            (bridge.changed, true, None)
        } else {
            // Read before listing, so output between the two is a change at
            // the next tick rather than lost. This is the pre-bridge polling
            // behavior and remains the complete fallback after stream loss.
            let stamps: HashMap<String, Option<i128>> = ttys
                .keys()
                .map(|tty| (tty.clone(), tty_mtime(tty)))
                .collect();
            let quiet = TTY_TIMES && stamps == ttys;
            let due = !quiet
                || force_pass
                || expired
                || started.saturating_sub(last_list) >= timing.list_every
                || started.saturating_sub(last_pass) >= timing.pass_every
                || started.saturating_sub(last_sweep) >= timing.ended_after;
            if !due {
                if let Ok(mut report) = control.report.lock() {
                    report.ticks += 1;
                    report.last_tick_ms = started;
                }
                continue;
            }
            let signature = match manager
                .listing(&["list-panes", "-a", "-F", SIGNATURE])
                .await
            {
                Ok(signature) => signature,
                Err(error) => {
                    errors.note(&error, &log, &control);
                    continue;
                }
            };
            last_list = started;
            // Seed the healthy path's digest, so the first healthy tick after
            // this one does not see a change from an empty digest.
            previous_digest = signature_digest(&signature);
            let changed = signature != previous;
            let listed: HashMap<String, Option<i128>> = signature
                .lines()
                .filter_map(|line| line.rsplit(' ').next())
                .filter(|tty| tty.starts_with('/'))
                .map(|tty| {
                    let stamp = stamps.get(tty).copied().unwrap_or_else(|| tty_mtime(tty));
                    (tty.to_owned(), stamp)
                })
                .collect();
            // A tty written but not yet read by the server lists the old
            // output generation: keep the old times once, so the next tick
            // looks again.
            if !changed
                && !held
                && listed
                    .iter()
                    .any(|(tty, stamp)| ttys.get(tty).is_some_and(|old| old != stamp))
            {
                held = true;
                ttys = listed
                    .into_iter()
                    .map(|(tty, stamp)| {
                        let old = ttys.get(&tty).copied().unwrap_or(stamp);
                        (tty, old)
                    })
                    .collect();
            } else {
                held = false;
                ttys = listed;
            }
            // Over the limit `collect` refuses; looking again every tick
            // would only start processes. `collect` also refuses more agent
            // panes than it manages, which a signature cannot tell apart.
            // A linked or grouped window lists its panes once per session, so
            // count distinct pane ids (the first field), as the CLI does.
            let manageable = signature
                .lines()
                .filter_map(|line| line.split(' ').next())
                .collect::<HashSet<_>>()
                .len()
                <= super::MAX_INVENTORY_PANES;
            if !manageable {
                errors.note(
                    "too_many_panes: masil reads at most 4096 panes per server",
                    &log,
                    &control,
                );
            }
            let panes = signature
                .lines()
                .filter_map(|line| line.split(' ').next())
                .map(str::to_owned)
                .collect();
            (changed, manageable, Some((signature, panes)))
        };
        let targeted_pane = if bridge_healthy
            && bridge_event_due
            && !force_pass
            && !expired
            && !bridge_safety_due
            && !bridge_sweep_due
        {
            bridge.targeted_dirty_pane()
        } else {
            None
        };
        let pass = if bridge_healthy {
            healthy_pass_needed(
                bridge.changed,
                bridge_event_due,
                force_pass,
                expired,
                bridge_safety_due,
                bridge_sweep_due,
            )
        } else {
            manageable
                && (changed
                    || force_pass
                    || expired
                    || started.saturating_sub(last_pass) >= timing.pass_every)
        };
        let mut pass_succeeded = false;
        let mut pass_inbox_effects = false;
        if pass {
            if bridge_healthy && bridge.changed {
                bridge.pass_started(started);
            }
            if let Some(pane) = targeted_pane {
                match manager.resident_collect_pane(&pane).await {
                    Ok((agents, inbox_effects)) => {
                        emit_pass_events(
                            &manager,
                            &control,
                            &agents,
                            false,
                            &mut last_agent_states,
                            &mut turn_seqs,
                            &mut states_seeded,
                        );
                        reports.replace_pane(&pane, &agents);
                        observers
                            .sync_pane(&manager, &pane, &agents, &updates)
                            .await;
                        retry = false;
                        if let Ok(mut report) = control.report.lock() {
                            report.observed = observers.len();
                            report.passes += 1;
                            report.last_pass_ms = now_ms();
                        }
                        pass_inbox_effects = inbox_effects;
                        pass_succeeded = true;
                    }
                    Err(error) => {
                        errors.note(&error, &log, &control);
                        retry = !retry;
                    }
                }
            } else {
                match manager.resident_list().await {
                    Ok((agents, bridge_scope, core_boot_id, inbox_effects)) => {
                        emit_pass_events(
                            &manager,
                            &control,
                            &agents,
                            true,
                            &mut last_agent_states,
                            &mut turn_seqs,
                            &mut states_seeded,
                        );
                        retry = false;
                        reports.panes = agents
                            .iter()
                            .filter(|agent| super::observe::observable(agent))
                            .map(|agent| (agent.run.clone(), agent.pane_id.clone()))
                            .collect();
                        reports.agents = agents
                            .iter()
                            .filter(|agent| super::observe::observable(agent))
                            .map(|agent| (agent.run.clone(), agent.clone()))
                            .collect();
                        observers.sync(&manager, &agents, &updates).await;
                        if let Ok(mut report) = control.report.lock() {
                            report.observed = observers.len();
                        }
                        // A blocked agent may wait for hours and its event is
                        // already written; only work changes on its own.
                        busy = agents.iter().any(|agent| agent.state == "working");
                        notifier.names = agents
                            .iter()
                            .map(|agent| (agent.run.clone(), agent.name.clone()))
                            .collect();
                        expiry = report_expiry(&agents, now_ms());
                        bridge.observe_boot(core_boot_id);
                        bridge.set_scope(bridge_scope);
                        if let Ok(mut report) = control.report.lock() {
                            report.passes += 1;
                            report.last_pass_ms = now_ms();
                        }
                        pass_inbox_effects = inbox_effects;
                        pass_succeeded = true;
                    }
                    Err(error) => {
                        errors.note(&error, &log, &control);
                        // Once more at the next tick, then wait for the next
                        // change: the change that called this pass is not lost,
                        // and a lasting failure does not start a process a tick.
                        retry = !retry;
                    }
                }
            }
            last_pass = started;
            if changed {
                hot_until = now_ms() + timing.hot;
            }
        }
        if bridge_healthy && pass {
            if pass_succeeded {
                bridge.pass_succeeded();
            } else if bridge.changed {
                bridge.pass_failed();
            }
        }
        let inbox_actions = post_pass_inbox_actions(pass_succeeded, pass_inbox_effects);
        if inbox_actions.count {
            // The pass's own inbox writes also marked the resident dirty; the
            // follow-up below covers them, so the next loop need not repeat
            // it. Nothing else writes the inbox on this task in between.
            if let Some(resident) = &manager.resident {
                resident.take_inbox_dirty();
            }
            badge.count(&manager, now_ms()).await;
        }
        if inbox_actions.signal {
            control.inbox_changed.notify_one();
            dispatch_local_inbox_hooks(&manager.native.socket, &mut hook_inbox_seq).await;
        }
        if poked || inbox_changed {
            dispatch_local_inbox_hooks(&manager.native.socket, &mut hook_inbox_seq).await;
        }
        if inbox_actions.notify
            && let Err(error) = notify(&manager, &mut notifier).await
        {
            errors.note(&error, &log, &control);
        }
        // The first successful pass is what discovers the managed pane scope.
        // Start its lifecycle stream immediately instead of waiting a quiet
        // tick before the initial bridge handshake.
        let bridge_now = now_ms();
        if bridge.can_start(bridge_now) {
            match manager.bridge_endpoint().await {
                Ok(Some(endpoint)) => {
                    bridge.start(endpoint, bridge_notices.clone(), control.clone());
                }
                Ok(None) => bridge.disabled(bridge_now, timing.pass_every),
                Err(error) => {
                    bridge.failed(bridge_now);
                    errors.note(&format!("bridge endpoint: {error}"), &log, &control);
                }
            }
        }
        let sweep_due = if bridge_healthy {
            bridge_sweep_due || (pass_succeeded && bridge.lifecycle_changed)
        } else {
            fallback_panes.as_ref().is_some_and(|(_, panes)| {
                manageable
                    && (panes != &previous_panes
                        || started.saturating_sub(last_sweep) >= timing.ended_after)
            })
        };
        if sweep_due {
            last_sweep = started;
            // A failed sweep follows the existing timed retry cadence instead
            // of turning one lifecycle event into a list-panes loop.
            if bridge_healthy {
                bridge.lifecycle_changed = false;
            }
            match sweep(&manager, &mut absent, started, timing.ended_after).await {
                Ok(ended) => {
                    if let Ok(mut report) = control.report.lock() {
                        report.ended_runs += ended as u64;
                    }
                    // The sweep resolved events outside a screen pass, so the
                    // badge is recounted in the next iteration, not at the
                    // periodic reread. `ended` is nonzero only after the
                    // resident store ran the work, so the resident exists.
                    if ended > 0
                        && let Some(resident) = &manager.resident
                    {
                        resident.mark_inbox_dirty();
                    }
                }
                Err(error) => {
                    if error.starts_with(STORE_NEWER) {
                        log(&format!("{error}; a newer masil-agent must take over"));
                        // The watch ends here, so its marks come off as they
                        // do on a normal stop.
                        if let Some(resident) = &manager.resident {
                            resident
                                .clear_attention(|args| manager.command_owned(args))
                                .await;
                        }
                        stop.notify_one();
                        return;
                    }
                    errors.note(&error, &log, &control);
                }
            }
        }
        if let Some((signature, panes)) = fallback_panes {
            previous = signature;
            previous_panes = panes;
        }
        let (count, last) = manager.resident.as_ref().map_or((0, None), |resident| {
            (
                resident.stood_back.load(Ordering::Relaxed),
                resident
                    .last_stood_back
                    .lock()
                    .ok()
                    .and_then(|last| last.clone()),
            )
        });
        if count > stood_back
            && let Some((pane, _)) = &last
        {
            log(&format!(
                "watch: stood back from {pane}: another process judged its screen differently"
            ));
        }
        stood_back = count;
        if let Ok(mut report) = control.report.lock() {
            report.ticks += 1;
            report.last_tick_ms = started;
            report.stood_back = count;
            report.last_stood_back = last;
        }
    }
}

#[derive(Clone, Debug)]
struct AgentWatchState {
    run: String,
    state: String,
    returned_idle: bool,
}

fn prompt_block_digest(agent: &Agent) -> String {
    use sha2::{Digest, Sha256};
    let raw = format!(
        "{}:{}:{}:{}",
        agent.run, agent.revision, agent.permission_count, agent.question_count
    );
    Sha256::digest(raw.as_bytes())[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Phase 3A (D-10): evaluates user-authored `auto_approve` policy rules against
/// a newly blocked pane using all 4 misfire guards (hard `Low` cap, no truncated
/// command, re-verified `(run_id, pane_output_generation, prompt_digest)` + explicit
/// non-destructive Allow option, and durable SQLite audit log).
fn try_four_guard_auto_approve(socket: &std::path::Path, agent: &Agent) {
    let (allow_tui, rules) = crate::policy::load_effective_rules(Some(socket));
    let has_auto = rules
        .iter()
        .any(|r| r.enabled && r.action == crate::policy::rules::PolicyAction::AutoApprove);
    if !has_auto {
        return;
    }
    let sock_str = socket.to_string_lossy();
    let prompts = crate::remote::prompts::collect_live_prompts_with_cwd(
        &sock_str,
        &agent.pane_id,
        &agent.provider,
        "blocked",
        Some(&agent.cwd),
        &[],
    );
    let Some(prompt) = prompts.first() else {
        return;
    };
    let Some(assessment) = prompt.risk.as_ref() else {
        return;
    };
    let matched = crate::policy::rules::evaluate_rules(&rules, assessment, Some(&agent.cwd));
    let Some(matched_policy) = matched else {
        return;
    };

    // Guard #3 re-verification immediately prior to delivery: re-read pane_output_generation
    // and live prompt digest directly from tmux.
    let Ok(masil_bin) = crate::native_ui::native_executable() else {
        return;
    };
    let cur_gen = std::process::Command::new(&masil_bin)
        .arg("-S")
        .arg(socket)
        .args([
            "display-message",
            "-p",
            "-t",
            &agent.pane_id,
            "#{pane_output_generation}",
        ])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(u64::MAX);

    let rechecked_prompts = crate::remote::prompts::collect_live_prompts_with_cwd(
        &sock_str,
        &agent.pane_id,
        &agent.provider,
        "blocked",
        Some(&agent.cwd),
        &[],
    );
    let current_digest = rechecked_prompts
        .first()
        .map(crate::policy::risk::compute_prompt_digest)
        .unwrap_or_default();

    let decision = crate::policy::guard::evaluate_auto_approve_guards(
        &crate::policy::guard::AutoApproveContext {
            run_id: &agent.run,
            pane_id: &agent.pane_id,
            provider: &agent.provider,
            prompt,
            assessment,
            matched_rule: Some(&matched_policy.rule),
            allow_tui_rule_auto_approve: allow_tui,
            observed_output_generation: agent.output_generation,
            current_output_generation: cur_gen,
            current_prompt_digest: &current_digest,
        },
    );

    if let crate::policy::guard::GuardDecision::Allow {
        rule_id,
        hotkey,
        mode,
        ..
    } = decision
    {
        let delivered = if mode == "structured_api" {
            if let Some(req_id) = prompt.request_id.as_deref() {
                crate::remote::discovery::run_self_agent_json(
                    Some(&sock_str),
                    &[
                        "answer".into(),
                        agent.pane_id.clone(),
                        req_id.to_owned(),
                        "--choice".into(),
                        "once".into(),
                    ],
                )
                .is_ok()
            } else {
                false
            }
        } else if let Some(hk) = hotkey
            .as_deref()
            .filter(|h| !h.is_empty() && *h != "\r" && *h != "\n")
        {
            let mut cmd = std::process::Command::new(&masil_bin);
            cmd.arg("-S")
                .arg(socket)
                .args(["send-keys", "-H", "-t", &agent.pane_id]);
            for b in hk.as_bytes() {
                cmd.arg(format!("{b:02x}"));
            }
            cmd.output().is_ok_and(|o| o.status.success())
        } else {
            false
        };

        if delivered && let Ok(mut store) = Store::open(socket) {
            let _ = crate::policy::guard::record_decision_audit(
                &mut store,
                &agent.run,
                &agent.pane_id,
                Some(&rule_id),
                &agent.provider,
                assessment,
                "auto_approved",
                prompt.screen_excerpt.as_deref(),
                now_ms(),
            );
        }
    }
}

/// Emits internal `CoordinatorEvent`s on the 512-slot bus, triggers post-turn
/// automatic checkpoints (`after_turn`), and dispatches local `agent.state_changed`
/// plugin hooks so desktop-only users get the same lifecycle hooks as remote users.
fn emit_pass_events(
    manager: &Manager,
    control: &Arc<WatchControl>,
    agents: &[Agent],
    full_pass: bool,
    last_states: &mut HashMap<String, AgentWatchState>,
    turn_seqs: &mut HashMap<String, u64>,
    seeded: &mut bool,
) {
    let at_ms = now_ms();
    if !*seeded {
        for agent in agents {
            last_states.insert(
                agent.pane_id.clone(),
                AgentWatchState {
                    run: agent.run.clone(),
                    state: agent.state.clone(),
                    returned_idle: agent.returned_idle,
                },
            );
        }
        if full_pass {
            *seeded = true;
        }
        return;
    }

    let mut state_changes: Vec<(String, String, Agent)> = Vec::new();
    let mut completed_turns: Vec<(Agent, u64)> = Vec::new();

    for agent in agents {
        let prev = last_states.get(&agent.pane_id);
        if let Some(prev) = prev {
            let same_run = prev.run == agent.run;
            if prev.state != agent.state {
                control
                    .event_bus
                    .publish(crate::coordinator::CoordinatorEvent::StateChanged {
                        pane_id: agent.pane_id.clone(),
                        run_id: agent.run.clone(),
                        prev: prev.state.clone(),
                        next: agent.state.clone(),
                        at_ms,
                    });
                state_changes.push((prev.state.clone(), agent.state.clone(), agent.clone()));
                if agent.state == "blocked" {
                    control.event_bus.publish(
                        crate::coordinator::CoordinatorEvent::PromptBlocked {
                            pane_id: agent.pane_id.clone(),
                            run_id: agent.run.clone(),
                            prompt_digest: prompt_block_digest(agent),
                            at_ms,
                        },
                    );
                    // Phase 3A (D-10): 4-guard automatic approval for explicit user low-risk rules.
                    let sock_for_policy = manager.native.socket.clone();
                    let blocked_agent = agent.clone();
                    tokio::spawn(async move {
                        let _ = tokio::task::spawn_blocking(move || {
                            try_four_guard_auto_approve(&sock_for_policy, &blocked_agent);
                        })
                        .await;
                    });
                }
            }
            if same_run
                && agent.state == "idle"
                && (matches!(prev.state.as_str(), "working" | "retrying")
                    || (!prev.returned_idle && agent.returned_idle))
            {
                let seq = turn_seqs.entry(agent.run.clone()).or_insert(0);
                *seq += 1;
                completed_turns.push((agent.clone(), *seq));
            }
        }
        last_states.insert(
            agent.pane_id.clone(),
            AgentWatchState {
                run: agent.run.clone(),
                state: agent.state.clone(),
                returned_idle: agent.returned_idle,
            },
        );
    }

    if full_pass {
        let active_panes: HashSet<&str> = agents.iter().map(|a| a.pane_id.as_str()).collect();
        last_states.retain(|pane, _| active_panes.contains(pane.as_str()));
    }

    let had_state_changes = !state_changes.is_empty();
    if had_state_changes {
        let socket = manager.native.socket.clone();
        tokio::spawn(async move {
            let has_hooks = tokio::task::spawn_blocking(|| {
                crate::plugin::manifest::load_catalog()
                    .is_ok_and(|c| c.has_hooks_for("agent.state_changed"))
            })
            .await
            .unwrap_or(false);
            if !has_hooks {
                return;
            }
            for (prev_state, next_state, agent) in state_changes {
                let agent_val = json!({
                    "name": agent.name,
                    "pane": agent.pane_id,
                    "pane_id": agent.pane_id,
                    "provider": agent.provider,
                    "state": next_state,
                    "cwd": agent.cwd,
                    "run": agent.run,
                    "session_id": agent.session_id,
                    "server_socket": socket.to_string_lossy(),
                });
                crate::plugin::runner::dispatch_hook_event(
                    "agent.state_changed",
                    json!({
                        "previous_state": prev_state,
                        "state": next_state,
                        "name": agent.name,
                        "pane": agent.pane_id,
                        "provider": agent.provider,
                    }),
                    Some(agent_val),
                    Some(socket.clone()),
                )
                .await;
            }
        });
    }

    let auto_ckpt = control.auto_turn_checkpoint.load(Ordering::SeqCst);
    let audit_on = control.audit_enabled.load(Ordering::SeqCst);
    let guard_on = control.guard_enabled.load(Ordering::SeqCst);
    let collision_on = control.collision_enabled.load(Ordering::SeqCst);
    let had_activity = !completed_turns.is_empty() || had_state_changes;

    for (agent, turn_seq) in completed_turns {
        let bus = control.event_bus.clone();
        let socket = manager.native.socket.clone();
        tokio::spawn(async move {
            let (checkpoint_id, tree_oid) = if auto_ckpt {
                let cwd = agent.cwd.clone();
                let name = agent.name.clone();
                let run = agent.run.clone();
                let provider = agent.provider.clone();
                tokio::task::spawn_blocking(move || {
                    crate::checkpoint::after_turn(&cwd, &name, &run, &provider, turn_seq, None)
                        .map(|made| (made.id, made.snapshot.tree))
                })
                .await
                .ok()
                .flatten()
                .map_or((None, None), |(id, tree)| (Some(id), Some(tree)))
            } else {
                (None, None)
            };
            bus.publish(crate::coordinator::CoordinatorEvent::TurnCompleted {
                pane_id: agent.pane_id.clone(),
                run_id: agent.run.clone(),
                provider: agent.provider.clone(),
                checkpoint_id,
                tree_oid: tree_oid.clone(),
                at_ms: now_ms(),
            });

            if audit_on || guard_on {
                let pane_id = agent.pane_id.clone();
                let run_id = agent.run.clone();
                let provider = agent.provider.clone();
                let cwd = agent.cwd.clone();
                let session_id = agent.session_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let socket_str = socket.to_string_lossy();
                    let pane_tail =
                        crate::remote::prompts::capture_visible_pane(&socket_str, &pane_id)
                            .unwrap_or_default();
                    let mut audit_verdict: Option<String> = None;
                    if audit_on
                        && let Some(report) = crate::audit::run_and_persist_turn_audit(
                            &socket,
                            &pane_id,
                            &run_id,
                            &provider,
                            &cwd,
                            session_id.as_deref(),
                            checkpoint_id,
                            &pane_tail,
                        )
                    {
                        audit_verdict = Some(report.verdict);
                    }
                    // Phase 3B: record completed turn into Time-Travel DVR (`dvr_turns`).
                    if let (Some(ckpt_id), Some(tree)) = (checkpoint_id, tree_oid.as_deref()) {
                        let _ = crate::dvr::record_turn(
                            &socket,
                            &run_id,
                            &pane_id,
                            turn_seq,
                            &provider,
                            None,
                            ckpt_id,
                            tree,
                            audit_verdict.as_deref(),
                            0,
                            (!pane_tail.is_empty()).then_some(pane_tail.as_str()),
                        );
                    }
                    if guard_on {
                        let guard_cfg = crate::guard::config::GuardConfig::load();
                        if guard_cfg.circuit_breaker.enabled {
                            let _ = crate::guard::breaker::record_and_evaluate_turn(
                                &socket,
                                &run_id,
                                &pane_id,
                                turn_seq,
                                tree_oid.as_deref(),
                                checkpoint_id,
                                &pane_tail,
                                &guard_cfg.circuit_breaker,
                            );
                        }
                        if guard_cfg.cache_warmth.enabled {
                            let agent_key = format!("{socket_str}::{pane_id}");
                            let page = crate::remote::transcripts::fetch_timeline(
                                crate::remote::transcripts::TimelineQuery {
                                    server_socket: &socket_str,
                                    pane_id: &pane_id,
                                    agent_key: &agent_key,
                                    provider: &provider,
                                    cwd: &cwd,
                                    reported_session_id: session_id.as_deref(),
                                    state: "idle",
                                    limit: Some(80),
                                },
                            );
                            let est_tokens =
                                crate::guard::cache_warmth::estimate_context_tokens(&page.items);
                            let _ = crate::guard::cache_warmth::record_turn_warmth(
                                &socket, &run_id, &pane_id, &provider, est_tokens, &guard_cfg,
                            );
                        }
                    }
                })
                .await;
            }
        });
    }

    // Phase 1B: 3-second debounced cross-worktree collision scan on agent activity.
    if collision_on && had_activity && agents.len() >= 2 {
        let prev_scan = control.last_collision_scan_ms.load(Ordering::Relaxed);
        if at_ms.saturating_sub(prev_scan) >= 3_000
            && control
                .last_collision_scan_ms
                .compare_exchange(prev_scan, at_ms, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            let socket = manager.native.socket.clone();
            let snapshot_agents = agents.to_vec();
            tokio::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    let cfg = crate::guard::config::GuardConfig::load();
                    crate::collision::scan_and_persist_socket(&socket, &snapshot_agents, &cfg);
                })
                .await;
            });
        }
    }
}

/// Dispatches local `inbox.event` plugin hooks for newly recorded inbox items.
/// Costs one catalog check when no inbox hooks are installed.
async fn dispatch_local_inbox_hooks(socket: &std::path::Path, cursor: &mut Option<i64>) {
    let has_hooks = tokio::task::spawn_blocking(|| {
        crate::plugin::manifest::load_catalog().is_ok_and(|c| c.has_hooks_for("inbox.event"))
    })
    .await
    .unwrap_or(false);
    if !has_hooks {
        return;
    }
    let sock = socket.to_path_buf();
    let after = *cursor;
    let Ok(Ok(Some((items, next)))) =
        tokio::task::spawn_blocking(move || Store::inbox_since(&sock, after)).await
    else {
        return;
    };
    *cursor = Some(next);
    if items.is_empty() {
        return;
    }
    let sock = socket.to_path_buf();
    let server_name = sock
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("default")
        .to_owned();
    tokio::spawn(async move {
        for mut item in items {
            let pane = item
                .get("pane")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            let provider = item
                .get("provider")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(obj) = item.as_object_mut() {
                obj.insert("server_name".into(), json!(server_name));
                obj.insert("server_socket".into(), json!(sock.to_string_lossy()));
            }
            let hook_agent = json!({
                "name": pane,
                "pane": pane,
                "pane_id": pane,
                "provider": provider,
                "server_socket": sock.to_string_lossy(),
            });
            crate::plugin::runner::dispatch_hook_event(
                "inbox.event",
                item,
                Some(hook_agent),
                Some(sock.clone()),
            )
            .await;
        }
    });
}

/// Reports from `--answers` OpenCode servers, written at most once a second
/// per run since every option write redraws every client. A newer state
/// replaces one still waiting.
#[derive(Default)]
struct Reports {
    /// Observed runs and their panes, from the last pass.
    panes: HashMap<String, String>,
    /// The observed agents as the last pass read them. A write against an
    /// older copy is refused by its guard and tried again after the next pass.
    agents: HashMap<String, Agent>,
    waiting: HashMap<String, Wanted>,
    written: HashMap<String, u64>,
    /// Writes refused in a row; a run is given up after a few, until its
    /// next state.
    failures: HashMap<String, u32>,
    /// User messages the servers recorded, kept while a delivered prompt
    /// may still be matched to them, with when they arrived.
    prompted: HashMap<String, Vec<(super::observe::Prompted, u64)>>,
    /// A message came since the last match.
    recheck: bool,
    matched_at: u64,
}

const REPORT_TRIES: u32 = 5;
/// How long a user message waits for the prompt masil delivered.
const PROMPT_KEEP_MS: u64 = 120_000;

#[derive(Clone, Copy)]
enum Wanted {
    State(super::observe::ApiState),
    /// The connection is lost: the screen decides again.
    Clear,
}

impl Reports {
    async fn apply(
        &mut self,
        manager: &Manager,
        update: super::observe::Update,
        observer: super::Observer,
    ) {
        use super::observe::Update;
        match update {
            Update::State { run, state } => {
                self.failures.remove(&run);
                self.waiting.insert(run, Wanted::State(state));
            }
            Update::Effects(effects) => {
                manager.inbox_apply(effects).await;
            }
            // One event per loss: a later loss in the same run is new.
            Update::Lost {
                run,
                provider,
                since,
            } => {
                if let Some(pane) = self.panes.get(&run) {
                    manager
                        .inbox_apply(vec![super::inbox::Effect::Event {
                            source: format!("api:{provider}"),
                            source_ref: format!("observation:{run}:{since}"),
                            provider: provider.into(),
                            pane: pane.clone(),
                            run: run.clone(),
                            revision: None,
                            kind: "observation_lost",
                            native_ref: None,
                            summary: None,
                        }])
                        .await;
                }
                self.failures.remove(&run);
                self.waiting.insert(run, Wanted::Clear);
            }
            Update::Prompted { run, message } => {
                // A reconnect's catch-up can report a message again.
                let messages = self.prompted.entry(run).or_default();
                if !messages
                    .iter()
                    .any(|(kept, _)| kept.message == message.message)
                {
                    messages.push((message, now_ms()));
                    self.recheck = true;
                }
            }
            Update::Restored { run } => {
                manager
                    .inbox_apply(vec![super::inbox::Effect::ResolveRun {
                        run,
                        kinds: &["observation_lost"],
                        resolution: "restored",
                    }])
                    .await;
            }
        }
        self.flush(manager, observer).await;
    }

    /// Matches the kept user messages with delivered prompts: a match is
    /// `native_accepted`, with the message as its turn. At most twice a
    /// second; a message that matches nothing waits for the next delivery.
    async fn accept(&mut self, manager: &Manager, woken: bool) {
        let now = now_ms();
        let panes = &self.panes;
        self.prompted.retain(|run, messages| {
            messages.retain(|(_, at)| now < at + PROMPT_KEEP_MS);
            !messages.is_empty() && panes.contains_key(run)
        });
        if self.prompted.is_empty() || !(self.recheck || woken) || now < self.matched_at + 500 {
            return;
        }
        self.recheck = false;
        self.matched_at = now;
        for (run, messages) in &mut self.prompted {
            let reports: Vec<_> = messages
                .iter()
                .map(|(message, _)| super::prompt::Reported {
                    digest: message.digest.clone(),
                    created_ms: Some(message.created_ms),
                    evidence: json!({"turn": message.message, "session": message.session}),
                })
                .collect();
            let Ok(results) = manager.accept_prompts(run, &reports, "provider_api").await else {
                continue;
            };
            let mut results = results.into_iter();
            messages.retain(|_| {
                !matches!(results.next(), Some(super::prompt::Acceptance::Accepted(_)))
            });
        }
    }

    fn retry_at(&self) -> Option<u64> {
        self.waiting
            .keys()
            .map(|run| {
                self.written
                    .get(run)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1_000)
            })
            .min()
    }

    fn retry_in(&self, now: u64) -> Option<Duration> {
        self.retry_at()
            .map(|at| Duration::from_millis(at.saturating_sub(now)))
    }

    /// A prompted update asks `accept` to run again once its rate limit ends.
    fn accept_at(&self) -> Option<u64> {
        (!self.prompted.is_empty() && self.recheck).then(|| self.matched_at.saturating_add(500))
    }

    /// Prompt messages are normally dropped by the next tick. When quiet
    /// healthy bridge mode sleeps longer, preserve that expiry explicitly.
    fn prompt_expiry_at(&self) -> Option<u64> {
        self.prompted
            .values()
            .flat_map(|messages| messages.iter())
            .map(|(_, at)| at.saturating_add(PROMPT_KEEP_MS))
            .min()
    }

    /// Drops reports tied to an old PTY before the next native pass decides
    /// whether that pane still holds the same managed run.
    fn invalidate_pane(&mut self, pane: &str) {
        let runs: Vec<String> = self
            .panes
            .iter()
            .filter(|(_, candidate)| candidate.as_str() == pane)
            .map(|(run, _)| run.clone())
            .collect();
        for run in runs {
            self.panes.remove(&run);
            self.agents.remove(&run);
            self.waiting.remove(&run);
            self.written.remove(&run);
            self.failures.remove(&run);
            self.prompted.remove(&run);
        }
    }

    /// Replace only one pane's observable runs after a targeted bridge pass.
    fn replace_pane(&mut self, pane: &str, agents: &[Agent]) {
        self.panes.retain(|_, candidate| candidate != pane);
        self.agents.retain(|_, agent| agent.pane_id != pane);
        for agent in agents
            .iter()
            .filter(|agent| super::observe::observable(agent))
        {
            self.panes.insert(agent.run.clone(), agent.pane_id.clone());
            self.agents.insert(agent.run.clone(), agent.clone());
        }
    }

    async fn flush(&mut self, manager: &Manager, observer: super::Observer) {
        let now = now_ms();
        self.waiting.retain(|run, _| self.panes.contains_key(run));
        let due: Vec<String> = self
            .waiting
            .keys()
            .filter(|run| self.written.get(*run).is_none_or(|at| now >= at + 1_000))
            .cloned()
            .collect();
        for run in due {
            let Some(wanted) = self.waiting.remove(&run) else {
                continue;
            };
            let Some(agent) = self.agents.get_mut(&run) else {
                continue;
            };
            // A closing report holds only while the screen stays as it is
            // now, so it needs the current output generation.
            if matches!(wanted, Wanted::State(state) if !state.live)
                && let Ok(fresh) = manager.get(&agent.pane_id).await
                && fresh.run == run
            {
                *agent = fresh;
            }
            let (state, generation) = match wanted {
                Wanted::State(state) => (state, Some(agent.output_generation)),
                Wanted::Clear => (
                    super::observe::ApiState {
                        state: "unknown",
                        permissions: 0,
                        questions: 0,
                        live: false,
                    },
                    None,
                ),
            };
            match manager.report_api(agent, state, observer, generation).await {
                Ok(written) => {
                    self.failures.remove(&run);
                    if written {
                        self.written.insert(run, now_ms());
                    }
                }
                // Kept for the next second unless a newer state came
                // meanwhile: a write that lost to a hook's is tried again,
                // against the pane read again.
                Err(_) => {
                    if let Ok(fresh) = manager.get(&agent.pane_id).await
                        && fresh.run == run
                    {
                        *agent = fresh;
                    }
                    let failures = self.failures.entry(run.clone()).or_default();
                    *failures += 1;
                    if *failures < REPORT_TRIES {
                        self.waiting.entry(run.clone()).or_insert(wanted);
                    }
                    self.written.insert(run, now_ms());
                }
            }
        }
        self.written.retain(|run, _| self.panes.contains_key(run));
        self.failures.retain(|run, _| self.panes.contains_key(run));
    }
}

/// Applies notices that the bridge reader queued before it woke the resident.
/// The debounce happens in the caller's normal `control.wake` branch;
/// this function performs no I/O and so can drain a burst atomically.
struct BridgeNoticeContext<'a, F> {
    manager: &'a Manager,
    observers: &'a mut super::observe::Observers,
    reports: &'a mut Reports,
    errors: &'a mut ErrorLog,
    log: &'a F,
    control: &'a WatchControl,
}

fn process_bridge_notices<F: Fn(&str)>(
    bridge: &mut BridgeState,
    notices: &mut mpsc::UnboundedReceiver<(u64, BridgeNotice)>,
    context: BridgeNoticeContext<'_, F>,
    now: u64,
) -> bool {
    let mut woken = false;
    let mut invalidated = HashSet::new();
    while let Ok((generation, notice)) = notices.try_recv() {
        match notice {
            // A supervisor that was stopped or replaced reports nothing about
            // the current one. Events still count: they are real observations.
            BridgeNotice::Ready { .. } | BridgeNotice::Failed(_)
                if generation != bridge.generation => {}
            BridgeNotice::Ready { scope } if scope == bridge.scope => {
                bridge.ready(now);
                woken = true;
            }
            // An old task can report ready just as a scope change asks it to
            // resubscribe. It is not a healthy projection for the new scope.
            BridgeNotice::Ready { .. } => {}
            BridgeNotice::Event(event) => {
                let action = bridge_event_action(&event);
                bridge.note_event(&event);
                bridge.lifecycle_changed |= action.lifecycle_changed;
                if let Some(pane) = action.invalidate_pane {
                    invalidated.insert(pane);
                }
                woken = true;
            }
            BridgeNotice::Failed(error) => {
                bridge.failed(now);
                context
                    .errors
                    .note(&format!("bridge: {error}"), context.log, context.control);
                woken = true;
            }
        }
    }
    for pane in invalidated {
        context.manager.invalidate_pane_observation(&pane);
        context.observers.invalidate_pane(&pane);
        context.reports.invalidate_pane(&pane);
    }
    woken
}

/// Claims the events recorded since the last claim and hands them to the
/// notification routes (P7a). Costs one read while nothing is new.
async fn notify(manager: &Manager, notifier: &mut crate::notify::Notifier) -> Result<(), String> {
    let Some(settings) = notifier.settings()? else {
        return Ok(());
    };
    let (kinds, routes) = (settings.events.clone(), settings.routes());
    let now = now_ms();
    let stale_before = now.saturating_sub(crate::notify::STALE_MS);
    let claimed = manager
        .with_resident_store(move |store| {
            let claim = store.notify_claim(&kinds, &routes, stale_before, now)?;
            // Claimed is committed: without the kept environment the
            // routes still run, with less.
            let env = if claim.events.is_empty() && claim.stale == 0 {
                Vec::new()
            } else {
                store.notify_env().unwrap_or_default()
            };
            Ok((claim, env))
        })
        .await;
    if let Some((claim, kept)) = claimed?
        && (!claim.events.is_empty() || claim.stale > 0)
    {
        let env = notifier.environment(kept).await;
        let skipped = notifier.send(claim.events, claim.stale, settings, env);
        if !skipped.is_empty() {
            record_outcome(manager, (skipped, "skipped_backlog".into())).await?;
        }
    }
    Ok(())
}

/// A test through every route, in the environment real notifications use;
/// the reply comes when all are done. Never blocks the watch.
async fn notify_test(
    manager: &Manager,
    notifier: &mut crate::notify::Notifier,
    reply: tokio::sync::oneshot::Sender<serde_json::Value>,
) {
    let settings = match crate::notify::Settings::load() {
        Ok(settings) => std::sync::Arc::new(settings),
        Err(error) => {
            let _ = reply.send(serde_json::json!({"error": error}));
            return;
        }
    };
    let kept = manager
        .with_resident_store(|store| store.notify_env())
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let env = notifier.environment(kept).await;
    notifier.test(settings, env, reply);
}

async fn record_outcome(
    manager: &Manager,
    (rows, outcome): crate::notify::Outcome,
) -> Result<(), String> {
    manager
        .with_resident_store(move |store| store.notify_outcome(&rows, &outcome))
        .await
        .map(drop)
}

/// The status-line badge: the unseen count, written only when it changes and
/// at most once a second. On a core that takes summaries it is published as
/// the `inbox` summary and the option is never written, even while the
/// connection is down; otherwise it is a server option, and every option
/// write redraws every client that shows it.
struct Badge {
    /// The value the server shows; None when unknown.
    shown: Option<i64>,
    /// A change not yet written because of the gap.
    pending: Option<i64>,
    last_write: u64,
    counted: u64,
    reread_at: u64,
    /// Whether the core takes summaries; None until the server answers.
    summary: Option<bool>,
    /// The core connection that publishes summaries, if this process has one.
    actions: Option<Arc<super::core_action::CoordinatorActions>>,
    /// The epoch of the connection the summary lives on, None while there is
    /// none. A new connection starts with an empty core cache.
    path_epoch: Option<u64>,
    /// When a reconnect was last started, so a down connection is retried at
    /// most once per BADGE_RECONNECT_MS.
    reconnect_at: u64,
}

const BADGE_GAP_MS: u64 = 1_000;
const BADGE_RECONNECT_MS: u64 = 5_000;

impl Badge {
    async fn read(
        manager: &Manager,
        actions: Option<Arc<super::core_action::CoordinatorActions>>,
    ) -> Self {
        let summary = manager.summary_capable().await.ok();
        let path_epoch = actions.as_ref().and_then(|actions| actions.summary_epoch());
        let mut badge = Self {
            shown: None,
            pending: None,
            last_write: 0,
            counted: 0,
            reread_at: 0,
            summary,
            actions,
            path_epoch,
            reconnect_at: 0,
        };
        match summary {
            Some(true) => {
                // A core with summaries starts empty; the first count publishes.
                if path_epoch.is_some() {
                    badge.retire_option(manager).await;
                }
            }
            Some(false) => badge.shown = badge.read_option(manager).await,
            None => {}
        }
        badge
    }

    async fn read_option(&self, manager: &Manager) -> Option<i64> {
        manager
            .command(&["show-options", "-gqv", crate::coordinator::BADGE_OPTION])
            .await
            .ok()
            .map(|text| text.trim().parse::<i64>().unwrap_or(0))
    }

    /// Removes a count an earlier process left in the option, once, so the
    /// summary is the only badge.
    async fn retire_option(&self, manager: &Manager) {
        if self
            .read_option(manager)
            .await
            .is_some_and(|value| value != 0)
        {
            let _ = manager
                .command(&["set-option", "-gqu", crate::coordinator::BADGE_OPTION])
                .await;
        }
    }

    fn retry_at(&self) -> Option<u64> {
        self.pending
            .map(|_| self.last_write.saturating_add(BADGE_GAP_MS))
    }

    fn retry_in(&self, now: u64) -> Option<Duration> {
        self.retry_at()
            .map(|at| Duration::from_millis(at.saturating_sub(now)))
    }

    async fn count(&mut self, manager: &Manager, now: u64) {
        self.counted = now;
        let Ok(count) = manager
            .with_resident_store(|store| store.inbox_unseen_count())
            .await
        else {
            // Wait a gap before trying again, never in a tight loop.
            self.last_write = now;
            return;
        };
        self.update(manager, count.unwrap_or(0), now).await;
    }

    /// Reads the shown value again: another process (`inbox status`, a
    /// stale coordinator) may have changed it. A summary has no other writer,
    /// so it is published again at the next count, which also finds a
    /// connection that died unnoticed.
    async fn reread(&mut self, manager: &Manager) {
        match self.summary {
            Some(true) => self.shown = None,
            Some(false) => {
                if let Some(shown) = self.read_option(manager).await {
                    self.shown = Some(shown);
                }
            }
            None => {}
        }
    }

    /// A recount request (`inbox status`) on a summary core publishes the
    /// value again: the core cache may be empty after an idle disconnect
    /// while `shown` still matches. The core answers `changed: false`
    /// without a redraw when it already holds the value.
    fn recount_requested(&mut self) {
        if self.summary == Some(true) {
            self.shown = None;
        }
    }

    /// Learns which path this server is on, and on a summary core notices a
    /// new connection, whose core cache has none of the old values.
    async fn follow_path(&mut self, manager: &Manager) {
        if self.summary.is_none() {
            self.summary = manager.summary_capable().await.ok();
        }
        if self.summary != Some(true) {
            return;
        }
        let current = self
            .actions
            .as_ref()
            .and_then(|actions| actions.summary_epoch());
        if current == self.path_epoch {
            return;
        }
        self.path_epoch = current;
        self.shown = None;
        if current.is_some() {
            self.retire_option(manager).await;
        }
    }

    /// Publishes the count; a zero count clears the summary. Without a live
    /// connection the value stays pending and a reconnect starts, but the
    /// option is not written in its place.
    async fn publish(&mut self, count: i64, now: u64) -> bool {
        let Some(actions) = &self.actions else {
            return false;
        };
        let value = (count != 0).then_some(count);
        match actions
            .publish_summary(crate::coordinator::BADGE_SUMMARY, value)
            .await
        {
            super::core_action::SummaryPublish::Published(epoch) => {
                self.path_epoch = Some(epoch);
                true
            }
            super::core_action::SummaryPublish::Disconnected => {
                if now.saturating_sub(self.reconnect_at) >= BADGE_RECONNECT_MS {
                    self.reconnect_at = now;
                    let actions = Arc::clone(actions);
                    tokio::spawn(async move { actions.reconnect().await });
                }
                // The core empties its cache when the connection closes, so
                // a clear is already what it shows.
                value.is_none()
            }
            _ => false,
        }
    }

    async fn write_option(&self, manager: &Manager, count: i64) -> bool {
        let value = count.to_string();
        let args: &[&str] = if count == 0 {
            &["set-option", "-gqu", crate::coordinator::BADGE_OPTION]
        } else {
            &[
                "set-option",
                "-gq",
                crate::coordinator::BADGE_OPTION,
                &value,
            ]
        };
        manager.command(args).await.is_ok()
    }

    async fn update(&mut self, manager: &Manager, count: i64, now: u64) {
        self.follow_path(manager).await;
        if self.summary.is_none() {
            // The path is unknown, so neither one is written yet.
            self.last_write = now;
            self.pending = Some(count);
            return;
        }
        if self.shown == Some(count) {
            self.pending = None;
            return;
        }
        if now.saturating_sub(self.last_write) < BADGE_GAP_MS {
            self.pending = Some(count);
            return;
        }
        // A failed write is retried after a gap, never in a tight loop.
        self.last_write = now;
        let written = if self.summary == Some(true) {
            self.publish(count, now).await
        } else {
            self.write_option(manager, count).await
        };
        if written {
            self.shown = Some(count);
            self.pending = None;
        } else {
            self.pending = Some(count);
        }
    }

    async fn clear(&mut self, manager: &Manager) {
        match self.summary {
            Some(true) => {
                // The option is not this badge's on a core with summaries.
                if self.shown != Some(0) && self.path_epoch.is_some() {
                    self.publish(0, now_ms()).await;
                }
            }
            Some(false) if self.shown != Some(0) => {
                let _ = manager
                    .command(&["set-option", "-gqu", crate::coordinator::BADGE_OPTION])
                    .await;
            }
            Some(false) | None => {}
        }
    }
}

/// When the earliest report that still overrides a screen stops doing so.
/// `collect` lets a report win for REPORT_FRESH_MS without any output (an
/// idle one longer on a silent screen no rule reads, which this look then
/// leaves as it is); a held turn ends on a quiet screen, which no output
/// announces, or on one that read the same at two looks, so it is looked at
/// again every TURN_QUIET_SECONDS.
fn report_expiry(agents: &[Agent], now: u64) -> Option<u64> {
    agents
        .iter()
        .filter_map(|agent| {
            let report = agent.metadata.as_ref()?.report.as_ref()?;
            let held = agent
                .run_evidence
                .as_ref()
                .and_then(|evidence| evidence.report.as_ref())
                .is_some_and(|source| source.sequence == report.sequence && source.hold.is_some());
            Some(if held {
                now.saturating_add(super::TURN_QUIET_SECONDS * 1000 + 1)
                    .min(report.at.saturating_add(super::TURN_HOLD_MAX_MS + 1))
            } else {
                report.at.saturating_add(super::REPORT_FRESH_MS + 1)
            })
        })
        .filter(|at| *at > now)
        .min()
}

/// Resolves the open events of runs that every successful look has missed
/// for `ended_after`. Returns how many runs ended.
async fn sweep(
    manager: &Manager,
    absent: &mut HashMap<String, u64>,
    seen_at: u64,
    ended_after: u64,
) -> Result<usize, String> {
    let (live, _) = manager.live_runs().await?;
    // The secret of an `--answers` run that ended goes with it; the last one
    // gone turns the `answers` feature off. A failure here does not hold up
    // the inbox's ended runs; the next sweep tries again.
    let _ = manager.prune_answer_secrets(&live).await;
    super::tokens::prune_ended(&manager.native.socket, &live);
    let Some(open) = manager
        .with_resident_store(|store| store.open_runs())
        .await?
    else {
        absent.clear();
        return Ok(0);
    };
    let ended = ended_runs(absent, &live, &open, seen_at, ended_after);
    if ended.is_empty() {
        return Ok(0);
    }
    let count = ended.len();
    manager
        .with_resident_store(move |store| {
            let now = now_ms();
            for (run, since) in ended {
                store.resolve_ended_run(&run, since, now)?;
            }
            Ok(())
        })
        .await?;
    Ok(count)
}

/// Updates the missing-since times and returns the runs to resolve, each with
/// the time it was first missed; events seen after that are kept.
fn ended_runs(
    absent: &mut HashMap<String, u64>,
    live: &HashSet<String>,
    open: &[String],
    now: u64,
    ended_after: u64,
) -> Vec<(String, u64)> {
    absent.retain(|run, _| open.contains(run) && !live.contains(run));
    for run in open.iter().filter(|run| !live.contains(*run)) {
        absent.entry(run.clone()).or_insert(now);
    }
    let ended: Vec<(String, u64)> = absent
        .iter()
        .filter(|(_, since)| now.saturating_sub(**since) >= ended_after)
        .map(|(run, since)| (run.clone(), *since))
        .collect();
    for (run, _) in &ended {
        absent.remove(run);
    }
    ended
}

/// One log line per error code per minute.
#[derive(Default)]
struct ErrorLog {
    last: HashMap<String, u64>,
}

impl ErrorLog {
    fn note(&mut self, error: &str, log: &impl Fn(&str), control: &WatchControl) {
        let now = now_ms();
        let code = error.split(':').next().unwrap_or(error).to_owned();
        if let Ok(mut report) = control.report.lock() {
            report.last_error = Some(error.chars().take(512).collect());
            report.last_error_ms = now;
        }
        let due = self
            .last
            .get(&code)
            .is_none_or(|at| now.saturating_sub(*at) >= 60_000);
        if due {
            self.last.insert(code, now);
            log(&format!("watch: {error}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STAND_BACK: u64 = 60_000;
    const ENDED_AFTER: u64 = 30_000;

    fn healthy_idle_state() -> HealthyBridgeWaitState {
        HealthyBridgeWaitState {
            healthy: true,
            busy: false,
            hot_until: 0,
            retry: false,
            inbox_dirty: false,
            changed: false,
            event_failed: false,
            last_event_pass: None,
            longest_wait: Duration::from_secs(86_400),
        }
    }

    fn healthy_idle_deadlines(at: u64) -> HealthyBridgeDeadlines {
        HealthyBridgeDeadlines {
            periodic: at,
            reopen: at,
            list: at,
            pass: at,
            sweep: at,
            report_expiry: Some(at),
            badge_retry: Some(at),
            report_retry: Some(at),
            report_accept: Some(at),
            prompt_expiry: Some(at),
            stable_watch: Some(at),
        }
    }

    fn assert_healthy_idle_wait(now: u64, at: u64, deadlines: HealthyBridgeDeadlines) {
        assert_eq!(
            healthy_bridge_wait_interval(
                Duration::from_secs(2),
                now,
                healthy_idle_state(),
                deadlines,
            ),
            Duration::from_millis(at - now)
        );
    }

    #[test]
    fn timings_scale_with_the_tick() {
        let timing = Timing::new(Duration::from_secs(2));
        assert_eq!(
            (timing.stand_back, timing.pass_every, timing.ended_after),
            (60_000, 60_000, 30_000)
        );
        assert_eq!(Timing::new(Duration::from_millis(200)).ended_after, 3_000);
    }

    #[test]
    fn the_coordinator_stands_back_where_another_writer_disagrees() {
        let mut memo = PaneMemo {
            output: 4,
            tracked: "ours".into(),
            since: None,
        };
        // Same output and the value it left: it may write.
        assert_eq!(
            decide(Some(&mut memo), 4, "ours", 100, STAND_BACK),
            (true, false)
        );
        // Another writer changed it under the same output: stand back.
        assert_eq!(
            decide(Some(&mut memo), 4, "theirs", 200, STAND_BACK),
            (false, true)
        );
        assert_eq!(
            decide(
                Some(&mut memo),
                4,
                "theirs",
                200 + STAND_BACK - 1,
                STAND_BACK
            ),
            (false, false)
        );
        // Each pass remembers the value it found, here the other writer's.
        memo.tracked = "theirs".into();
        // Expired with nothing new from the other writer: one write goes.
        assert_eq!(
            decide(Some(&mut memo), 4, "theirs", 200 + STAND_BACK, STAND_BACK),
            (true, false)
        );
        // That write is remembered; the other writer answers it: stand back
        // again, so the two never trade writes faster than once a period.
        memo.tracked = "ours-again".into();
        assert_eq!(
            decide(Some(&mut memo), 4, "theirs", 300 + STAND_BACK, STAND_BACK),
            (false, true)
        );
        // New output: judge afresh.
        assert_eq!(
            decide(Some(&mut memo), 5, "theirs", 300, STAND_BACK),
            (true, false)
        );
        assert_eq!(decide(None, 5, "x", 300, STAND_BACK), (true, false));
    }

    #[test]
    fn a_run_ends_only_after_it_stays_missing() {
        let mut absent = HashMap::new();
        let live: HashSet<String> = ["r1".to_owned()].into();
        let open = ["r1".to_owned(), "r2".to_owned()];
        assert!(ended_runs(&mut absent, &live, &open, 1_000, ENDED_AFTER).is_empty());
        assert_eq!(absent.get("r2"), Some(&1_000));
        // Back again: forgotten.
        let both: HashSet<String> = ["r1".to_owned(), "r2".to_owned()].into();
        assert!(ended_runs(&mut absent, &both, &open, 2_000, ENDED_AFTER).is_empty());
        assert!(absent.is_empty());
        assert!(ended_runs(&mut absent, &live, &open, 3_000, ENDED_AFTER).is_empty());
        assert!(
            ended_runs(
                &mut absent,
                &live,
                &open,
                3_000 + ENDED_AFTER - 1,
                ENDED_AFTER
            )
            .is_empty()
        );
        assert_eq!(
            ended_runs(&mut absent, &live, &open, 3_000 + ENDED_AFTER, ENDED_AFTER),
            [("r2".to_owned(), 3_000)]
        );
        assert!(absent.is_empty());
    }

    #[test]
    fn bridge_retry_backs_off_then_resets_for_a_fresh_watch() {
        let mut retry = BridgeRetry::default();
        assert!(retry.due(0));
        retry.failed(10);
        assert_eq!((retry.next_at, retry.delay), (1_010, 2_000));
        assert!(!retry.due(1_009));
        assert!(retry.due(1_010));
        for _ in 0..8 {
            retry.failed(retry.next_at);
        }
        assert_eq!(retry.delay, 30_000);
        retry.unavailable(100, 60_000);
        assert_eq!((retry.next_at, retry.delay), (60_100, 1_000));
        retry.succeeded();
        assert_eq!(retry, BridgeRetry::default());
    }

    #[test]
    fn bridge_ready_keeps_a_persistent_wake_until_a_pass_runs() {
        let mut bridge = BridgeState::default();
        bridge.ready(10);
        assert!(healthy_pass_needed(
            bridge.changed,
            bridge.event_pass_due(10),
            false,
            false,
            false,
            false,
        ));
        bridge.pass_started(10);
        bridge.pass_succeeded();
        assert!(!bridge.changed);
    }

    #[test]
    fn bridge_event_passes_coalesce_for_half_a_second() {
        let mut bridge = BridgeState::default();
        bridge.ready(0);
        assert!(bridge.event_pass_due(0));
        bridge.pass_started(0);
        bridge.pass_succeeded();
        bridge.scope.insert("%4".into());
        bridge.note_event(&Event::Pane {
            pane_id: "%4".into(),
            reason: PaneReason::ScreenDirty,
        });
        assert!(!bridge.event_pass_due(BRIDGE_EVENT_PASS_MS - 1));
        assert!(bridge.event_pass_due(BRIDGE_EVENT_PASS_MS));
    }

    #[test]
    fn bridge_targets_exactly_one_dirty_pane_and_uses_full_for_many() {
        let mut bridge = BridgeState::default();
        bridge.changed = true;
        bridge.dirty_panes.insert("%4".into());
        assert_eq!(bridge.targeted_dirty_pane(), Some("%4".into()));
        bridge.dirty_panes.insert("%5".into());
        assert_eq!(bridge.targeted_dirty_pane(), None);
        bridge.dirty_panes.remove("%5");
        bridge.needs_full_pass = true;
        assert_eq!(bridge.targeted_dirty_pane(), None);
    }

    #[test]
    fn bridge_wait_is_clamped_to_the_remaining_event_interval() {
        let tick = Duration::from_secs(2);
        assert_eq!(
            bridge_wait_interval(tick, true, true, false, Some(1_000), 1_100),
            Duration::from_millis(200)
        );
        assert_eq!(
            bridge_wait_interval(tick, true, true, false, Some(1_000), 1_500),
            Duration::ZERO
        );
        assert_eq!(
            bridge_wait_interval(tick, false, true, false, Some(1_000), 1_100),
            tick
        );
    }

    #[test]
    fn healthy_idle_deadline_tracks_every_periodic_duty() {
        let now = 10_000;
        let due = now + 250;
        let far = now + 100_000;
        let base = healthy_idle_deadlines(far);
        for deadlines in [
            HealthyBridgeDeadlines {
                periodic: due,
                ..base
            },
            HealthyBridgeDeadlines {
                reopen: due,
                ..base
            },
            HealthyBridgeDeadlines { list: due, ..base },
            HealthyBridgeDeadlines { pass: due, ..base },
            HealthyBridgeDeadlines { sweep: due, ..base },
            HealthyBridgeDeadlines {
                report_expiry: Some(due),
                ..base
            },
            HealthyBridgeDeadlines {
                badge_retry: Some(due),
                ..base
            },
            HealthyBridgeDeadlines {
                report_retry: Some(due),
                ..base
            },
            HealthyBridgeDeadlines {
                report_accept: Some(due),
                ..base
            },
            HealthyBridgeDeadlines {
                prompt_expiry: Some(due),
                ..base
            },
            HealthyBridgeDeadlines {
                stable_watch: Some(due),
                ..base
            },
        ] {
            assert_healthy_idle_wait(now, due, deadlines);
        }
    }

    #[test]
    fn healthy_idle_deadline_skips_quiet_ticks_until_the_signature_audit() {
        let now = 10_000;
        let deadlines = HealthyBridgeDeadlines {
            periodic: now + 30_000,
            reopen: now + 30_000,
            list: now + 10_000,
            pass: now + 60_000,
            sweep: now + 30_000,
            report_expiry: None,
            badge_retry: None,
            report_retry: None,
            report_accept: None,
            prompt_expiry: None,
            stable_watch: None,
        };
        assert_healthy_idle_wait(now, now + 10_000, deadlines);
    }

    #[test]
    fn healthy_idle_deadline_retains_fixed_tick_for_active_or_overdue_work() {
        let now = 10_000;
        let tick = Duration::from_secs(2);
        let deadlines = healthy_idle_deadlines(now + 100_000);
        let mut state = healthy_idle_state();
        state.healthy = false;
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        state = healthy_idle_state();
        state.busy = true;
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        state = healthy_idle_state();
        state.hot_until = now + 1;
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        state = healthy_idle_state();
        state.retry = true;
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        state = healthy_idle_state();
        state.inbox_dirty = true;
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        state = healthy_idle_state();
        state.changed = true;
        state.event_failed = true;
        state.last_event_pass = Some(now);
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, state, deadlines),
            tick
        );
        let overdue = HealthyBridgeDeadlines {
            periodic: now,
            ..deadlines
        };
        assert_eq!(
            healthy_bridge_wait_interval(tick, now, healthy_idle_state(), overdue),
            tick
        );
    }

    #[test]
    fn healthy_idle_deadline_wakes_for_a_coalesced_bridge_event() {
        let now = 10_000;
        let state = HealthyBridgeWaitState {
            changed: true,
            last_event_pass: Some(now),
            ..healthy_idle_state()
        };
        let deadlines = healthy_idle_deadlines(now + 100_000);
        assert_eq!(
            healthy_bridge_wait_interval(Duration::from_secs(2), now, state, deadlines),
            Duration::from_millis(BRIDGE_EVENT_PASS_MS)
        );
        assert_eq!(
            healthy_bridge_wait_interval(
                Duration::from_secs(2),
                now + BRIDGE_EVENT_PASS_MS,
                state,
                deadlines,
            ),
            Duration::ZERO
        );
    }

    #[test]
    fn failed_bridge_event_pass_waits_for_the_normal_tick() {
        let tick = Duration::from_secs(2);
        let mut bridge = BridgeState::default();
        bridge.ready(1_000);
        bridge.pass_started(1_000);
        bridge.pass_failed();
        // Fresh notices after a failure are still limited to 2 Hz.
        assert!(!bridge.event_pass_due(1_100));
        assert!(bridge.event_pass_due(1_000 + BRIDGE_EVENT_PASS_MS));
        // The failure itself does not schedule a short event retry.
        assert_eq!(
            bridge_wait_interval(
                tick,
                bridge.healthy,
                bridge.changed,
                bridge.event_failed,
                bridge.last_event_pass,
                1_100,
            ),
            tick
        );
    }

    #[test]
    fn resident_inbox_dirty_is_consumed_once_even_with_a_pending_recount() {
        let control = WatchControl::default();
        let resident = Resident::new(
            Duration::from_secs(1),
            Arc::new(super::super::core_action::PaneActionLocks::default()),
        );
        resident.mark_inbox_dirty();
        control.recount.store(true, Ordering::SeqCst);
        assert_eq!(take_inbox_changes(&control, Some(&resident)), (true, true));
        assert_eq!(
            take_inbox_changes(&control, Some(&resident)),
            (false, false)
        );

        resident.mark_inbox_dirty();
        assert_eq!(take_inbox_changes(&control, Some(&resident)), (true, false));
        assert_eq!(
            take_inbox_changes(&control, Some(&resident)),
            (false, false)
        );
    }

    fn test_badge(
        summary: Option<bool>,
        actions: Option<Arc<super::super::core_action::CoordinatorActions>>,
    ) -> Badge {
        Badge {
            shown: Some(3),
            pending: None,
            last_write: 0,
            counted: 0,
            reread_at: 0,
            summary,
            actions,
            path_epoch: None,
            reconnect_at: u64::MAX,
        }
    }

    #[test]
    fn a_recount_request_forgets_the_shown_value_on_a_summary_core_only() {
        let mut badge = test_badge(Some(true), None);
        badge.recount_requested();
        assert_eq!(badge.shown, None);
        let mut badge = test_badge(Some(false), None);
        badge.recount_requested();
        assert_eq!(badge.shown, Some(3));
    }

    #[tokio::test]
    async fn a_clear_without_a_connection_counts_as_written_but_a_count_does_not() {
        let actions = Arc::new(super::super::core_action::CoordinatorActions::new(
            std::path::PathBuf::from("/nonexistent/masil-test.sock"),
            Arc::new(super::super::core_action::PaneActionLocks::default()),
        ));
        let mut badge = test_badge(Some(true), Some(actions));
        assert!(badge.publish(0, 0).await);
        assert!(!badge.publish(2, 0).await);
    }

    #[test]
    fn successful_inbox_effects_drive_all_post_pass_follow_up() {
        let none = PostPassInboxActions {
            count: false,
            signal: false,
            notify: false,
        };
        assert_eq!(post_pass_inbox_actions(false, true), none);
        assert_eq!(post_pass_inbox_actions(true, false), none);
        assert_eq!(
            post_pass_inbox_actions(true, true),
            PostPassInboxActions {
                count: true,
                signal: true,
                notify: true,
            }
        );
    }

    #[test]
    fn a_stopped_or_restarted_supervisor_gets_a_new_generation() {
        let mut bridge = BridgeState::default();
        let first = bridge.generation;
        bridge.stop_task();
        assert!(bridge.generation > first);
        let stopped = bridge.generation;
        bridge.observe_boot(Some("boot".into()));
        assert!(bridge.generation > stopped);
    }

    #[test]
    fn bridge_backoff_resets_only_after_a_stable_watch() {
        let mut bridge = BridgeState::default();
        bridge.retry.failed(10);
        assert_eq!(bridge.retry.delay, 2_000);
        bridge.ready(20);
        bridge.reset_retry_after_stable_watch(79, 60);
        assert_eq!(bridge.retry.delay, 2_000);
        bridge.reset_retry_after_stable_watch(80, 60);
        assert_eq!(bridge.retry, BridgeRetry::default());
    }

    #[test]
    fn bridge_events_only_invalidate_replaced_or_removed_panes() {
        let pty = bridge_event_action(&Event::Pane {
            pane_id: "%4".into(),
            reason: PaneReason::PtyChanged,
        });
        assert_eq!(
            pty,
            BridgeEventAction {
                lifecycle_changed: false,
                invalidate_pane: Some("%4".into()),
            }
        );
        let removed = bridge_event_action(&Event::Pane {
            pane_id: "%4".into(),
            reason: PaneReason::Removed,
        });
        assert_eq!(
            removed,
            BridgeEventAction {
                lifecycle_changed: true,
                invalidate_pane: Some("%4".into()),
            }
        );
        assert_eq!(
            bridge_event_action(&Event::Pane {
                pane_id: "%4".into(),
                reason: PaneReason::ScreenDirty,
            }),
            BridgeEventAction::default()
        );
        assert!(
            bridge_event_action(&Event::WindowRemoved {
                window_id: "@2".into(),
            })
            .lifecycle_changed
        );
    }

    #[test]
    fn the_signature_digest_is_the_sha256_hex_of_the_listed_bytes() {
        assert_eq!(
            signature_digest(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            signature_digest("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(signature_digest("%1 a\n"), signature_digest("%1 b\n"));
    }

    #[test]
    fn an_unhealthy_listing_seeds_the_healthy_digest() {
        let listed = "%1 boot 0 1 10 zsh - -\n";
        // Unhealthy tick lists, then the bridge recovers and the core answers
        // with the digest of the same bytes: no change.
        let mut previous = String::new();
        let seeded = signature_digest(listed);
        previous.clone_from(&seeded);
        assert!(!note_digest(&mut previous, signature_digest(listed)));
        // Without the seed the first healthy tick always reads as a change.
        let mut unseeded = String::new();
        assert!(note_digest(&mut unseeded, signature_digest(listed)));
        assert!(note_digest(&mut previous, signature_digest("%1 other\n")));
    }

    #[tokio::test]
    async fn the_digest_falls_back_to_hashing_the_listing() {
        let listed = async { Ok::<_, String>("abc".to_owned()) };
        assert_eq!(
            digest_or_list(None, listed).await.unwrap(),
            signature_digest("abc")
        );
        let core = digest_or_list(Some("from-core".into()), async {
            Err::<String, _>("must not list".to_owned())
        })
        .await;
        assert_eq!(core.unwrap(), "from-core");
        let failed = digest_or_list(None, async { Err::<String, _>("down".to_owned()) }).await;
        assert_eq!(failed.unwrap_err(), "down");
    }

    fn column_agent(pane: &str, state: &str, returned_idle: bool, columns: bool) -> Agent {
        serde_json::from_value(json!({
            "id": pane, "name": pane, "provider": "claude", "pane_id": pane,
            "window_id": "@1", "workspace": "main", "cwd": "/tmp", "boot": "b",
            "generation": "1", "run": "r", "process": "running", "state": state,
            "evidence": {"state": state, "source": "screen"},
            "seen": false, "revision": "1", "returned_idle": returned_idle,
            "columns": columns,
        }))
        .unwrap()
    }

    fn panes(list: &[&str]) -> HashSet<String> {
        list.iter().map(|pane| (*pane).to_owned()).collect()
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn read_command() -> Vec<String> {
        ["list-panes", "-a", "-F", "#{pane_id} #{@masil-attention}"]
            .map(String::from)
            .to_vec()
    }

    #[test]
    fn a_column_agent_that_needs_attention_is_wanted() {
        let agents = [
            column_agent("%1", "blocked", false, true),
            column_agent("%2", "idle", true, true),
            column_agent("%3", "working", false, true),
            column_agent("%4", "idle", false, true),
        ];
        let wanted = wanted_marks(&agents, &panes(&["%1", "%2", "%3", "%4"]));
        assert_eq!(wanted, panes(&["%1", "%2"]));
        let change = attention_change(&HashSet::new(), &wanted);
        assert_eq!(change.set, words("%1 %2"));
        assert!(change.unset.is_empty());
    }

    #[test]
    fn the_mark_rule_is_the_projection_attention_rule() {
        for state in ["blocked", "idle", "working", "unknown", "exited"] {
            for returned_idle in [false, true] {
                let agent = column_agent("%1", state, returned_idle, true);
                let projection = agent.projection();
                let attention = &projection["attention"];
                assert_eq!(
                    wanted_marks(std::slice::from_ref(&agent), &panes(&["%1"])).contains("%1"),
                    attention["pending"] == true && attention["available"] == true,
                    "{state} {returned_idle}"
                );
            }
        }
    }

    #[test]
    fn a_mark_that_is_still_wanted_is_not_written_again() {
        let agents = [column_agent("%1", "blocked", false, true)];
        let wanted = wanted_marks(&agents, &panes(&["%1"]));
        assert_eq!(wanted, panes(&["%1"]));
        assert_eq!(
            attention_change(&panes(&["%1"]), &wanted),
            AttentionChange::default()
        );
    }

    #[test]
    fn a_mark_is_cleared_when_the_agent_no_longer_needs_attention() {
        let agents = [
            column_agent("%1", "working", false, true),
            column_agent("%2", "idle", false, true),
        ];
        let wanted = wanted_marks(&agents, &panes(&["%1", "%2"]));
        assert!(wanted.is_empty());
        let change = attention_change(&panes(&["%1", "%2"]), &wanted);
        assert!(change.set.is_empty());
        assert_eq!(change.unset, words("%1 %2"));
    }

    #[test]
    fn an_agent_whose_pane_is_not_listed_is_not_wanted() {
        let agents = [
            column_agent("%1", "blocked", false, true),
            column_agent("%2", "blocked", false, true),
        ];
        assert_eq!(wanted_marks(&agents, &panes(&["%1"])), panes(&["%1"]));
        assert!(wanted_marks(&agents, &HashSet::new()).is_empty());
    }

    #[test]
    fn an_agent_outside_a_column_window_is_never_wanted() {
        let agents = [
            column_agent("%1", "blocked", false, false),
            column_agent("%2", "idle", true, false),
        ];
        let existing = panes(&["%1", "%2"]);
        let wanted = wanted_marks(&agents, &existing);
        assert!(wanted.is_empty());
        assert_eq!(
            attention_change(&HashSet::new(), &wanted),
            AttentionChange::default()
        );
        // The window left column mode: its marks come off.
        let change = attention_change(&panes(&["%1"]), &wanted);
        assert_eq!(change.unset, words("%1"));
        assert!(change.set.is_empty());
    }

    #[test]
    fn nothing_to_do_is_empty_lists() {
        let change = attention_change(&HashSet::new(), &HashSet::new());
        assert_eq!(change, AttentionChange::default());
        assert!(attention_argv(&change).is_empty());
        let idle = [column_agent("%1", "idle", false, true)];
        assert!(wanted_marks(&idle, &panes(&["%1"])).is_empty());
    }

    #[test]
    fn the_attention_writes_are_one_semicolon_separated_command() {
        let change = AttentionChange {
            set: words("%1 %4"),
            unset: words("%2"),
        };
        assert_eq!(
            attention_argv(&change),
            words(
                "set-option -p -t %1 @masil-attention 1 ; set-option -p -t %4 @masil-attention 1 ; set-option -pu -t %2 @masil-attention"
            )
        );
        let only_unset = AttentionChange {
            unset: words("%2"),
            ..AttentionChange::default()
        };
        assert_eq!(
            attention_argv(&only_unset),
            words("set-option -pu -t %2 @masil-attention")
        );
    }

    #[test]
    fn the_marks_listing_names_the_panes_that_exist_and_those_marked_one() {
        let listing = "%1 1\n%2 \n%3 0\n%4 1\nbad 1\n%5\n%6 1 \n";
        let marks = pane_marks(listing);
        assert_eq!(marks.marked, panes(&["%1", "%4"]));
        assert_eq!(marks.existing, panes(&["%1", "%2", "%3", "%4", "%5", "%6"]));
        assert_eq!(pane_marks(""), PaneMarks::default());
        assert_eq!(MARKS_FORMAT, format!("#{{pane_id}} #{{{ATTENTION}}}"));
        assert_eq!(marks_argv(), read_command());
    }

    #[test]
    fn a_single_pane_pass_changes_only_its_own_mark() {
        let blocked = [
            column_agent("%2", "blocked", false, true),
            column_agent("%3", "blocked", false, true),
        ];
        // Wanted and not marked: only %2 is set, though %3 is in the pass too
        // and %9 is remembered.
        assert_eq!(
            pane_change(&panes(&["%9"]), "%2", &blocked),
            AttentionChange {
                set: words("%2"),
                unset: Vec::new()
            }
        );
        // Wanted and already marked.
        assert_eq!(
            pane_change(&panes(&["%2"]), "%2", &blocked),
            AttentionChange::default()
        );
        // Marked and no longer needing attention.
        let idle = [column_agent("%2", "idle", false, true)];
        assert_eq!(
            pane_change(&panes(&["%2", "%9"]), "%2", &idle),
            AttentionChange {
                set: Vec::new(),
                unset: words("%2")
            }
        );
        // Marked and no longer in a column window.
        let plain = [column_agent("%2", "blocked", false, false)];
        assert_eq!(
            pane_change(&panes(&["%2"]), "%2", &plain).unset,
            words("%2")
        );
    }

    #[test]
    fn a_single_pane_pass_with_nothing_to_change_writes_nothing() {
        let plain = [column_agent("%2", "blocked", false, false)];
        let idle = [column_agent("%2", "idle", false, true)];
        let other = [column_agent("%3", "blocked", false, true)];
        let nothing = AttentionChange::default();
        // Not in a column window and not remembered.
        assert_eq!(pane_change(&panes(&["%9"]), "%2", &plain), nothing);
        // In a column window, not needing attention, not remembered.
        assert_eq!(pane_change(&HashSet::new(), "%2", &idle), nothing);
        // The target's agent is not in the pass: another pane's agent is no
        // reason to write, and a remembered mark waits for a full pass.
        assert_eq!(pane_change(&HashSet::new(), "%2", &other), nothing);
        assert_eq!(pane_change(&panes(&["%2"]), "%2", &[]), nothing);
    }

    #[test]
    fn the_stop_clean_up_unsets_exactly_the_remembered_marks() {
        assert!(clear_argv(&HashSet::new()).is_empty());
        assert_eq!(
            clear_argv(&panes(&["%3", "%1"])),
            vec![
                words("set-option -pu -t %1 @masil-attention"),
                words("set-option -pu -t %3 @masil-attention"),
            ]
        );
    }

    fn fresh_resident() -> Resident {
        Resident::new(
            Duration::from_secs(2),
            Arc::new(super::super::core_action::PaneActionLocks::default()),
        )
    }

    /// The tmux server as the attention code sees it: it records every
    /// invocation and answers the marks listing.
    struct Tmux {
        sent: Mutex<Vec<Vec<String>>>,
        listing: Mutex<String>,
        reads_fail: AtomicBool,
        writes_fail: AtomicBool,
    }

    impl Tmux {
        fn new(listing: &str) -> Self {
            Self {
                sent: Mutex::new(Vec::new()),
                listing: Mutex::new(listing.to_owned()),
                reads_fail: AtomicBool::new(false),
                writes_fail: AtomicBool::new(false),
            }
        }

        fn show(&self, listing: &str) {
            *self.listing.lock().unwrap() = listing.to_owned();
        }

        async fn run(&self, args: Vec<String>) -> Result<String, String> {
            let read = args[0] == "list-panes";
            self.sent.lock().unwrap().push(args);
            let failing = if read {
                &self.reads_fail
            } else {
                &self.writes_fail
            };
            if failing.load(Ordering::SeqCst) {
                return Err("server_unreachable".into());
            }
            Ok(if read {
                self.listing.lock().unwrap().clone()
            } else {
                String::new()
            })
        }

        fn take(&self) -> Vec<Vec<String>> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn with_column_mode_unused_a_full_pass_sends_no_command() {
        let resident = fresh_resident();
        let tmux = Tmux::new("%1 \n%2 \n");
        let agents = [
            column_agent("%1", "blocked", false, false),
            column_agent("%2", "idle", true, false),
        ];
        for _ in 0..2 {
            resident
                .sync_attention(false, &agents, |args| tmux.run(args))
                .await;
        }
        assert!(tmux.take().is_empty());
        assert!(resident.remembered().is_empty());
        // A coordinator that serves only `--answers` runs leaves panes alone,
        // even with a window in column mode.
        let columns = [column_agent("%1", "blocked", false, true)];
        resident.set_answers_only(true);
        resident
            .sync_attention(true, &columns, |args| tmux.run(args))
            .await;
        assert!(tmux.take().is_empty());
    }

    #[tokio::test]
    async fn a_stale_mark_on_a_pane_whose_agent_is_gone_is_read_and_cleared() {
        // A replaced resident left %5 marked; its agent quit and %5 is a
        // shell. This resident remembers nothing, but %2 is in a column
        // window.
        let resident = fresh_resident();
        let tmux = Tmux::new("%2 \n%5 1\n");
        resident
            .sync_attention(true, &[], |args| tmux.run(args))
            .await;
        assert_eq!(
            tmux.take(),
            vec![
                read_command(),
                words("set-option -pu -t %5 @masil-attention")
            ]
        );
        assert!(resident.remembered().is_empty());
        // Cleared: the next pass reads and finds nothing to write.
        tmux.show("%2 \n%5 \n");
        resident
            .sync_attention(true, &[], |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take(), vec![read_command()]);
    }

    #[tokio::test]
    async fn a_full_pass_reads_the_marks_and_writes_the_differences_in_one_command() {
        let resident = fresh_resident();
        let tmux = Tmux::new("%1 1\n%2 1\n%3 \n%4 \n%5 1\n");
        let agents = [
            column_agent("%1", "blocked", false, true),
            column_agent("%2", "idle", false, true),
            column_agent("%3", "blocked", false, false),
            column_agent("%4", "idle", true, true),
        ];
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        // %4 is new, %2 is cleared, and %5 (marked, no longer an agent) is
        // cleared; %1 stays.
        assert_eq!(
            tmux.take(),
            vec![
                read_command(),
                words(
                    "set-option -p -t %4 @masil-attention 1 ; set-option -pu -t %2 @masil-attention ; set-option -pu -t %5 @masil-attention"
                ),
            ]
        );
        assert_eq!(resident.remembered(), panes(&["%1", "%4"]));
        // The server now agrees: the pass still reads, and writes nothing.
        tmux.show("%1 1\n%2 \n%3 \n%4 1\n%5 \n");
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take(), vec![read_command()]);
    }

    #[tokio::test]
    async fn a_mark_that_columns_off_and_on_removed_is_written_again() {
        // `layout columns off` unset %1's mark and `on` came back before the
        // next listing: memory says marked, the server says not.
        let resident = fresh_resident();
        resident.remember_marks(panes(&["%1"]));
        let tmux = Tmux::new("%1 \n");
        let agents = [column_agent("%1", "blocked", false, true)];
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        assert_eq!(
            tmux.take(),
            vec![
                read_command(),
                words("set-option -p -t %1 @masil-attention 1")
            ]
        );
        assert_eq!(resident.remembered(), panes(&["%1"]));
    }

    #[tokio::test]
    async fn a_failed_read_changes_nothing() {
        let resident = fresh_resident();
        resident.remember_marks(panes(&["%1"]));
        let tmux = Tmux::new("%1 1\n%2 \n");
        tmux.reads_fail.store(true, Ordering::SeqCst);
        let agents = [column_agent("%2", "blocked", false, true)];
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        // No write follows a read that failed, and the memory stays.
        assert_eq!(tmux.take(), vec![read_command()]);
        assert_eq!(resident.remembered(), panes(&["%1"]));
    }

    #[tokio::test]
    async fn a_failed_write_is_tried_again_at_the_next_full_pass() {
        let resident = fresh_resident();
        let tmux = Tmux::new("%1 \n%2 1\n");
        tmux.writes_fail.store(true, Ordering::SeqCst);
        let agents = [column_agent("%1", "blocked", false, true)];
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        let write =
            words("set-option -p -t %1 @masil-attention 1 ; set-option -pu -t %2 @masil-attention");
        assert_eq!(tmux.take(), vec![read_command(), write.clone()]);
        // Part of the list may have been written: every pane that may carry
        // a mark is remembered, so a pass without a column window reads too.
        assert_eq!(resident.remembered(), panes(&["%1", "%2"]));
        tmux.writes_fail.store(false, Ordering::SeqCst);
        resident
            .sync_attention(false, &agents, |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take(), vec![read_command(), write]);
        assert_eq!(resident.remembered(), panes(&["%1"]));
    }

    #[tokio::test]
    async fn marks_come_off_when_column_mode_ends_and_then_cost_nothing() {
        let resident = fresh_resident();
        let tmux = Tmux::new("%1 \n");
        let columns = [column_agent("%1", "blocked", false, true)];
        resident
            .sync_attention(true, &columns, |args| tmux.run(args))
            .await;
        tmux.take();
        // No pane is in a column window now, but %1 is still marked.
        tmux.show("%1 1\n");
        let plain = [column_agent("%1", "blocked", false, false)];
        resident
            .sync_attention(false, &plain, |args| tmux.run(args))
            .await;
        assert_eq!(
            tmux.take(),
            vec![
                read_command(),
                words("set-option -pu -t %1 @masil-attention")
            ]
        );
        assert!(resident.remembered().is_empty());
        tmux.show("%1 \n");
        resident
            .sync_attention(false, &plain, |args| tmux.run(args))
            .await;
        assert!(tmux.take().is_empty());
    }

    #[tokio::test]
    async fn a_pane_that_closed_or_a_new_server_needs_no_write() {
        let resident = fresh_resident();
        let tmux = Tmux::new("%1 \n");
        let agents = [column_agent("%1", "blocked", false, true)];
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        tmux.take();
        assert_eq!(resident.remembered(), panes(&["%1"]));
        // %1 closed after the inventory: it is not listed, so it is neither
        // marked nor unmarked.
        tmux.show("%2 \n");
        resident
            .sync_attention(true, &agents, |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take(), vec![read_command()]);
        assert!(resident.remembered().is_empty());
        // A restarted server has no marks to find.
        resident.remember_marks(panes(&["%1"]));
        tmux.show("");
        resident
            .sync_attention(false, &[], |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take(), vec![read_command()]);
        assert!(resident.remembered().is_empty());
    }

    #[tokio::test]
    async fn a_single_pane_pass_marks_and_unmarks_its_pane_from_memory() {
        let resident = fresh_resident();
        resident.remember_marks(panes(&["%9"]));
        let tmux = Tmux::new("");
        let blocked = [
            column_agent("%2", "blocked", false, true),
            column_agent("%3", "blocked", false, true),
        ];
        resident
            .sync_pane_attention("%2", &blocked, |args| tmux.run(args))
            .await;
        // One write for %2 and no read: %3 and %9 are not touched.
        assert_eq!(
            tmux.take(),
            vec![words("set-option -p -t %2 @masil-attention 1")]
        );
        assert_eq!(resident.remembered(), panes(&["%2", "%9"]));
        // The same pass again writes nothing.
        resident
            .sync_pane_attention("%2", &blocked, |args| tmux.run(args))
            .await;
        assert!(tmux.take().is_empty());
        let idle = [column_agent("%2", "idle", false, true)];
        resident
            .sync_pane_attention("%2", &idle, |args| tmux.run(args))
            .await;
        assert_eq!(
            tmux.take(),
            vec![words("set-option -pu -t %2 @masil-attention")]
        );
        assert_eq!(resident.remembered(), panes(&["%9"]));
    }

    #[tokio::test]
    async fn a_single_pane_pass_without_a_change_sends_no_command() {
        let resident = fresh_resident();
        resident.remember_marks(panes(&["%9"]));
        let tmux = Tmux::new("");
        let plain = [column_agent("%2", "blocked", false, false)];
        resident
            .sync_pane_attention("%2", &plain, |args| tmux.run(args))
            .await;
        let idle = [column_agent("%2", "idle", false, true)];
        resident
            .sync_pane_attention("%2", &idle, |args| tmux.run(args))
            .await;
        assert!(tmux.take().is_empty());
        assert_eq!(resident.remembered(), panes(&["%9"]));
        // A coordinator that serves only `--answers` runs leaves panes alone.
        let blocked = [column_agent("%2", "blocked", false, true)];
        resident.set_answers_only(true);
        resident
            .sync_pane_attention("%2", &blocked, |args| tmux.run(args))
            .await;
        assert!(tmux.take().is_empty());
    }

    #[tokio::test]
    async fn a_failed_single_pane_write_leaves_the_memory() {
        let resident = fresh_resident();
        resident.remember_marks(panes(&["%2", "%9"]));
        let tmux = Tmux::new("");
        tmux.writes_fail.store(true, Ordering::SeqCst);
        let idle = [column_agent("%2", "idle", false, true)];
        resident
            .sync_pane_attention("%2", &idle, |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take().len(), 1);
        assert_eq!(resident.remembered(), panes(&["%2", "%9"]));
        let blocked = [column_agent("%3", "blocked", false, true)];
        resident
            .sync_pane_attention("%3", &blocked, |args| tmux.run(args))
            .await;
        assert_eq!(tmux.take().len(), 1);
        assert_eq!(resident.remembered(), panes(&["%2", "%9"]));
    }

    #[tokio::test]
    async fn stopping_clears_each_remembered_mark() {
        let resident = fresh_resident();
        let tmux = Tmux::new("");
        resident.clear_attention(|args| tmux.run(args)).await;
        assert!(tmux.take().is_empty());
        resident.remember_marks(panes(&["%3", "%1"]));
        resident.clear_attention(|args| tmux.run(args)).await;
        assert_eq!(
            tmux.take(),
            vec![
                words("set-option -pu -t %1 @masil-attention"),
                words("set-option -pu -t %3 @masil-attention"),
            ]
        );
        assert!(resident.remembered().is_empty());
        // A failed pane does not stop the others, and errors are ignored.
        tmux.writes_fail.store(true, Ordering::SeqCst);
        resident.remember_marks(panes(&["%1", "%2"]));
        resident.clear_attention(|args| tmux.run(args)).await;
        assert_eq!(tmux.take().len(), 2);
        assert!(resident.remembered().is_empty());
    }

    #[tokio::test]
    async fn an_aborted_watch_clears_every_mark_the_server_has() {
        let tmux = Tmux::new("%1 1\n%2 \n%3 1\n%4 0\n");
        clear_all_marks(|args| tmux.run(args)).await;
        assert_eq!(
            tmux.take(),
            vec![
                marks_argv(),
                words("set-option -pu -t %1 @masil-attention"),
                words("set-option -pu -t %3 @masil-attention"),
            ]
        );
        // No read, no writes.
        tmux.reads_fail.store(true, Ordering::SeqCst);
        clear_all_marks(|args| tmux.run(args)).await;
        assert_eq!(tmux.take().len(), 1);
    }
}
