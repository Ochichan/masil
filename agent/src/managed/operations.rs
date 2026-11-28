//! Durable management operations. A request is admitted and its dispatch
//! intent committed before any external effect; the confirmed stage is
//! committed after it. Nothing here repeats an effect whose outcome is
//! unknown. See docs/design/state-and-recovery.md sections 4–5.

use super::inbox::{AttentionPage, AttentionQuery, InboxItem, InboxTarget, WAITING};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const SCHEMA_VERSION: i64 = 2;
const V1: i64 = 1;
/// A store whose `meta.min_reader` is above this refuses this binary.
/// Additive changes keep min_reader; only a change older readers would
/// corrupt raises it.
pub(super) const READER_GENERATION: i64 = 2;
/// Live data (pages in use) at which pruning starts and admission stops,
/// docs/design/performance.md:145-150.
const SOFT_BYTES: i64 = 128 << 20;
const HIGH_WATER_BYTES: i64 = 224 << 20;
/// WAL content that checkpoints could not move, as when a reader holds an
/// old snapshot; admission stops above it.
const WAL_PRESSURE_BYTES: i64 = 32 << 20;
const JOURNAL_LIMIT_BYTES: i64 = 8 << 20;
const AUTOCHECKPOINT_PAGES: i64 = 2048;
/// The pre-v2 backup is kept this long after a successful upgrade.
const BACKUP_KEEP_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// SQLite 3.51.3 fixed the WAL-reset corruption bug.
const MIN_SQLITE: i32 = 3_051_003;
pub(super) const LEASE_MS: u64 = 30_000;
const RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PRUNE_ABOVE: i64 = 2048;
/// Records a store holds, not counting compacted ones.
const CAPACITY: i64 = 4096;
/// Compacted records (a live namespace's finished records past the
/// retention period): the key, action, last stage and times only.
const COMPACTED_CAPACITY: i64 = 65536;
/// A prune for age runs at most this often; one for size at most once a
/// minute, unless the store is nearly full.
const PRUNE_EVERY_MS: u64 = 60 * 60 * 1000;
const PRUNE_PRESSED_MS: u64 = 60 * 1000;
const MAX_EVIDENCE: usize = 2048;

/// States from which a new attempt may start: the previous attempt is proven
/// to have had no effect.
/// States after which the same key may run again: nothing took effect.
/// `cwd_rejected`: the launched child refused its directory and never
/// started the agent.
const RETRYABLE: [&str; 3] = ["rejected_before_effect", "not_applied", "cwd_rejected"];
pub(super) const DISPATCHING: &str = "dispatching";
pub(super) const UNKNOWN: &str = "outcome_unknown";

const SCHEMA: &str = "
CREATE TABLE operations (
  id INTEGER PRIMARY KEY,
  key TEXT NOT NULL UNIQUE,
  namespace TEXT NOT NULL,
  action TEXT NOT NULL,
  client_id TEXT NOT NULL,
  explicit INTEGER NOT NULL,
  target TEXT NOT NULL,
  run TEXT,
  boot TEXT NOT NULL,
  digest TEXT NOT NULL,
  payload_bytes INTEGER NOT NULL,
  state TEXT NOT NULL,
  ticket TEXT NOT NULL,
  attempts INTEGER NOT NULL,
  lease_until_ms INTEGER NOT NULL,
  owner_pid INTEGER NOT NULL,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  store_seq INTEGER NOT NULL
);
CREATE TABLE receipts (
  operation_id INTEGER NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
  ordinal INTEGER NOT NULL,
  stage TEXT NOT NULL,
  source TEXT NOT NULL,
  evidence TEXT,
  at_ms INTEGER NOT NULL,
  store_seq INTEGER NOT NULL,
  PRIMARY KEY (operation_id, ordinal)
);
CREATE TABLE meta (name TEXT PRIMARY KEY, value INTEGER NOT NULL);
INSERT INTO meta VALUES ('store_seq', 0);
CREATE INDEX operations_state ON operations(state, lease_until_ms);
CREATE INDEX operations_updated ON operations(updated_ms);
";

/// Version 2: feature migrations are recorded by name so that phases can
/// add tables in any order, and coordinator features are switched on here.
const V2_SCHEMA: &str = "
CREATE TABLE schema_features (name TEXT PRIMARY KEY, applied_ms INTEGER NOT NULL);
CREATE TABLE coordinator_features (name TEXT PRIMARY KEY, enabled_ms INTEGER NOT NULL);
INSERT INTO meta VALUES ('min_reader', 2);
";

/// Additive schema per feature, applied once each in any order. Later
/// phases add entries; names are never reused.
const FEATURES: &[(&str, &str)] = &[
    ("inbox", INBOX_SCHEMA),
    ("provider_secrets", PROVIDER_SECRETS_SCHEMA),
    ("prompt_queue", PROMPT_QUEUE_SCHEMA),
    ("notify", NOTIFY_SCHEMA),
    ("schedules", SCHEDULES_SCHEMA),
    ("remote_links", REMOTE_LINKS_SCHEMA),
    ("extensions", EXTENSIONS_SCHEMA),
    ("operations_compaction", COMPACTION_SCHEMA),
    ("restore_plans", RESTORE_SCHEMA),
    ("workspace_closures", WORKSPACE_CLOSURES_SCHEMA),
    ("view_preferences", VIEW_PREFERENCES_SCHEMA),
    ("turn_audits", TURN_AUDITS_SCHEMA),
    ("collision_snapshots", COLLISION_SNAPSHOTS_SCHEMA),
    ("circuit_breakers", CIRCUIT_BREAKERS_SCHEMA),
    ("cache_warmth", CACHE_WARMTH_SCHEMA),
    ("focus_shield", FOCUS_SHIELD_SCHEMA),
    ("permission_policies", PERMISSION_POLICIES_SCHEMA),
    ("permission_audit_log", PERMISSION_AUDIT_LOG_SCHEMA),
    ("arenas", ARENAS_SCHEMA),
    ("dvr_turns", DVR_TURNS_SCHEMA),
    ("composer_drafts", COMPOSER_DRAFTS_SCHEMA),
];

/// Phase 1A: deterministic per-turn audit reports & top risk-ranked hunks.
const TURN_AUDITS_SCHEMA: &str = "
CREATE TABLE turn_audits (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pane_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  checkpoint_id TEXT,
  prev_checkpoint_id TEXT,
  verdict TEXT NOT NULL,
  risk_score INTEGER NOT NULL,
  claim_verified INTEGER,
  findings_json TEXT NOT NULL,
  hunks_json TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
CREATE INDEX turn_audits_run ON turn_audits(run_id, created_ms DESC);
";

/// Phase 1B: live cross-worktree collision radar matrix snapshots.
const COLLISION_SNAPSHOTS_SCHEMA: &str = "
CREATE TABLE collision_snapshots (
  repo_key TEXT NOT NULL,
  agent_a TEXT NOT NULL,
  agent_b TEXT NOT NULL,
  severity TEXT NOT NULL,
  files_json TEXT NOT NULL,
  details_json TEXT NOT NULL,
  last_warned_ms INTEGER,
  computed_ms INTEGER NOT NULL,
  PRIMARY KEY (repo_key, agent_a, agent_b)
);
";

/// Phase 1C: per-run oscillation and same-error circuit breaker state.
const CIRCUIT_BREAKERS_SCHEMA: &str = "
CREATE TABLE circuit_breakers (
  run_id TEXT PRIMARY KEY,
  pane_id TEXT NOT NULL,
  recent_trees_json TEXT NOT NULL,
  last_error_hash TEXT,
  same_error_streak INTEGER NOT NULL DEFAULT 0,
  no_progress_streak INTEGER NOT NULL DEFAULT 0,
  tripped_reason TEXT,
  tripped_at_ms INTEGER,
  bypass_until_turn INTEGER NOT NULL DEFAULT 0,
  updated_ms INTEGER NOT NULL
);
";

/// Phase 1C: estimated prompt cache TTL tracking per run.
const CACHE_WARMTH_SCHEMA: &str = "
CREATE TABLE cache_warmth (
  run_id TEXT PRIMARY KEY,
  pane_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  ttl_secs INTEGER NOT NULL,
  last_turn_at_ms INTEGER NOT NULL,
  est_context_tokens INTEGER NOT NULL DEFAULT 0,
  updated_ms INTEGER NOT NULL
);
";

/// Phase 2B: deep-work Attention Shield state & held notification queue.
const FOCUS_SHIELD_SCHEMA: &str = "
CREATE TABLE focus_shield (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  active INTEGER NOT NULL DEFAULT 0,
  started_ms INTEGER,
  until_ms INTEGER,
  reason TEXT,
  updated_ms INTEGER NOT NULL
);
CREATE TABLE focus_held_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  pane_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  summary_json TEXT,
  created_ms INTEGER NOT NULL
);
CREATE INDEX focus_held_created ON focus_held_events(created_ms DESC);
";

/// Phase 3A: user-authored zero-trust permission firewall rules.
const PERMISSION_POLICIES_SCHEMA: &str = "
CREATE TABLE permission_policies (
  id TEXT PRIMARY KEY,
  scope TEXT NOT NULL,
  match_json TEXT NOT NULL,
  max_risk TEXT NOT NULL,
  action TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  source TEXT NOT NULL DEFAULT 'user',
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
";

/// Phase 3A: durable audit trail for every automated or manual firewall decision.
const PERMISSION_AUDIT_LOG_SCHEMA: &str = "
CREATE TABLE permission_audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id TEXT NOT NULL,
  pane_id TEXT NOT NULL,
  rule_id TEXT,
  provider TEXT NOT NULL,
  command TEXT NOT NULL,
  risk_tier TEXT NOT NULL,
  decision TEXT NOT NULL,
  prompt_digest TEXT NOT NULL,
  screen_excerpt TEXT,
  revoked_ms INTEGER,
  created_ms INTEGER NOT NULL
);
CREATE INDEX permission_audit_run ON permission_audit_log(run_id, created_ms DESC);
";

/// Phase 3B: multi-provider Best-of-N Agent Arena runs and racers.
const ARENAS_SCHEMA: &str = "
CREATE TABLE arenas (
  id TEXT PRIMARY KEY,
  repo_key TEXT NOT NULL,
  base_commit TEXT NOT NULL,
  base_tree_oid TEXT,
  prompt TEXT NOT NULL,
  verify_cmd TEXT,
  status TEXT NOT NULL,
  winner_racer TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE TABLE arena_racers (
  arena_id TEXT NOT NULL REFERENCES arenas(id) ON DELETE CASCADE,
  racer_name TEXT NOT NULL,
  provider TEXT NOT NULL,
  model TEXT,
  worktree_id TEXT NOT NULL,
  pane_id TEXT NOT NULL,
  run_id TEXT NOT NULL,
  status TEXT NOT NULL,
  elapsed_ms INTEGER,
  verify_exit_code INTEGER,
  audit_verdict TEXT,
  files_changed INTEGER,
  insertions INTEGER,
  deletions INTEGER,
  PRIMARY KEY (arena_id, racer_name)
);
";

/// Phase 3B: cross-provider Time-Travel DVR turn index with pin protection.
const DVR_TURNS_SCHEMA: &str = "
CREATE TABLE dvr_turns (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id TEXT NOT NULL,
  pane_id TEXT NOT NULL,
  turn_seq INTEGER NOT NULL,
  provider TEXT NOT NULL,
  prompt_preview TEXT,
  checkpoint_id TEXT NOT NULL,
  tree_oid TEXT NOT NULL,
  audit_verdict TEXT,
  files_changed INTEGER NOT NULL,
  terminal_excerpt TEXT,
  pinned INTEGER NOT NULL DEFAULT 0,
  pin_note TEXT,
  created_ms INTEGER NOT NULL,
  UNIQUE(run_id, turn_seq)
);
";

const PROMPT_CORE_LEDGER_FEATURE: &[(&str, &str)] =
    &[("prompt_core_ledger", PROMPT_CORE_LEDGER_SCHEMA)];

/// C2b keeps the prompt number outside the pane option ledger on servers
/// whose input goes through the core ledger.  The operation record remains
/// the receipt; this small table preserves the highest consumed number after
/// old receipts are compacted.
const PROMPT_CORE_LEDGER_SCHEMA: &str = "
CREATE TABLE prompt_sequences (
  run TEXT PRIMARY KEY,
  sequence INTEGER NOT NULL
);
";

/// T1-d (AM-14): an agent restore's plan, found by the snapshot's SHA-256,
/// and how far each of its targets got. The store is this server's, so
/// another server keeps its own plan (claims beside the snapshot tell it
/// what this one restored).
const WORKSPACE_CLOSURES_SCHEMA: &str = "
CREATE TABLE workspace_closures (
 source TEXT NOT NULL, boot TEXT NOT NULL, kind TEXT NOT NULL, target TEXT NOT NULL,
 seq INTEGER NOT NULL, cause TEXT NOT NULL CHECK(cause='explicit_delete'), at_ms INTEGER NOT NULL,
 PRIMARY KEY(source,boot,kind,target,seq)
);
CREATE TABLE workspace_bindings (
 source TEXT NOT NULL, snapshot TEXT NOT NULL, slot INTEGER NOT NULL,
 boot TEXT NOT NULL, session_id TEXT NOT NULL, window_id TEXT NOT NULL,
 window_index INTEGER NOT NULL, pane_id TEXT NOT NULL, link_id TEXT NOT NULL,
 PRIMARY KEY(source,snapshot,slot,boot,pane_id)
);
";

const RESTORE_SCHEMA: &str = "
CREATE TABLE restore_plans (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  snapshot_sha256 TEXT NOT NULL UNIQUE,
  snapshot_path TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL
);
CREATE TABLE restore_targets (
  plan_id INTEGER NOT NULL REFERENCES restore_plans(id) ON DELETE CASCADE,
  target INTEGER NOT NULL,
  name TEXT NOT NULL,
  stage TEXT NOT NULL,
  boot TEXT,
  attempt INTEGER NOT NULL,
  start_key TEXT,
  pane_id TEXT,
  run TEXT,
  detail TEXT,
  updated_ms INTEGER NOT NULL,
  PRIMARY KEY (plan_id, target)
);
";

/// D1 (RL-12): what one terminal client keeps of the agent views, keyed by
/// the core's `masil_client_profile`. `view` is a saved list view (NULL
/// follows the server's `@masil-agent-view`); `ui` is the agent UI's filter
/// tab, selection and scroll as JSON.
const VIEW_PREFERENCES_SCHEMA: &str = "
CREATE TABLE view_preferences (
  profile TEXT PRIMARY KEY,
  view TEXT,
  ui TEXT NOT NULL,
  updated_ms INTEGER NOT NULL
);
";

/// At most this many client rows; a write drops the least recently used.
const VIEW_PREFERENCES_MAX: i64 = 64;
/// A client row unused this long is dropped.
const VIEW_PREFERENCES_KEEP_MS: u64 = 90 * 24 * 60 * 60 * 1000;
/// Aggregate JSON budget shared by independent per-client UI namespaces.
pub(super) const VIEW_UI_MAX: usize = 16_384;

/// One client's stored view preferences.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewPreference {
    pub view: Option<String>,
    pub ui: String,
}

/// What a write to a client row changes; the other column keeps its value
/// (a new row starts with no view and an empty UI state).
#[derive(Clone, Debug)]
pub enum ViewChange {
    View(Option<String>),
    #[cfg(test)]
    Ui(String),
}

/// M-13: what a person writes in a Masil composer, per terminal client
/// profile and agent run (`composer_drafts`). A body stays until the person
/// sends, empties or discards it, as queue bodies do (D8); past the quota a
/// save is refused, and no draft is dropped to make room.
/// Slots closed in the boot that bound them, and every slot each boot bound.
type ClosedSessionSlots = (
    std::collections::HashSet<(String, usize)>,
    std::collections::HashSet<(String, usize)>,
);
/// Closed targets and closed slot indexes of one boot.
type ClosedTargets = (
    std::collections::HashSet<(String, String)>,
    std::collections::HashSet<usize>,
);

const COMPOSER_DRAFTS_SCHEMA: &str = "
CREATE TABLE composer_drafts (
  id TEXT PRIMARY KEY NOT NULL,
  profile TEXT NOT NULL,
  endpoint_key TEXT NOT NULL,
  pane TEXT NOT NULL,
  boot TEXT NOT NULL,
  generation TEXT NOT NULL,
  run TEXT NOT NULL,
  provider TEXT NOT NULL,
  label TEXT NOT NULL,
  body TEXT NOT NULL,
  attachments TEXT NOT NULL,
  revision INTEGER NOT NULL,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  send_unknown TEXT,
  UNIQUE (profile, endpoint_key, run)
);
";
/// Drafts and bytes of bodies and attachments one profile keeps, and all
/// profiles together.
const DRAFTS_PROFILE_ITEMS: i64 = 64;
const DRAFTS_PROFILE_BYTES: i64 = 2 << 20;
const DRAFTS_ITEMS: i64 = 256;
const DRAFTS_BYTES: i64 = 8 << 20;
const DRAFT_TAKEN: &str = "draft_conflict: another composer already keeps a draft for this agent; reload it before saving";
const DRAFT_GONE: &str =
    "draft_conflict: the draft was sent or discarded in another composer; nothing was saved";
const DRAFT_CHANGED: &str =
    "draft_conflict: the draft changed in another composer; reload it first";
const DRAFT_MOVED: &str =
    "draft_conflict: the draft belongs to another agent run; nothing was saved";

const DRAFT_COLUMNS: &str = "id, endpoint_key, pane, boot, generation, run, provider, label, body, attachments, revision, created_ms, updated_ms, send_unknown";

/// A draft row read without trusting its column types: its ID and
/// revision as far as they read, and the draft or why it cannot be read.
struct StoredDraft {
    id: String,
    revision: u64,
    draft: Result<super::composer_drafts::Draft, String>,
}

/// Reads one row of `DRAFT_COLUMNS`; a column of the wrong type or a value
/// `composer_drafts::check` refuses makes only this row unreadable.
fn stored_draft(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredDraft> {
    use super::composer_drafts::{Draft, Owner, check};
    use rusqlite::types::ValueRef;
    const NAMES: [&str; 14] = [
        "ID",
        "endpoint key",
        "pane",
        "boot",
        "generation",
        "run",
        "provider",
        "label",
        "body",
        "attachments",
        "revision",
        "created time",
        "updated time",
        "send mark",
    ];
    let text = |index: usize| -> rusqlite::Result<Result<String, String>> {
        Ok(match row.get_ref(index)? {
            ValueRef::Text(bytes) => String::from_utf8(bytes.to_vec())
                .map_err(|_| format!("its {} is not UTF-8", NAMES[index])),
            _ => Err(format!("its {} is not text", NAMES[index])),
        })
    };
    let integer = |index: usize| -> rusqlite::Result<Result<i64, String>> {
        Ok(match row.get_ref(index)? {
            ValueRef::Integer(value) => Ok(value),
            _ => Err(format!("its {} is not an integer", NAMES[index])),
        })
    };
    let id = match row.get_ref(0)? {
        ValueRef::Text(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => String::new(),
    };
    let texts = (0..10).map(text).collect::<rusqlite::Result<Vec<_>>>()?;
    let (revision, created, updated) = (integer(10)?, integer(11)?, integer(12)?);
    let send_unknown = match row.get_ref(13)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(_) => text(13)?.map(Some),
        _ => Err(format!("its {} is not text", NAMES[13])),
    };
    let stored_revision = revision.clone().map_or(0, |revision| revision as u64);
    let draft = (|| {
        let mut texts = texts.into_iter();
        let mut next = || texts.next().expect("ten text columns");
        let id = next()?;
        let owner = Owner {
            endpoint_key: next()?,
            pane: next()?,
            boot: next()?,
            generation: next()?,
            run: next()?,
            provider: next()?,
            label: next()?,
        };
        let body = next()?;
        let attachments: Vec<String> = serde_json::from_str(&next()?)
            .map_err(|error| format!("its attachments are not a list of paths: {error}"))?;
        let revision = revision?;
        if !(1..i64::MAX).contains(&revision) {
            return Err("its revision is out of range".to_owned());
        }
        check(&owner, &body, &attachments)?;
        let send_unknown = send_unknown?;
        if let Some(key) = &send_unknown {
            super::composer_drafts::check_send_mark(key)?;
        }
        Ok(Draft {
            id,
            owner,
            body,
            attachments,
            revision: revision as u64,
            created_ms: created?.max(0) as u64,
            updated_ms: updated?.max(0) as u64,
            send_unknown,
        })
    })();
    Ok(StoredDraft {
        id,
        revision: stored_revision,
        draft,
    })
}

/// A restore plan unused this long is dropped.
const RESTORE_KEEP_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// One target of a restore plan: its snapshot index and progress
/// (`pending`, `started`, `ready`, `readiness_unconfirmed`,
/// `resume_mismatch`, `exited`, `failed_not_started`, `unknown`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RestoreTarget {
    pub index: usize,
    pub stage: String,
    pub boot: Option<String>,
    pub attempt: u32,
    pub start_key: Option<String>,
    pub pane_id: Option<String>,
    pub run: Option<String>,
    pub detail: Option<String>,
}

/// T1-e (RL-02): a live namespace (a run that still runs, this server's
/// boot) never ends, so its finished records are compacted after the
/// retention period instead of deleted: the receipts go, and a retry with
/// the same key gets the recorded stage. Earlier binaries ignore the
/// column; they count compacted records toward their capacity.
const COMPACTION_SCHEMA: &str = "
ALTER TABLE operations ADD COLUMN compacted_ms INTEGER;
CREATE INDEX operations_compacted ON operations(compacted_ms);
";

/// Resident extensions this server's coordinator keeps (P9,
/// docs/extensions.md); their state survives a coordinator that is
/// replaced, so a failing one is not started again by the next.
const EXTENSIONS_SCHEMA: &str = "
CREATE TABLE extensions (
  name TEXT PRIMARY KEY,
  enabled INTEGER NOT NULL,
  state TEXT NOT NULL,
  restarts INTEGER NOT NULL DEFAULT 0,
  window_ms INTEGER NOT NULL DEFAULT 0,
  failed_ms INTEGER,
  changed_ms INTEGER NOT NULL
);
";

/// A resident extension as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ExtensionRow {
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) state: String,
    pub(crate) restarts: i64,
    pub(crate) window_ms: i64,
    /// When it was last switched on or off (`ext enable|disable`).
    pub(crate) changed_ms: i64,
}

/// Connections this server's coordinator holds to endpoints (P8b,
/// docs/agent-endpoints.md): what the person asked for, where the merged
/// inbox stands, and the caller's SSH agent and configuration root.
const REMOTE_LINKS_SCHEMA: &str = "
CREATE TABLE remote_links (
  endpoint TEXT PRIMARY KEY,
  desired TEXT NOT NULL,
  revision INTEGER NOT NULL,
  instance INTEGER,
  cursor INTEGER,
  ssh_auth_sock TEXT,
  config_root TEXT,
  changed_ms INTEGER NOT NULL
);
";

/// A link as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LinkRow {
    pub(crate) endpoint: String,
    pub(crate) desired: String,
    pub(crate) revision: i64,
    pub(crate) instance: Option<i64>,
    pub(crate) cursor: Option<i64>,
    pub(crate) ssh_auth_sock: Option<String>,
    pub(crate) config_root: Option<String>,
}

/// Schedules (docs/schedules.md). A run row is claimed before its action
/// starts, so a due time runs at most once; `missed` rows settle the times
/// that were not run.
const SCHEDULES_SCHEMA: &str = "
CREATE TABLE schedules (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  spec TEXT NOT NULL,
  action TEXT NOT NULL,
  enabled INTEGER NOT NULL,
  created_ms INTEGER NOT NULL,
  changed_ms INTEGER NOT NULL
);
CREATE TABLE schedule_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  schedule_id INTEGER NOT NULL,
  due_ms INTEGER NOT NULL,
  state TEXT NOT NULL,
  started_ms INTEGER,
  ended_ms INTEGER,
  result TEXT,
  UNIQUE (schedule_id, due_ms)
);
";
/// Run rows kept per schedule.
const SCHEDULE_RUNS_KEPT: i64 = 200;

/// A schedule as stored, with the latest due time it settled.
#[derive(Clone, Debug)]
pub(crate) struct ScheduleRow {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) spec: String,
    pub(crate) action: Value,
    pub(crate) enabled: bool,
    pub(crate) created_ms: i64,
    pub(crate) changed_ms: i64,
    pub(crate) last_due: Option<i64>,
    pub(crate) last_state: Option<String>,
}

/// One read of a server's inbox for another server's stream (P8b).
#[derive(Debug)]
pub(crate) struct StreamInbox {
    pub(crate) instance: i64,
    pub(crate) enabled: bool,
    /// The snapshot's `store_seq`.
    pub(crate) as_of: i64,
    /// Where the next read starts.
    pub(crate) cursor: i64,
    pub(crate) items: Vec<Value>,
    /// Ids open (unread and unresolved) as of the snapshot, newest first.
    pub(crate) open: Vec<i64>,
    pub(crate) truncated: bool,
}

/// What `schedule_record` settled: the due time this caller may run, and
/// whether a missed-schedule event was written.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ScheduleClaim {
    pub(crate) run: Option<i64>,
    pub(crate) event: bool,
}

/// Notifications (docs/notifications.md). A row is written, in the same
/// transaction that moves the cursor past its event, before anything is
/// sent: a notification is tried at most once, never twice.
const NOTIFY_SCHEMA: &str = "
CREATE TABLE notify_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  event_id INTEGER NOT NULL,
  store_seq INTEGER NOT NULL,
  route TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  outcome TEXT NOT NULL,
  UNIQUE (event_id, store_seq, route)
);
CREATE TABLE notify_env (name TEXT PRIMARY KEY, value TEXT NOT NULL);
INSERT INTO meta VALUES ('notify_enabled', 0);
INSERT INTO meta VALUES ('notify_seq', 0);
";
const NOTIFY_KEEP: i64 = 1000;
const NOTIFY_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;
/// Events read per notification batch.
const NOTIFY_BATCH: i64 = 200;

/// An event a notification pass claimed, with the log rows for its routes.
#[derive(Clone, Debug)]
pub(crate) struct NotifyEvent {
    pub(crate) id: i64,
    pub(crate) kind: String,
    pub(crate) provider: String,
    pub(crate) pane: String,
    pub(crate) run: String,
    pub(crate) summary: Option<Value>,
    pub(crate) observed_ms: u64,
    /// Log row per route, to record how sending went.
    pub(crate) rows: Vec<(String, i64)>,
}

/// What a claim found: events to send, and how many were too old to.
#[derive(Default, Debug)]
pub(crate) struct NotifyClaim {
    pub(crate) events: Vec<NotifyEvent>,
    pub(crate) stale: usize,
}

/// The prompt queue (docs/prompt-queue.md). A row's prompt is the operation
/// `operation_key`; the trigger copies that operation's state to the row in
/// the same transaction, whoever changes it, so the row keeps it after the
/// operation is pruned. Bodies stay until the person removes them (D8); a
/// sent body goes 24 h after `sent_ms`.
const PROMPT_QUEUE_SCHEMA: &str = "
CREATE TABLE prompt_queue (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  run TEXT NOT NULL,
  pane TEXT NOT NULL,
  provider TEXT NOT NULL,
  position INTEGER NOT NULL,
  body TEXT,
  attachments TEXT NOT NULL,
  revision INTEGER NOT NULL,
  operation_key TEXT,
  op_state TEXT,
  op_updated_ms INTEGER,
  note TEXT,
  created_ms INTEGER NOT NULL,
  updated_ms INTEGER NOT NULL,
  sent_ms INTEGER
);
CREATE INDEX prompt_queue_run ON prompt_queue (run, position, id);
CREATE INDEX prompt_queue_operation ON prompt_queue (operation_key);
CREATE TRIGGER prompt_queue_follow AFTER UPDATE OF state ON operations
WHEN NEW.action = 'prompt'
BEGIN
  UPDATE prompt_queue SET op_state = NEW.state, op_updated_ms = NEW.updated_ms,
    sent_ms = CASE
      WHEN sent_ms IS NULL
        AND NEW.state IN ('delivered', 'native_accepted', 'user_confirmed_delivered')
      THEN NEW.updated_ms ELSE sent_ms END
  WHERE operation_key = NEW.key;
END;
";
/// A sent body is kept this long, the row a week (to read its receipt).
const QUEUE_SENT_BODY_MS: u64 = 24 * 60 * 60 * 1000;
const QUEUE_SENT_ROW_MS: u64 = 7 * 24 * 60 * 60 * 1000;
/// Queue quota: items and bytes of kept bodies and attachments.
const QUEUE_ITEMS: i64 = 256;
const QUEUE_BYTES: i64 = 2 << 20;
const QUEUE_RUN_ITEMS: i64 = 64;

/// Per-run secrets a provider's local server checks (OpenCode's server
/// password, docs/agent-answers.md). The store is 0600 and doctor bundles
/// leave it out.
const PROVIDER_SECRETS_SCHEMA: &str = "
CREATE TABLE provider_secrets (
  run TEXT PRIMARY KEY,
  provider TEXT NOT NULL,
  secret TEXT NOT NULL,
  created_ms INTEGER NOT NULL
);
";
/// Secrets of runs that are gone are kept this long against a run that is
/// registering while the cleanup lists live runs.
const SECRET_GRACE_MS: u64 = 60_000;
const SECRET_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Durable attention events (docs/inbox.md). AUTOINCREMENT keeps public IDs
/// unique after pruning; a resolution may arrive before its request.
const INBOX_SCHEMA: &str = "
CREATE TABLE inbox_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  store_seq INTEGER NOT NULL,
  source TEXT NOT NULL,
  source_ref TEXT NOT NULL,
  provider TEXT NOT NULL,
  pane TEXT NOT NULL,
  run TEXT NOT NULL,
  revision INTEGER,
  kind TEXT NOT NULL,
  native_ref TEXT,
  summary TEXT,
  observed_ms INTEGER NOT NULL,
  acked_ms INTEGER,
  resolved_ms INTEGER,
  resolution TEXT,
  UNIQUE (source, source_ref)
);
CREATE INDEX inbox_open ON inbox_events(resolved_ms, acked_ms, store_seq);
CREATE INDEX inbox_run ON inbox_events(run, store_seq);
CREATE TABLE inbox_resolutions (
  source TEXT NOT NULL,
  source_ref TEXT NOT NULL,
  resolved_ms INTEGER NOT NULL,
  resolution TEXT NOT NULL,
  PRIMARY KEY (source, source_ref)
);
INSERT INTO meta VALUES ('inbox_fence', 0);
INSERT INTO meta VALUES ('inbox_enabled', 0);
INSERT INTO meta VALUES ('inbox_dropped', 0);
";
const INBOX_KEEP: i64 = 4096;
const INBOX_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;
const INBOX_SUMMARY_BYTES: usize = 2048;

/// One attention event as a producer reports it.
pub(crate) struct InboxEvent<'a> {
    pub source: &'a str,
    pub source_ref: &'a str,
    pub provider: &'a str,
    pub pane: &'a str,
    pub run: &'a str,
    pub revision: Option<i64>,
    pub kind: &'a str,
    pub native_ref: Option<&'a str>,
    pub summary: Option<Value>,
    pub observed_ms: u64,
}

const INBOX_ITEM_COLUMNS: &str = "id, store_seq, source, pane, run, revision, kind, summary,
    observed_ms, acked_ms, resolution";

/// One SQL predicate is shared by attention counts, pages and exact checks.
/// WAITING is a fixed internal list, so quoting it here cannot admit input.
fn inbox_attention_predicate(fence: &str) -> String {
    let waiting = WAITING
        .iter()
        .map(|kind| format!("'{}'", kind.replace('\'', "''")))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "resolved_ms IS NULL AND (kind IN ({waiting}) OR (acked_ms IS NULL AND store_seq > {fence}))"
    )
}

fn inbox_item_from_row(row: &rusqlite::Row<'_>, fence: i64) -> rusqlite::Result<InboxItem> {
    let seq: i64 = row.get(1)?;
    let summary: Option<String> = row.get(7)?;
    let acked: Option<i64> = row.get(9)?;
    Ok(InboxItem {
        id: row.get(0)?,
        seq,
        source: row.get(2)?,
        pane: row.get(3)?,
        run: row.get(4)?,
        revision: row.get(5)?,
        kind: row.get(6)?,
        summary: summary.and_then(|text| serde_json::from_str(&text).ok()),
        observed_ms: row.get::<_, i64>(8)?.max(0) as u64,
        read: acked.is_some() || seq <= fence,
        resolution: row.get(10)?,
    })
}

#[derive(Debug)]
pub(crate) struct Store {
    conn: Connection,
    path: PathBuf,
}

const QUEUE_COLUMNS: &str = "id, run, pane, provider, position, body, attachments, revision,
  operation_key, op_state, note, created_ms, updated_ms, sent_ms";

/// One queued prompt (docs/prompt-queue.md).
#[derive(Clone, Debug, Serialize)]
pub(crate) struct QueueItem {
    pub id: i64,
    pub run: String,
    pub pane: String,
    pub provider: String,
    pub position: i64,
    /// None once a sent body's day is over.
    pub body: Option<String>,
    pub attachments: Value,
    pub revision: i64,
    pub operation_key: Option<String>,
    pub op_state: Option<String>,
    pub note: Option<String>,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub sent_ms: Option<u64>,
}

/// A change of a staged queued prompt.
pub(crate) enum QueueChange {
    Body(String),
    Attachments(Value),
    /// 1-based place among the run's items.
    Position(i64),
}

impl QueueItem {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let attachments: String = row.get(6)?;
        Ok(Self {
            id: row.get(0)?,
            run: row.get(1)?,
            pane: row.get(2)?,
            provider: row.get(3)?,
            position: row.get(4)?,
            body: row.get(5)?,
            attachments: serde_json::from_str(&attachments).unwrap_or(Value::Array(Vec::new())),
            revision: row.get(7)?,
            operation_key: row.get(8)?,
            op_state: row.get(9)?,
            note: row.get(10)?,
            created_ms: row.get::<_, i64>(11)?.max(0) as u64,
            updated_ms: row.get::<_, i64>(12)?.max(0) as u64,
            sent_ms: row.get::<_, Option<i64>>(13)?.map(|at| at.max(0) as u64),
        })
    }

    fn hidden_after(mut self, now: u64) -> Self {
        if self
            .sent_ms
            .is_some_and(|sent| now.saturating_sub(sent) >= QUEUE_SENT_BODY_MS)
        {
            self.body = None;
        }
        self
    }

    /// staged, sending, sent, unknown or not_sent, from its operation.
    pub fn state(&self) -> &'static str {
        match self.op_state.as_deref() {
            None | Some("rejected_before_effect" | "not_applied") => "staged",
            Some(DISPATCHING) => "sending",
            Some("delivered" | "native_accepted" | "user_confirmed_delivered") => "sent",
            Some(UNKNOWN) => "unknown",
            Some("user_confirmed_not_delivered") => "not_sent",
            Some(_) => "unknown",
        }
    }

    fn stale() -> String {
        "queue_stale: the queued prompt changed since it was shown; look at it again".into()
    }

    /// Whether this item of `current_run` may change now.
    fn changeable(&self, revision: Option<i64>, current_run: &str) -> Result<(), String> {
        if self.run != current_run {
            return Err("queue_held: this prompt was queued for an earlier run of the agent; it can be removed or added again".into());
        }
        match self.state() {
            "staged" => {}
            "sending" => {
                return Err(
                    "queue_sending: this prompt is being sent; look at it again shortly".into(),
                );
            }
            state => {
                return Err(format!(
                    "queue_not_staged: this prompt is {state}; settle an unknown one with `agent operation resolve`, or queue a sent one again with `add --from`"
                ));
            }
        }
        if revision.is_some_and(|revision| revision != self.revision) {
            return Err(Self::stale());
        }
        Ok(())
    }
}

pub(crate) struct NewOperation<'a> {
    pub namespace: &'a str,
    pub action: &'a str,
    pub id: &'a str,
    pub explicit: bool,
    pub target: &'a str,
    pub run: Option<&'a str>,
    pub boot: &'a str,
    pub digest: &'a str,
    pub payload_bytes: u64,
}

/// The queue row a prompt admission marks (`admit_with`).
pub(crate) struct QueuedPrompt<'a> {
    pub item: i64,
    pub revision: i64,
    pub run: &'a str,
}

/// Permission to attempt the effect once, identified by `ticket`.
#[derive(Clone, Debug)]
pub(crate) struct Ticket {
    pub op: i64,
    pub key: String,
    pub ticket: String,
}

#[derive(Debug)]
pub(crate) enum Admission {
    Dispatch(Ticket),
    /// The key already has a result. Report it; never repeat the effect.
    Recorded(Record),
    /// A previous attempt's lease expired without a result.
    NeedsReconcile(Record),
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Record {
    #[serde(skip)]
    pub op: i64,
    pub operation_key: String,
    pub action: String,
    pub id: String,
    pub explicit: bool,
    pub target: String,
    pub run: Option<String>,
    pub boot: String,
    pub digest: String,
    pub payload_bytes: u64,
    pub state: String,
    #[serde(skip)]
    pub ticket: String,
    pub attempts: u32,
    pub lease_until_ms: u64,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// When its receipts were dropped (T1-e); the stage stays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compacted_ms: Option<u64>,
    pub receipts: Vec<ReceiptRow>,
}

impl Record {
    /// The dispatch intent evidence of the current attempt.
    pub fn intent(&self) -> Option<&Value> {
        self.receipts
            .iter()
            .rev()
            .filter(|receipt| receipt.stage == "dispatch_intent")
            .filter_map(|receipt| receipt.evidence.as_ref())
            .find(|evidence| evidence["ticket"] == self.ticket.as_str())
    }
}

fn prompt_slot(record: &Record) -> Option<u64> {
    record
        .intent()
        .and_then(|intent| intent["slot"].as_u64())
        .filter(|slot| *slot != 0)
}

fn prompt_consumes_slot(state: &str) -> bool {
    matches!(
        state,
        DISPATCHING
            | "delivered"
            | "native_accepted"
            | "user_confirmed_delivered"
            | "user_confirmed_not_delivered"
            | UNKNOWN
    )
}

/// Only outcomes that are final for a prompt number belong in the compact
/// sequence row. Live and unknown attempts are found from their operation
/// records instead, so a later proof of `not_applied` can reuse the number.
fn prompt_persists_slot(state: &str) -> bool {
    matches!(
        state,
        "delivered"
            | "native_accepted"
            | "user_confirmed_delivered"
            | "user_confirmed_not_delivered"
    )
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ReceiptRow {
    pub ordinal: u32,
    pub stage: String,
    pub source: String,
    pub evidence: Option<Value>,
    pub at_ms: u64,
}

pub(super) fn key(namespace: &str, action: &str, id: &str) -> String {
    format!("{namespace}/{action}/{id}")
}

/// Client-chosen operation IDs are short printable tokens.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// `$XDG_STATE_HOME/masil/operations`, else `~/.local/state/masil/operations`,
/// owner-only and canonical: SQLITE_OPEN_NOFOLLOW rejects any symlinked component.
pub(super) fn state_base() -> Result<PathBuf, String> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/state"))
        })
        .ok_or_else(|| "no absolute XDG_STATE_HOME or HOME".into())
}

/// One file per server socket.
fn store_name(socket: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    let digest = Sha256::digest(socket.as_os_str().as_bytes());
    let name: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("{name}.sqlite3")
}

fn state_directory() -> Result<PathBuf, String> {
    private_directory(&state_base()?.join("masil/operations"))
}

/// Creates `directory` if needed and returns its canonical path, owned by
/// this user and closed to group and other.
pub(crate) fn private_directory(directory: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let directory = directory
        .canonicalize()
        .map_err(|error| format!("{}: {error}", directory.display()))?;
    let metadata = fs::symlink_metadata(&directory).map_err(|error| error.to_string())?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(format!(
            "{} is not a directory you own",
            directory.display()
        ));
    }
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    Ok(directory)
}

fn sql(error: rusqlite::Error) -> String {
    format!("operation store: {error}")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) const STORE_NEWER: &str = "store_newer";

/// How far a run-wide read reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Through {
    /// Up to this store sequence, the newest a client displayed.
    Seq(i64),
    /// Events recorded at or before this time, when a command read the agent.
    Before(u64),
}

fn reader_allowed(minimum: Option<i64>) -> Result<(), String> {
    match minimum {
        Some(minimum) if minimum > READER_GENERATION => Err(format!(
            "{STORE_NEWER}: the operation store needs masil-agent reader generation {minimum}; \
             this process is generation {READER_GENERATION}. Restart long-running masil-agent \
             processes such as agent ui and session autosave after an upgrade"
        )),
        _ => Ok(()),
    }
}

fn backup_path(store: &Path) -> PathBuf {
    let mut path = store.as_os_str().to_owned();
    path.push(".pre-v2.bak");
    PathBuf::from(path)
}

/// Copies the store as it is now through a second, read-only connection.
/// The caller holds the write lock, so no commit can land in between.
fn take_backup(store: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let backup = backup_path(store);
    match fs::symlink_metadata(&backup) {
        // The leftover of an earlier failed attempt.
        Ok(metadata) if metadata.is_file() => {
            fs::remove_file(&backup).map_err(|error| format!("store backup: {error}"))?
        }
        Ok(_) => return Err(format!("{} is not a regular file", backup.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("store backup: {error}")),
    }
    let target = backup
        .to_str()
        .ok_or("store backup path is not UTF-8")?
        .to_owned();
    let reader = Connection::open_with_flags(
        store,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    reader.busy_timeout(Duration::from_secs(2)).map_err(sql)?;
    let copied = reader
        .execute("VACUUM INTO ?1", [&target])
        .map_err(sql)
        .and_then(|_| {
            // The directory is owner-only, so the moment before this is not
            // visible to other users.
            fs::set_permissions(&backup, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("store backup: {error}"))
        });
    if let Err(error) = copied {
        let _ = fs::remove_file(&backup);
        return Err(error);
    }
    Ok(backup)
}

/// Removes the pre-v2 backup once it is older than the keep period.
fn expire_backup(store: &Path, now: u64) {
    let backup = backup_path(store);
    let Ok(metadata) = fs::symlink_metadata(&backup) else {
        return;
    };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_millis() as u64);
    if metadata.is_file() && modified.is_some_and(|modified| modified + BACKUP_KEEP_MS <= now) {
        let _ = fs::remove_file(&backup);
    }
}

/// Applies each feature migration not yet recorded, one transaction each.
/// The check is repeated under the write lock, so concurrent openers apply
/// a feature once.
fn apply_features(
    conn: &mut Connection,
    features: &[(&str, &str)],
    now: u64,
) -> Result<(), String> {
    if features.is_empty() {
        return Ok(());
    }
    let applied = |conn: &Connection, name: &str| -> Result<bool, String> {
        conn.query_row(
            "SELECT 1 FROM schema_features WHERE name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()
        .map(|found| found.is_some())
        .map_err(sql)
    };
    for (name, schema) in features {
        if applied(conn, name)? {
            continue;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        if !applied(&tx, name)? {
            tx.execute_batch(schema).map_err(sql)?;
            tx.execute(
                "INSERT INTO schema_features VALUES (?1, ?2)",
                params![name, now as i64],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
    }
    Ok(())
}

/// Bytes in pages that hold data; freed pages stay in the file.
fn live_bytes(conn: &Connection) -> Result<i64, String> {
    conn.query_row(
        "SELECT ((SELECT page_count FROM pragma_page_count())
                 - (SELECT freelist_count FROM pragma_freelist_count()))
                * (SELECT page_size FROM pragma_page_size())",
        [],
        |row| row.get(0),
    )
    .map_err(sql)
}

impl Store {
    /// Open the store for one server socket (the environment). It lives in
    /// the private state directory, not beside the socket: temporary
    /// directories are cleaned while a server can still be running.
    pub fn open(socket: &Path) -> Result<Self, String> {
        let unavailable = |error: String| {
            if super::failure::has_registered_code(&error) {
                error
            } else {
                format!("store_unavailable: {error}")
            }
        };
        let directory = state_directory().map_err(unavailable)?;
        Self::open_path(&directory.join(store_name(socket))).map_err(unavailable)
    }

    /// Status of the store for `socket` without creating anything; `None`
    /// when no management command has used one for this server yet.
    pub fn inspect(socket: &Path) -> Result<Option<Value>, String> {
        let socket = socket
            .canonicalize()
            .map_err(|error| format!("native socket: {error}"))?;
        let Ok(directory) = state_base().map(|base| base.join("masil/operations")) else {
            return Ok(None);
        };
        let Ok(directory) = directory.canonicalize() else {
            return Ok(None);
        };
        let path = directory.join(store_name(&socket));
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        super::store::validate_private_metadata(&metadata, "operation store")?;
        // Read-only: no migration, no journal-mode change, no instance.
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        conn.busy_timeout(Duration::from_secs(2)).map_err(sql)?;
        let version = Self::user_version(&conn)?;
        let minimum: Option<i64> = if version >= SCHEMA_VERSION {
            conn.query_row(
                "SELECT value FROM meta WHERE name = 'min_reader'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
        } else {
            None
        };
        if version < V1 || reader_allowed(minimum).is_err() {
            return Ok(Some(json!({
                "path": path,
                "schema_version": version,
                "min_reader": minimum,
                "reader_generation": READER_GENERATION,
                "initialized": version != 0,
                "supported": false,
            })));
        }
        let store = Self { conn, path };
        let mut status = store.status()?;
        // Per-connection settings of this reader, not of the writers.
        if let Some(object) = status.as_object_mut() {
            object.remove("synchronous");
            object.remove("fullfsync");
        }
        status["initialized"] = json!(true);
        if version == V1 {
            status["migrates_on_next_write"] = json!(true);
        }
        // A count, not records: a store no writer of this version opened
        // yet lacks later columns.
        let unresolved: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM operations WHERE state IN (?1, ?2)",
                [DISPATCHING, UNKNOWN],
                |row| row.get(0),
            )
            .map_err(sql)?;
        status["unresolved"] = json!(unresolved);
        Ok(Some(status))
    }

    /// Coordinator features switched on in the store for `socket` under the
    /// state directory `base`, read without creating or changing anything.
    /// Empty when no store or no version 2 store exists yet. The inbox is a
    /// feature while its own switch is on, so the two never disagree.
    pub fn enabled_features(base: &Path, socket: &Path) -> Result<Vec<String>, String> {
        let socket = socket
            .canonicalize()
            .map_err(|error| format!("native socket: {error}"))?;
        let Ok(directory) = base.join("masil/operations").canonicalize() else {
            return Ok(Vec::new());
        };
        let path = directory.join(store_name(&socket));
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return Ok(Vec::new());
        };
        super::store::validate_private_metadata(&metadata, "operation store")?;
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        conn.busy_timeout(Duration::from_secs(2)).map_err(sql)?;
        if Self::user_version(&conn)? < SCHEMA_VERSION {
            return Ok(Vec::new());
        }
        // A newer masil-agent owns this store: this one starts nothing for it.
        Self::check_reader_in(&conn)?;
        let mut statement = conn
            .prepare("SELECT name FROM coordinator_features ORDER BY name")
            .map_err(sql)?;
        let mut features = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        if Self::inbox_enabled_in(&conn)? && !features.iter().any(|name| name == "inbox") {
            features.push("inbox".into());
        }
        if Self::notify_enabled_in(&conn)? && !features.iter().any(|name| name == "notify") {
            features.push("notify".into());
        }
        let schedules: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schedules')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if schedules
            && conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM schedules WHERE enabled = 1)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql)?
            && !features.iter().any(|name| name == "schedules")
        {
            features.push("schedules".into());
        }
        let extensions: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'extensions')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if extensions
            && conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM extensions WHERE enabled = 1 AND state != 'failed' AND state != 'stopped')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql)?
            && !features.iter().any(|name| name == "extensions")
        {
            features.push("extensions".into());
        }
        // A link counts while its endpoint is still configured and on.
        let links: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'remote_links')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if links {
            let mut statement = conn
                .prepare(
                    "SELECT endpoint, config_root FROM remote_links WHERE desired = 'connected'",
                )
                .map_err(sql)?;
            let wanted: Vec<(String, Option<String>)> = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?;
            let live = wanted.iter().any(|(endpoint, root)| {
                super::endpoints::load_in(root.as_deref().map(Path::new))
                    .is_ok_and(|all| all.iter().any(|e| e.id == *endpoint && e.enabled))
            });
            if live && !features.iter().any(|name| name == "remote") {
                features.push("remote".into());
            }
        }
        // An `--answers` run keeps its secret until the coordinator sees it end.
        let secrets: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'provider_secrets')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if secrets
            && conn
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM provider_secrets)",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(sql)?
            && !features.iter().any(|name| name == "answers")
        {
            features.push("answers".into());
        }
        features.sort();
        Ok(features)
    }

    /// Random identity of this database, recorded in the server so that a
    /// store deleted under a running server is noticed instead of recreated.
    pub fn instance(&self) -> Result<i64, String> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'instance'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)
    }

    /// A store at `path`, for tests of code outside this module.
    #[cfg(test)]
    pub(super) fn open_at(path: &Path) -> Result<Self, String> {
        Self::open_path(path)
    }

    pub(crate) fn open_path(path: &Path) -> Result<Self, String> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => super::store::validate_private_metadata(&metadata, "operation store")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(path)
                {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                        let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
                        super::store::validate_private_metadata(&metadata, "operation store")?;
                    }
                    Err(error) => return Err(format!("operation store: {error}")),
                }
            }
            Err(error) => return Err(format!("operation store: {error}")),
        }
        if rusqlite::version_number() < MIN_SQLITE {
            return Err(format!(
                "store_unsupported: SQLite {} lacks the WAL-reset fix",
                rusqlite::version()
            ));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        conn.busy_timeout(Duration::from_secs(2)).map_err(sql)?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
            .map_err(sql)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(format!(
                "store_unsupported: operation store journal mode is {mode}"
            ));
        }
        // FULL syncs every commit. F_FULLFSYNC is off: every namespace (run,
        // server boot) ends with the OS, so power-loss durability would not
        // prevent any duplicate; `operations status` reports this profile.
        conn.execute_batch(&format!(
            "PRAGMA synchronous=FULL; PRAGMA fullfsync=OFF; PRAGMA checkpoint_fullfsync=OFF;
             PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;
             PRAGMA journal_size_limit={JOURNAL_LIMIT_BYTES}; PRAGMA wal_autocheckpoint={AUTOCHECKPOINT_PAGES};"
        ))
        .map_err(sql)?;
        let mut store = Self {
            conn,
            path: path.to_path_buf(),
        };
        store.migrate()?;
        Ok(store)
    }

    fn user_version(conn: &Connection) -> Result<i64, String> {
        conn.query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(sql)
    }

    fn migrate(&mut self) -> Result<(), String> {
        // The common case needs no write lock.
        if Self::user_version(&self.conn)? < SCHEMA_VERSION {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql)?;
            // Another process may have created or upgraded the store first.
            match Self::user_version(&tx)? {
                0 => {
                    tx.execute_batch(SCHEMA).map_err(sql)?;
                    tx.execute_batch(V2_SCHEMA).map_err(sql)?;
                    let instance = i64::from_str_radix(&super::nonce()?[..15], 16)
                        .map_err(|error| error.to_string())?;
                    tx.execute("INSERT INTO meta VALUES ('instance', ?1)", [instance])
                        .map_err(sql)?;
                    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
                        .map_err(sql)?;
                    tx.commit().map_err(sql)?;
                }
                V1 => {
                    // The backup is taken while this transaction holds the
                    // write lock, so it is exactly the state being upgraded.
                    let backup = take_backup(&self.path)?;
                    let upgraded = tx
                        .execute_batch(V2_SCHEMA)
                        .and_then(|()| tx.pragma_update(None, "user_version", SCHEMA_VERSION))
                        .and_then(|()| tx.commit());
                    if let Err(error) = upgraded {
                        // The live store is still an intact version 1.
                        let _ = fs::remove_file(&backup);
                        return Err(sql(error));
                    }
                }
                _ => tx.commit().map_err(sql)?,
            }
        }
        self.check_reader()?;
        self.apply_features()?;
        expire_backup(&self.path, now_ms());
        Ok(())
    }

    /// Refuses a store that a newer, incompatible masil-agent has upgraded.
    fn check_reader(&self) -> Result<(), String> {
        let minimum: Option<i64> = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'min_reader'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        reader_allowed(minimum)
    }

    fn apply_features(&mut self) -> Result<(), String> {
        apply_features(&mut self.conn, FEATURES, now_ms())
    }

    /// Run inside every write transaction, so a long-lived connection
    /// notices a newer binary raising min_reader before it writes again.
    fn check_reader_in(conn: &Connection) -> Result<(), String> {
        let minimum: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'min_reader'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        reader_allowed(minimum)
    }

    fn next_seq(tx: &Connection) -> Result<i64, String> {
        Self::check_reader_in(tx)?;
        tx.query_row(
            "UPDATE meta SET value = value + 1 WHERE name = 'store_seq' RETURNING value",
            [],
            |row| row.get(0),
        )
        .map_err(sql)
    }

    fn append(
        tx: &rusqlite::Transaction<'_>,
        op: i64,
        stage: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<(), String> {
        let seq = Self::next_seq(tx)?;
        let evidence = evidence
            .map(Value::to_string)
            .filter(|text| text.len() <= MAX_EVIDENCE);
        tx.execute(
            "INSERT INTO receipts (operation_id, ordinal, stage, source, evidence, at_ms, store_seq)
             VALUES (?1, (SELECT COALESCE(MAX(ordinal), 0) + 1 FROM receipts WHERE operation_id = ?1),
                     ?2, ?3, ?4, ?5, ?6)",
            params![op, stage, source, evidence, now as i64, seq],
        )
        .map_err(sql)?;
        Ok(())
    }

    /// Admit a request and commit its dispatch intent in one transaction.
    /// `intent` holds what reconcile needs to judge this attempt later.
    /// The plan for a snapshot, made the first time with `legacy` (what a
    /// receipt from before plans proved) in the same transaction; true when
    /// it is new. Plans unused for `RESTORE_KEEP_MS` go first. IDs are never
    /// reused, so a new plan's start keys are its own.
    pub fn restore_plan(
        &mut self,
        sha256: &str,
        path: &str,
        legacy: &[(String, RestoreTarget)],
        now: u64,
    ) -> Result<(i64, bool), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        tx.execute(
            "DELETE FROM restore_plans WHERE updated_ms < ?1
             AND (snapshot_sha256 NOT LIKE 'workspace:%' OR NOT EXISTS (
               SELECT 1 FROM restore_targets t WHERE t.plan_id = restore_plans.id
               AND t.stage NOT IN ('ready', 'dismissed')
             ))",
            [now.saturating_sub(RESTORE_KEEP_MS) as i64],
        )
        .map_err(sql)?;
        let found: Option<i64> = tx
            .query_row(
                "SELECT id FROM restore_plans WHERE snapshot_sha256 = ?1",
                [sha256],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        let plan = match found {
            Some(id) => {
                tx.execute(
                    "UPDATE restore_plans SET updated_ms = ?2, snapshot_path = ?3 WHERE id = ?1",
                    params![id, now as i64, path],
                )
                .map_err(sql)?;
                (id, false)
            }
            None => {
                tx.execute(
                    "INSERT INTO restore_plans (snapshot_sha256, snapshot_path, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?3)",
                    params![sha256, path, now as i64],
                )
                .map_err(sql)?;
                let id = tx.last_insert_rowid();
                for (name, target) in legacy {
                    Self::restore_set_in(&tx, id, name, target, now)?;
                }
                (id, true)
            }
        };
        tx.commit().map_err(sql)?;
        Ok(plan)
    }

    /// Snapshot files referenced by workspace targets not yet verified ready
    /// or explicitly dismissed. Ordinary snapshot retention must preserve them.
    pub(crate) fn workspace_recovery_snapshots(&self) -> Result<Vec<String>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT DISTINCT p.snapshot_path FROM restore_plans p
             JOIN restore_targets t ON t.plan_id = p.id
             WHERE p.snapshot_sha256 LIKE 'workspace:%'
               AND t.stage NOT IN ('ready', 'dismissed') ORDER BY p.snapshot_path",
            )
            .map_err(sql)?;
        statement
            .query_map([], |row| row.get(0))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    pub(crate) fn workspace_record_closures(
        &mut self,
        source: &str,
        boot: &str,
        targets: &[(String, String, u64)],
        now: u64,
    ) -> Result<(), String> {
        super::valid_boot(boot)?;
        if source.len() != 64
            || !source.bytes().all(|b| b.is_ascii_hexdigit())
            || targets.is_empty()
            || targets.len() > 128
        {
            return Err("invalid workspace closure batch".into());
        }
        for (kind, target, seq) in targets {
            Self::workspace_object(kind, target)?;
            if *seq == 0 || *seq > i64::MAX as u64 {
                return Err("invalid workspace close sequence".into());
            }
        }
        // These records outlive the server boot, unlike dispatch receipts.
        self.conn
            .execute_batch("PRAGMA fullfsync=ON; PRAGMA checkpoint_fullfsync=ON;")
            .map_err(sql)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        for (kind, target, seq) in targets {
            tx.execute(
                "INSERT INTO workspace_closures VALUES (?1,?2,?3,?4,?5,'explicit_delete',?6)
                ON CONFLICT(source,boot,kind,target,seq) DO NOTHING",
                params![source, boot, kind, target, *seq as i64, now as i64],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    pub(crate) fn workspace_object(kind: &str, target: &str) -> Result<(), String> {
        let id = |text: &str, prefix: char| {
            text.strip_prefix(prefix).is_some_and(|n| {
                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<u32>().is_ok()
            })
        };
        let valid = match kind {
            "pane" => id(target, '%'),
            "window" => id(target, '@'),
            "session" => id(target, '$'),
            "linkpane" => target.split_once(':').is_some_and(|(link, pane)| {
                link.strip_prefix('l').is_some_and(|n| {
                    !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                        && n.parse::<u64>()
                            .is_ok_and(|n| n > 0 && n <= i64::MAX as u64)
                }) && id(pane, '%')
            }),
            // A restore pane's creation tag: workspace.<snapshot digest>.<slot>.
            "binding" => target
                .strip_prefix("workspace.")
                .and_then(|rest| rest.split_once('.'))
                .is_some_and(|(digest, slot)| {
                    digest.len() == 64
                        && digest.bytes().all(|b| b.is_ascii_hexdigit())
                        && !slot.is_empty()
                        && slot.bytes().all(|b| b.is_ascii_digit())
                        && slot.parse::<usize>().is_ok_and(|n| n < 4096)
                }),
            "link" => {
                let fields: Vec<_> = target.split(':').collect();
                matches!(fields.as_slice(), [session, window, index] if id(session, '$') && id(window, '@')
                    && !index.is_empty() && index.bytes().all(|b| b.is_ascii_digit()) && index.parse::<u32>().is_ok())
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err("invalid workspace closure target".into())
        }
    }

    pub(crate) fn workspace_bind(
        &mut self,
        source: &str,
        digest: &str,
        boot: &str,
        bindings: &[(usize, String, String, i64, String, String)],
    ) -> Result<(), String> {
        super::valid_boot(boot)?;
        if [source, digest]
            .iter()
            .any(|v| v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("invalid workspace binding identity".into());
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        for (slot, session, window, index, pane, link) in bindings {
            Self::workspace_object("session", session)?;
            Self::workspace_object("window", window)?;
            Self::workspace_object("pane", pane)?;
            Self::workspace_object("linkpane", &format!("{link}:%0"))?;
            if *slot >= 4096 || *index < 0 {
                return Err("invalid workspace binding index".into());
            }
            tx.execute(
                "INSERT INTO workspace_bindings VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)
                ON CONFLICT(source,snapshot,slot,boot,pane_id) DO NOTHING",
                params![
                    source,
                    digest,
                    *slot as i64,
                    boot,
                    session,
                    window,
                    index,
                    pane,
                    link
                ],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Slots of `digest` whose restore pane closed before its binding was
    /// written, in any boot: the creation tag names the slot. A slot bound in
    /// the boot of the close is recorded against its pane, so it is left out.
    pub(crate) fn workspace_closed_tags(
        &self,
        source: &str,
        digest: &str,
    ) -> Result<std::collections::HashSet<usize>, String> {
        let prefix = format!("workspace.{digest}.");
        let mut tagged = self
            .conn
            .prepare(
                "SELECT boot,target FROM workspace_closures WHERE source=?1 AND kind='binding'",
            )
            .map_err(sql)?;
        let targets = tagged
            .query_map(params![source], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        let mut bound = self
            .conn
            .prepare(
                "SELECT DISTINCT boot,slot FROM workspace_bindings WHERE source=?1 AND snapshot=?2",
            )
            .map_err(sql)?;
        let bound: std::collections::HashSet<(String, usize)> = bound
            .query_map(params![source, digest], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        Ok(targets
            .into_iter()
            .filter_map(|(boot, target)| {
                let slot = target.strip_prefix(&prefix)?.parse::<usize>().ok()?;
                (!bound.contains(&(boot, slot))).then_some(slot)
            })
            .collect())
    }

    /// Slots of `digest` bound in a boot whose session a person closed in
    /// that boot, and every slot bound in each boot.
    pub(crate) fn workspace_closed_sessions(
        &self,
        source: &str,
        digest: &str,
    ) -> Result<ClosedSessionSlots, String> {
        let pairs = |query: &str| -> Result<std::collections::HashSet<(String, usize)>, String> {
            let mut statement = self.conn.prepare(query).map_err(sql)?;
            statement
                .query_map(params![source, digest], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
                })
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)
        };
        Ok((
            pairs(
                "SELECT DISTINCT b.boot,b.slot FROM workspace_bindings b
            JOIN workspace_closures c ON c.source=b.source AND c.boot=b.boot
              AND c.kind='session' AND c.target=b.session_id
            WHERE b.source=?1 AND b.snapshot=?2",
            )?,
            pairs(
                "SELECT DISTINCT boot,slot FROM workspace_bindings WHERE source=?1 AND snapshot=?2",
            )?,
        ))
    }

    /// Slots of `digest` closed in `boot`, bound or not, and the session
    /// each slot bound in `boot` was created in.
    pub(crate) fn workspace_boot_closures(
        &self,
        source: &str,
        digest: &str,
        boot: &str,
    ) -> Result<
        (
            std::collections::HashSet<usize>,
            std::collections::HashMap<usize, String>,
        ),
        String,
    > {
        let mut bound = self
            .conn
            .prepare(
                "SELECT DISTINCT b.slot FROM workspace_bindings b
            JOIN workspace_closures c ON c.source=b.source AND c.boot=b.boot
            WHERE b.source=?1 AND b.snapshot=?2 AND b.boot=?3 AND (
              (c.kind='pane' AND c.target=b.pane_id) OR
              (c.kind='linkpane' AND c.target=b.link_id || ':' || b.pane_id))",
            )
            .map_err(sql)?;
        let mut closed: std::collections::HashSet<usize> = bound
            .query_map(params![source, digest, boot], |r| {
                r.get::<_, i64>(0).map(|n| n as usize)
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        let prefix = format!("workspace.{digest}.");
        let mut tagged = self
            .conn
            .prepare(
                "SELECT target FROM workspace_closures WHERE source=?1 AND boot=?2 AND kind='binding'",
            )
            .map_err(sql)?;
        for target in tagged
            .query_map(params![source, boot], |r| r.get::<_, String>(0))
            .map_err(sql)?
        {
            if let Some(slot) = target
                .map_err(sql)?
                .strip_prefix(&prefix)
                .and_then(|slot| slot.parse::<usize>().ok())
            {
                closed.insert(slot);
            }
        }
        let mut sessions = self
            .conn
            .prepare(
                "SELECT slot,session_id FROM workspace_bindings WHERE source=?1 AND snapshot=?2 AND boot=?3",
            )
            .map_err(sql)?;
        let sessions = sessions
            .query_map(params![source, digest, boot], |r| {
                Ok((r.get::<_, i64>(0)? as usize, r.get::<_, String>(1)?))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        Ok((closed, sessions))
    }

    pub(crate) fn workspace_closed(
        &self,
        source: &str,
        boot: &str,
        digest: &str,
        after: u64,
    ) -> Result<ClosedTargets, String> {
        let mut direct = self
            .conn
            .prepare(
                "SELECT kind,target FROM workspace_closures WHERE source=?1 AND boot=?2 AND seq>?3",
            )
            .map_err(sql)?;
        let direct = direct
            .query_map(params![source, boot, after as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        let mut slots = self
            .conn
            .prepare(
                "SELECT DISTINCT b.slot FROM workspace_bindings b
            JOIN workspace_closures c ON c.source=b.source AND c.boot=b.boot
            WHERE b.source=?1 AND b.snapshot=?2 AND (
              (c.kind='pane' AND c.target=b.pane_id) OR
              (c.kind='linkpane' AND c.target=b.link_id || ':' || b.pane_id))",
            )
            .map_err(sql)?;
        let slots = slots
            .query_map(params![source, digest], |r| {
                r.get::<_, i64>(0).map(|n| n as usize)
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        Ok((direct, slots))
    }

    pub(crate) fn workspace_recovery_entries(&self) -> Result<Vec<Value>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT p.snapshot_path,t.target,t.stage,t.boot,t.pane_id,t.run,t.detail
             FROM restore_plans p JOIN restore_targets t ON t.plan_id=p.id
             WHERE p.snapshot_sha256 LIKE 'workspace:%' AND t.stage NOT IN ('ready','dismissed')
             ORDER BY p.updated_ms DESC,t.target",
            )
            .map_err(sql)?;
        statement.query_map([], |row| Ok(json!({
            "path": row.get::<_,String>(0)?, "index": row.get::<_,i64>(1)?,
            "stage": row.get::<_,String>(2)?, "boot": row.get::<_,Option<String>>(3)?,
            "pane_id": row.get::<_,Option<String>>(4)?, "run": row.get::<_,Option<String>>(5)?,
            "detail": row.get::<_,Option<String>>(6)?,
        }))).map_err(sql)?.collect::<Result<_,_>>().map_err(sql)
    }

    /// A report reads targets and launch records from one SQLite snapshot.
    /// It neither creates a store nor admits/reconciles any effect.
    pub(crate) fn workspace_report_readonly(
        socket: &Path,
        instance: &str,
    ) -> Result<Vec<Value>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return if instance.is_empty() {
                Ok(Vec::new())
            } else {
                Err("store_replaced: workspace operation receipts are unavailable".into())
            };
        };
        if instance.is_empty() || store.instance()?.to_string() != instance {
            return Err("store_replaced: workspace operation store identity changed".into());
        }
        store.workspace_report_rows()
    }

    fn workspace_report_rows(&self) -> Result<Vec<Value>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT p.snapshot_sha256,p.snapshot_path,t.target,t.name,t.stage,t.boot,
                    t.pane_id,t.run,t.detail,t.start_key,o.state,o.ticket,o.action,o.boot
             FROM restore_plans p JOIN restore_targets t ON t.plan_id=p.id
             LEFT JOIN operations o ON o.key=t.start_key
             WHERE p.snapshot_sha256 LIKE 'workspace:%' AND t.stage!='dismissed'
             ORDER BY p.updated_ms DESC,t.target",
            )
            .map_err(sql)?;
        statement.query_map([], |r| Ok(json!({
            "snapshot_sha":r.get::<_,String>(0)?, "path":r.get::<_,String>(1)?,
            "index":r.get::<_,i64>(2)?, "name":r.get::<_,String>(3)?,
            "stage":r.get::<_,String>(4)?, "boot":r.get::<_,Option<String>>(5)?,
            "pane_id":r.get::<_,Option<String>>(6)?, "run":r.get::<_,Option<String>>(7)?,
            "detail":r.get::<_,Option<String>>(8)?, "start_key":r.get::<_,Option<String>>(9)?,
            "operation_state":r.get::<_,Option<String>>(10)?,
            "operation_run":r.get::<_,Option<String>>(11)?,
            "operation_action":r.get::<_,Option<String>>(12)?,
            "operation_boot":r.get::<_,Option<String>>(13)?,
        }))).map_err(sql)?.collect::<Result<Vec<_>,_>>().map_err(sql)
    }

    /// The targets of a plan that got anywhere, by snapshot index.
    pub fn restore_targets(
        &self,
        plan: i64,
    ) -> Result<std::collections::BTreeMap<usize, RestoreTarget>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT target, stage, boot, attempt, start_key, pane_id, run, detail
                 FROM restore_targets WHERE plan_id = ?1",
            )
            .map_err(sql)?;
        statement
            .query_map([plan], |row| {
                let index = row.get::<_, i64>(0)? as usize;
                Ok((
                    index,
                    RestoreTarget {
                        index,
                        stage: row.get(1)?,
                        boot: row.get(2)?,
                        attempt: row.get::<_, i64>(3)? as u32,
                        start_key: row.get(4)?,
                        pane_id: row.get(5)?,
                        run: row.get(6)?,
                        detail: row.get(7)?,
                    },
                ))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    /// Compare and set a workspace placement in one transaction. A losing
    /// claim or a late outcome cannot overwrite the winning pane or boot.
    pub(crate) fn workspace_restore_set(
        &mut self,
        plan: i64,
        name: &str,
        target: &RestoreTarget,
        outcome: bool,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        type PlacementRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let previous: Option<PlacementRow> = tx.query_row(
            "SELECT boot, pane_id, start_key, detail FROM restore_targets WHERE plan_id=?1 AND target=?2",
            params![plan, target.index as i64],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional().map_err(sql)?;
        if let Some((boot, pane, key, detail)) = previous {
            if boot == target.boot {
                let previous: Value = serde_json::from_str(detail.as_deref().unwrap_or(""))
                    .map_err(|_| "workspace restore placement record is invalid")?;
                let next: Value = serde_json::from_str(target.detail.as_deref().unwrap_or(""))
                    .map_err(|_| "workspace restore placement record is invalid")?;
                if pane != target.pane_id
                    || key != target.start_key
                    || previous["generation"] != next["generation"]
                    || previous["restore_slot"] != next["restore_slot"]
                {
                    return Err("identity_mismatch: workspace slot already belongs to another pane or generation".into());
                }
                if !outcome {
                    return tx.commit().map_err(sql);
                }
            } else if outcome {
                return Err(
                    "identity_mismatch: workspace outcome belongs to an earlier boot".into(),
                );
            }
        } else if outcome {
            return Err("workspace outcome has no admitted placement".into());
        }
        Self::restore_set_in(&tx, plan, name, target, now)?;
        tx.commit().map_err(sql)
    }

    /// Records a refused workspace slot unless this boot already has a row
    /// for it, which may name a placed pane or a launch.
    pub(crate) fn workspace_refuse_set(
        &mut self,
        plan: i64,
        name: &str,
        target: &RestoreTarget,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let previous: Option<Option<String>> = tx
            .query_row(
                "SELECT boot FROM restore_targets WHERE plan_id=?1 AND target=?2",
                params![plan, target.index as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if previous.is_none_or(|boot| boot != target.boot) {
            Self::restore_set_in(&tx, plan, name, target, now)?;
        }
        tx.commit().map_err(sql)
    }

    /// Records how far a target got.
    pub fn restore_set(
        &mut self,
        plan: i64,
        name: &str,
        target: &RestoreTarget,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::restore_set_in(&tx, plan, name, target, now)?;
        tx.commit().map_err(sql)
    }

    /// A readiness verdict, kept only while the row is still that launch's.
    pub fn restore_settle(
        &mut self,
        plan: i64,
        target: &RestoreTarget,
        now: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE restore_targets SET stage = ?4, updated_ms = ?5
                 WHERE plan_id = ?1 AND target = ?2 AND start_key IS ?3",
                params![
                    plan,
                    target.index as i64,
                    target.start_key,
                    target.stage,
                    now as i64
                ],
            )
            .map(drop)
            .map_err(sql)
    }

    fn restore_set_in(
        tx: &Connection,
        plan: i64,
        name: &str,
        target: &RestoreTarget,
        now: u64,
    ) -> Result<(), String> {
        tx.execute(
            "INSERT INTO restore_targets (plan_id, target, name, stage, boot, attempt, start_key,
               pane_id, run, detail, updated_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT (plan_id, target) DO UPDATE SET name = excluded.name,
               stage = excluded.stage, boot = excluded.boot, attempt = excluded.attempt,
               start_key = excluded.start_key, pane_id = excluded.pane_id, run = excluded.run,
               detail = excluded.detail, updated_ms = excluded.updated_ms",
            params![
                plan,
                target.index as i64,
                name,
                target.stage,
                target.boot,
                target.attempt as i64,
                target.start_key,
                target.pane_id,
                target.run,
                target.detail,
                now as i64
            ],
        )
        .map_err(sql)?;
        tx.execute(
            "UPDATE restore_plans SET updated_ms = ?2 WHERE id = ?1",
            params![plan, now as i64],
        )
        .map_err(sql)?;
        Ok(())
    }

    /// Room for one more record: under `CAPACITY` whole records and
    /// `COMPACTED_CAPACITY` compacted ones.
    fn check_capacity_in(tx: &Connection) -> Result<(), String> {
        let (count, compacted) = Self::counts_in(tx)?;
        if count >= CAPACITY {
            return Err("operation_store_full: resolve or wait for older operations to expire before new durable requests".into());
        }
        if compacted >= COMPACTED_CAPACITY {
            return Err("operation_store_full: a long-running agent or this server's boot holds 65,536 compacted results; they go when that run ends or the server restarts".into());
        }
        Ok(())
    }

    /// Whole and compacted records.
    fn counts_in(conn: &Connection) -> Result<(i64, i64), String> {
        conn.query_row(
            "SELECT COUNT(*) - COUNT(compacted_ms), COUNT(compacted_ms) FROM operations",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(sql)
    }

    fn prompt_records_in(conn: &Connection, run: &str) -> Result<Vec<Record>, String> {
        let keys: Vec<String> = {
            let mut statement = conn
                .prepare(
                    "SELECT key FROM operations
                     WHERE namespace = ?1 AND action = 'prompt'
                     ORDER BY store_seq DESC",
                )
                .map_err(sql)?;
            statement
                .query_map([format!("run:{run}")], |row| row.get(0))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        keys.iter()
            .filter_map(|key| Self::record_in(conn, key).transpose())
            .collect()
    }

    fn prompt_record_in(conn: &Connection, run: &str, slot: u64) -> Result<Option<Record>, String> {
        Ok(Self::prompt_records_in(conn, run)?
            .into_iter()
            .find(|record| prompt_slot(record) == Some(slot)))
    }

    fn prompt_unresolved_in(conn: &Connection, run: &str) -> Result<bool, String> {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM operations
              WHERE namespace = ?1 AND action = 'prompt' AND state IN (?2, ?3))",
            params![format!("run:{run}"), DISPATCHING, UNKNOWN],
            |row| row.get(0),
        )
        .map_err(sql)
    }

    fn prompt_next_in(conn: &Connection, run: &str) -> Result<u64, String> {
        let stored: Option<i64> = conn
            .query_row(
                "SELECT sequence FROM prompt_sequences WHERE run = ?1",
                [run],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        let stored = u64::try_from(stored.unwrap_or_default())
            .map_err(|_| "prompt operation counter is invalid")?;
        let recovered = Self::prompt_records_in(conn, run)?
            .iter()
            .filter(|record| prompt_consumes_slot(&record.state))
            .filter_map(prompt_slot)
            .max()
            .unwrap_or_default();
        stored
            .max(recovered)
            .checked_add(1)
            .ok_or_else(|| "prompt operation counter exhausted".into())
    }

    fn set_prompt_sequence_in(
        tx: &rusqlite::Transaction<'_>,
        run: &str,
        slot: u64,
    ) -> Result<(), String> {
        let slot = i64::try_from(slot).map_err(|_| "prompt operation counter exhausted")?;
        Self::check_reader_in(tx)?;
        tx.execute(
            "INSERT INTO prompt_sequences (run, sequence) VALUES (?1, ?2)
             ON CONFLICT (run) DO UPDATE SET sequence = MAX(sequence, excluded.sequence)",
            params![run, slot],
        )
        .map_err(sql)?;
        Ok(())
    }

    fn enable_prompt_core_ledger(&mut self) -> Result<(), String> {
        apply_features(&mut self.conn, PROMPT_CORE_LEDGER_FEATURE, now_ms())
    }

    pub fn admit(
        &mut self,
        new: &NewOperation<'_>,
        intent: Value,
        now: u64,
    ) -> Result<Admission, String> {
        self.admit_with(new, intent, now, None)
    }

    /// The next prompt slot for a run on the core-ledger path.  The number
    /// survives receipt compaction in `prompt_sequences`; the scan repairs a
    /// narrow crash window after a receipt commits before its sequence row.
    pub fn prompt_next(&mut self, run: &str) -> Result<u64, String> {
        self.enable_prompt_core_ledger()?;
        Self::prompt_next_in(&self.conn, run)
    }

    /// The current receipt for a numbered prompt slot, if its receipts have
    /// not expired.  A prompt can have a non-numeric operation key (queues
    /// and automatic submissions), so this cannot be reconstructed from the
    /// public operation number alone.
    pub fn prompt_record(&mut self, run: &str, slot: u64) -> Result<Option<Record>, String> {
        self.enable_prompt_core_ledger()?;
        Self::prompt_record_in(&self.conn, run, slot)
    }

    /// A dispatching or unknown prompt blocks every new prompt for its run.
    pub fn prompt_unresolved(&mut self, run: &str) -> Result<bool, String> {
        self.enable_prompt_core_ledger()?;
        Self::prompt_unresolved_in(&self.conn, run)
    }

    /// Records a prompt's terminal consumed slot. A live dispatch or unknown
    /// attempt occupies its number through the operation scan; keeping either
    /// in the compact sequence would make a later `not_applied` proof consume
    /// a number that native delivery can reuse.
    pub fn note_prompt_result(&mut self, record: &Record) -> Result<(), String> {
        if record.action != "prompt" {
            return Ok(());
        }
        self.enable_prompt_core_ledger()?;
        let Some(run) = record.run.as_deref() else {
            return Ok(());
        };
        let Some(slot) = prompt_slot(record) else {
            return Ok(());
        };
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        if prompt_persists_slot(&record.state) {
            Self::set_prompt_sequence_in(&tx, run, slot)?;
        } else {
            // Repair sequence rows written by an earlier C2b binary when an
            // unknown prompt is later proven not to have reached the pane.
            // Do not lower a later terminal sequence.
            tx.execute(
                "DELETE FROM prompt_sequences WHERE run = ?1 AND sequence = ?2",
                params![
                    run,
                    i64::try_from(slot).map_err(|_| "prompt operation counter exhausted")?
                ],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    /// Admit one core-ledger prompt and reserve its SQLite operation before
    /// input staging begins.  The slot check and the durable intent share one
    /// immediate transaction, so another prompt cannot claim the same number.
    pub fn admit_prompt(
        &mut self,
        new: &NewOperation<'_>,
        intent: Value,
        now: u64,
        requested_slot: Option<u64>,
        queued: Option<&QueuedPrompt<'_>>,
    ) -> Result<(Admission, u64), String> {
        let run = new.run.ok_or("invalid prompt operation run")?;
        self.enable_prompt_core_ledger()?;
        self.check_wal_pressure()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let next = Self::prompt_next_in(&tx, run)?;
        let slot = requested_slot.unwrap_or(next);
        if slot == 0 || slot > next {
            return Err(format!("next prompt operation must be {next}"));
        }

        let key = key(new.namespace, new.action, new.id);
        let existing_slot = Self::prompt_record_in(&tx, run, slot)?;
        if slot < next {
            let record = existing_slot.ok_or(
                "outcome_unknown: prompt receipt expired; the operation will not be repeated",
            )?;
            if record.digest != new.digest {
                return Err("prompt operation was already used with different content".into());
            }
            tx.commit().map_err(sql)?;
            return Ok((Admission::Recorded(record), slot));
        }

        if let Some(record) = &existing_slot {
            if record.operation_key == key {
                // As in `admit_in`: a slot masil numbered itself takes new
                // content after a proven no-op (an edited queue body).
                let rebind = RETRYABLE.contains(&record.state.as_str()) && !record.explicit;
                if record.digest != new.digest && !rebind {
                    return Err("prompt operation was already used with different content".into());
                }
                if matches!(record.state.as_str(), DISPATCHING | UNKNOWN) {
                    let record = record.clone();
                    tx.commit().map_err(sql)?;
                    return Ok((Admission::Recorded(record), slot));
                }
            } else if matches!(record.state.as_str(), DISPATCHING | UNKNOWN) {
                return Err("a prompt delivery is unresolved; inspect its receipt and the native TUI before any new submission".into());
            }
        }
        if Self::prompt_unresolved_in(&tx, run)? {
            return Err("a prompt delivery is unresolved; inspect its receipt and the native TUI before any new submission".into());
        }

        let admission = Self::admit_in(&tx, new, intent, now, queued)?;
        tx.commit().map_err(sql)?;
        Ok((admission, slot))
    }

    /// As `admit`; a dispatch of a queued prompt also marks its queue row in
    /// the same transaction, which commits only if the row still has the
    /// revision the text was made from.
    pub fn admit_with(
        &mut self,
        new: &NewOperation<'_>,
        intent: Value,
        now: u64,
        queued: Option<&QueuedPrompt<'_>>,
    ) -> Result<Admission, String> {
        self.check_wal_pressure()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let admission = Self::admit_in(&tx, new, intent, now, queued)?;
        tx.commit().map_err(sql)?;
        Ok(admission)
    }

    fn admit_in(
        tx: &rusqlite::Transaction<'_>,
        new: &NewOperation<'_>,
        intent: Value,
        now: u64,
        queued: Option<&QueuedPrompt<'_>>,
    ) -> Result<Admission, String> {
        let key = key(new.namespace, new.action, new.id);
        let existing = Self::record_in(tx, &key)?;
        let ticket = super::nonce()?;
        let op = match existing {
            None => {
                Self::check_capacity_in(tx)?;
                if live_bytes(tx)? >= HIGH_WATER_BYTES {
                    return Err("store_full: the operation store holds 224 MiB of data; resolve or wait for older operations to expire".into());
                }
                let seq = Self::next_seq(tx)?;
                tx.execute(
                    "INSERT INTO operations (key, namespace, action, client_id, explicit, target, run, boot,
                       digest, payload_bytes, state, ticket, attempts, lease_until_ms, owner_pid,
                       created_ms, updated_ms, store_seq)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1, ?13, ?14, ?15, ?15, ?16)",
                    params![
                        key,
                        new.namespace,
                        new.action,
                        new.id,
                        new.explicit,
                        new.target,
                        new.run,
                        new.boot,
                        new.digest,
                        new.payload_bytes as i64,
                        DISPATCHING,
                        ticket,
                        (now + LEASE_MS) as i64,
                        std::process::id() as i64,
                        now as i64,
                        seq
                    ],
                )
                .map_err(sql)?;
                tx.last_insert_rowid()
            }
            Some(record) => {
                let retryable = RETRYABLE.contains(&record.state.as_str());
                // A client key binds its content for good; only a slot that
                // masil numbered itself may carry new content after a proven no-op.
                let rebind = retryable && !record.explicit;
                if record.target != new.target && !rebind {
                    return Err("operation key was already used for a different target".into());
                }
                if record.digest != new.digest && !rebind {
                    return Err("operation was already used with different content".into());
                }
                if record.state == DISPATCHING {
                    if record.lease_until_ms > now {
                        return Err(format!(
                            "outcome_unknown: operation {key} is in progress; query its receipt before retrying"
                        ));
                    }
                    return Ok(Admission::NeedsReconcile(record));
                }
                if !retryable {
                    return Ok(Admission::Recorded(record));
                }
                // A compacted record made whole again counts toward capacity.
                if record.compacted_ms.is_some() {
                    Self::check_capacity_in(tx)?;
                }
                let seq = Self::next_seq(tx)?;
                tx.execute(
                    "UPDATE operations SET state = ?2, digest = ?3, payload_bytes = ?4, target = ?5,
                       ticket = ?6, attempts = attempts + 1, lease_until_ms = ?7, owner_pid = ?8,
                       updated_ms = ?9, store_seq = ?10, compacted_ms = NULL WHERE id = ?1",
                    params![
                        record.op,
                        DISPATCHING,
                        new.digest,
                        new.payload_bytes as i64,
                        new.target,
                        ticket,
                        (now + LEASE_MS) as i64,
                        std::process::id() as i64,
                        now as i64,
                        seq
                    ],
                )
                .map_err(sql)?;
                record.op
            }
        };
        let mut intent = intent;
        if let Some(object) = intent.as_object_mut() {
            object.insert("ticket".into(), json!(ticket));
            object.insert("digest".into(), json!(new.digest));
        }
        Self::append(tx, op, "accepted_durable", "masil", None, now)?;
        Self::append(tx, op, "dispatch_intent", "masil", Some(&intent), now)?;
        if let Some(queued) = queued {
            let marked = tx
                .execute(
                    "UPDATE prompt_queue SET operation_key = ?1, op_state = ?2, op_updated_ms = ?3,
                       revision = revision + 1, note = NULL, updated_ms = ?3
                     WHERE id = ?4 AND revision = ?5 AND run = ?6",
                    params![
                        key,
                        DISPATCHING,
                        now as i64,
                        queued.item,
                        queued.revision,
                        queued.run
                    ],
                )
                .map_err(sql)?;
            // Dropping the transaction undoes the admission.
            if marked != 1 {
                return Err(
                    "queue_stale: the queued prompt changed before it was sent; look at it again"
                        .into(),
                );
            }
        }
        Ok(Admission::Dispatch(Ticket { op, key, ticket }))
    }

    /// Commit the result of this attempt. Fails if another process already
    /// resolved it (for example a reconcile after the lease expired).
    pub fn finish(
        &mut self,
        ticket: &Ticket,
        state: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        self.transition(
            ticket.op,
            &ticket.ticket,
            None,
            state,
            source,
            evidence,
            now,
        )
    }

    /// Persist an intermediate durable receipt while an operation is still
    /// dispatching. Core-ledger interrupts use this after an earlier key has
    /// a result and before their later key is issued, so each retained core
    /// receipt can be retired only after SQLite has recorded it.
    pub fn note_dispatch(
        &mut self,
        ticket: &Ticket,
        stage: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT state FROM operations WHERE id = ?1 AND ticket = ?2",
                params![ticket.op, ticket.ticket],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if current.as_deref() != Some(DISPATCHING) {
            return Err("operation receipt changed concurrently; query it again".into());
        }
        Self::append(&tx, ticket.op, stage, source, evidence, now)?;
        let key: String = tx
            .query_row(
                "SELECT key FROM operations WHERE id = ?1",
                [ticket.op],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let record = Self::record_in(&tx, &key)?.ok_or("operation disappeared")?;
        tx.commit().map_err(sql)?;
        Ok(record)
    }

    /// Append evidence to an unresolved outcome without changing its state.
    /// Reconciliation uses this before it retires a core-ledger receipt, so
    /// the proof remains available even when the entry leaves the core.
    pub fn note_unknown(
        &mut self,
        record: &Record,
        stage: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let current: Option<String> = tx
            .query_row(
                "SELECT state FROM operations WHERE id = ?1 AND ticket = ?2",
                params![record.op, record.ticket],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if current.as_deref() != Some(UNKNOWN) {
            return Err("operation receipt changed concurrently; query it again".into());
        }
        Self::append(&tx, record.op, stage, source, evidence, now)?;
        let updated =
            Self::record_in(&tx, &record.operation_key)?.ok_or("operation disappeared")?;
        tx.commit().map_err(sql)?;
        Ok(updated)
    }

    /// Replace `outcome_unknown` with a state established later: new
    /// evidence found by reconcile or an explicit user decision.
    pub fn settle_unknown(
        &mut self,
        record: &Record,
        state: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        if state == DISPATCHING || state == UNKNOWN {
            return Err("invalid operation transition".into());
        }
        let mut tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let seq = Self::next_seq(&tx)?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = ?3, updated_ms = ?4, store_seq = ?5
                 WHERE id = ?1 AND ticket = ?2 AND state = ?6",
                params![record.op, record.ticket, state, now as i64, seq, UNKNOWN],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err("operation receipt changed concurrently; query it again".into());
        }
        Self::append(&tx, record.op, state, source, evidence, now)?;
        let updated =
            Self::record_in(&tx, &record.operation_key)?.ok_or("operation disappeared")?;
        let source_ref = format!("{}:{}", record.operation_key, record.ticket);
        Self::inbox_best_effort(&mut tx, |conn| {
            conn.execute(
                "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'settled'
                 WHERE source = 'operation' AND source_ref = ?1 AND resolved_ms IS NULL",
                params![source_ref, now as i64],
            )
            .map(drop)
            .map_err(sql)
        })?;
        tx.commit().map_err(sql)?;
        Ok(updated)
    }

    /// Resolve an attempt whose lease expired, using evidence gathered by the caller.
    pub fn resolve(
        &mut self,
        record: &Record,
        state: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        self.transition(
            record.op,
            &record.ticket,
            Some(now),
            state,
            source,
            evidence,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn transition(
        &mut self,
        op: i64,
        ticket: &str,
        expired_at: Option<u64>,
        state: &str,
        source: &str,
        evidence: Option<&Value>,
        now: u64,
    ) -> Result<Record, String> {
        if state == DISPATCHING {
            return Err("invalid operation transition".into());
        }
        let mut tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let seq = Self::next_seq(&tx)?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = ?3, updated_ms = ?4, store_seq = ?5
                 WHERE id = ?1 AND ticket = ?2 AND state = ?6
                   AND (?7 IS NULL OR lease_until_ms <= ?7)",
                params![
                    op,
                    ticket,
                    state,
                    now as i64,
                    seq,
                    DISPATCHING,
                    expired_at.map(|at| at as i64)
                ],
            )
            .map_err(sql)?;
        if changed != 1 {
            return Err("operation receipt changed concurrently; query it again".into());
        }
        Self::append(&tx, op, state, source, evidence, now)?;
        let key: String = tx
            .query_row("SELECT key FROM operations WHERE id = ?1", [op], |row| {
                row.get(0)
            })
            .map_err(sql)?;
        let record = Self::record_in(&tx, &key)?.ok_or("operation disappeared")?;
        if state == UNKNOWN {
            // An unknown outcome needs a person; the inbox records each
            // attempt's once. Best-effort: a failed insert is rolled back
            // to the savepoint and the transition still commits.
            let source_ref = format!("{}:{}", record.operation_key, record.ticket);
            let event = InboxEvent {
                source: "operation",
                source_ref: &source_ref,
                provider: "",
                pane: &record.target,
                run: record.run.as_deref().unwrap_or(""),
                revision: None,
                kind: "operation_unknown",
                native_ref: Some(&record.operation_key),
                summary: Some(json!({"action": record.action})),
                observed_ms: now,
            };
            Self::inbox_best_effort(&mut tx, |conn| {
                Self::inbox_insert_in(conn, &event).map(drop)
            })?;
        }
        tx.commit().map_err(sql)?;
        Ok(record)
    }

    pub fn get(&self, key: &str) -> Result<Option<Record>, String> {
        Self::record_in(&self.conn, key)
    }

    fn record_in(conn: &Connection, key: &str) -> Result<Option<Record>, String> {
        let record = conn
            .query_row(
                "SELECT id, key, action, client_id, explicit, target, run, boot, digest, payload_bytes,
                        state, ticket, attempts, lease_until_ms, created_ms, updated_ms, compacted_ms
                 FROM operations WHERE key = ?1",
                [key],
                |row| {
                    Ok(Record {
                        op: row.get(0)?,
                        operation_key: row.get(1)?,
                        action: row.get(2)?,
                        id: row.get(3)?,
                        explicit: row.get(4)?,
                        target: row.get(5)?,
                        run: row.get(6)?,
                        boot: row.get(7)?,
                        digest: row.get(8)?,
                        payload_bytes: row.get::<_, i64>(9)? as u64,
                        state: row.get(10)?,
                        ticket: row.get(11)?,
                        attempts: row.get(12)?,
                        lease_until_ms: row.get::<_, i64>(13)? as u64,
                        created_ms: row.get::<_, i64>(14)? as u64,
                        updated_ms: row.get::<_, i64>(15)? as u64,
                        compacted_ms: row.get::<_, Option<i64>>(16)?.map(|at| at as u64),
                        receipts: Vec::new(),
                    })
                },
            )
            .optional()
            .map_err(sql)?;
        let Some(mut record) = record else {
            return Ok(None);
        };
        let mut statement = conn
            .prepare(
                "SELECT ordinal, stage, source, evidence, at_ms FROM receipts
                 WHERE operation_id = ?1 ORDER BY ordinal",
            )
            .map_err(sql)?;
        record.receipts = statement
            .query_map([record.op], |row| {
                let evidence: Option<String> = row.get(3)?;
                Ok(ReceiptRow {
                    ordinal: row.get(0)?,
                    stage: row.get(1)?,
                    source: row.get(2)?,
                    evidence: evidence.and_then(|text| serde_json::from_str(&text).ok()),
                    at_ms: row.get::<_, i64>(4)? as u64,
                })
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        Ok(Some(record))
    }

    /// Most recent operations first; `unresolved` keeps dispatching and unknown outcomes.
    pub fn list(&self, unresolved: bool, limit: usize) -> Result<Vec<Record>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT key FROM operations
                 WHERE ?1 = 0 OR state IN ('dispatching', 'outcome_unknown')
                 ORDER BY store_seq DESC LIMIT ?2",
            )
            .map_err(sql)?;
        let keys = statement
            .query_map(params![unresolved, limit as i64], |row| {
                row.get::<_, String>(0)
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        keys.iter()
            .filter_map(|key| Self::record_in(&self.conn, key).transpose())
            .collect()
    }

    /// Attempts whose lease expired without a committed result.
    pub fn expired(&self, now: u64, limit: usize) -> Result<Vec<Record>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT key FROM operations WHERE state = ?1 AND lease_until_ms <= ?2
                 ORDER BY store_seq LIMIT ?3",
            )
            .map_err(sql)?;
        let keys = statement
            .query_map(params![DISPATCHING, now as i64, limit as i64], |row| {
                row.get::<_, String>(0)
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        keys.iter()
            .filter_map(|key| Self::record_in(&self.conn, key).transpose())
            .collect()
    }

    /// Whether `prune` may free or compact something. A live namespace's
    /// unknown outcomes and young records can stay past every limit, so
    /// the checks are spaced out (`PRUNE_EVERY_MS`, `PRUNE_PRESSED_MS`)
    /// instead of running a prune on every store open.
    pub fn needs_prune(&self, now: u64) -> Result<bool, String> {
        let pruned: i64 = self
            .conn
            .query_row(
                "SELECT COALESCE((SELECT value FROM meta WHERE name = 'pruned_ms'), 0)",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        // A prune recorded in the future (the clock went back) is stale.
        let pruned = pruned.max(0) as u64;
        let since = if pruned > now { u64::MAX } else { now - pruned };
        let (count, compacted) = Self::counts_in(&self.conn)?;
        let old: bool = self
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM operations WHERE state != ?1 AND updated_ms < ?2
                   AND compacted_ms IS NULL)",
                params![DISPATCHING, now.saturating_sub(RETENTION_MS) as i64],
                |row| row.get(0),
            )
            .map_err(sql)?;
        // Nearly full: a namespace that just ended frees room now.
        if count >= CAPACITY - CAPACITY / 8
            || compacted >= COMPACTED_CAPACITY - COMPACTED_CAPACITY / 8
        {
            return Ok(true);
        }
        let pressed = count > PRUNE_ABOVE || live_bytes(&self.conn)? >= SOFT_BYTES;
        Ok((pressed && since >= PRUNE_PRESSED_MS) || (old && since >= PRUNE_EVERY_MS))
    }

    /// Refuses admission while the WAL holds more than the pressure limit
    /// that checkpoints could not move. The file size is checked first:
    /// journal_size_limit keeps it small unless a reader blocks checkpoints.
    fn check_wal_pressure(&self) -> Result<(), String> {
        let mut wal = self.path.as_os_str().to_owned();
        wal.push("-wal");
        let size = fs::metadata(PathBuf::from(wal))
            .map(|metadata| metadata.len() as i64)
            .unwrap_or(0);
        if size < WAL_PRESSURE_BYTES {
            return Ok(());
        }
        let (log, moved): (i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })
            .map_err(sql)?;
        let page: i64 = self
            .conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .map_err(sql)?;
        if (log - moved).max(0) * page >= WAL_PRESSURE_BYTES {
            return Err("store_busy: a reader holds the operation store's write-ahead log; close long-running masil-agent readers and retry".into());
        }
        Ok(())
    }

    /// Delete resolved operations whose namespace can no longer be retried:
    /// runs that are not live and server boots other than `boot`. Unresolved
    /// attempts and active namespaces are never deleted.
    pub fn prune(
        &mut self,
        live_runs: &HashSet<String>,
        boot: &str,
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let candidates = {
            let mut statement = tx
                .prepare(
                    "SELECT id, run, boot, compacted_ms IS NOT NULL, state, updated_ms,
                            explicit = 0 AND client_id LIKE 'auto-%'
                     FROM operations WHERE state != ?1 ORDER BY updated_ms",
                )
                .map_err(sql)?;
            statement
                .query_map([DISPATCHING], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, bool>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, i64>(5)? as u64,
                        row.get::<_, bool>(6)?,
                    ))
                })
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?
        };
        Self::check_reader_in(&tx)?;
        let mut whole = candidates
            .iter()
            .filter(|(_, _, _, compacted, ..)| !compacted)
            .count() as i64;
        let oversize = live_bytes(&tx)? >= SOFT_BYTES;
        let mut removed = 0usize;
        for (id, run, op_boot, compacted, state, updated, automatic) in candidates {
            let active = match &run {
                Some(run) => live_runs.contains(run),
                None => op_boot == boot,
            };
            let old = updated + RETENTION_MS <= now;
            let over = whole > PRUNE_ABOVE;
            // A live namespace keeps every key: an automatic outcome_unknown
            // record is what `operation resolve` needs to release its slot,
            // and a finished one past retention keeps its stage only.
            // Unknown outcomes also stay for the full retention period.
            // A key masil made up (`auto-…`) is never asked for again: in a
            // live namespace its finished result goes rather than stays.
            let deletable = (!active && (old || ((over || oversize) && state != UNKNOWN)))
                || (active && old && automatic && state != UNKNOWN);
            if deletable {
                tx.execute("DELETE FROM operations WHERE id = ?1", [id])
                    .map_err(sql)?;
                removed += 1;
                whole -= i64::from(!compacted);
            } else if active && old && !compacted && state != UNKNOWN {
                tx.execute("DELETE FROM receipts WHERE operation_id = ?1", [id])
                    .map_err(sql)?;
                tx.execute(
                    "UPDATE operations SET compacted_ms = ?2 WHERE id = ?1",
                    params![id, now as i64],
                )
                .map_err(sql)?;
                whole -= 1;
            }
        }
        tx.execute(
            "INSERT INTO meta VALUES ('pruned_ms', ?1)
             ON CONFLICT (name) DO UPDATE SET value = excluded.value",
            [now as i64],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(removed)
    }

    /// Opens the existing store for `socket` without creating anything, for
    /// event producers: None when there is no store yet or its instance is
    /// not the one the server recorded.
    pub fn open_existing(socket: &Path, instance: &str) -> Result<Option<Self>, String> {
        let Ok(directory) = state_base().map(|base| base.join("masil/operations")) else {
            return Ok(None);
        };
        let Ok(directory) = directory.canonicalize() else {
            return Ok(None);
        };
        let path = directory.join(store_name(socket));
        if fs::symlink_metadata(&path).is_err() {
            return Ok(None);
        }
        let store = Self::open_path(&path)?;
        // Producers never wait long: an event is best-effort.
        store
            .conn
            .busy_timeout(Duration::from_millis(200))
            .map_err(sql)?;
        Ok((store.instance()?.to_string() == instance).then_some(store))
    }

    /// The store for `socket` opened read-only without creating anything;
    /// None when it does not exist or predates schema 2.
    fn readonly(socket: &Path) -> Result<Option<Self>, String> {
        let Ok(socket) = socket.canonicalize() else {
            return Ok(None);
        };
        let Ok(directory) = state_base().map(|base| base.join("masil/operations")) else {
            return Ok(None);
        };
        let Ok(directory) = directory.canonicalize() else {
            return Ok(None);
        };
        let path = directory.join(store_name(&socket));
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            return Ok(None);
        };
        Self::readonly_at(path, &metadata)
    }

    /// Like `readonly`, but only a store directory or file that does not
    /// exist reads as no store. Any other failure, and a server socket that
    /// is gone, is an error.
    fn readonly_strict(socket: &Path) -> Result<Option<Self>, String> {
        fn found<T>(result: std::io::Result<T>, what: &str) -> Result<Option<T>, String> {
            match result {
                Ok(value) => Ok(Some(value)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(format!("{what}: {error}")),
            }
        }
        let socket = socket
            .canonicalize()
            .map_err(|error| format!("server socket {}: {error}", socket.display()))?;
        let directory = state_base()?.join("masil/operations");
        let Some(directory) = found(directory.canonicalize(), "operation store directory")? else {
            return Ok(None);
        };
        let path = directory.join(store_name(&socket));
        let Some(metadata) = found(fs::symlink_metadata(&path), "operation store")? else {
            return Ok(None);
        };
        Self::readonly_at(path, &metadata)
    }

    fn readonly_at(path: PathBuf, metadata: &fs::Metadata) -> Result<Option<Self>, String> {
        super::store::validate_private_metadata(metadata, "operation store")?;
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        conn.busy_timeout(Duration::from_millis(200)).map_err(sql)?;
        if Self::user_version(&conn)? < SCHEMA_VERSION {
            return Ok(None);
        }
        Ok(Some(Self { conn, path }))
    }

    /// The store's inbox switch and instance, read without creating or
    /// changing anything; None when there is no store.
    pub fn inbox_probe(socket: &Path) -> Option<(bool, String)> {
        let store = Self::readonly(socket).ok().flatten()?;
        let instance = store.instance().ok()?.to_string();
        Some((store.inbox_enabled().unwrap_or(false), instance))
    }

    /// One client's view preferences, read without creating or changing
    /// anything: None without a store, without the table, or without a row.
    pub fn view_preference_readonly(
        socket: &Path,
        profile: &str,
    ) -> Result<Option<ViewPreference>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return Ok(None);
        };
        let table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'view_preferences')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !table {
            return Ok(None);
        }
        store.view_preference(profile)
    }

    pub fn view_preference(&self, profile: &str) -> Result<Option<ViewPreference>, String> {
        self.conn
            .query_row(
                "SELECT view, ui FROM view_preferences WHERE profile = ?1",
                [profile],
                |row| {
                    Ok(ViewPreference {
                        view: row.get(0)?,
                        ui: row.get(1)?,
                    })
                },
            )
            .optional()
            .map_err(sql)
    }

    /// Writes one column of a client's row and, in the same transaction,
    /// drops rows unused for `VIEW_PREFERENCES_KEEP_MS` and all but the
    /// `VIEW_PREFERENCES_MAX` most recently used.
    pub fn set_view_preference(
        &mut self,
        profile: &str,
        change: &ViewChange,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        match change {
            ViewChange::View(view) => tx.execute(
                "INSERT INTO view_preferences (profile, view, ui, updated_ms) VALUES (?1, ?2, '{}', ?3)
                 ON CONFLICT (profile) DO UPDATE SET view = excluded.view, updated_ms = excluded.updated_ms",
                params![profile, view, now as i64],
            ),
            #[cfg(test)]
            ViewChange::Ui(ui) => tx.execute(
                "INSERT INTO view_preferences (profile, view, ui, updated_ms) VALUES (?1, NULL, ?2, ?3)
                 ON CONFLICT (profile) DO UPDATE SET ui = excluded.ui, updated_ms = excluded.updated_ms",
                params![profile, ui, now as i64],
            ),
        }
        .map_err(sql)?;
        Self::retain_view_preferences(&tx, now)?;
        tx.commit().map_err(sql)
    }

    /// Transactionally merges selected keys into the latest per-client UI
    /// object. The callback runs after the row is reread under the write
    /// transaction, so independent namespaces cannot overwrite one another.
    pub(super) fn merge_view_ui<F>(
        &mut self,
        profile: &str,
        now: u64,
        merge: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut serde_json::Map<String, Value>) -> Result<(), String>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let stored: Option<String> = tx
            .query_row(
                "SELECT ui FROM view_preferences WHERE profile = ?1",
                [profile],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        let mut ui = match stored {
            Some(stored) => serde_json::from_str::<Value>(&stored)
                .map_err(|error| format!("invalid client UI state: {error}"))?
                .as_object()
                .cloned()
                .ok_or("invalid client UI state: expected an object")?,
            None => serde_json::Map::new(),
        };
        merge(&mut ui)?;
        let encoded = serde_json::to_string(&ui)
            .map_err(|error| format!("invalid client UI state: {error}"))?;
        if encoded.len() > VIEW_UI_MAX {
            return Err(format!("agent UI state exceeds {VIEW_UI_MAX} bytes"));
        }
        tx.execute(
            "INSERT INTO view_preferences (profile, view, ui, updated_ms) VALUES (?1, NULL, ?2, ?3)
             ON CONFLICT (profile) DO UPDATE SET ui = excluded.ui, updated_ms = excluded.updated_ms",
            params![profile, encoded, now as i64],
        )
        .map_err(sql)?;
        Self::retain_view_preferences(&tx, now)?;
        tx.commit().map_err(sql)
    }

    fn retain_view_preferences(tx: &rusqlite::Transaction<'_>, now: u64) -> Result<(), String> {
        tx.execute(
            "DELETE FROM view_preferences WHERE updated_ms < ?1",
            [now.saturating_sub(VIEW_PREFERENCES_KEEP_MS) as i64],
        )
        .map_err(sql)?;
        tx.execute(
            "DELETE FROM view_preferences WHERE profile NOT IN (
               SELECT profile FROM view_preferences ORDER BY updated_ms DESC, profile LIMIT ?1)",
            [VIEW_PREFERENCES_MAX],
        )
        .map_err(sql)?;
        Ok(())
    }

    // Composer drafts (M-13).

    /// One profile's drafts, read without creating or changing anything.
    /// No store file or no table reads as no drafts; a store that cannot be
    /// read, or a server socket that is gone, is an error.
    pub fn composer_drafts_readonly(
        socket: &Path,
        profile: &str,
    ) -> Result<super::composer_drafts::Drafts, String> {
        Self::composer_drafts_in(Self::readonly_strict(socket)?, profile)
    }

    fn composer_drafts_in(
        store: Option<Self>,
        profile: &str,
    ) -> Result<super::composer_drafts::Drafts, String> {
        let Some(store) = store else {
            return Ok(Default::default());
        };
        let table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'composer_drafts')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !table {
            return Ok(Default::default());
        }
        store.composer_drafts(profile)
    }

    /// One profile's drafts, oldest first. A row this reader cannot read is
    /// reported apart and left as it is.
    pub fn composer_drafts(&self, profile: &str) -> Result<super::composer_drafts::Drafts, String> {
        use super::composer_drafts::{Damaged, Drafts};
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {DRAFT_COLUMNS} FROM composer_drafts WHERE profile = ?1 ORDER BY created_ms, id"
            ))
            .map_err(sql)?;
        let rows = statement.query_map([profile], stored_draft).map_err(sql)?;
        let mut drafts = Drafts::default();
        for row in rows {
            let stored = row.map_err(sql)?;
            match stored.draft {
                Ok(draft) => drafts.drafts.push(draft),
                Err(error) => drafts.damaged.push(Damaged {
                    id: stored.id,
                    revision: stored.revision,
                    error,
                }),
            }
        }
        Ok(drafts)
    }

    /// Saves what a composer holds for `owner`'s run. With no `base` it
    /// creates the run's draft; with one it replaces that draft at the
    /// revision the composer read. An empty composer removes its draft.
    pub fn save_composer_draft(
        &mut self,
        profile: &str,
        owner: &super::composer_drafts::Owner,
        base: Option<super::composer_drafts::Base<'_>>,
        body: &str,
        attachments: &[String],
        now: u64,
    ) -> Result<super::composer_drafts::Saved, String> {
        use super::composer_drafts::{Saved, check, is_empty};
        check(owner, body, attachments)?;
        let encoded = serde_json::to_string(attachments).map_err(|error| error.to_string())?;
        let bytes = body.len() + encoded.len();
        let empty = is_empty(body, attachments);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let saved = match base {
            None => {
                let taken: Option<String> = tx
                    .query_row(
                        "SELECT id FROM composer_drafts WHERE profile = ?1 AND endpoint_key = ?2 AND run = ?3",
                        params![profile, owner.endpoint_key, owner.run],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql)?;
                if taken.is_some() {
                    return Err(DRAFT_TAKEN.into());
                }
                if empty {
                    return Ok(Saved::Cleared);
                }
                Self::draft_quota_in(&tx, profile, None, bytes)?;
                let id = super::nonce()?;
                tx.execute(
                    "INSERT INTO composer_drafts (id, profile, endpoint_key, pane, boot, generation,
                       run, provider, label, body, attachments, revision, created_ms, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 1, ?12, ?12)",
                    params![
                        id,
                        profile,
                        owner.endpoint_key,
                        owner.pane,
                        owner.boot,
                        owner.generation,
                        owner.run,
                        owner.provider,
                        owner.label,
                        body,
                        encoded,
                        now as i64
                    ],
                )
                .map_err(sql)?;
                Saved::Kept { id, revision: 1 }
            }
            Some(base) => {
                let Some(stored) = Self::draft_at_in(&tx, profile, base)? else {
                    // Sent or discarded elsewhere: an empty composer wanted
                    // exactly that.
                    return if empty {
                        Ok(Saved::Cleared)
                    } else {
                        Err(DRAFT_GONE.into())
                    };
                };
                if !stored.owner.same_run(owner) {
                    return Err(DRAFT_MOVED.into());
                }
                let revision = stored.revision + 1;
                if empty {
                    tx.execute("DELETE FROM composer_drafts WHERE id = ?1", [base.id])
                        .map_err(sql)?;
                    Saved::Cleared
                } else {
                    Self::draft_quota_in(&tx, profile, Some(base.id), bytes)?;
                    tx.execute(
                        "UPDATE composer_drafts SET body = ?2, attachments = ?3, provider = ?4,
                           label = ?5, revision = ?6, updated_ms = ?7
                         WHERE id = ?1",
                        params![
                            base.id,
                            body,
                            encoded,
                            owner.provider,
                            owner.label,
                            revision as i64,
                            now as i64
                        ],
                    )
                    .map_err(sql)?;
                    Saved::Kept {
                        id: base.id.to_owned(),
                        revision,
                    }
                }
            }
        };
        tx.commit().map_err(sql)?;
        Ok(saved)
    }

    /// Removes a draft at the revision the caller read, readable or not;
    /// one already gone is not an error.
    pub fn discard_composer_draft(
        &mut self,
        profile: &str,
        base: super::composer_drafts::Base<'_>,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let stored = tx
            .query_row(
                &format!(
                    "SELECT {DRAFT_COLUMNS} FROM composer_drafts WHERE id = ?1 AND profile = ?2"
                ),
                params![base.id, profile],
                stored_draft,
            )
            .optional()
            .map_err(sql)?;
        match stored {
            None => return Ok(()),
            Some(stored) if stored.revision == base.revision => {
                tx.execute("DELETE FROM composer_drafts WHERE id = ?1", [base.id])
                    .map_err(sql)?;
            }
            Some(_) => return Err(DRAFT_CHANGED.into()),
        }
        tx.commit().map_err(sql)
    }

    /// Records that the last send of a draft has an unknown outcome
    /// (`Some`, holding its operation key or nothing), or clears that
    /// record. It is not text, so the revision stays and a composer that
    /// changed the text since still gets the record. A draft already gone
    /// is not an error.
    pub fn mark_composer_draft_send(
        &mut self,
        profile: &str,
        id: &str,
        unknown: Option<&str>,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        tx.execute(
            "UPDATE composer_drafts SET send_unknown = ?3 WHERE id = ?1 AND profile = ?2",
            params![id, profile, unknown],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// Moves a held draft to `owner`'s run when that run has no other
    /// draft. Adopting a draft into its own run changes nothing.
    pub fn adopt_composer_draft(
        &mut self,
        profile: &str,
        base: super::composer_drafts::Base<'_>,
        owner: &super::composer_drafts::Owner,
        now: u64,
    ) -> Result<super::composer_drafts::Saved, String> {
        use super::composer_drafts::Saved;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let stored = Self::draft_at_in(&tx, profile, base)?.ok_or(DRAFT_GONE)?;
        if stored.owner.same_run(owner) {
            return Ok(Saved::Kept {
                id: stored.id,
                revision: stored.revision,
            });
        }
        let taken: Option<String> = tx
            .query_row(
                "SELECT id FROM composer_drafts
                 WHERE profile = ?1 AND endpoint_key = ?2 AND run = ?3 AND id != ?4",
                params![profile, owner.endpoint_key, owner.run, base.id],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if taken.is_some() {
            return Err("draft_conflict: this agent already has a draft; send or discard it before adopting another".into());
        }
        let revision = stored.revision + 1;
        tx.execute(
            "UPDATE composer_drafts SET endpoint_key = ?2, pane = ?3, boot = ?4, generation = ?5,
               run = ?6, provider = ?7, label = ?8, revision = ?9, updated_ms = ?10
             WHERE id = ?1",
            params![
                base.id,
                owner.endpoint_key,
                owner.pane,
                owner.boot,
                owner.generation,
                owner.run,
                owner.provider,
                owner.label,
                revision as i64,
                now as i64
            ],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(Saved::Kept {
            id: base.id.to_owned(),
            revision,
        })
    }

    /// The draft `base` names when it is still at that revision; None when
    /// it no longer exists. A row this reader cannot read is refused, so no
    /// write replaces what a newer writer stored.
    fn draft_at_in(
        tx: &rusqlite::Transaction<'_>,
        profile: &str,
        base: super::composer_drafts::Base<'_>,
    ) -> Result<Option<super::composer_drafts::Draft>, String> {
        let stored = tx
            .query_row(
                &format!(
                    "SELECT {DRAFT_COLUMNS} FROM composer_drafts WHERE id = ?1 AND profile = ?2"
                ),
                params![base.id, profile],
                stored_draft,
            )
            .optional()
            .map_err(sql)?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        if stored.revision != base.revision {
            return Err(DRAFT_CHANGED.into());
        }
        stored.draft.map(Some).map_err(|error| {
            format!(
                "draft_damaged: this version of masil cannot read the stored draft ({error}); discard it to write a new one"
            )
        })
    }

    /// Refuses a draft of `bytes` that would pass the profile's or the
    /// store's quota; `except` is the draft it replaces.
    fn draft_quota_in(
        tx: &rusqlite::Transaction<'_>,
        profile: &str,
        except: Option<&str>,
        bytes: usize,
    ) -> Result<(), String> {
        let usage = |profile: Option<&str>| -> Result<(i64, i64), String> {
            tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(CAST(body AS BLOB)) + length(CAST(attachments AS BLOB))), 0)
                 FROM composer_drafts WHERE (?1 IS NULL OR profile = ?1) AND id IS NOT ?2",
                params![profile, except],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(sql)
        };
        let bytes = bytes as i64;
        let (items, used) = usage(Some(profile))?;
        if items + 1 > DRAFTS_PROFILE_ITEMS || used + bytes > DRAFTS_PROFILE_BYTES {
            return Err(format!(
                "draft_quota: this terminal keeps at most {DRAFTS_PROFILE_ITEMS} drafts and {} MiB of draft text; discard held drafts to save this one",
                DRAFTS_PROFILE_BYTES >> 20
            ));
        }
        let (items, used) = usage(None)?;
        if items + 1 > DRAFTS_ITEMS || used + bytes > DRAFTS_BYTES {
            return Err(format!(
                "draft_quota: all terminals together keep at most {DRAFTS_ITEMS} drafts and {} MiB of draft text; discard held drafts to save this one",
                DRAFTS_BYTES >> 20
            ));
        }
        Ok(())
    }

    // Resident extensions (P9).

    pub fn extensions(&self) -> Result<Vec<ExtensionRow>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT name, enabled, state, restarts, window_ms, changed_ms FROM extensions ORDER BY name",
            )
            .map_err(sql)?;
        statement
            .query_map([], |row| {
                Ok(ExtensionRow {
                    name: row.get(0)?,
                    enabled: row.get(1)?,
                    state: row.get(2)?,
                    restarts: row.get(3)?,
                    window_ms: row.get(4)?,
                    changed_ms: row.get(5)?,
                })
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    /// The stored extensions, read-only; none without a store or table.
    pub fn extensions_readonly(socket: &Path) -> Result<Vec<ExtensionRow>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return Ok(Vec::new());
        };
        let table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'extensions')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if table {
            store.extensions()
        } else {
            Ok(Vec::new())
        }
    }

    /// Switches a resident extension on (afresh: no restarts counted) or
    /// off. At most `limit` are on.
    pub fn extension_set(
        &mut self,
        name: &str,
        enabled: bool,
        limit: i64,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if enabled {
            let on: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM extensions WHERE enabled = 1 AND name != ?1",
                    [name],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if on >= limit {
                return Err(format!(
                    "extension_limit: at most {limit} resident extensions per server"
                ));
            }
        }
        tx.execute(
            "INSERT INTO extensions (name, enabled, state, restarts, window_ms, failed_ms, changed_ms)
             VALUES (?1, ?2, ?3, 0, 0, NULL, ?4)
             ON CONFLICT (name) DO UPDATE SET enabled = ?2, state = ?3, restarts = 0,
               window_ms = 0, failed_ms = NULL, changed_ms = ?4",
            params![name, enabled, if enabled { "starting" } else { "disabled" }, now as i64],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// What became of a resident extension, while it is still on.
    pub fn extension_state(
        &mut self,
        name: &str,
        state: &str,
        restarts: i64,
        window_ms: i64,
        now: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE extensions SET state = ?2, restarts = ?3, window_ms = ?4,
                   failed_ms = CASE WHEN ?2 = 'failed' THEN ?5 ELSE failed_ms END
                 WHERE name = ?1 AND enabled = 1",
                params![name, state, restarts, window_ms, now as i64],
            )
            .map(drop)
            .map_err(sql)
    }

    // Remote links (P8b).

    fn link_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<LinkRow> {
        Ok(LinkRow {
            endpoint: row.get(0)?,
            desired: row.get(1)?,
            revision: row.get(2)?,
            instance: row.get(3)?,
            cursor: row.get(4)?,
            ssh_auth_sock: row.get(5)?,
            config_root: row.get(6)?,
        })
    }

    const LINK_COLUMNS: &'static str =
        "endpoint, desired, revision, instance, cursor, ssh_auth_sock, config_root";

    pub fn links(&self) -> Result<Vec<LinkRow>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM remote_links ORDER BY endpoint",
                Self::LINK_COLUMNS
            ))
            .map_err(sql)?;
        statement
            .query_map([], Self::link_row)
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    /// The links, read without creating or changing anything.
    pub fn links_readonly(socket: &Path) -> Result<Vec<LinkRow>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return Ok(Vec::new());
        };
        let has_table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'remote_links')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !has_table {
            return Ok(Vec::new());
        }
        store.links()
    }

    /// Records what the person wants of a link. Every change is a new
    /// revision, so work begun for an earlier one cannot write. Stopping
    /// settles the endpoint's merged events.
    pub fn link_set(
        &mut self,
        endpoint: &str,
        connected: bool,
        ssh_auth_sock: Option<&str>,
        config_root: Option<&str>,
        now: u64,
    ) -> Result<LinkRow, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let desired = if connected { "connected" } else { "stopped" };
        tx.execute(
            "INSERT INTO remote_links (endpoint, desired, revision, ssh_auth_sock, config_root, changed_ms)
             VALUES (?1, ?2, 1, ?3, ?4, ?5)
             ON CONFLICT (endpoint) DO UPDATE SET desired = ?2, revision = revision + 1,
               ssh_auth_sock = CASE WHEN ?6 THEN ?3 ELSE ssh_auth_sock END,
               config_root = CASE WHEN ?6 THEN ?4 ELSE config_root END,
               changed_ms = ?5",
            params![endpoint, desired, ssh_auth_sock, config_root, now as i64, connected],
        )
        .map_err(sql)?;
        if !connected {
            Self::link_settle_in(&tx, endpoint, "remote_disconnected", now)?;
        }
        let row = tx
            .query_row(
                &format!(
                    "SELECT {} FROM remote_links WHERE endpoint = ?1",
                    Self::LINK_COLUMNS
                ),
                [endpoint],
                Self::link_row,
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(row)
    }

    fn link_settle_in(
        tx: &Connection,
        endpoint: &str,
        resolution: &str,
        now: u64,
    ) -> Result<usize, String> {
        if !Self::inbox_table_in(tx)? {
            return Ok(0);
        }
        tx.execute(
            "UPDATE inbox_events SET resolved_ms = ?2, resolution = ?3
             WHERE source = ?1 AND resolved_ms IS NULL",
            params![format!("endpoint:{endpoint}"), now as i64, resolution],
        )
        .map_err(sql)
    }

    fn inbox_table_in(tx: &Connection) -> Result<bool, String> {
        tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'inbox_events')",
            [],
            |row| row.get(0),
        )
        .map_err(sql)
    }

    /// Settles an endpoint's open merged events (`remote_disconnected` and
    /// the like); none is waiting here while nothing is seen of it.
    pub fn link_settle(
        &mut self,
        endpoint: &str,
        resolution: &str,
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let settled = Self::link_settle_in(&tx, endpoint, resolution, now)?;
        tx.commit().map_err(sql)?;
        Ok(settled)
    }

    /// Merges an endpoint's inbox events, in the transaction that moves the
    /// link's cursor, and only while the link is still the one `revision`
    /// names and wanted. A new remote store instance settles what came from
    /// the old one. Returns how many events were added, or None when the
    /// link changed meanwhile.
    #[allow(clippy::too_many_arguments)]
    pub fn link_merge(
        &mut self,
        endpoint: &str,
        revision: i64,
        instance: i64,
        items: &[Value],
        cursor: i64,
        skew_ms: i64,
        seed: bool,
        now: u64,
    ) -> Result<Option<usize>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let link: Option<(String, i64, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT desired, revision, instance, cursor FROM remote_links WHERE endpoint = ?1",
                [endpoint],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((desired, current, known, at)) = link else {
            return Ok(None);
        };
        if desired != "connected" || current != revision {
            return Ok(None);
        }
        let source = format!("endpoint:{endpoint}");
        if known.is_some_and(|known| known != instance) {
            Self::link_settle_in(&tx, endpoint, "remote_replaced", now)?;
        } else if known == Some(instance) && at.is_some_and(|at| cursor < at) {
            // An earlier connection's late batch: never go back.
            return Ok(Some(0));
        }
        let mut added = 0;
        for item in items {
            let (Some(id), Some(seq), Some(kind)) = (
                item["id"].as_i64(),
                item["seq"].as_i64(),
                item["kind"].as_str(),
            ) else {
                continue;
            };
            let pane = format!("{endpoint}::{}", item["pane"].as_str().unwrap_or_default());
            let run = item["run"].as_str().unwrap_or_default();
            let source_ref = format!("{instance}:{id}:{seq}");
            let mut summary = item["summary"].clone();
            if let Some(agent) = item["agent"].as_str() {
                let name = json!(format!("{endpoint}::{agent}"));
                if summary.is_object() {
                    summary["endpoint_agent"] = name.clone();
                }
                // Too large with the name, the summary would go entirely;
                // the name is what a notification needs.
                if !summary.is_object() || summary.to_string().len() > INBOX_SUMMARY_BYTES {
                    summary = json!({"endpoint_agent": name});
                }
            }
            let observed = item["observed_ms"].as_i64().unwrap_or(now as i64) + skew_ms;
            let inserted = Self::inbox_insert_in(
                &tx,
                &InboxEvent {
                    source: &source,
                    source_ref: &source_ref,
                    provider: item["provider"].as_str().unwrap_or_default(),
                    pane: &pane,
                    run,
                    revision: None,
                    kind,
                    native_ref: None,
                    summary: (!summary.is_null()).then_some(summary),
                    observed_ms: observed.max(0) as u64,
                },
            )?;
            let Some(local) = inserted else {
                // Known already: an event settled while the link was down
                // and still open there is open again (it was notified once).
                if seed {
                    tx.execute(
                        "UPDATE inbox_events SET resolved_ms = NULL, resolution = NULL
                         WHERE source = ?1 AND source_ref = ?2 AND resolution = 'remote_disconnected'",
                        params![source, source_ref],
                    )
                    .map_err(sql)?;
                }
                continue;
            };
            added += 1;
            // What was read or settled there arrives so here.
            if item["read"] == true {
                tx.execute(
                    "UPDATE inbox_events SET acked_ms = ?2 WHERE id = ?1",
                    params![local, now as i64],
                )
                .map_err(sql)?;
            }
            if let Some(resolution) = item["resolution"].as_str() {
                tx.execute(
                    "UPDATE inbox_events SET resolved_ms = ?2, resolution = ?3 WHERE id = ?1",
                    params![local, now as i64, resolution],
                )
                .map_err(sql)?;
            }
            // A re-armed event: its earlier copy is done.
            tx.execute(
                "UPDATE inbox_events SET resolved_ms = ?3, resolution = 'superseded'
                 WHERE source = ?1 AND source_ref LIKE ?2 AND id != ?4 AND resolved_ms IS NULL",
                params![source, format!("{instance}:{id}:%"), now as i64, local],
            )
            .map_err(sql)?;
        }
        tx.execute(
            "UPDATE remote_links SET instance = ?2, cursor = ?3 WHERE endpoint = ?1",
            params![endpoint, instance, cursor],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(Some(added))
    }

    /// Settles merged events the endpoint no longer has open: those of
    /// `instance` it had recorded by `as_of` and does not list.
    pub fn link_open(
        &mut self,
        endpoint: &str,
        instance: i64,
        as_of: i64,
        open: &[i64],
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if !Self::inbox_table_in(&tx)? {
            return Ok(0);
        }
        let open: std::collections::HashSet<i64> = open.iter().copied().collect();
        let rows: Vec<(i64, String)> = {
            let mut statement = tx
                .prepare(
                    "SELECT id, source_ref FROM inbox_events
                     WHERE source = ?1 AND resolved_ms IS NULL AND source_ref LIKE ?2",
                )
                .map_err(sql)?;
            statement
                .query_map(
                    params![format!("endpoint:{endpoint}"), format!("{instance}:%")],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let mut settled = 0;
        for (local, source_ref) in rows {
            let mut parts = source_ref.split(':').skip(1);
            let (Some(Ok(id)), Some(Ok(seq))) = (
                parts.next().map(str::parse::<i64>),
                parts.next().map(str::parse::<i64>),
            ) else {
                continue;
            };
            if seq <= as_of && !open.contains(&id) {
                settled += tx
                    .execute(
                        "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'remote_resolved'
                         WHERE id = ?1 AND resolved_ms IS NULL",
                        params![local, now as i64],
                    )
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)?;
        Ok(settled)
    }

    /// What an endpoint's stream sends another server (P8b), read without
    /// changing anything and in one read transaction: the events recorded
    /// after `after`, or with None the open ones (up to `limit`, newest), and
    /// the ids still open as of the same snapshot. None without a store or
    /// an inbox table.
    pub fn stream_inbox(
        socket: &Path,
        after: Option<i64>,
        limit: i64,
        open_limit: i64,
    ) -> Result<Option<StreamInbox>, String> {
        let Some(mut store) = Self::readonly(socket)? else {
            return Ok(None);
        };
        let tx = store.conn.transaction().map_err(sql)?;
        let has_table: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'inbox_events')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !has_table {
            return Ok(None);
        }
        let meta = |name: &str| -> Result<i64, String> {
            tx.query_row("SELECT value FROM meta WHERE name = ?1", [name], |row| {
                row.get(0)
            })
            .optional()
            .map_err(sql)
            .map(|value| value.unwrap_or(0))
        };
        let (instance, seq, fence) = (meta("instance")?, meta("store_seq")?, meta("inbox_fence")?);
        let enabled = Self::inbox_enabled_in(&tx)?;
        let row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            let summary: Option<String> = row.get(6)?;
            Ok(json!({
                "id": row.get::<_, i64>(0)?,
                "seq": row.get::<_, i64>(1)?,
                "kind": row.get::<_, String>(2)?,
                "provider": row.get::<_, String>(3)?,
                "pane": row.get::<_, String>(4)?,
                "run": row.get::<_, String>(5)?,
                "summary": summary.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                "observed_ms": row.get::<_, i64>(7)?,
                "read": row.get::<_, bool>(8)?,
                "resolution": row.get::<_, Option<String>>(9)?,
            }))
        };
        const COLUMNS: &str = "id, store_seq, kind, provider, pane, run, summary, observed_ms,
            acked_ms IS NOT NULL OR store_seq <= ?2, resolution";
        let (items, cursor) = match after {
            Some(after) => {
                let mut statement = tx
                    .prepare(&format!(
                        "SELECT {COLUMNS} FROM inbox_events
                         WHERE store_seq > ?1 AND source NOT LIKE 'endpoint:%'
                         ORDER BY store_seq LIMIT ?3"
                    ))
                    .map_err(sql)?;
                let items: Vec<Value> = statement
                    .query_map(params![after, fence, limit], row)
                    .map_err(sql)?
                    .collect::<Result<_, _>>()
                    .map_err(sql)?;
                // Cut short: go on from the last row read, not past rows
                // never sent.
                let cursor = if items.len() as i64 >= limit {
                    items
                        .last()
                        .and_then(|item| item["seq"].as_i64())
                        .unwrap_or(after)
                } else {
                    seq
                };
                (items, cursor)
            }
            None => {
                let mut statement = tx
                    .prepare(&format!(
                        "SELECT {COLUMNS} FROM inbox_events
                         WHERE resolved_ms IS NULL AND acked_ms IS NULL AND store_seq > ?2
                           AND source NOT LIKE 'endpoint:%'
                         ORDER BY store_seq DESC LIMIT ?3"
                    ))
                    .map_err(sql)?;
                let mut items: Vec<Value> = statement
                    .query_map(params![0, fence, limit], row)
                    .map_err(sql)?
                    .collect::<Result<_, _>>()
                    .map_err(sql)?;
                items.reverse();
                (items, seq)
            }
        };
        let open: Vec<i64> = {
            let mut statement = tx
                .prepare(
                    "SELECT id FROM inbox_events
                     WHERE resolved_ms IS NULL AND acked_ms IS NULL AND store_seq > ?1
                       AND source NOT LIKE 'endpoint:%'
                     ORDER BY store_seq DESC LIMIT ?2",
                )
                .map_err(sql)?;
            statement
                .query_map(params![fence, open_limit + 1], |row| row.get(0))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let truncated = open.len() as i64 > open_limit;
        Ok(Some(StreamInbox {
            instance,
            enabled,
            as_of: seq,
            cursor,
            items,
            open: open.into_iter().take(open_limit as usize).collect(),
            truncated,
        }))
    }

    /// The events recorded after `after` (any source), up to 200, and where
    /// the next read starts; with None, nothing and the current end. Read
    /// without changing anything, in one transaction (extension API).
    pub fn inbox_since(
        socket: &Path,
        after: Option<i64>,
    ) -> Result<Option<(Vec<Value>, i64)>, String> {
        const LIMIT: i64 = 200;
        let Some(mut store) = Self::readonly(socket)? else {
            return Ok(None);
        };
        let tx = store.conn.transaction().map_err(sql)?;
        if !Self::inbox_table_in(&tx)? {
            return Ok(None);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'store_seq'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let Some(after) = after else {
            return Ok(Some((Vec::new(), seq)));
        };
        let mut statement = tx
            .prepare(
                "SELECT id, store_seq, source, kind, provider, pane, run, summary, observed_ms,
                   acked_ms IS NOT NULL, resolution
                 FROM inbox_events WHERE store_seq > ?1 ORDER BY store_seq LIMIT ?2",
            )
            .map_err(sql)?;
        let items: Vec<Value> = statement
            .query_map(params![after, LIMIT], |row| {
                let summary: Option<String> = row.get(7)?;
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "seq": row.get::<_, i64>(1)?,
                    "source": row.get::<_, String>(2)?,
                    "kind": row.get::<_, String>(3)?,
                    "provider": row.get::<_, String>(4)?,
                    "pane": row.get::<_, String>(5)?,
                    "run": row.get::<_, String>(6)?,
                    "summary": summary.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                    "observed_ms": row.get::<_, i64>(8)?,
                    "read": row.get::<_, bool>(9)?,
                    "resolution": row.get::<_, Option<String>>(10)?,
                }))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        let next = if items.len() as i64 >= LIMIT {
            items
                .last()
                .and_then(|item| item["seq"].as_i64())
                .unwrap_or(after)
        } else {
            seq
        };
        Ok(Some((items, next)))
    }

    /// The store's inbox switch, or why it could not be read.
    pub fn inbox_flag_checked(socket: &Path) -> Result<bool, String> {
        match Self::readonly(socket)? {
            Some(store) => store.inbox_enabled(),
            None => Ok(false),
        }
    }

    /// The inbox read without creating or changing anything; None when there
    /// is no store or no inbox table yet.
    pub fn inbox_readonly(socket: &Path, all: bool, limit: usize) -> Result<Option<Value>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return Ok(None);
        };
        let has_table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'inbox_events')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !has_table {
            return Ok(None);
        }
        let mut value = store.inbox(all, limit)?;
        let enabled = store.inbox_enabled()?;
        value["enabled"] = json!(enabled);
        value["unseen"] = json!(store.inbox_unseen_count()?);
        value["instance"] = if enabled {
            json!(store.instance()?)
        } else {
            Value::Null
        };
        let ceiling: i64 = store
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'store_seq'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        value["attention_total"] = if enabled {
            json!(Self::inbox_attention_count_in(&store.conn, ceiling)?)
        } else {
            json!(0)
        };
        Ok(Some(value))
    }

    /// One keyset page of the shared attention set, read without creating or
    /// migrating a store. A continued query binds to the store instance.
    pub fn inbox_attention_readonly(
        socket: &Path,
        query: &AttentionQuery,
    ) -> Result<AttentionPage, String> {
        query.validate()?;
        let Some(mut store) = Self::readonly(socket)? else {
            if query.instance.is_some() {
                return Err("store_replaced: the operation store is missing or replaced".into());
            }
            return Ok(AttentionPage::default());
        };
        store.inbox_attention_page(query)
    }

    fn inbox_attention_page(&mut self, query: &AttentionQuery) -> Result<AttentionPage, String> {
        query.validate()?;
        let tx = self.conn.transaction().map_err(sql)?;
        if !Self::inbox_table_in(&tx)? {
            if query.instance.is_some() {
                return Err("store_replaced: the operation store is missing or replaced".into());
            }
            return Ok(AttentionPage::default());
        }
        let meta = |name: &str| -> Result<i64, String> {
            tx.query_row("SELECT value FROM meta WHERE name = ?1", [name], |row| {
                row.get(0)
            })
            .map_err(sql)
        };
        let instance = meta("instance")?;
        if query.instance.is_some_and(|expected| expected != instance) {
            return Err("store_replaced: the operation store identity changed".into());
        }
        let latest = meta("store_seq")?;
        let ceiling = query.ceiling.unwrap_or(latest).min(latest);
        let enabled = Self::inbox_enabled_in(&tx)?;
        if !enabled {
            return Ok(AttentionPage {
                enabled: false,
                instance: Some(instance),
                ceiling,
                ..AttentionPage::default()
            });
        }
        let fence = meta("inbox_fence")?;
        let unseen: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM inbox_events
                 WHERE acked_ms IS NULL AND resolved_ms IS NULL AND store_seq > ?1",
                [fence],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let total = Self::inbox_attention_count_in(&tx, ceiling)?;
        let predicate = inbox_attention_predicate("?1");
        let mut events = {
            let (comparison, cursor, order) = match query.before {
                Some(before) => ("<", before, "DESC"),
                None => (">", query.after.unwrap_or(0), "ASC"),
            };
            let query_sql = format!(
                "SELECT {INBOX_ITEM_COLUMNS} FROM inbox_events
                 WHERE {predicate} AND store_seq <= ?2 AND store_seq {comparison} ?3
                 ORDER BY store_seq {order} LIMIT ?4"
            );
            let mut statement = tx.prepare(&query_sql).map_err(sql)?;
            statement
                .query_map(params![fence, ceiling, cursor, query.limit as i64], |row| {
                    inbox_item_from_row(row, fence)
                })
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?
        };
        if query.before.is_some() {
            events.reverse();
        }

        let exists = |comparison: &str, cursor: i64| -> Result<bool, String> {
            tx.query_row(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM inbox_events
                     WHERE {predicate} AND store_seq <= ?2 AND store_seq {comparison} ?3)"
                ),
                params![fence, ceiling, cursor],
                |row| row.get(0),
            )
            .map_err(sql)
        };
        let (has_before, has_after) = match (events.first(), events.last()) {
            (Some(first), Some(last)) => (exists("<", first.seq)?, exists(">", last.seq)?),
            _ if query.before.is_some() => (false, total > 0),
            _ if query.after.is_some() => (total > 0, false),
            _ => (false, false),
        };
        Ok(AttentionPage {
            enabled,
            instance: Some(instance),
            ceiling,
            unseen,
            total,
            events,
            has_before,
            has_after,
        })
    }

    /// Confirms the exact tuple still belongs to this store and, when asked,
    /// remains in the shared attention set. This never creates or writes.
    pub fn verify_inbox_target_readonly(
        socket: &Path,
        target: &InboxTarget,
        require_attention: bool,
    ) -> Result<(), String> {
        target.validate()?;
        let Some(mut store) = Self::readonly(socket)? else {
            return Err("store_replaced: the operation store is missing or replaced".into());
        };
        store.verify_inbox_target(target, require_attention)
    }

    fn verify_inbox_target(
        &mut self,
        target: &InboxTarget,
        require_attention: bool,
    ) -> Result<(), String> {
        let tx = self.conn.transaction().map_err(sql)?;
        if !Self::inbox_table_in(&tx)? {
            return Err("store_replaced: the operation store is missing or replaced".into());
        }
        let instance: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'instance'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if instance != target.instance {
            return Err("store_replaced: the operation store identity changed".into());
        }
        if !Self::inbox_enabled_in(&tx)? {
            return Err("inbox_off: the inbox is off".into());
        }
        let exact: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM inbox_events
                 WHERE id = ?1 AND store_seq = ?2 AND source = ?3 AND pane = ?4 AND run = ?5)",
                params![
                    target.id,
                    target.seq,
                    &target.source,
                    &target.pane,
                    &target.run
                ],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !exact {
            return Err("identity_mismatch: inbox incident changed or disappeared".into());
        }
        if require_attention {
            let fence: i64 = tx
                .query_row(
                    "SELECT value FROM meta WHERE name = 'inbox_fence'",
                    [],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            let predicate = inbox_attention_predicate("?1");
            let attentive: bool = tx
                .query_row(
                    &format!(
                        "SELECT EXISTS (SELECT 1 FROM inbox_events WHERE {predicate}
                         AND id = ?2 AND store_seq = ?3 AND source = ?4 AND pane = ?5 AND run = ?6)"
                    ),
                    params![
                        fence,
                        target.id,
                        target.seq,
                        &target.source,
                        &target.pane,
                        &target.run
                    ],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if !attentive {
                return Err("target_absent: inbox incident no longer needs attention".into());
            }
        }
        Ok(())
    }

    fn inbox_attention_count_in(conn: &Connection, ceiling: i64) -> Result<i64, String> {
        let fence: i64 = conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let predicate = inbox_attention_predicate("?1");
        conn.query_row(
            &format!("SELECT COUNT(*) FROM inbox_events WHERE {predicate} AND store_seq <= ?2"),
            params![fence, ceiling],
            |row| row.get(0),
        )
        .map_err(sql)
    }

    /// Whether the inbox is switched on; false before the inbox feature
    /// exists in this store.
    pub fn inbox_enabled(&self) -> Result<bool, String> {
        Self::inbox_enabled_in(&self.conn)
    }

    fn inbox_enabled_in(conn: &Connection) -> Result<bool, String> {
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_enabled'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(sql)?
            == Some(1))
    }

    /// Runs an inbox write inside a savepoint of an operation's
    /// transaction. A failure is logged and rolled back to the savepoint, so
    /// the operation still commits.
    fn inbox_best_effort(
        tx: &mut rusqlite::Transaction<'_>,
        write: impl FnOnce(&Connection) -> Result<(), String>,
    ) -> Result<(), String> {
        let savepoint = tx.savepoint().map_err(sql)?;
        match write(&savepoint) {
            Ok(()) => savepoint.commit().map_err(sql),
            Err(error) => {
                super::inbox::log("inbox.log", &json!({"error": error}));
                Ok(())
            }
        }
    }

    pub fn set_inbox_enabled(&mut self, enabled: bool) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        // In the same transaction as `set_notify`'s check, so the two never
        // end up as notifications on with the inbox off.
        if !enabled && Self::notify_enabled_in(&tx)? {
            return Err("inbox_in_use: notifications read the inbox; run `masil-agent agent notify disable` first".into());
        }
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE name = 'inbox_enabled'",
            [i64::from(enabled)],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// Idempotently registers a coordinator feature (e.g. `auto_turn_checkpoint`,
    /// `audit`, `collision`, `guard`). Returns true if the feature was newly added.
    pub fn enable_coordinator_feature(&mut self, name: &str, now: u64) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let changed = tx
            .execute(
                "INSERT OR IGNORE INTO coordinator_features (name, enabled_ms) VALUES (?1, ?2)",
                params![name, now as i64],
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(changed > 0)
    }

    /// Removes a coordinator feature registration. Returns true if it was present.
    pub fn disable_coordinator_feature(&mut self, name: &str) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let changed = tx
            .execute("DELETE FROM coordinator_features WHERE name = ?1", [name])
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(changed > 0)
    }

    // Notifications.

    fn notify_enabled_in(conn: &Connection) -> Result<bool, String> {
        Ok(conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'notify_enabled'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(sql)?
            == Some(1))
    }

    pub fn notify_enabled(&self) -> Result<bool, String> {
        Self::notify_enabled_in(&self.conn)
    }

    /// Turns notifications on or off. Turning them on starts after the
    /// latest event, so nothing already recorded is notified; turning them
    /// on again keeps the cursor. Either way `env` replaces the environment
    /// the routes run in.
    pub fn set_notify(&mut self, enabled: bool, env: &[(String, String)]) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if enabled && !Self::inbox_enabled_in(&tx)? {
            return Err("inbox_in_use: the inbox was switched off meanwhile; run `masil-agent agent notify enable` again".into());
        }
        if enabled && !Self::notify_enabled_in(&tx)? {
            tx.execute(
                "UPDATE meta SET value = (SELECT value FROM meta WHERE name = 'store_seq')
                 WHERE name = 'notify_seq'",
                [],
            )
            .map_err(sql)?;
        }
        if enabled {
            tx.execute("DELETE FROM notify_env", []).map_err(sql)?;
            for (name, value) in env {
                tx.execute(
                    "INSERT INTO notify_env (name, value) VALUES (?1, ?2)",
                    params![name, value],
                )
                .map_err(sql)?;
            }
        }
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE name = 'notify_enabled'",
            [i64::from(enabled)],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    pub fn notify_env(&self) -> Result<Vec<(String, String)>, String> {
        let mut statement = self
            .conn
            .prepare("SELECT name, value FROM notify_env ORDER BY name")
            .map_err(sql)?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    /// Claims the events recorded since the last claim: the cursor moves
    /// past every one read, and each event of `kinds` gets a log row per
    /// route, `sending`, or `skipped_stale` when observed before
    /// `stale_before`. Acknowledged, resolved and read-all events are
    /// passed over. Nothing is claimed while notifications are off.
    pub fn notify_claim(
        &mut self,
        kinds: &[String],
        routes: &[String],
        stale_before: u64,
        now: u64,
    ) -> Result<NotifyClaim, String> {
        let mut claim = NotifyClaim::default();
        // Most passes find nothing new; they take no write lock. The cursor
        // follows `store_seq` (operations move it too), so this stays false
        // until something is recorded.
        let pending: bool = self
            .conn
            .query_row(
                "SELECT COALESCE((SELECT value FROM meta WHERE name = 'notify_enabled') = 1
                   AND (SELECT value FROM meta WHERE name = 'store_seq')
                     > (SELECT value FROM meta WHERE name = 'notify_seq'), 0)",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !pending {
            return Ok(claim);
        }
        loop {
            match self.notify_claim_batch(kinds, routes, stale_before, now, &mut claim) {
                Ok(true) => {}
                Ok(false) => return Ok(claim),
                // Batches already committed are claimed: they go out, and
                // the rest waits for the next pass.
                Err(_) if !claim.events.is_empty() || claim.stale > 0 => return Ok(claim),
                Err(error) => return Err(error),
            }
        }
    }

    /// One batch of [`Store::notify_claim`], committed on its own; true if
    /// there may be more.
    fn notify_claim_batch(
        &mut self,
        kinds: &[String],
        routes: &[String],
        stale_before: u64,
        now: u64,
        claim: &mut NotifyClaim,
    ) -> Result<bool, String> {
        struct Row {
            id: i64,
            seq: i64,
            kind: String,
            provider: String,
            pane: String,
            run: String,
            summary: Option<String>,
            observed: i64,
            closed: bool,
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if !Self::notify_enabled_in(&tx)? {
            return Ok(false);
        }
        let meta = |name: &str| -> Result<i64, String> {
            tx.query_row("SELECT value FROM meta WHERE name = ?1", [name], |row| {
                row.get(0)
            })
            .map_err(sql)
        };
        let (cursor, fence, latest) = (
            meta("notify_seq")?,
            meta("inbox_fence")?,
            meta("store_seq")?,
        );
        let rows: Vec<Row> = {
            let mut statement = tx
                .prepare(
                    "SELECT id, store_seq, kind, provider, pane, run, summary, observed_ms,
                       acked_ms IS NOT NULL OR resolved_ms IS NOT NULL
                     FROM inbox_events WHERE store_seq > ?1 ORDER BY store_seq LIMIT ?2",
                )
                .map_err(sql)?;
            statement
                .query_map(params![cursor, NOTIFY_BATCH], |row| {
                    Ok(Row {
                        id: row.get(0)?,
                        seq: row.get(1)?,
                        kind: row.get(2)?,
                        provider: row.get(3)?,
                        pane: row.get(4)?,
                        run: row.get(5)?,
                        summary: row.get(6)?,
                        observed: row.get(7)?,
                        closed: row.get(8)?,
                    })
                })
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        for row in &rows {
            if row.closed || row.seq <= fence || !kinds.contains(&row.kind) {
                continue;
            }
            let stale = (row.observed as u64) < stale_before;
            let outcome = if stale { "skipped_stale" } else { "sending" };
            let mut logged = Vec::new();
            for route in routes {
                tx.execute(
                    "INSERT OR IGNORE INTO notify_log (event_id, store_seq, route, created_ms, outcome)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![row.id, row.seq, route, now as i64, outcome],
                )
                .map_err(sql)?;
                if tx.changes() == 1 {
                    logged.push((route.clone(), tx.last_insert_rowid()));
                }
            }
            if stale {
                claim.stale += 1;
            } else if !logged.is_empty() {
                claim.events.push(NotifyEvent {
                    id: row.id,
                    kind: row.kind.clone(),
                    provider: row.provider.clone(),
                    pane: row.pane.clone(),
                    run: row.run.clone(),
                    summary: row
                        .summary
                        .as_deref()
                        .and_then(|text| serde_json::from_str(text).ok()),
                    observed_ms: row.observed as u64,
                    rows: logged,
                });
            }
        }
        let more = rows.len() as i64 >= NOTIFY_BATCH;
        // Read to the end: under the write lock nothing can still commit
        // below `store_seq`, so the cursor goes all the way.
        let cursor = if more {
            rows.last().map_or(cursor, |row| row.seq)
        } else {
            latest
        };
        tx.execute(
            "UPDATE meta SET value = ?1 WHERE name = 'notify_seq'",
            [cursor],
        )
        .map_err(sql)?;
        if !more {
            // Keep the log bounded while here.
            tx.execute(
                "DELETE FROM notify_log WHERE created_ms < ?1
                   OR id <= (SELECT id FROM notify_log ORDER BY id DESC LIMIT 1 OFFSET ?2)",
                params![now.saturating_sub(NOTIFY_RETENTION_MS) as i64, NOTIFY_KEEP],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(more)
    }

    /// How sending went for claimed rows.
    pub fn notify_outcome(&mut self, rows: &[i64], outcome: &str) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        for row in rows {
            tx.execute(
                "UPDATE notify_log SET outcome = ?2 WHERE id = ?1",
                params![row, outcome],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)
    }

    // Schedules.

    const SCHEDULE_COLUMNS: &'static str = "s.id, s.name, s.spec, s.action, s.enabled, s.created_ms, s.changed_ms,
        (SELECT MAX(due_ms) FROM schedule_runs r WHERE r.schedule_id = s.id),
        (SELECT state FROM schedule_runs r WHERE r.schedule_id = s.id ORDER BY due_ms DESC LIMIT 1)";

    fn schedule_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRow> {
        let action: String = row.get(3)?;
        Ok(ScheduleRow {
            id: row.get(0)?,
            name: row.get(1)?,
            spec: row.get(2)?,
            action: serde_json::from_str(&action).unwrap_or(Value::Null),
            enabled: row.get(4)?,
            created_ms: row.get(5)?,
            changed_ms: row.get(6)?,
            last_due: row.get(7)?,
            last_state: row.get(8)?,
        })
    }

    pub fn schedules(&self) -> Result<Vec<ScheduleRow>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {} FROM schedules s ORDER BY s.name",
                Self::SCHEDULE_COLUMNS
            ))
            .map_err(sql)?;
        statement
            .query_map([], Self::schedule_row)
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    fn schedule_named_in(tx: &Connection, name: &str) -> Result<ScheduleRow, String> {
        tx.query_row(
            &format!(
                "SELECT {} FROM schedules s WHERE s.name = ?1",
                Self::SCHEDULE_COLUMNS
            ),
            [name],
            Self::schedule_row,
        )
        .optional()
        .map_err(sql)?
        .ok_or_else(|| format!("schedule_absent: no schedule named {name}"))
    }

    pub fn schedule_add(
        &mut self,
        name: &str,
        spec: &str,
        action: &Value,
        now: u64,
    ) -> Result<ScheduleRow, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM schedules", [], |row| row.get(0))
            .map_err(sql)?;
        if count >= crate::schedule::MAX_SCHEDULES {
            return Err(format!(
                "schedule_invalid: a server holds at most {} schedules",
                crate::schedule::MAX_SCHEDULES
            ));
        }
        let inserted = tx
            .execute(
                "INSERT INTO schedules (name, spec, action, enabled, created_ms, changed_ms)
                 VALUES (?1, ?2, ?3, 1, ?4, ?4) ON CONFLICT (name) DO NOTHING",
                params![name, spec, action.to_string(), now as i64],
            )
            .map_err(sql)?;
        if inserted == 0 {
            return Err(format!("schedule_exists: a schedule named {name} exists"));
        }
        let row = Self::schedule_named_in(&tx, name)?;
        tx.commit().map_err(sql)?;
        Ok(row)
    }

    /// Switches a schedule on or off. Either way its times up to now are
    /// settled: switching on never makes up for the time it was off.
    pub fn schedule_set_enabled(
        &mut self,
        name: &str,
        enabled: bool,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::schedule_named_in(&tx, name)?;
        tx.execute(
            "UPDATE schedules SET enabled = ?2, changed_ms = ?3 WHERE name = ?1",
            params![name, enabled, now as i64],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    pub fn schedule_remove(&mut self, name: &str) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let row = Self::schedule_named_in(&tx, name)?;
        tx.execute("DELETE FROM schedule_runs WHERE schedule_id = ?1", [row.id])
            .map_err(sql)?;
        tx.execute("DELETE FROM schedules WHERE id = ?1", [row.id])
            .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    pub fn schedule_runs(&self, name: &str, limit: usize) -> Result<Vec<Value>, String> {
        let row = Self::schedule_named_in(&self.conn, name)?;
        let mut statement = self
            .conn
            .prepare(
                "SELECT due_ms, state, started_ms, ended_ms, result FROM schedule_runs
                 WHERE schedule_id = ?1 ORDER BY due_ms DESC LIMIT ?2",
            )
            .map_err(sql)?;
        statement
            .query_map(params![row.id, limit as i64], |row| {
                let result: Option<String> = row.get(4)?;
                Ok(json!({
                    "due_ms": row.get::<_, i64>(0)?,
                    "state": row.get::<_, String>(1)?,
                    "started_ms": row.get::<_, Option<i64>>(2)?,
                    "ended_ms": row.get::<_, Option<i64>>(3)?,
                    "result": result.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                }))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    /// Settles what the scheduler found for one schedule, if the schedule
    /// is still on and unchanged since it was read (`changed_ms`): one
    /// `missed` row for the latest missed time (and an inbox event, when
    /// the inbox is on), and a `running` row for the time to run, claimed
    /// only while `now` is within the grace. A row already there means
    /// another settled it; nothing is claimed twice.
    pub fn schedule_record(
        &mut self,
        id: i64,
        changed_ms: i64,
        missed: Option<crate::schedule::Missed>,
        run: Option<i64>,
        now: u64,
    ) -> Result<ScheduleClaim, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let current: Option<(String, bool, i64)> = tx
            .query_row(
                "SELECT name, enabled, changed_ms FROM schedules WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(sql)?;
        let mut claim = ScheduleClaim::default();
        let Some((name, true, current_changed)) = current else {
            return Ok(claim);
        };
        if current_changed != changed_ms {
            return Ok(claim);
        }
        let now = now as i64;
        // A time to run that is late by now is missed after all.
        let (run, missed) = match run {
            Some(due) if now - due > crate::schedule::GRACE_MS => (
                None,
                Some(crate::schedule::Missed {
                    due_ms: due,
                    count: missed.map_or(0, |missed| missed.count) + 1,
                    at_least: missed.is_some_and(|missed| missed.at_least),
                }),
            ),
            other => (other, missed),
        };
        if let Some(missed) = missed {
            let result = json!({"missed": missed.count, "at_least": missed.at_least});
            let inserted = tx
                .execute(
                    "INSERT INTO schedule_runs (schedule_id, due_ms, state, ended_ms, result)
                     VALUES (?1, ?2, 'missed', ?3, ?4) ON CONFLICT DO NOTHING",
                    params![id, missed.due_ms, now, result.to_string()],
                )
                .map_err(sql)?;
            if inserted == 1 {
                let source_ref = format!("{id}:{}", missed.due_ms);
                // The event is a courtesy: a full store keeps the run rows.
                claim.event = Self::inbox_insert_in(
                    &tx,
                    &InboxEvent {
                        source: "schedule",
                        source_ref: &source_ref,
                        provider: "",
                        pane: "",
                        run: "",
                        revision: None,
                        kind: "missed_schedule",
                        native_ref: None,
                        summary: Some(json!({
                            "schedule": name,
                            "due_ms": missed.due_ms,
                            "missed": missed.count,
                            "at_least": missed.at_least,
                        })),
                        observed_ms: now as u64,
                    },
                )
                .is_ok_and(|event| event.is_some());
            }
        }
        if let Some(due) = run {
            let inserted = tx
                .execute(
                    "INSERT INTO schedule_runs (schedule_id, due_ms, state, started_ms)
                     VALUES (?1, ?2, 'running', ?3) ON CONFLICT DO NOTHING",
                    params![id, due, now],
                )
                .map_err(sql)?;
            if inserted == 1 {
                claim.run = Some(due);
            }
        }
        tx.execute(
            "DELETE FROM schedule_runs WHERE schedule_id = ?1 AND id <=
               (SELECT id FROM schedule_runs WHERE schedule_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)",
            params![id, SCHEDULE_RUNS_KEPT],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(claim)
    }

    /// How a claimed run ended. A row settled otherwise meanwhile (marked
    /// unknown by a later coordinator) keeps that.
    pub fn schedule_finish(
        &mut self,
        id: i64,
        due_ms: i64,
        state: &str,
        result: &Value,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        tx.execute(
            "UPDATE schedule_runs SET state = ?3, ended_ms = ?4, result = ?5
             WHERE schedule_id = ?1 AND due_ms = ?2 AND state = 'running'",
            params![id, due_ms, state, now as i64, result.to_string()],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// Runs a coordinator that ended left `running`: started before
    /// `before_ms`, their outcome is unknown. They are never run again.
    pub fn schedule_settle(&mut self, before_ms: u64, now: u64) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let settled = tx
            .execute(
                "UPDATE schedule_runs SET state = 'unknown', ended_ms = ?2
                 WHERE state = 'running' AND started_ms < ?1",
                params![before_ms as i64, now as i64],
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(settled)
    }

    /// Notification status read without creating or changing anything;
    /// None when there is no store or no notification table yet.
    pub fn notify_readonly(socket: &Path) -> Result<Option<Value>, String> {
        let Some(store) = Self::readonly(socket)? else {
            return Ok(None);
        };
        let has_table: bool = store
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'notify_log')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !has_table {
            return Ok(None);
        }
        store.notify_status().map(Some)
    }

    /// Whether notifications are on, where the cursor is, and the latest
    /// log rows.
    pub fn notify_status(&self) -> Result<Value, String> {
        let cursor: i64 = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'notify_seq'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let mut statement = self
            .conn
            .prepare(
                "SELECT l.event_id, l.route, l.created_ms, l.outcome, e.kind, e.pane
                 FROM notify_log l LEFT JOIN inbox_events e ON e.id = l.event_id
                 ORDER BY l.id DESC LIMIT 20",
            )
            .map_err(sql)?;
        let recent: Vec<Value> = statement
            .query_map([], |row| {
                Ok(json!({
                    "event": row.get::<_, i64>(0)?,
                    "route": row.get::<_, String>(1)?,
                    "created_ms": row.get::<_, i64>(2)?,
                    "outcome": row.get::<_, String>(3)?,
                    "kind": row.get::<_, Option<String>>(4)?,
                    "pane": row.get::<_, Option<String>>(5)?,
                }))
            })
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        let unsent: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM notify_log WHERE outcome = 'sending'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        Ok(json!({
            "enabled": self.notify_enabled()?,
            "inbox_enabled": self.inbox_enabled()?,
            "cursor": cursor,
            "interrupted": unsent,
            "recent": recent,
        }))
    }

    /// Records one attention event if the inbox is on; an existing event
    /// with the same source key is left as it is. Returns the new event ID.
    pub fn record_event(&mut self, event: &InboxEvent<'_>) -> Result<Option<i64>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let id = Self::inbox_insert_in(&tx, event)?;
        tx.commit().map_err(sql)?;
        Ok(id)
    }

    fn inbox_insert_in(tx: &Connection, event: &InboxEvent<'_>) -> Result<Option<i64>, String> {
        if !Self::inbox_enabled_in(tx)? {
            return Ok(None);
        }
        if live_bytes(tx)? >= HIGH_WATER_BYTES {
            return Err("store_full: the operation store holds 224 MiB of data".into());
        }
        if event.source == "screen" {
            // A provider callback already recorded this request more
            // precisely than the screen can. A run whose turn ends a hook
            // records needs no screen return to idle.
            let covered: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM inbox_events
                       WHERE run = ?1 AND (source LIKE 'hook:%' OR source LIKE 'api:%') AND (
                         (?2 = 'blocked' AND kind IN ('blocked', 'approval_requested', 'question_asked')
                            AND resolved_ms IS NULL)
                         OR (?2 = 'returned_idle' AND kind = 'turn_completed')))",
                    params![event.run, event.kind],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if covered {
                return Ok(None);
            }
        }
        let seq = Self::next_seq(tx)?;
        // A resolution seen first makes a late request arrive resolved.
        let resolution: Option<(i64, String)> = tx
            .query_row(
                "SELECT resolved_ms, resolution FROM inbox_resolutions WHERE source = ?1 AND source_ref = ?2",
                params![event.source, event.source_ref],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql)?;
        let summary = event
            .summary
            .as_ref()
            .map(Value::to_string)
            .filter(|text| text.len() <= INBOX_SUMMARY_BYTES);
        let inserted = tx
            .execute(
                "INSERT INTO inbox_events (store_seq, source, source_ref, provider, pane, run, revision,
                   kind, native_ref, summary, observed_ms, resolved_ms, resolution)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT (source, source_ref) DO NOTHING",
                params![
                    seq,
                    event.source,
                    event.source_ref,
                    event.provider,
                    event.pane,
                    event.run,
                    event.revision,
                    event.kind,
                    event.native_ref,
                    summary,
                    event.observed_ms as i64,
                    resolution.as_ref().map(|(at, _)| *at),
                    resolution.as_ref().map(|(_, why)| why.as_str()),
                ],
            )
            .map_err(sql)?;
        let mut id = (inserted != 0).then(|| tx.last_insert_rowid());
        if id.is_none() && event.source.starts_with("hook:") && event.kind == "turn_completed" {
            // The same turn ends again after another Stop hook made it go
            // on, and the first end was resolved by the work in between or
            // already read: this end is new to the person. Hooks are not
            // redelivered, so a repeat is a real second end.
            id = tx
                .query_row(
                    "UPDATE inbox_events SET store_seq = ?3, observed_ms = ?4, acked_ms = NULL,
                       resolved_ms = NULL, resolution = NULL
                     WHERE source = ?1 AND source_ref = ?2
                       AND (resolution = 'next_turn' OR (resolved_ms IS NULL AND acked_ms IS NOT NULL))
                     RETURNING id",
                    params![
                        event.source,
                        event.source_ref,
                        seq,
                        event.observed_ms as i64
                    ],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql)?;
        }
        // Also for a repeated callback: a turn can end twice with one ID
        // when another Stop hook made it continue.
        if event.source.starts_with("hook:") {
            match event.kind {
                "blocked" | "approval_requested" | "question_asked" => {
                    // The callback describes the screen's `blocked` more precisely.
                    tx.execute(
                        "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'covered'
                         WHERE run = ?1 AND source = 'screen' AND kind = 'blocked'
                           AND resolved_ms IS NULL",
                        params![event.run, event.observed_ms as i64],
                    )
                    .map_err(sql)?;
                }
                "turn_completed" => {
                    // Nothing in the run waits for the person once its turn
                    // ended, and a screen return to idle is this turn end.
                    tx.execute(
                        "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'turn_completed'
                         WHERE run = ?1 AND resolved_ms IS NULL
                           AND kind IN ('blocked', 'approval_requested', 'question_asked')",
                        params![event.run, event.observed_ms as i64],
                    )
                    .map_err(sql)?;
                    tx.execute(
                        "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'covered'
                         WHERE run = ?1 AND source = 'screen' AND kind = 'returned_idle'
                           AND resolved_ms IS NULL",
                        params![event.run, event.observed_ms as i64],
                    )
                    .map_err(sql)?;
                }
                _ => {}
            }
        }
        // A turn end read from the provider's own server is this turn's
        // screen return to idle. Requests of other sessions still wait, and
        // a read again after a restart is not a new turn end.
        if event.source.starts_with("api:") && event.kind == "turn_completed" {
            tx.execute(
                "UPDATE inbox_events SET resolved_ms = ?2, resolution = 'covered'
                 WHERE run = ?1 AND source = 'screen' AND kind = 'returned_idle'
                   AND resolved_ms IS NULL",
                params![event.run, event.observed_ms as i64],
            )
            .map_err(sql)?;
        }
        if id.is_some() {
            Self::inbox_prune_in(tx, event.observed_ms)?;
        }
        Ok(id)
    }

    /// Keeps at most INBOX_KEEP events for INBOX_RETENTION_MS, removing read
    /// or resolved events first; unread ones removed over the cap are counted.
    fn inbox_prune_in(tx: &Connection, now: u64) -> Result<(), String> {
        // A resolution waits only for a request that has not arrived yet.
        tx.execute(
            "DELETE FROM inbox_resolutions WHERE resolved_ms < ?1",
            [now.saturating_sub(INBOX_RETENTION_MS) as i64],
        )
        .map_err(sql)?;
        tx.execute(
            "DELETE FROM inbox_resolutions WHERE rowid IN (
               SELECT rowid FROM inbox_resolutions ORDER BY resolved_ms DESC LIMIT -1 OFFSET ?1)",
            [INBOX_KEEP],
        )
        .map_err(sql)?;
        let fence: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.execute(
            "DELETE FROM inbox_events WHERE observed_ms < ?1",
            [now.saturating_sub(INBOX_RETENTION_MS) as i64],
        )
        .map_err(sql)?;
        let count: i64 = tx
            .query_row("SELECT COUNT(*) FROM inbox_events", [], |row| row.get(0))
            .map_err(sql)?;
        if count <= INBOX_KEEP {
            return Ok(());
        }
        let over = count - INBOX_KEEP;
        let removed_read = tx
            .execute(
                "DELETE FROM inbox_events WHERE id IN (
                   SELECT id FROM inbox_events
                   WHERE acked_ms IS NOT NULL OR resolved_ms IS NOT NULL OR store_seq <= ?1
                   ORDER BY store_seq LIMIT ?2)",
                params![fence, over],
            )
            .map_err(sql)? as i64;
        let unread = over - removed_read;
        if unread > 0 {
            tx.execute(
                "DELETE FROM inbox_events WHERE id IN (
                   SELECT id FROM inbox_events ORDER BY store_seq LIMIT ?1)",
                [unread],
            )
            .map_err(sql)?;
            tx.execute(
                "UPDATE meta SET value = value + ?1 WHERE name = 'inbox_dropped'",
                [unread],
            )
            .map_err(sql)?;
        }
        Ok(())
    }

    /// Marks the open request with this source key resolved, or remembers
    /// the resolution for a request that has not arrived yet.
    pub fn resolve_event(
        &mut self,
        source: &str,
        source_ref: &str,
        resolution: &str,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if !Self::inbox_enabled_in(&tx)? {
            return Ok(());
        }
        let known: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM inbox_events WHERE source = ?1 AND source_ref = ?2)",
                params![source, source_ref],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if known {
            tx.execute(
                "UPDATE inbox_events SET resolved_ms = ?3, resolution = ?4
                 WHERE source = ?1 AND source_ref = ?2 AND resolved_ms IS NULL",
                params![source, source_ref, now as i64, resolution],
            )
            .map_err(sql)?;
        } else {
            tx.execute(
                "INSERT INTO inbox_resolutions VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (source, source_ref) DO NOTHING",
                params![source, source_ref, now as i64, resolution],
            )
            .map_err(sql)?;
            Self::inbox_prune_in(&tx, now)?;
        }
        tx.commit().map_err(sql)
    }

    /// Clears sent bodies after a day and sent rows after a week. Writes
    /// only when something is due.
    fn queue_retention_in(tx: &Connection, now: u64) -> Result<(), String> {
        let body_before = now.saturating_sub(QUEUE_SENT_BODY_MS) as i64;
        let row_before = now.saturating_sub(QUEUE_SENT_ROW_MS) as i64;
        let due: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM prompt_queue WHERE sent_ms IS NOT NULL
                   AND (sent_ms <= ?2 OR (body IS NOT NULL AND sent_ms <= ?1)))",
                params![body_before, row_before],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if due {
            tx.execute(
                "DELETE FROM prompt_queue WHERE sent_ms IS NOT NULL AND sent_ms <= ?1",
                [row_before],
            )
            .map_err(sql)?;
            tx.execute(
                "UPDATE prompt_queue SET body = NULL WHERE body IS NOT NULL AND sent_ms <= ?1",
                [body_before],
            )
            .map_err(sql)?;
        }
        Ok(())
    }

    /// Refuses a change that would pass the queue's quota: kept bodies and
    /// attachments, counted in bytes.
    fn queue_quota_in(
        tx: &Connection,
        run: &str,
        added_items: i64,
        added_bytes: i64,
    ) -> Result<(), String> {
        let (items, bytes, run_items): (i64, i64, i64) = tx
            .query_row(
                "SELECT COUNT(*),
                   COALESCE(SUM(length(CAST(body AS BLOB)) + length(CAST(attachments AS BLOB))), 0),
                   COALESCE(SUM(run = ?1), 0)
                 FROM prompt_queue WHERE body IS NOT NULL",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(sql)?;
        if items + added_items > QUEUE_ITEMS
            || run_items + added_items > QUEUE_RUN_ITEMS
            || bytes + added_bytes > QUEUE_BYTES
        {
            return Err(format!(
                "queue_full: the prompt queue holds at most {QUEUE_ITEMS} items ({QUEUE_RUN_ITEMS} per agent run) and 2 MiB; remove some first"
            ));
        }
        Ok(())
    }

    fn queue_item_in(tx: &Connection, id: i64, now: u64) -> Result<Option<QueueItem>, String> {
        tx.query_row(
            &format!("SELECT {QUEUE_COLUMNS} FROM prompt_queue WHERE id = ?1"),
            [id],
            QueueItem::from_row,
        )
        .optional()
        .map_err(sql)
        .map(|item| item.map(|item| item.hidden_after(now)))
    }

    /// Adds a staged prompt at the end of the run's queue.
    pub fn queue_add(
        &mut self,
        run: &str,
        pane: &str,
        provider: &str,
        body: &str,
        attachments: &Value,
        now: u64,
    ) -> Result<QueueItem, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::queue_retention_in(&tx, now)?;
        let attachments = attachments.to_string();
        Self::queue_quota_in(&tx, run, 1, (body.len() + attachments.len()) as i64)?;
        let position: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), 0) + 1 FROM prompt_queue WHERE run = ?1",
                [run],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.execute(
            "INSERT INTO prompt_queue (run, pane, provider, position, body, attachments, revision,
               created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
            params![run, pane, provider, position, body, attachments, now as i64],
        )
        .map_err(sql)?;
        let id = tx.last_insert_rowid();
        let item = Self::queue_item_in(&tx, id, now)?.ok_or("queue item disappeared")?;
        tx.commit().map_err(sql)?;
        Ok(item)
    }

    /// Adds drafts at the end of the run's queue in one transaction, leaving
    /// out any the run already waits on (unsent, same text); nothing is
    /// added if the rest does not fit.
    pub fn queue_add_drafts(
        &mut self,
        run: &str,
        pane: &str,
        provider: &str,
        drafts: &[String],
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::queue_retention_in(&tx, now)?;
        let mut waiting: std::collections::HashSet<String> = {
            let mut statement = tx
                .prepare(
                    "SELECT body FROM prompt_queue
                     WHERE run = ?1 AND body IS NOT NULL AND sent_ms IS NULL",
                )
                .map_err(sql)?;
            statement
                .query_map([run], |row| row.get::<_, String>(0))
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let fresh: Vec<&String> = drafts
            .iter()
            .filter(|draft| waiting.insert((*draft).clone()))
            .collect();
        if fresh.is_empty() {
            return Ok(0);
        }
        let attachments = "[]";
        let bytes: usize = fresh
            .iter()
            .map(|draft| draft.len() + attachments.len())
            .sum();
        Self::queue_quota_in(&tx, run, fresh.len() as i64, bytes as i64)?;
        let mut position: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(position), 0) FROM prompt_queue WHERE run = ?1",
                [run],
                |row| row.get(0),
            )
            .map_err(sql)?;
        for draft in &fresh {
            position += 1;
            tx.execute(
                "INSERT INTO prompt_queue (run, pane, provider, position, body, attachments, revision,
                   created_ms, updated_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?7)",
                params![run, pane, provider, position, draft, attachments, now as i64],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(fresh.len())
    }

    /// Every queued prompt, by run and position. A sent body past its day
    /// reads as gone even before the next change clears it.
    pub fn queue_items(&self, now: u64) -> Result<Vec<QueueItem>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {QUEUE_COLUMNS} FROM prompt_queue ORDER BY run, position, id"
            ))
            .map_err(sql)?;
        statement
            .query_map([], QueueItem::from_row)
            .map_err(sql)?
            .map(|item| item.map(|item| item.hidden_after(now)))
            .collect::<Result<_, _>>()
            .map_err(sql)
    }

    pub fn queue_item(&self, id: i64, now: u64) -> Result<Option<QueueItem>, String> {
        Self::queue_item_in(&self.conn, id, now)
    }

    /// Changes a staged prompt of the agent's current run. `revision`, when
    /// given, must be the one the caller showed.
    pub fn queue_change(
        &mut self,
        id: i64,
        revision: Option<i64>,
        current_run: &str,
        change: QueueChange,
        now: u64,
    ) -> Result<QueueItem, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::queue_retention_in(&tx, now)?;
        let item = Self::queue_item_in(&tx, id, now)?
            .ok_or_else(|| format!("target_absent: queued prompt {id} does not exist"))?;
        item.changeable(revision, current_run)?;
        match change {
            QueueChange::Body(body) => {
                let grown = body.len() as i64 - item.body.as_deref().map_or(0, str::len) as i64;
                Self::queue_quota_in(&tx, &item.run, 0, grown.max(0))?;
                tx.execute(
                    "UPDATE prompt_queue SET body = ?2, revision = revision + 1, updated_ms = ?3
                     WHERE id = ?1",
                    params![id, body, now as i64],
                )
                .map_err(sql)?;
            }
            QueueChange::Attachments(attachments) => {
                let attachments = attachments.to_string();
                let grown = attachments.len() as i64 - item.attachments.to_string().len() as i64;
                Self::queue_quota_in(&tx, &item.run, 0, grown.max(0))?;
                tx.execute(
                    "UPDATE prompt_queue SET attachments = ?2, revision = revision + 1, updated_ms = ?3
                     WHERE id = ?1",
                    params![id, attachments, now as i64],
                )
                .map_err(sql)?;
            }
            QueueChange::Position(position) => {
                let ids: Vec<i64> = {
                    let mut statement = tx
                        .prepare(
                            "SELECT id FROM prompt_queue WHERE run = ?1 AND id != ?2 ORDER BY position, id",
                        )
                        .map_err(sql)?;
                    statement
                        .query_map(params![item.run, id], |row| row.get(0))
                        .map_err(sql)?
                        .collect::<Result<_, _>>()
                        .map_err(sql)?
                };
                let at = (position.max(1) as usize - 1).min(ids.len());
                let mut order = ids;
                order.insert(at, id);
                for (index, other) in order.iter().enumerate() {
                    tx.execute(
                        "UPDATE prompt_queue SET position = ?2 WHERE id = ?1",
                        params![other, index as i64 + 1],
                    )
                    .map_err(sql)?;
                }
                tx.execute(
                    "UPDATE prompt_queue SET revision = revision + 1, updated_ms = ?2 WHERE id = ?1",
                    params![id, now as i64],
                )
                .map_err(sql)?;
            }
        }
        let item = Self::queue_item_in(&tx, id, now)?.ok_or("queue item disappeared")?;
        tx.commit().map_err(sql)?;
        Ok(item)
    }

    /// Removes a queued prompt. One of a run that is not live any more goes
    /// in any state; one of a live run unless it is being sent or its
    /// outcome is unknown (which a person settles first).
    pub fn queue_remove(
        &mut self,
        id: i64,
        revision: Option<i64>,
        live_runs: &HashSet<String>,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        Self::queue_retention_in(&tx, now)?;
        let item = Self::queue_item_in(&tx, id, now)?
            .ok_or_else(|| format!("target_absent: queued prompt {id} does not exist"))?;
        if live_runs.contains(&item.run) && matches!(item.state(), "sending" | "unknown") {
            item.changeable(revision, &item.run)?;
        } else if revision.is_some_and(|revision| revision != item.revision) {
            return Err(QueueItem::stale());
        }
        tx.execute("DELETE FROM prompt_queue WHERE id = ?1", [id])
            .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// The reason the last send of an item did not go out; not a change of
    /// its content, so the revision stays.
    pub fn queue_note(&mut self, id: i64, note: &str, now: u64) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        tx.execute(
            "UPDATE prompt_queue SET note = ?2, updated_ms = ?3 WHERE id = ?1",
            params![id, note.chars().take(512).collect::<String>(), now as i64],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// Prompts of `run` delivered at or after `since` and not yet taken in
    /// by the provider, the latest delivery first.
    pub fn delivered_prompts(&self, run: &str, since: u64) -> Result<Vec<Record>, String> {
        let keys: Vec<String> = {
            let mut statement = self
                .conn
                .prepare(
                    "SELECT key FROM operations
                     WHERE namespace = ?1 AND action = 'prompt' AND state = 'delivered'
                       AND updated_ms >= ?2
                     ORDER BY updated_ms DESC LIMIT 16",
                )
                .map_err(sql)?;
            statement
                .query_map(params![format!("run:{run}"), since as i64], |row| {
                    row.get(0)
                })
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let mut records = Vec::new();
        for key in keys {
            if let Some(record) = Self::record_in(&self.conn, &key)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// Whether a prompt of `run` admitted (or retried) at or after `since` is
    /// still being delivered.
    pub fn prompt_dispatching(&self, run: &str, since: u64) -> Result<bool, String> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM operations
                   WHERE namespace = ?1 AND action = 'prompt' AND state = ?2 AND updated_ms >= ?3)",
                params![format!("run:{run}"), DISPATCHING, since as i64],
                |row| row.get(0),
            )
            .map_err(sql)
    }

    /// What followed a delivered interrupt key (`provider_stopped`,
    /// `turn_end_observed`, `completed_before_interrupt`, `provider_exited`).
    /// False when the record is no longer `interrupt_key_delivered`.
    pub fn confirm_interrupt(
        &mut self,
        record: &Record,
        stage: &str,
        evidence: &Value,
        now: u64,
    ) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let seq = Self::next_seq(&tx)?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = ?3, updated_ms = ?4, store_seq = ?5
                 WHERE id = ?1 AND ticket = ?2 AND state = 'interrupt_key_delivered'",
                params![record.op, record.ticket, stage, now as i64, seq],
            )
            .map_err(sql)?;
        if changed == 1 {
            Self::append(&tx, record.op, stage, "observation", Some(evidence), now)?;
        }
        tx.commit().map_err(sql)?;
        Ok(changed == 1)
    }

    /// A run's approval and question requests nobody has answered yet.
    pub fn open_requests(&self, run: &str) -> Result<i64, String> {
        if !Self::inbox_table_in(&self.conn)? {
            return Ok(0);
        }
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM inbox_events
                 WHERE run = ?1 AND resolved_ms IS NULL
                   AND kind IN ('approval_requested', 'question_asked')",
                [run],
                |row| row.get(0),
            )
            .map_err(sql)
    }

    /// Records that the provider took a delivered prompt in as a turn of
    /// its own. False when the record is no longer `delivered`.
    pub fn accept_prompt(
        &mut self,
        record: &Record,
        source: &str,
        evidence: &Value,
        now: u64,
    ) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let seq = Self::next_seq(&tx)?;
        let changed = tx
            .execute(
                "UPDATE operations SET state = 'native_accepted', updated_ms = ?3, store_seq = ?4
                 WHERE id = ?1 AND ticket = ?2 AND state = 'delivered'",
                params![record.op, record.ticket, now as i64, seq],
            )
            .map_err(sql)?;
        if changed == 1 {
            Self::append(
                &tx,
                record.op,
                "native_accepted",
                source,
                Some(evidence),
                now,
            )?;
        }
        tx.commit().map_err(sql)?;
        Ok(changed == 1)
    }

    /// Resolves the run's open request events from `source` whose native
    /// request is not in `present`.
    pub fn resolve_absent(
        &mut self,
        run: &str,
        source: &str,
        present: &[String],
        before: u64,
        resolution: &str,
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let open: Vec<(i64, Option<String>)> = {
            let mut statement = tx
                .prepare(
                    "SELECT id, native_ref FROM inbox_events
                     WHERE run = ?1 AND source = ?2 AND resolved_ms IS NULL AND observed_ms < ?3
                       AND kind IN ('approval_requested', 'question_asked')",
                )
                .map_err(sql)?;
            statement
                .query_map(params![run, source, before as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(sql)?
                .collect::<Result<_, _>>()
                .map_err(sql)?
        };
        let mut changed = 0;
        for (id, native) in open {
            if native.is_some_and(|native| present.contains(&native)) {
                continue;
            }
            changed += tx
                .execute(
                    "UPDATE inbox_events SET resolved_ms = ?2, resolution = ?3 WHERE id = ?1",
                    params![id, now as i64, resolution],
                )
                .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(changed)
    }

    /// Resolves a run's open attention events of the given kinds.
    pub fn resolve_run(
        &mut self,
        run: &str,
        kinds: &[&str],
        resolution: &str,
        now: u64,
    ) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let mut changed = 0;
        for kind in kinds {
            changed += tx
                .execute(
                    "UPDATE inbox_events SET resolved_ms = ?3, resolution = ?4
                     WHERE run = ?1 AND kind = ?2 AND resolved_ms IS NULL",
                    params![run, kind, now as i64, resolution],
                )
                .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(changed)
    }

    /// Records the secret a provider started with for `run`.
    pub fn put_secret(
        &mut self,
        run: &str,
        provider: &str,
        secret: &str,
        now: u64,
    ) -> Result<(), String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        tx.execute(
            "INSERT INTO provider_secrets VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (run) DO UPDATE SET provider = ?2, secret = ?3, created_ms = ?4",
            params![run, provider, secret, now as i64],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    }

    /// The secret `run`'s provider started with, if any.
    pub fn secret(&self, run: &str, provider: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT secret FROM provider_secrets WHERE run = ?1 AND provider = ?2",
                params![run, provider],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)
    }

    /// Forgets secrets of runs that are no longer live, after a grace for a
    /// run registering meanwhile, and every secret past the retention.
    pub fn prune_secrets(&mut self, live: &HashSet<String>, now: u64) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let rows = {
            let mut statement = tx
                .prepare("SELECT run, created_ms FROM provider_secrets")
                .map_err(sql)?;
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?
        };
        let mut removed = 0;
        for (run, created) in rows {
            let age = now.saturating_sub(created.max(0) as u64);
            if age >= SECRET_RETENTION_MS || (!live.contains(&run) && age >= SECRET_GRACE_MS) {
                removed += tx
                    .execute("DELETE FROM provider_secrets WHERE run = ?1", [&run])
                    .map_err(sql)?;
            }
        }
        tx.commit().map_err(sql)?;
        Ok(removed)
    }

    /// Runs with open attention events, for the coordinator's check of runs
    /// whose pane is gone.
    pub fn open_runs(&self) -> Result<Vec<String>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT DISTINCT run FROM inbox_events
                 WHERE resolved_ms IS NULL AND source != 'operation' AND run != ''
                   AND source NOT LIKE 'endpoint:%'",
            )
            .map_err(sql)?;
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)
    }

    /// Resolves the open events of a run that ended, observed before `before`;
    /// later events belong to a pane the caller had not seen yet.
    pub fn resolve_ended_run(&mut self, run: &str, before: u64, now: u64) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if !Self::inbox_enabled_in(&tx)? {
            return Ok(0);
        }
        let changed = tx
            .execute(
                "UPDATE inbox_events SET resolved_ms = ?3, resolution = 'run_ended'
                 WHERE run = ?1 AND resolved_ms IS NULL AND source != 'operation'
                   AND observed_ms < ?2",
                params![run, before as i64, now as i64],
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(changed)
    }

    /// Marks events read by ID; unknown IDs are reported back.
    pub fn ack_events(&mut self, ids: &[i64], now: u64) -> Result<Vec<i64>, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let mut missing = Vec::new();
        for id in ids {
            let found: Option<i64> = tx
                .query_row("SELECT id FROM inbox_events WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(sql)?;
            if found.is_none() {
                missing.push(*id);
                continue;
            }
            tx.execute(
                "UPDATE inbox_events SET acked_ms = ?2 WHERE id = ?1 AND acked_ms IS NULL",
                params![id, now as i64],
            )
            .map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(missing)
    }

    /// Marks exactly one UI-presented incident read. Re-armed rows reuse an
    /// ID with a new sequence and therefore cannot be acknowledged by an old
    /// target. This does not resolve or approve provider state.
    pub fn ack_inbox_target(&mut self, target: &InboxTarget, now: u64) -> Result<(), String> {
        target.validate()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        if !Self::inbox_table_in(&tx)? {
            return Err("store_replaced: the operation store is missing or replaced".into());
        }
        let instance: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'instance'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if instance != target.instance {
            return Err("store_replaced: the operation store identity changed".into());
        }
        if !Self::inbox_enabled_in(&tx)? {
            return Err("inbox_off: the inbox is off".into());
        }
        let matched: Option<i64> = tx
            .query_row(
                "UPDATE inbox_events SET acked_ms = COALESCE(acked_ms, ?6)
                 WHERE id = ?1 AND store_seq = ?2 AND source = ?3 AND pane = ?4 AND run = ?5
                 RETURNING id",
                params![
                    target.id,
                    target.seq,
                    &target.source,
                    &target.pane,
                    &target.run,
                    now as i64
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        if matched.is_none() {
            return Err("identity_mismatch: inbox incident changed or disappeared".into());
        }
        tx.commit().map_err(sql)
    }

    /// Marks a run's events read, but only those the person can have seen:
    /// up to a sequence a client displayed, or recorded before the moment a
    /// command read the agent. Unknown outcomes are read one by one.
    pub fn ack_run(&mut self, run: &str, through: Through, now: u64) -> Result<usize, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let (seq, before) = match through {
            Through::Seq(seq) => (seq, i64::MAX),
            Through::Before(at) => (i64::MAX, at as i64),
        };
        let changed = tx
            .execute(
                "UPDATE inbox_events SET acked_ms = ?4
                 WHERE run = ?1 AND source != 'operation' AND acked_ms IS NULL
                   AND store_seq <= ?2 AND observed_ms <= ?3",
                params![run, seq, before, now as i64],
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(changed)
    }

    /// The events a client lists as unseen, counted the same way.
    pub fn inbox_unseen_count(&self) -> Result<i64, String> {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM inbox_events
                 WHERE acked_ms IS NULL AND resolved_ms IS NULL
                   AND store_seq > (SELECT value FROM meta WHERE name = 'inbox_fence')",
                [],
                |row| row.get(0),
            )
            .map_err(sql)
    }

    /// Marks everything up to `through` (default: now) read; events written
    /// later stay unread.
    pub fn read_all(&mut self, through: Option<i64>) -> Result<i64, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let latest: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'store_seq'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        let through = through.unwrap_or(latest).min(latest);
        tx.execute(
            "UPDATE meta SET value = MAX(value, ?1) WHERE name = 'inbox_fence'",
            [through],
        )
        .map_err(sql)?;
        let fence: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(fence)
    }

    /// Advances the read-all fence only when this is still the exact store
    /// instance whose events a UI displayed.
    pub fn read_all_in_instance(&mut self, instance: i64, through: i64) -> Result<i64, String> {
        if instance <= 0 || through < 0 {
            return Err(
                "invalid_argument: inbox fence must be nonnegative and instance positive".into(),
            );
        }
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        Self::check_reader_in(&tx)?;
        let current: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'instance'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if current != instance {
            return Err("store_replaced: the operation store identity changed".into());
        }
        if !Self::inbox_enabled_in(&tx)? {
            return Err("inbox_off: the inbox is off".into());
        }
        let latest: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'store_seq'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.execute(
            "UPDATE meta SET value = MAX(value, ?1) WHERE name = 'inbox_fence'",
            [through.min(latest)],
        )
        .map_err(sql)?;
        let fence: i64 = tx
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(fence)
    }

    /// Events newest last; unread and unresolved ones only unless `all`.
    pub fn inbox(&self, all: bool, limit: usize) -> Result<Value, String> {
        let fence: i64 = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
            .unwrap_or(0);
        let dropped: i64 = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_dropped'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?
            .unwrap_or(0);
        let mut statement = self
            .conn
            .prepare(
                "SELECT id, store_seq, source, provider, pane, run, revision, kind, native_ref, summary,
                        observed_ms, acked_ms, resolved_ms, resolution
                 FROM (SELECT * FROM inbox_events
                       WHERE ?1 OR (acked_ms IS NULL AND resolved_ms IS NULL AND store_seq > ?2)
                       ORDER BY store_seq DESC LIMIT ?3)
                 ORDER BY store_seq",
            )
            .map_err(sql)?;
        let events = statement
            .query_map(params![all, fence, limit as i64], |row| {
                let summary: Option<String> = row.get(9)?;
                let seq: i64 = row.get(1)?;
                let acked: Option<i64> = row.get(11)?;
                let resolved: Option<i64> = row.get(12)?;
                Ok(json!({
                    "id": row.get::<_, i64>(0)?,
                    "seq": seq,
                    "source": row.get::<_, String>(2)?,
                    "provider": row.get::<_, String>(3)?,
                    "pane": row.get::<_, String>(4)?,
                    "run": row.get::<_, String>(5)?,
                    "revision": row.get::<_, Option<i64>>(6)?,
                    "kind": row.get::<_, String>(7)?,
                    "native_ref": row.get::<_, Option<String>>(8)?,
                    "summary": summary.and_then(|text| serde_json::from_str::<Value>(&text).ok()),
                    "observed_ms": row.get::<_, i64>(10)?,
                    "read": acked.is_some() || seq <= fence,
                    "resolved_ms": resolved,
                    "resolution": row.get::<_, Option<String>>(13)?,
                }))
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        Ok(json!({"events": events, "fence": fence, "dropped": dropped}))
    }

    pub fn status(&self) -> Result<Value, String> {
        let pragma = |name: &str| -> Result<Value, String> {
            self.conn
                .query_row(&format!("PRAGMA {name}"), [], |row| {
                    row.get::<_, rusqlite::types::Value>(0)
                })
                .map(|value| match value {
                    rusqlite::types::Value::Integer(n) => json!(n),
                    rusqlite::types::Value::Text(text) => json!(text),
                    _ => Value::Null,
                })
                .map_err(sql)
        };
        let mut statement = self
            .conn
            .prepare("SELECT state, COUNT(*) FROM operations GROUP BY state")
            .map_err(sql)?;
        let counts = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, json!(row.get::<_, i64>(1)?)))
            })
            .map_err(sql)?
            .collect::<Result<serde_json::Map<_, _>, _>>()
            .map_err(sql)?;
        let version = Self::user_version(&self.conn)?;
        let (minimum, features) = if version >= SCHEMA_VERSION {
            let minimum: Option<i64> = self
                .conn
                .query_row(
                    "SELECT value FROM meta WHERE name = 'min_reader'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql)?;
            let mut statement = self
                .conn
                .prepare("SELECT name FROM schema_features ORDER BY name")
                .map_err(sql)?;
            let features = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            (minimum, features)
        } else {
            (None, Vec::new())
        };
        let backup = backup_path(&self.path);
        let backup = fs::symlink_metadata(&backup).ok().map(|metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_millis() as u64);
            json!({"path": backup, "modified_ms": modified, "kept_ms": BACKUP_KEEP_MS})
        });
        Ok(json!({
            "path": self.path,
            "sqlite_version": rusqlite::version(),
            "schema_version": version,
            "min_reader": minimum,
            "reader_generation": READER_GENERATION,
            "features": features,
            "live_bytes": live_bytes(&self.conn)?,
            "backup": backup,
            "journal_mode": pragma("journal_mode")?,
            "synchronous": pragma("synchronous")?,
            "fullfsync": pragma("fullfsync")?,
            "durability": "commit synced with fsync; F_FULLFSYNC off because run and boot namespaces end with the OS",
            "lease_ms": LEASE_MS,
            "retention_ms": RETENTION_MS,
            "capacity": CAPACITY,
            "counts": counts,
            "instance": self.instance()?,
        }))
    }

    // ── Phase 1A: turn_audits CRUD ───────────────────────────────────────────

    pub fn record_turn_audit(&mut self, record: &TurnAuditRecord) -> Result<i64, String> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let claim_val: Option<i64> = record.claim_verified.map(i64::from);
        tx.execute(
            "INSERT INTO turn_audits
             (pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict, risk_score,
              claim_verified, findings_json, hunks_json, created_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                record.pane_id,
                record.run_id,
                record.checkpoint_id,
                record.prev_checkpoint_id,
                record.verdict,
                record.risk_score,
                claim_val,
                record.findings_json,
                record.hunks_json,
                record.created_ms as i64,
            ],
        )
        .map_err(sql)?;
        let id = tx.last_insert_rowid();
        // Keep bounded history (newest 500 audits per server store).
        tx.execute(
            "DELETE FROM turn_audits WHERE id NOT IN (
                 SELECT id FROM turn_audits ORDER BY id DESC LIMIT 500
             )",
            [],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)?;
        Ok(id)
    }

    pub fn turn_audit_by_id(&self, id: i64) -> Result<Option<TurnAuditRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                        risk_score, claim_verified, findings_json, hunks_json, created_ms
                 FROM turn_audits WHERE id = ?1",
                params![id],
                row_to_turn_audit,
            )
            .optional()
            .map_err(sql)
    }

    pub fn latest_turn_audit(
        &self,
        run_id: Option<&str>,
        pane_id: Option<&str>,
    ) -> Result<Option<TurnAuditRecord>, String> {
        if let Some(run) = run_id.filter(|s| !s.is_empty())
            && let Some(found) = self
                .conn
                .query_row(
                    "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                            risk_score, claim_verified, findings_json, hunks_json, created_ms
                     FROM turn_audits WHERE run_id = ?1
                     ORDER BY created_ms DESC, id DESC LIMIT 1",
                    params![run],
                    row_to_turn_audit,
                )
                .optional()
                .map_err(sql)?
        {
            return Ok(Some(found));
        }
        if let Some(pane) = pane_id.filter(|s| !s.is_empty()) {
            return self
                .conn
                .query_row(
                    "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                            risk_score, claim_verified, findings_json, hunks_json, created_ms
                     FROM turn_audits WHERE pane_id = ?1
                     ORDER BY created_ms DESC, id DESC LIMIT 1",
                    params![pane],
                    row_to_turn_audit,
                )
                .optional()
                .map_err(sql);
        }
        Ok(None)
    }

    pub fn list_turn_audits(
        &self,
        run_id: Option<&str>,
        pane_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TurnAuditRecord>, String> {
        let cap = limit.clamp(1, 200) as i64;
        if let Some(run) = run_id.filter(|s| !s.is_empty()) {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                            risk_score, claim_verified, findings_json, hunks_json, created_ms
                     FROM turn_audits WHERE run_id = ?1
                     ORDER BY created_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(params![run, cap], row_to_turn_audit)
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            return Ok(rows);
        }
        if let Some(pane) = pane_id.filter(|s| !s.is_empty()) {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                            risk_score, claim_verified, findings_json, hunks_json, created_ms
                     FROM turn_audits WHERE pane_id = ?1
                     ORDER BY created_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(params![pane, cap], row_to_turn_audit)
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            return Ok(rows);
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, pane_id, run_id, checkpoint_id, prev_checkpoint_id, verdict,
                        risk_score, claim_verified, findings_json, hunks_json, created_ms
                 FROM turn_audits
                 ORDER BY created_ms DESC, id DESC LIMIT ?1",
            )
            .map_err(sql)?;
        stmt.query_map(params![cap], row_to_turn_audit)
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)
    }

    // ── Phase 1B: collision_snapshots CRUD ───────────────────────────────────

    pub fn upsert_collision_snapshot(
        &mut self,
        record: &CollisionSnapshotRecord,
    ) -> Result<(), String> {
        let (a, b) = canonical_pair(&record.agent_a, &record.agent_b);
        self.conn
            .execute(
                "INSERT INTO collision_snapshots
                 (repo_key, agent_a, agent_b, severity, files_json, details_json, last_warned_ms, computed_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(repo_key, agent_a, agent_b) DO UPDATE SET
                   severity = excluded.severity,
                   files_json = excluded.files_json,
                   details_json = excluded.details_json,
                   last_warned_ms = COALESCE(excluded.last_warned_ms, collision_snapshots.last_warned_ms),
                   computed_ms = excluded.computed_ms",
                params![
                    record.repo_key,
                    a,
                    b,
                    record.severity,
                    record.files_json,
                    record.details_json,
                    record.last_warned_ms.map(|v| v as i64),
                    record.computed_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn list_collision_snapshots(
        &self,
        repo_key: Option<&str>,
    ) -> Result<Vec<CollisionSnapshotRecord>, String> {
        if let Some(repo) = repo_key.filter(|s| !s.is_empty()) {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT repo_key, agent_a, agent_b, severity, files_json, details_json,
                            last_warned_ms, computed_ms
                     FROM collision_snapshots WHERE repo_key = ?1
                     ORDER BY computed_ms DESC, agent_a ASC, agent_b ASC",
                )
                .map_err(sql)?;
            return stmt
                .query_map(params![repo], row_to_collision)
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql);
        }
        let mut stmt = self
            .conn
            .prepare(
                "SELECT repo_key, agent_a, agent_b, severity, files_json, details_json,
                        last_warned_ms, computed_ms
                 FROM collision_snapshots
                 ORDER BY computed_ms DESC, repo_key ASC, agent_a ASC, agent_b ASC",
            )
            .map_err(sql)?;
        stmt.query_map([], row_to_collision)
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)
    }

    pub fn mark_collision_warned(
        &mut self,
        repo_key: &str,
        agent_a: &str,
        agent_b: &str,
        now_ms: u64,
    ) -> Result<(), String> {
        let (a, b) = canonical_pair(agent_a, agent_b);
        self.conn
            .execute(
                "UPDATE collision_snapshots SET last_warned_ms = ?1
                 WHERE repo_key = ?2 AND agent_a = ?3 AND agent_b = ?4",
                params![now_ms as i64, repo_key, a, b],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn prune_collisions_for_repo(
        &mut self,
        repo_key: &str,
        keep_pairs: &[(String, String)],
    ) -> Result<(), String> {
        let existing = self.list_collision_snapshots(Some(repo_key))?;
        let keep: HashSet<(String, String)> = keep_pairs
            .iter()
            .map(|(a, b)| {
                let (ca, cb) = canonical_pair(a, b);
                (ca.to_owned(), cb.to_owned())
            })
            .collect();
        for row in existing {
            if !keep.contains(&(row.agent_a.clone(), row.agent_b.clone())) {
                self.conn
                    .execute(
                        "DELETE FROM collision_snapshots
                         WHERE repo_key = ?1 AND agent_a = ?2 AND agent_b = ?3",
                        params![repo_key, row.agent_a, row.agent_b],
                    )
                    .map_err(sql)?;
            }
        }
        Ok(())
    }

    // ── Phase 1C: circuit_breakers & cache_warmth CRUD ───────────────────────

    pub fn get_circuit_breaker(
        &self,
        run_id: &str,
    ) -> Result<Option<CircuitBreakerRecord>, String> {
        self.conn
            .query_row(
                "SELECT run_id, pane_id, recent_trees_json, last_error_hash, same_error_streak,
                        no_progress_streak, tripped_reason, tripped_at_ms, bypass_until_turn, updated_ms
                 FROM circuit_breakers WHERE run_id = ?1",
                params![run_id],
                row_to_circuit_breaker,
            )
            .optional()
            .map_err(sql)
    }

    pub fn upsert_circuit_breaker(&mut self, record: &CircuitBreakerRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO circuit_breakers
                 (run_id, pane_id, recent_trees_json, last_error_hash, same_error_streak,
                  no_progress_streak, tripped_reason, tripped_at_ms, bypass_until_turn, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(run_id) DO UPDATE SET
                   pane_id = excluded.pane_id,
                   recent_trees_json = excluded.recent_trees_json,
                   last_error_hash = excluded.last_error_hash,
                   same_error_streak = excluded.same_error_streak,
                   no_progress_streak = excluded.no_progress_streak,
                   tripped_reason = excluded.tripped_reason,
                   tripped_at_ms = excluded.tripped_at_ms,
                   bypass_until_turn = excluded.bypass_until_turn,
                   updated_ms = excluded.updated_ms",
                params![
                    record.run_id,
                    record.pane_id,
                    record.recent_trees_json,
                    record.last_error_hash,
                    record.same_error_streak as i64,
                    record.no_progress_streak as i64,
                    record.tripped_reason,
                    record.tripped_at_ms.map(|v| v as i64),
                    record.bypass_until_turn as i64,
                    record.updated_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn list_circuit_breakers(&self) -> Result<Vec<CircuitBreakerRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT run_id, pane_id, recent_trees_json, last_error_hash, same_error_streak,
                        no_progress_streak, tripped_reason, tripped_at_ms, bypass_until_turn, updated_ms
                 FROM circuit_breakers ORDER BY updated_ms DESC LIMIT 200",
            )
            .map_err(sql)?;
        stmt.query_map([], row_to_circuit_breaker)
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)
    }

    pub fn get_cache_warmth(&self, run_id: &str) -> Result<Option<CacheWarmthRecord>, String> {
        self.conn
            .query_row(
                "SELECT run_id, pane_id, provider, ttl_secs, last_turn_at_ms, est_context_tokens, updated_ms
                 FROM cache_warmth WHERE run_id = ?1",
                params![run_id],
                row_to_cache_warmth,
            )
            .optional()
            .map_err(sql)
    }

    pub fn upsert_cache_warmth(&mut self, record: &CacheWarmthRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO cache_warmth
                 (run_id, pane_id, provider, ttl_secs, last_turn_at_ms, est_context_tokens, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(run_id) DO UPDATE SET
                   pane_id = excluded.pane_id,
                   provider = excluded.provider,
                   ttl_secs = excluded.ttl_secs,
                   last_turn_at_ms = excluded.last_turn_at_ms,
                   est_context_tokens = excluded.est_context_tokens,
                   updated_ms = excluded.updated_ms",
                params![
                    record.run_id,
                    record.pane_id,
                    record.provider,
                    record.ttl_secs as i64,
                    record.last_turn_at_ms as i64,
                    record.est_context_tokens as i64,
                    record.updated_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn list_cache_warmth(&self) -> Result<Vec<CacheWarmthRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT run_id, pane_id, provider, ttl_secs, last_turn_at_ms, est_context_tokens, updated_ms
                 FROM cache_warmth ORDER BY updated_ms DESC LIMIT 200",
            )
            .map_err(sql)?;
        stmt.query_map([], row_to_cache_warmth)
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)
    }

    // -------------------------------------------------------------------------
    // Phase 2B: Attention Shield (`focus_shield` & `focus_held_events`)
    // -------------------------------------------------------------------------

    pub fn get_focus_shield(&self) -> Result<FocusShieldRecord, String> {
        self.conn
            .query_row(
                "SELECT active, started_ms, until_ms, reason, updated_ms
                 FROM focus_shield WHERE id = 1",
                [],
                row_to_focus_shield,
            )
            .optional()
            .map_err(sql)
            .map(|opt| opt.unwrap_or_default())
    }

    pub fn set_focus_shield(&mut self, record: &FocusShieldRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO focus_shield (id, active, started_ms, until_ms, reason, updated_ms)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                   active = excluded.active,
                   started_ms = excluded.started_ms,
                   until_ms = excluded.until_ms,
                   reason = excluded.reason,
                   updated_ms = excluded.updated_ms",
                params![
                    i64::from(record.active),
                    record.started_ms.map(|v| v as i64),
                    record.until_ms.map(|v| v as i64),
                    record.reason,
                    record.updated_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn record_focus_held_event(
        &mut self,
        pane_id: &str,
        run_id: &str,
        kind: &str,
        summary_json: Option<&str>,
        created_ms: u64,
    ) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO focus_held_events (pane_id, run_id, kind, summary_json, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![pane_id, run_id, kind, summary_json, created_ms as i64],
            )
            .map_err(sql)?;
        let id = self.conn.last_insert_rowid();
        let _ = self.conn.execute(
            "DELETE FROM focus_held_events WHERE id NOT IN (
               SELECT id FROM focus_held_events ORDER BY id DESC LIMIT 500
             )",
            [],
        );
        Ok(id)
    }

    pub fn list_focus_held_events(
        &self,
        since_ms: Option<u64>,
        limit: usize,
    ) -> Result<Vec<FocusHeldEventRecord>, String> {
        let cap = limit.clamp(1, 500) as i64;
        if let Some(since) = since_ms {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, pane_id, run_id, kind, summary_json, created_ms
                     FROM focus_held_events WHERE created_ms >= ?1
                     ORDER BY created_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(sql)?;
            stmt.query_map(params![since as i64, cap], row_to_focus_held_event)
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, pane_id, run_id, kind, summary_json, created_ms
                     FROM focus_held_events
                     ORDER BY created_ms DESC, id DESC LIMIT ?1",
                )
                .map_err(sql)?;
            stmt.query_map(params![cap], row_to_focus_held_event)
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)
        }
    }

    pub fn count_focus_held_events(&self, since_ms: Option<u64>) -> Result<u64, String> {
        let count: i64 = if let Some(since) = since_ms {
            self.conn
                .query_row(
                    "SELECT COUNT(*) FROM focus_held_events WHERE created_ms >= ?1",
                    params![since as i64],
                    |row| row.get(0),
                )
                .map_err(sql)?
        } else {
            self.conn
                .query_row("SELECT COUNT(*) FROM focus_held_events", [], |row| {
                    row.get(0)
                })
                .map_err(sql)?
        };
        Ok(count.max(0) as u64)
    }

    #[cfg(test)]
    pub fn clear_focus_held_events(&mut self) -> Result<usize, String> {
        self.conn
            .execute("DELETE FROM focus_held_events", [])
            .map_err(sql)
    }

    // ------------------------------------------------------------------
    // Phase 3A: permission_policies & permission_audit_log
    // ------------------------------------------------------------------

    pub fn upsert_permission_policy(&mut self, rec: &PermissionPolicyRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO permission_policies
                 (id, scope, match_json, max_risk, action, enabled, source, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   scope = excluded.scope,
                   match_json = excluded.match_json,
                   max_risk = excluded.max_risk,
                   action = excluded.action,
                   enabled = excluded.enabled,
                   source = excluded.source,
                   updated_ms = excluded.updated_ms",
                params![
                    rec.id,
                    rec.scope,
                    rec.match_json,
                    rec.max_risk,
                    rec.action,
                    i64::from(rec.enabled),
                    rec.source,
                    rec.created_ms as i64,
                    rec.updated_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn list_permission_policies(&self) -> Result<Vec<PermissionPolicyRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, scope, match_json, max_risk, action, enabled, source, created_ms, updated_ms
                 FROM permission_policies ORDER BY created_ms ASC, id ASC",
            )
            .map_err(sql)?;
        let rows = stmt.query_map([], row_to_permission_policy).map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql)?);
        }
        Ok(out)
    }

    pub fn remove_permission_policy(&mut self, id: &str) -> Result<bool, String> {
        let n = self
            .conn
            .execute("DELETE FROM permission_policies WHERE id = ?1", params![id])
            .map_err(sql)?;
        Ok(n > 0)
    }

    pub fn set_permission_policy_enabled(
        &mut self,
        id: &str,
        enabled: bool,
        now_ms: u64,
    ) -> Result<bool, String> {
        let n = self
            .conn
            .execute(
                "UPDATE permission_policies SET enabled = ?2, updated_ms = ?3 WHERE id = ?1",
                params![id, i64::from(enabled), now_ms as i64],
            )
            .map_err(sql)?;
        Ok(n > 0)
    }

    pub fn record_permission_audit(&mut self, rec: &PermissionAuditRecord) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO permission_audit_log
                 (run_id, pane_id, rule_id, provider, command, risk_tier, decision,
                  prompt_digest, screen_excerpt, revoked_ms, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    rec.run_id,
                    rec.pane_id,
                    rec.rule_id,
                    rec.provider,
                    rec.command,
                    rec.risk_tier,
                    rec.decision,
                    rec.prompt_digest,
                    rec.screen_excerpt,
                    rec.revoked_ms.map(|v| v as i64),
                    rec.created_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_permission_audit_log(
        &self,
        run_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PermissionAuditRecord>, String> {
        let cap = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if let Some(run) = run_id {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, run_id, pane_id, rule_id, provider, command, risk_tier, decision,
                            prompt_digest, screen_excerpt, revoked_ms, created_ms
                     FROM permission_audit_log
                     WHERE run_id = ?1
                     ORDER BY created_ms DESC, id DESC LIMIT ?2",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(params![run, cap], row_to_permission_audit)
                .map_err(sql)?;
            for row in rows {
                out.push(row.map_err(sql)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT id, run_id, pane_id, rule_id, provider, command, risk_tier, decision,
                            prompt_digest, screen_excerpt, revoked_ms, created_ms
                     FROM permission_audit_log
                     ORDER BY created_ms DESC, id DESC LIMIT ?1",
                )
                .map_err(sql)?;
            let rows = stmt
                .query_map(params![cap], row_to_permission_audit)
                .map_err(sql)?;
            for row in rows {
                out.push(row.map_err(sql)?);
            }
        }
        Ok(out)
    }

    pub fn revoke_permission_rule_audit(
        &mut self,
        rule_id: &str,
        now_ms: u64,
    ) -> Result<usize, String> {
        self.conn
            .execute(
                "UPDATE permission_audit_log SET revoked_ms = ?2
                 WHERE rule_id = ?1 AND revoked_ms IS NULL",
                params![rule_id, now_ms as i64],
            )
            .map_err(sql)
    }

    // ------------------------------------------------------------------
    // Phase 3B: arenas & arena_racers
    // ------------------------------------------------------------------

    pub fn upsert_arena(&mut self, rec: &ArenaRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO arenas
                 (id, repo_key, base_commit, base_tree_oid, prompt, verify_cmd, status,
                  winner_racer, created_ms, updated_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                   base_tree_oid = excluded.base_tree_oid,
                   verify_cmd = excluded.verify_cmd,
                   status = excluded.status,
                   winner_racer = excluded.winner_racer,
                   updated_ms = excluded.updated_ms",
                params![
                    rec.id,
                    rec.repo_key,
                    rec.base_commit,
                    rec.base_tree_oid,
                    rec.prompt,
                    rec.verify_cmd,
                    rec.status,
                    rec.winner_racer,
                    rec.created_ms as i64,
                    rec.updated_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn get_arena(&self, id: &str) -> Result<Option<ArenaRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, repo_key, base_commit, base_tree_oid, prompt, verify_cmd, status,
                        winner_racer, created_ms, updated_ms
                 FROM arenas WHERE id = ?1",
                params![id],
                row_to_arena,
            )
            .optional()
            .map_err(sql)
    }

    pub fn list_arenas(&self, limit: usize) -> Result<Vec<ArenaRecord>, String> {
        let cap = limit.clamp(1, 100) as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, repo_key, base_commit, base_tree_oid, prompt, verify_cmd, status,
                        winner_racer, created_ms, updated_ms
                 FROM arenas ORDER BY created_ms DESC LIMIT ?1",
            )
            .map_err(sql)?;
        let rows = stmt.query_map(params![cap], row_to_arena).map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql)?);
        }
        Ok(out)
    }

    pub fn upsert_arena_racer(&mut self, rec: &ArenaRacerRecord) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO arena_racers
                 (arena_id, racer_name, provider, model, worktree_id, pane_id, run_id, status,
                  elapsed_ms, verify_exit_code, audit_verdict, files_changed, insertions, deletions)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 ON CONFLICT(arena_id, racer_name) DO UPDATE SET
                   model = excluded.model,
                   worktree_id = excluded.worktree_id,
                   pane_id = excluded.pane_id,
                   run_id = excluded.run_id,
                   status = excluded.status,
                   elapsed_ms = excluded.elapsed_ms,
                   verify_exit_code = excluded.verify_exit_code,
                   audit_verdict = excluded.audit_verdict,
                   files_changed = excluded.files_changed,
                   insertions = excluded.insertions,
                   deletions = excluded.deletions",
                params![
                    rec.arena_id,
                    rec.racer_name,
                    rec.provider,
                    rec.model,
                    rec.worktree_id,
                    rec.pane_id,
                    rec.run_id,
                    rec.status,
                    rec.elapsed_ms.map(|v| v as i64),
                    rec.verify_exit_code,
                    rec.audit_verdict,
                    rec.files_changed,
                    rec.insertions,
                    rec.deletions,
                ],
            )
            .map_err(sql)?;
        Ok(())
    }

    pub fn list_arena_racers(&self, arena_id: &str) -> Result<Vec<ArenaRacerRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT arena_id, racer_name, provider, model, worktree_id, pane_id, run_id,
                        status, elapsed_ms, verify_exit_code, audit_verdict,
                        files_changed, insertions, deletions
                 FROM arena_racers WHERE arena_id = ?1 ORDER BY racer_name ASC",
            )
            .map_err(sql)?;
        let rows = stmt
            .query_map(params![arena_id], row_to_arena_racer)
            .map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql)?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------
    // Phase 3B: dvr_turns (Time-Travel DVR with pin protection)
    // ------------------------------------------------------------------

    pub fn upsert_dvr_turn(&mut self, rec: &DvrTurnRecord) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO dvr_turns
                 (run_id, pane_id, turn_seq, provider, prompt_preview, checkpoint_id, tree_oid,
                  audit_verdict, files_changed, terminal_excerpt, pinned, pin_note, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(run_id, turn_seq) DO UPDATE SET
                   pane_id = excluded.pane_id,
                   prompt_preview = COALESCE(excluded.prompt_preview, dvr_turns.prompt_preview),
                   checkpoint_id = excluded.checkpoint_id,
                   tree_oid = excluded.tree_oid,
                   audit_verdict = COALESCE(excluded.audit_verdict, dvr_turns.audit_verdict),
                   files_changed = excluded.files_changed,
                   terminal_excerpt = COALESCE(excluded.terminal_excerpt, dvr_turns.terminal_excerpt)",
                params![
                    rec.run_id,
                    rec.pane_id,
                    rec.turn_seq as i64,
                    rec.provider,
                    rec.prompt_preview,
                    rec.checkpoint_id,
                    rec.tree_oid,
                    rec.audit_verdict,
                    rec.files_changed as i64,
                    rec.terminal_excerpt,
                    i64::from(rec.pinned),
                    rec.pin_note,
                    rec.created_ms as i64,
                ],
            )
            .map_err(sql)?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn list_dvr_turns(&self, run_id: &str, limit: usize) -> Result<Vec<DvrTurnRecord>, String> {
        let cap = limit.clamp(1, 500) as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, run_id, pane_id, turn_seq, provider, prompt_preview, checkpoint_id,
                        tree_oid, audit_verdict, files_changed, terminal_excerpt, pinned,
                        pin_note, created_ms
                 FROM dvr_turns
                 WHERE run_id = ?1
                 ORDER BY turn_seq ASC LIMIT ?2",
            )
            .map_err(sql)?;
        let rows = stmt
            .query_map(params![run_id, cap], row_to_dvr_turn)
            .map_err(sql)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(sql)?);
        }
        Ok(out)
    }

    pub fn get_dvr_turn(
        &self,
        run_id: &str,
        turn_seq: u64,
    ) -> Result<Option<DvrTurnRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, run_id, pane_id, turn_seq, provider, prompt_preview, checkpoint_id,
                        tree_oid, audit_verdict, files_changed, terminal_excerpt, pinned,
                        pin_note, created_ms
                 FROM dvr_turns
                 WHERE run_id = ?1 AND turn_seq = ?2",
                params![run_id, turn_seq as i64],
                row_to_dvr_turn,
            )
            .optional()
            .map_err(sql)
    }

    pub fn set_dvr_turn_pin(
        &mut self,
        run_id: &str,
        turn_seq: u64,
        pinned: bool,
        pin_note: Option<&str>,
    ) -> Result<bool, String> {
        let n = self
            .conn
            .execute(
                "UPDATE dvr_turns SET pinned = ?3, pin_note = ?4
                 WHERE run_id = ?1 AND turn_seq = ?2",
                params![run_id, turn_seq as i64, i64::from(pinned), pin_note],
            )
            .map_err(sql)?;
        Ok(n > 0)
    }

    /// D-12: Prunes oldest unpinned DVR turns past `keep_unpinned` (default 100)
    /// while permanently preserving every `pinned = 1` turn.
    pub fn prune_unpinned_dvr_turns(
        &mut self,
        run_id: &str,
        keep_unpinned: usize,
    ) -> Result<usize, String> {
        let n = self
            .conn
            .execute(
                "DELETE FROM dvr_turns
                 WHERE run_id = ?1
                   AND pinned = 0
                   AND id NOT IN (
                     SELECT id FROM dvr_turns
                     WHERE run_id = ?1 AND pinned = 0
                     ORDER BY turn_seq DESC
                     LIMIT ?2
                   )",
                params![run_id, keep_unpinned as i64],
            )
            .map_err(sql)?;
        Ok(n)
    }

    pub fn count_dvr_turns(&self, run_id: &str) -> Result<u64, String> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM dvr_turns WHERE run_id = ?1",
                params![run_id],
                |row| row.get(0),
            )
            .map_err(sql)?;
        Ok(count.max(0) as u64)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct PermissionPolicyRecord {
    pub(crate) id: String,
    pub(crate) scope: String,
    pub(crate) match_json: String,
    pub(crate) max_risk: String,
    pub(crate) action: String,
    pub(crate) enabled: bool,
    pub(crate) source: String,
    pub(crate) created_ms: u64,
    pub(crate) updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct PermissionAuditRecord {
    pub(crate) id: i64,
    pub(crate) run_id: String,
    pub(crate) pane_id: String,
    pub(crate) rule_id: Option<String>,
    pub(crate) provider: String,
    pub(crate) command: String,
    pub(crate) risk_tier: String,
    pub(crate) decision: String,
    pub(crate) prompt_digest: String,
    pub(crate) screen_excerpt: Option<String>,
    pub(crate) revoked_ms: Option<u64>,
    pub(crate) created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct ArenaRecord {
    pub(crate) id: String,
    pub(crate) repo_key: String,
    pub(crate) base_commit: String,
    pub(crate) base_tree_oid: Option<String>,
    pub(crate) prompt: String,
    pub(crate) verify_cmd: Option<String>,
    pub(crate) status: String,
    pub(crate) winner_racer: Option<String>,
    pub(crate) created_ms: u64,
    pub(crate) updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct ArenaRacerRecord {
    pub(crate) arena_id: String,
    pub(crate) racer_name: String,
    pub(crate) provider: String,
    pub(crate) model: Option<String>,
    pub(crate) worktree_id: String,
    pub(crate) pane_id: String,
    pub(crate) run_id: String,
    pub(crate) status: String,
    pub(crate) elapsed_ms: Option<u64>,
    pub(crate) verify_exit_code: Option<i64>,
    pub(crate) audit_verdict: Option<String>,
    pub(crate) files_changed: Option<i64>,
    pub(crate) insertions: Option<i64>,
    pub(crate) deletions: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct DvrTurnRecord {
    pub(crate) id: i64,
    pub(crate) run_id: String,
    pub(crate) pane_id: String,
    pub(crate) turn_seq: u64,
    pub(crate) provider: String,
    pub(crate) prompt_preview: Option<String>,
    pub(crate) checkpoint_id: String,
    pub(crate) tree_oid: String,
    pub(crate) audit_verdict: Option<String>,
    pub(crate) files_changed: u64,
    pub(crate) terminal_excerpt: Option<String>,
    pub(crate) pinned: bool,
    pub(crate) pin_note: Option<String>,
    pub(crate) created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct TurnAuditRecord {
    pub(crate) id: i64,
    pub(crate) pane_id: String,
    pub(crate) run_id: String,
    pub(crate) checkpoint_id: Option<String>,
    pub(crate) prev_checkpoint_id: Option<String>,
    pub(crate) verdict: String,
    pub(crate) risk_score: i64,
    pub(crate) claim_verified: Option<bool>,
    pub(crate) findings_json: String,
    pub(crate) hunks_json: String,
    pub(crate) created_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct CollisionSnapshotRecord {
    pub(crate) repo_key: String,
    pub(crate) agent_a: String,
    pub(crate) agent_b: String,
    pub(crate) severity: String,
    pub(crate) files_json: String,
    pub(crate) details_json: String,
    pub(crate) last_warned_ms: Option<u64>,
    pub(crate) computed_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct CircuitBreakerRecord {
    pub(crate) run_id: String,
    pub(crate) pane_id: String,
    pub(crate) recent_trees_json: String,
    pub(crate) last_error_hash: Option<String>,
    pub(crate) same_error_streak: u64,
    pub(crate) no_progress_streak: u64,
    pub(crate) tripped_reason: Option<String>,
    pub(crate) tripped_at_ms: Option<u64>,
    pub(crate) bypass_until_turn: u64,
    pub(crate) updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct CacheWarmthRecord {
    pub(crate) run_id: String,
    pub(crate) pane_id: String,
    pub(crate) provider: String,
    pub(crate) ttl_secs: u64,
    pub(crate) last_turn_at_ms: u64,
    pub(crate) est_context_tokens: u64,
    pub(crate) updated_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct FocusShieldRecord {
    pub(crate) active: bool,
    pub(crate) started_ms: Option<u64>,
    pub(crate) until_ms: Option<u64>,
    pub(crate) reason: Option<String>,
    pub(crate) updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct FocusHeldEventRecord {
    pub(crate) id: i64,
    pub(crate) pane_id: String,
    pub(crate) run_id: String,
    pub(crate) kind: String,
    pub(crate) summary_json: Option<String>,
    pub(crate) created_ms: u64,
}

fn canonical_pair<'a>(a: &'a str, b: &'a str) -> (&'a str, &'a str) {
    if a <= b { (a, b) } else { (b, a) }
}

fn row_to_turn_audit(row: &rusqlite::Row<'_>) -> rusqlite::Result<TurnAuditRecord> {
    let claim: Option<i64> = row.get(7)?;
    Ok(TurnAuditRecord {
        id: row.get(0)?,
        pane_id: row.get(1)?,
        run_id: row.get(2)?,
        checkpoint_id: row.get(3)?,
        prev_checkpoint_id: row.get(4)?,
        verdict: row.get(5)?,
        risk_score: row.get(6)?,
        claim_verified: claim.map(|v| v != 0),
        findings_json: row.get(8)?,
        hunks_json: row.get(9)?,
        created_ms: row.get::<_, i64>(10)?.max(0) as u64,
    })
}

fn row_to_collision(row: &rusqlite::Row<'_>) -> rusqlite::Result<CollisionSnapshotRecord> {
    let warned: Option<i64> = row.get(6)?;
    Ok(CollisionSnapshotRecord {
        repo_key: row.get(0)?,
        agent_a: row.get(1)?,
        agent_b: row.get(2)?,
        severity: row.get(3)?,
        files_json: row.get(4)?,
        details_json: row.get(5)?,
        last_warned_ms: warned.map(|v| v.max(0) as u64),
        computed_ms: row.get::<_, i64>(7)?.max(0) as u64,
    })
}

fn row_to_circuit_breaker(row: &rusqlite::Row<'_>) -> rusqlite::Result<CircuitBreakerRecord> {
    let tripped_at: Option<i64> = row.get(7)?;
    Ok(CircuitBreakerRecord {
        run_id: row.get(0)?,
        pane_id: row.get(1)?,
        recent_trees_json: row.get(2)?,
        last_error_hash: row.get(3)?,
        same_error_streak: row.get::<_, i64>(4)?.max(0) as u64,
        no_progress_streak: row.get::<_, i64>(5)?.max(0) as u64,
        tripped_reason: row.get(6)?,
        tripped_at_ms: tripped_at.map(|v| v.max(0) as u64),
        bypass_until_turn: row.get::<_, i64>(8)?.max(0) as u64,
        updated_ms: row.get::<_, i64>(9)?.max(0) as u64,
    })
}

fn row_to_cache_warmth(row: &rusqlite::Row<'_>) -> rusqlite::Result<CacheWarmthRecord> {
    Ok(CacheWarmthRecord {
        run_id: row.get(0)?,
        pane_id: row.get(1)?,
        provider: row.get(2)?,
        ttl_secs: row.get::<_, i64>(3)?.max(0) as u64,
        last_turn_at_ms: row.get::<_, i64>(4)?.max(0) as u64,
        est_context_tokens: row.get::<_, i64>(5)?.max(0) as u64,
        updated_ms: row.get::<_, i64>(6)?.max(0) as u64,
    })
}

fn row_to_focus_shield(row: &rusqlite::Row<'_>) -> rusqlite::Result<FocusShieldRecord> {
    let active: i64 = row.get(0)?;
    let started: Option<i64> = row.get(1)?;
    let until: Option<i64> = row.get(2)?;
    Ok(FocusShieldRecord {
        active: active != 0,
        started_ms: started.map(|v| v.max(0) as u64),
        until_ms: until.map(|v| v.max(0) as u64),
        reason: row.get(3)?,
        updated_ms: row.get::<_, i64>(4)?.max(0) as u64,
    })
}

fn row_to_focus_held_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<FocusHeldEventRecord> {
    Ok(FocusHeldEventRecord {
        id: row.get(0)?,
        pane_id: row.get(1)?,
        run_id: row.get(2)?,
        kind: row.get(3)?,
        summary_json: row.get(4)?,
        created_ms: row.get::<_, i64>(5)?.max(0) as u64,
    })
}

fn row_to_permission_policy(row: &rusqlite::Row<'_>) -> rusqlite::Result<PermissionPolicyRecord> {
    let enabled: i64 = row.get(5)?;
    Ok(PermissionPolicyRecord {
        id: row.get(0)?,
        scope: row.get(1)?,
        match_json: row.get(2)?,
        max_risk: row.get(3)?,
        action: row.get(4)?,
        enabled: enabled != 0,
        source: row.get(6)?,
        created_ms: row.get::<_, i64>(7)?.max(0) as u64,
        updated_ms: row.get::<_, i64>(8)?.max(0) as u64,
    })
}

fn row_to_permission_audit(row: &rusqlite::Row<'_>) -> rusqlite::Result<PermissionAuditRecord> {
    let revoked: Option<i64> = row.get(10)?;
    Ok(PermissionAuditRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        pane_id: row.get(2)?,
        rule_id: row.get(3)?,
        provider: row.get(4)?,
        command: row.get(5)?,
        risk_tier: row.get(6)?,
        decision: row.get(7)?,
        prompt_digest: row.get(8)?,
        screen_excerpt: row.get(9)?,
        revoked_ms: revoked.map(|v| v.max(0) as u64),
        created_ms: row.get::<_, i64>(11)?.max(0) as u64,
    })
}

fn row_to_arena(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArenaRecord> {
    Ok(ArenaRecord {
        id: row.get(0)?,
        repo_key: row.get(1)?,
        base_commit: row.get(2)?,
        base_tree_oid: row.get(3)?,
        prompt: row.get(4)?,
        verify_cmd: row.get(5)?,
        status: row.get(6)?,
        winner_racer: row.get(7)?,
        created_ms: row.get::<_, i64>(8)?.max(0) as u64,
        updated_ms: row.get::<_, i64>(9)?.max(0) as u64,
    })
}

fn row_to_arena_racer(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArenaRacerRecord> {
    let elapsed: Option<i64> = row.get(8)?;
    Ok(ArenaRacerRecord {
        arena_id: row.get(0)?,
        racer_name: row.get(1)?,
        provider: row.get(2)?,
        model: row.get(3)?,
        worktree_id: row.get(4)?,
        pane_id: row.get(5)?,
        run_id: row.get(6)?,
        status: row.get(7)?,
        elapsed_ms: elapsed.map(|v| v.max(0) as u64),
        verify_exit_code: row.get(9)?,
        audit_verdict: row.get(10)?,
        files_changed: row.get(11)?,
        insertions: row.get(12)?,
        deletions: row.get(13)?,
    })
}

fn row_to_dvr_turn(row: &rusqlite::Row<'_>) -> rusqlite::Result<DvrTurnRecord> {
    let pinned: i64 = row.get(11)?;
    Ok(DvrTurnRecord {
        id: row.get(0)?,
        run_id: row.get(1)?,
        pane_id: row.get(2)?,
        turn_seq: row.get::<_, i64>(3)?.max(0) as u64,
        provider: row.get(4)?,
        prompt_preview: row.get(5)?,
        checkpoint_id: row.get(6)?,
        tree_oid: row.get(7)?,
        audit_verdict: row.get(8)?,
        files_changed: row.get::<_, i64>(9)?.max(0) as u64,
        terminal_excerpt: row.get(10)?,
        pinned: pinned != 0,
        pin_note: row.get(12)?,
        created_ms: row.get::<_, i64>(13)?.max(0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("masil-ops-{}", super::super::nonce().unwrap()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        // SQLITE_OPEN_NOFOLLOW rejects symlinks anywhere in the path (/var on macOS).
        dir.canonicalize().unwrap()
    }

    fn request<'a>(digest: &'a str) -> NewOperation<'a> {
        NewOperation {
            namespace: "run:r1",
            action: "prompt",
            id: "1",
            explicit: true,
            target: "%1",
            run: Some("r1"),
            boot: "b1",
            digest,
            payload_bytes: 5,
        }
    }

    fn dispatch(admission: Admission) -> Ticket {
        match admission {
            Admission::Dispatch(ticket) => ticket,
            other => panic!("expected dispatch, got {other:?}"),
        }
    }

    #[test]
    fn workspace_report_reads_current_launch_state_without_settling_it() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let mut launch = request("digest");
        launch.namespace = "boot:b1";
        launch.action = "start";
        launch.target = "builder";
        launch.run = None;
        let ticket = dispatch(store.admit(&launch, json!({}), 1).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 2).unwrap();
        let (plan, _) = store
            .restore_plan("workspace:abc", "/snapshot.json", &[], 3)
            .unwrap();
        let mut target = RestoreTarget {
            index: 0,
            stage: "pending".into(),
            boot: Some("b1".into()),
            attempt: 0,
            start_key: Some(ticket.key.clone()),
            pane_id: Some("%1".into()),
            run: None,
            detail: None,
        };
        store.restore_set(plan, "builder", &target, 3).unwrap();
        target.index = 1;
        target.stage = "ready".into();
        target.start_key = None;
        store.restore_set(plan, "other", &target, 4).unwrap();
        let before = serde_json::to_value(store.get(&ticket.key).unwrap().unwrap()).unwrap();
        let rows = store.workspace_report_rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["stage"], "pending");
        assert_eq!(rows[0]["operation_state"], UNKNOWN);
        assert_eq!(rows[0]["operation_run"], ticket.ticket);
        assert_eq!(rows[1]["stage"], "ready");
        assert!(rows[1]["operation_state"].is_null());
        assert_eq!(
            serde_json::to_value(store.get(&ticket.key).unwrap().unwrap()).unwrap(),
            before
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workspace_closures_follow_capture_cutoffs_and_late_bindings() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let source = "a".repeat(64);
        let digest = "b".repeat(64);
        let boot = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let other = "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb";
        let target = ("pane".into(), "%9".into(), 3);
        store
            .workspace_record_closures(&source, boot, std::slice::from_ref(&target), 10)
            .unwrap();
        store
            .workspace_record_closures(&source, boot, &[target], 11)
            .unwrap();
        assert_eq!(
            store
                .conn
                .query_row("SELECT count(*) FROM workspace_closures", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .workspace_closed(&source, boot, &digest, 0)
                .unwrap()
                .0
                .len(),
            1
        );
        assert!(
            store
                .workspace_closed(&source, boot, &digest, 3)
                .unwrap()
                .0
                .is_empty()
        );
        assert!(
            store
                .workspace_closed(&source, other, &digest, 0)
                .unwrap()
                .0
                .is_empty()
        );
        // A close can be committed before the corresponding layout binding.
        store
            .workspace_bind(
                &source,
                &digest,
                boot,
                &[(7, "$1".into(), "@2".into(), 0, "%9".into(), "l3".into())],
            )
            .unwrap();
        assert_eq!(
            store
                .workspace_closed(&source, other, &digest, 0)
                .unwrap()
                .1,
            HashSet::from([7])
        );
        assert!(
            store
                .workspace_closed(&"c".repeat(64), other, &digest, 0)
                .unwrap()
                .1
                .is_empty()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn invalid_workspace_close_batch_has_no_partial_write() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        assert!(
            store
                .workspace_record_closures(
                    &"a".repeat(64),
                    "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                    &[
                        ("pane".into(), "%0".into(), 1),
                        ("link".into(), "$1:@2".into(), 2)
                    ],
                    0
                )
                .is_err()
        );
        assert_eq!(
            store
                .conn
                .query_row("SELECT count(*) FROM workspace_closures", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workspace_recovery_keeps_unresolved_plans_and_pins_their_snapshots() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let (pending, _) = store
            .restore_plan("workspace:pending", "/pending.json", &[], 10)
            .unwrap();
        let (ready, _) = store
            .restore_plan("workspace:ready", "/ready.json", &[], 10)
            .unwrap();
        let (legacy, _) = store
            .restore_plan("legacy", "/legacy.json", &[], 10)
            .unwrap();
        let mut target = RestoreTarget {
            index: 0,
            stage: "unknown".into(),
            boot: Some("boot".into()),
            attempt: 0,
            start_key: Some("start-key".into()),
            pane_id: Some("%1".into()),
            run: None,
            detail: None,
        };
        store.restore_set(pending, "builder", &target, 10).unwrap();
        store.restore_set(legacy, "builder", &target, 10).unwrap();
        target.stage = "ready".into();
        store.restore_set(ready, "builder", &target, 10).unwrap();
        let now = RESTORE_KEEP_MS + 100;
        store
            .restore_plan("trigger", "/trigger.json", &[], now)
            .unwrap();
        assert_eq!(
            store.workspace_recovery_snapshots().unwrap(),
            ["/pending.json"]
        );
        assert_eq!(store.restore_targets(pending).unwrap().len(), 1);
        assert!(store.restore_targets(ready).unwrap().is_empty());
        assert!(store.restore_targets(legacy).unwrap().is_empty());
        target.stage = "dismissed".into();
        store.restore_set(pending, "builder", &target, now).unwrap();
        assert!(store.workspace_recovery_snapshots().unwrap().is_empty());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workspace_placement_claim_and_outcome_are_atomic_and_boot_fenced() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        let mut first = Store::open_path(&path).unwrap();
        let mut second = Store::open_path(&path).unwrap();
        let (plan, _) = first
            .restore_plan("workspace:claim", "/snapshot.json", &[], 10)
            .unwrap();
        let mut winner = RestoreTarget {
            index: 0,
            stage: "pending".into(),
            boot: Some("old".into()),
            attempt: 0,
            start_key: Some("boot:old/start/slot".into()),
            pane_id: Some("%1".into()),
            run: None,
            detail: Some(json!({"generation":"1", "restore_slot":"slot"}).to_string()),
        };
        let mut loser = winner.clone();
        loser.pane_id = Some("%2".into());
        first
            .workspace_restore_set(plan, "builder", &winner, false, 11)
            .unwrap();
        assert!(
            second
                .workspace_restore_set(plan, "builder", &loser, false, 12)
                .is_err()
        );
        assert!(
            second
                .workspace_restore_set(plan, "builder", &loser, true, 13)
                .is_err()
        );
        winner.stage = "process_started".into();
        first
            .workspace_restore_set(plan, "builder", &winner, true, 14)
            .unwrap();
        assert_eq!(first.restore_targets(plan).unwrap()[&0], winner);
        loser.boot = Some("new".into());
        loser.start_key = Some("boot:new/start/slot".into());
        second
            .workspace_restore_set(plan, "builder", &loser, false, 15)
            .unwrap();
        assert!(
            first
                .workspace_restore_set(plan, "builder", &winner, true, 16)
                .is_err()
        );
        assert_eq!(second.restore_targets(plan).unwrap()[&0], loser);
        drop(first);
        drop(second);
        fs::remove_dir_all(dir).unwrap();
    }

    fn queued_request<'a>(id: &'a str, digest: &'a str) -> NewOperation<'a> {
        NewOperation {
            namespace: "run:r1",
            action: "prompt",
            id,
            explicit: false,
            target: "%1",
            run: Some("r1"),
            boot: "b1",
            digest,
            payload_bytes: 5,
        }
    }

    #[test]
    fn core_prompt_numbers_and_unresolved_slots_live_in_sqlite() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let first = request("d1");
        let (admission, slot) = store
            .admit_prompt(
                &first,
                json!({"slot": 1, "path": "core_ledger"}),
                100,
                Some(1),
                None,
            )
            .unwrap();
        assert_eq!(slot, 1);
        let first_ticket = dispatch(admission);
        assert_eq!(store.prompt_next("r1").unwrap(), 2);
        assert!(store.prompt_unresolved("r1").unwrap());

        let delivered = store
            .finish(&first_ticket, "delivered", "core_ledger", None, 110)
            .unwrap();
        store.note_prompt_result(&delivered).unwrap();
        assert_eq!(store.prompt_next("r1").unwrap(), 2);
        assert!(matches!(
            store
                .admit_prompt(
                    &NewOperation { id: "3", ..request("d3") },
                    json!({"slot": 3, "path": "core_ledger"}),
                    120,
                    Some(3),
                    None,
                )
                .unwrap_err(),
            error if error == "next prompt operation must be 2"
        ));

        let second = NewOperation {
            id: "2",
            ..request("d2")
        };
        let (admission, slot) = store
            .admit_prompt(
                &second,
                json!({"slot": 2, "path": "core_ledger"}),
                130,
                Some(2),
                None,
            )
            .unwrap();
        assert_eq!(slot, 2);
        let unknown = store
            .finish(&dispatch(admission), UNKNOWN, "core_ledger", None, 140)
            .unwrap();
        store.note_prompt_result(&unknown).unwrap();
        assert_eq!(store.prompt_next("r1").unwrap(), 3);
        assert!(store.prompt_unresolved("r1").unwrap());
        assert!(
            store
                .admit_prompt(
                    &NewOperation {
                        id: "3",
                        ..request("d3")
                    },
                    json!({"slot": 3, "path": "core_ledger"}),
                    150,
                    Some(3),
                    None,
                )
                .unwrap_err()
                .starts_with("a prompt delivery is unresolved")
        );

        let settled = store
            .settle_unknown(&unknown, "user_confirmed_not_delivered", "user", None, 160)
            .unwrap();
        store.note_prompt_result(&settled).unwrap();
        assert!(!store.prompt_unresolved("r1").unwrap());
        assert_eq!(store.prompt_next("r1").unwrap(), 3);

        let third = NewOperation {
            id: "3",
            ..request("d3")
        };
        let (admission, slot) = store
            .admit_prompt(
                &third,
                json!({"slot": 3, "path": "core_ledger"}),
                170,
                Some(3),
                None,
            )
            .unwrap();
        assert_eq!(slot, 3);
        let unknown = store
            .finish(&dispatch(admission), UNKNOWN, "core_ledger", None, 180)
            .unwrap();
        store.note_prompt_result(&unknown).unwrap();
        assert_eq!(store.prompt_next("r1").unwrap(), 4);

        let not_applied = store
            .settle_unknown(&unknown, "not_applied", "core_ledger_reconcile", None, 190)
            .unwrap();
        store.note_prompt_result(&not_applied).unwrap();
        assert_eq!(store.prompt_next("r1").unwrap(), 3);
        let (admission, slot) = store
            .admit_prompt(
                &third,
                json!({"slot": 3, "path": "core_ledger"}),
                200,
                Some(3),
                None,
            )
            .unwrap();
        assert_eq!(slot, 3);
        assert!(matches!(admission, Admission::Dispatch(_)));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_queued_prompt_follows_its_operation_and_admission_needs_its_revision() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let item = store
            .queue_add("r1", "%1", "codex", "hello", &json!([]), 100)
            .unwrap();
        assert_eq!(
            (item.state(), item.revision, item.position),
            ("staged", 1, 1)
        );
        // A stale revision admits nothing.
        let stale = QueuedPrompt {
            item: item.id,
            revision: 7,
            run: "r1",
        };
        let id = format!("q{}", item.id);
        assert!(
            store
                .admit_with(&queued_request(&id, "d1"), json!({}), 110, Some(&stale))
                .unwrap_err()
                .starts_with("queue_stale")
        );
        assert!(store.get(&key("run:r1", "prompt", &id)).unwrap().is_none());
        let current = QueuedPrompt {
            item: item.id,
            revision: 1,
            run: "r1",
        };
        let ticket = dispatch(
            store
                .admit_with(&queued_request(&id, "d1"), json!({}), 120, Some(&current))
                .unwrap(),
        );
        let sending = store.queue_item(item.id, 120).unwrap().unwrap();
        assert_eq!((sending.state(), sending.revision), ("sending", 2));
        assert!(
            store
                .queue_change(item.id, None, "r1", QueueChange::Body("x".into()), 125)
                .unwrap_err()
                .starts_with("queue_sending")
        );
        // A no-op attempt leaves it staged; the trigger follows the operation.
        store
            .finish(&ticket, "not_applied", "test", None, 130)
            .unwrap();
        assert_eq!(
            store.queue_item(item.id, 130).unwrap().unwrap().state(),
            "staged"
        );
        let edited = store
            .queue_change(
                item.id,
                Some(2),
                "r1",
                QueueChange::Body("hello again".into()),
                140,
            )
            .unwrap();
        let again = QueuedPrompt {
            item: item.id,
            revision: edited.revision,
            run: "r1",
        };
        let ticket = dispatch(
            store
                .admit_with(&queued_request(&id, "d2"), json!({}), 150, Some(&again))
                .unwrap(),
        );
        store
            .finish(&ticket, "delivered", "test", None, 160)
            .unwrap();
        let sent = store.queue_item(item.id, 160).unwrap().unwrap();
        assert_eq!((sent.state(), sent.sent_ms), ("sent", Some(160)));
        assert!(
            store
                .queue_change(item.id, None, "r1", QueueChange::Body("x".into()), 170)
                .unwrap_err()
                .starts_with("queue_not_staged")
        );
        // The sent body reads as gone after a day and is cleared at the next change.
        let day = 160 + QUEUE_SENT_BODY_MS;
        assert!(
            store
                .queue_item(item.id, day)
                .unwrap()
                .unwrap()
                .body
                .is_none()
        );
        store
            .queue_add("r1", "%1", "codex", "next", &json!([]), day)
            .unwrap();
        let raw: Option<String> = store
            .conn
            .query_row(
                "SELECT body FROM prompt_queue WHERE id = ?1",
                [item.id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(raw.is_none());
    }

    #[test]
    fn queue_items_of_an_ended_run_are_held_and_removable_in_any_state() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let first = store
            .queue_add("r1", "%1", "codex", "a", &json!([]), 100)
            .unwrap();
        let second = store
            .queue_add("r1", "%1", "codex", "b", &json!([]), 100)
            .unwrap();
        let moved = store
            .queue_change(second.id, Some(1), "r1", QueueChange::Position(1), 110)
            .unwrap();
        assert_eq!(moved.position, 1);
        assert_eq!(
            store.queue_item(first.id, 110).unwrap().unwrap().position,
            2
        );
        // The agent now runs r2: r1's items are held.
        assert!(
            store
                .queue_change(first.id, None, "r2", QueueChange::Body("c".into()), 120)
                .unwrap_err()
                .starts_with("queue_held")
        );
        let live: HashSet<String> = ["r2".to_owned()].into();
        store.queue_remove(first.id, None, &live, 130).unwrap();
        assert!(store.queue_item(first.id, 130).unwrap().is_none());
        assert!(
            store
                .queue_remove(second.id, Some(9), &live, 140)
                .unwrap_err()
                .starts_with("queue_stale")
        );
    }

    #[test]
    fn the_queue_quota_counts_bytes_not_characters() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let korean = "가".repeat(10_000);
        for _ in 0..QUEUE_RUN_ITEMS {
            store
                .queue_add("r1", "%1", "codex", "x", &json!([]), 100)
                .unwrap();
        }
        assert!(
            store
                .queue_add("r1", "%1", "codex", "x", &json!([]), 100)
                .unwrap_err()
                .starts_with("queue_full")
        );
        // 30 KB of Korean text, 70 times, passes 2 MiB in bytes.
        let mut full = false;
        for index in 0..80 {
            if let Err(error) = store.queue_add(
                &format!("run{index}"),
                "%2",
                "codex",
                &korean,
                &json!([]),
                100,
            ) {
                assert!(error.starts_with("queue_full"));
                full = true;
                break;
            }
        }
        assert!(full);
    }

    #[test]
    fn a_delivered_prompt_is_accepted_once_and_only_from_delivered() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(
            store
                .admit(&request("d1"), json!({"accept_digest": "a1"}), 100)
                .unwrap(),
        );
        assert!(store.prompt_dispatching("r1", 0).unwrap());
        assert!(store.delivered_prompts("r1", 0).unwrap().is_empty());
        store
            .finish(&ticket, "delivered", "pane_ledger", None, 110)
            .unwrap();
        assert!(!store.prompt_dispatching("r1", 0).unwrap());
        let delivered = store.delivered_prompts("r1", 0).unwrap();
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].intent().unwrap()["accept_digest"], "a1");
        // Outside the window, or another run, lists nothing.
        assert!(store.delivered_prompts("r1", 111).unwrap().is_empty());
        assert!(store.delivered_prompts("r2", 0).unwrap().is_empty());
        let turn = json!({"turn": "msg_1"});
        assert!(
            store
                .accept_prompt(&delivered[0], "provider_api", &turn, 120)
                .unwrap()
        );
        assert!(
            !store
                .accept_prompt(&delivered[0], "provider_api", &turn, 130)
                .unwrap()
        );
        let record = store.get("run:r1/prompt/1").unwrap().unwrap();
        assert_eq!(record.state, "native_accepted");
        assert_eq!(
            record.receipts.last().unwrap().evidence.as_ref().unwrap()["turn"],
            "msg_1"
        );
        assert!(store.delivered_prompts("r1", 0).unwrap().is_empty());
    }

    #[test]
    fn a_result_is_returned_and_never_dispatched_twice() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        assert_eq!(ticket.key, "run:r1/prompt/1");
        let record = store
            .finish(&ticket, "delivered", "pane_ledger", None, 110)
            .unwrap();
        assert_eq!(record.state, "delivered");
        let stages: Vec<_> = record.receipts.iter().map(|r| r.stage.as_str()).collect();
        assert_eq!(stages, ["accepted_durable", "dispatch_intent", "delivered"]);
        match store.admit(&request("d1"), json!({}), 120).unwrap() {
            Admission::Recorded(record) => assert_eq!(record.state, "delivered"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            store
                .admit(&request("d2"), json!({}), 130)
                .unwrap_err()
                .contains("different content")
        );
        assert!(
            store
                .finish(&ticket, "delivered", "again", None, 140)
                .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn in_progress_and_expired_attempts_are_not_redispatched() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        assert!(
            store
                .admit(&request("d1"), json!({}), 101)
                .unwrap_err()
                .contains("in progress")
        );
        let expired = match store
            .admit(&request("d1"), json!({}), 100 + LEASE_MS)
            .unwrap()
        {
            Admission::NeedsReconcile(record) => record,
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(store.expired(100 + LEASE_MS, 8).unwrap().len(), 1);
        // A reconcile before the lease expires is refused.
        assert!(
            store
                .resolve(&expired, "outcome_unknown", "reconcile", None, 101)
                .is_err()
        );
        let resolved = store
            .resolve(
                &expired,
                "outcome_unknown",
                "reconcile",
                None,
                100 + LEASE_MS,
            )
            .unwrap();
        assert_eq!(resolved.state, "outcome_unknown");
        // The late owner cannot overwrite the reconciled result.
        assert!(
            store
                .finish(&ticket, "delivered", "late", None, 200 + LEASE_MS)
                .is_err()
        );
        assert!(matches!(
            store
                .admit(&request("d1"), json!({}), 300 + LEASE_MS)
                .unwrap(),
            Admission::Recorded(_)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_slot_proven_unused_can_start_a_new_attempt() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let first = dispatch(
            store
                .admit(&request("d1"), json!({"slot": 1}), 100)
                .unwrap(),
        );
        store
            .finish(&first, "rejected_before_effect", "guard", None, 101)
            .unwrap();
        // A client key keeps its content even after a proven no-op.
        assert!(
            store
                .admit(&request("d2"), json!({}), 102)
                .unwrap_err()
                .contains("different content")
        );
        let second = dispatch(
            store
                .admit(&request("d1"), json!({"slot": 2}), 103)
                .unwrap(),
        );
        assert_ne!(first.ticket, second.ticket);
        let record = store
            .finish(&second, "delivered", "pane_ledger", None, 104)
            .unwrap();
        assert_eq!(record.attempts, 2);
        assert_eq!(record.intent().unwrap()["slot"], 2);

        let auto = NewOperation {
            id: "auto-x",
            explicit: false,
            ..request("d1")
        };
        let first = dispatch(store.admit(&auto, json!({}), 105).unwrap());
        store
            .finish(&first, "not_applied", "fence", None, 106)
            .unwrap();
        let rebound = NewOperation {
            digest: "d9",
            ..auto
        };
        let second = dispatch(store.admit(&rebound, json!({}), 107).unwrap());
        assert_eq!(
            store
                .finish(&second, "delivered", "test", None, 108)
                .unwrap()
                .digest,
            "d9"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_core_prompt_slot_proven_unused_takes_new_content_unless_explicit() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let auto = NewOperation {
            id: "q5",
            explicit: false,
            ..request("d1")
        };
        let intent = json!({"slot": 1, "path": "core_ledger"});
        let (admission, slot) = store
            .admit_prompt(&auto, intent.clone(), 100, None, None)
            .unwrap();
        assert_eq!(slot, 1);
        let first = dispatch(admission);
        let record = store
            .finish(&first, "not_applied", "fence", None, 101)
            .unwrap();
        store.note_prompt_result(&record).unwrap();
        // The edited body has a new digest and rebinds the same key.
        let edited = NewOperation {
            digest: "d2",
            ..auto
        };
        let (admission, slot) = store
            .admit_prompt(&edited, intent.clone(), 102, None, None)
            .unwrap();
        assert_eq!(slot, 1);
        let second = dispatch(admission);
        let record = store
            .finish(&second, "delivered", "core_ledger", None, 103)
            .unwrap();
        assert_eq!((record.digest.as_str(), record.attempts), ("d2", 2));
        store.note_prompt_result(&record).unwrap();
        // A client key keeps its content after a proven no-op.
        let explicit = NewOperation {
            id: "7",
            explicit: true,
            ..request("d1")
        };
        let (admission, slot) = store
            .admit_prompt(
                &explicit,
                json!({"slot": 2, "path": "core_ledger"}),
                110,
                None,
                None,
            )
            .unwrap();
        assert_eq!(slot, 2);
        let record = store
            .finish(&dispatch(admission), "not_applied", "fence", None, 111)
            .unwrap();
        store.note_prompt_result(&record).unwrap();
        assert!(
            store
                .admit_prompt(
                    &NewOperation {
                        digest: "d2",
                        ..explicit
                    },
                    json!({"slot": 2, "path": "core_ledger"}),
                    112,
                    None,
                    None,
                )
                .unwrap_err()
                .contains("different content")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_rebound_core_prompt_marks_its_queue_row_in_the_same_transaction() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let item = store
            .queue_add("r1", "%1", "codex", "hello", &json!([]), 100)
            .unwrap();
        let id = format!("q{}", item.id);
        let intent = json!({"slot": 1, "path": "core_ledger"});
        let current = QueuedPrompt {
            item: item.id,
            revision: 1,
            run: "r1",
        };
        let (admission, slot) = store
            .admit_prompt(
                &queued_request(&id, "d1"),
                intent.clone(),
                110,
                None,
                Some(&current),
            )
            .unwrap();
        assert_eq!(slot, 1);
        let ticket = dispatch(admission);
        assert_eq!(
            store.queue_item(item.id, 110).unwrap().unwrap().state(),
            "sending"
        );
        let record = store
            .finish(&ticket, "not_applied", "test", None, 120)
            .unwrap();
        store.note_prompt_result(&record).unwrap();
        assert_eq!(
            store.queue_item(item.id, 120).unwrap().unwrap().state(),
            "staged"
        );
        let edited = store
            .queue_change(
                item.id,
                Some(2),
                "r1",
                QueueChange::Body("hello again".into()),
                130,
            )
            .unwrap();
        // A stale revision admits nothing and leaves the record as it was.
        let stale = QueuedPrompt {
            revision: 1,
            ..current
        };
        assert!(
            store
                .admit_prompt(
                    &queued_request(&id, "d2"),
                    intent.clone(),
                    135,
                    None,
                    Some(&stale)
                )
                .unwrap_err()
                .starts_with("queue_stale")
        );
        let again = QueuedPrompt {
            revision: edited.revision,
            ..current
        };
        let (admission, slot) = store
            .admit_prompt(&queued_request(&id, "d2"), intent, 140, None, Some(&again))
            .unwrap();
        assert_eq!(slot, 1);
        let ticket = dispatch(admission);
        let sending = store.queue_item(item.id, 140).unwrap().unwrap();
        assert_eq!(sending.state(), "sending");
        assert_eq!(sending.revision, edited.revision + 1);
        store
            .finish(&ticket, "delivered", "test", None, 150)
            .unwrap();
        assert_eq!(
            store.queue_item(item.id, 150).unwrap().unwrap().state(),
            "sent"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_compacted_record_alone_does_not_make_needs_prune_true() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        store
            .finish(&ticket, "delivered", "test", None, 101)
            .unwrap();
        let now = 101 + RETENTION_MS + PRUNE_EVERY_MS;
        assert!(store.needs_prune(now).unwrap());
        store
            .conn
            .execute("UPDATE operations SET compacted_ms = 102", [])
            .unwrap();
        assert!(!store.needs_prune(now).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unknown_outcomes_settle_only_once() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        let unknown = store.finish(&ticket, UNKNOWN, "test", None, 101).unwrap();
        let settled = store
            .settle_unknown(&unknown, "user_confirmed_delivered", "user", None, 102)
            .unwrap();
        assert_eq!(settled.state, "user_confirmed_delivered");
        assert!(
            store
                .settle_unknown(&unknown, "delivered", "late", None, 103)
                .is_err()
        );
        assert!(
            store
                .settle_unknown(&settled, UNKNOWN, "x", None, 104)
                .is_err()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prune_keeps_active_namespaces_and_unknown_outcomes() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        for (namespace, run, boot, id, state) in [
            ("run:live", Some("live"), "b1", "1", "delivered"),
            ("run:gone", Some("gone"), "b1", "1", "delivered"),
            ("run:gone", Some("gone"), "b1", "2", "outcome_unknown"),
            ("boot:b1", None, "b1", "s", "process_started"),
            ("boot:b0", None, "b0", "s", "process_started"),
        ] {
            let new = NewOperation {
                namespace,
                run,
                boot,
                id,
                ..request("d")
            };
            let ticket = dispatch(store.admit(&new, json!({}), 100).unwrap());
            store.finish(&ticket, state, "test", None, 100).unwrap();
        }
        // An automatic record in a live run stays too.
        let auto = NewOperation {
            namespace: "run:live",
            run: Some("live"),
            id: "auto-1",
            explicit: false,
            ..request("d")
        };
        let ticket = dispatch(store.admit(&auto, json!({}), 100).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 100).unwrap();
        let live = HashSet::from(["live".to_owned()]);
        assert_eq!(store.prune(&live, "b1", 200).unwrap(), 0);
        assert_eq!(store.prune(&live, "b1", 100 + RETENTION_MS).unwrap(), 3);
        let left: Vec<_> = store
            .list(false, 10)
            .unwrap()
            .into_iter()
            .map(|r| r.operation_key)
            .collect();
        assert_eq!(left.len(), 3);
        assert!(left.contains(&"run:live/prompt/1".to_owned()));
        assert!(left.contains(&"run:live/prompt/auto-1".to_owned()));
        assert!(left.contains(&"boot:b1/prompt/s".to_owned()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_live_namespace_compacts_its_finished_records_past_retention() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let named = |id: &'static str| NewOperation {
            namespace: "run:live",
            run: Some("live"),
            id,
            ..request("d")
        };
        for (id, state) in [("1", "delivered"), ("2", UNKNOWN), ("3", "not_applied")] {
            let ticket = dispatch(store.admit(&named(id), json!({}), 100).unwrap());
            store.finish(&ticket, state, "test", None, 100).unwrap();
        }
        let automatic = NewOperation {
            explicit: false,
            ..named("auto-1")
        };
        let ticket = dispatch(store.admit(&automatic, json!({}), 100).unwrap());
        store
            .finish(&ticket, "delivered", "test", None, 100)
            .unwrap();
        let live = HashSet::from(["live".to_owned()]);
        let later = 100 + RETENTION_MS;
        // A key masil made up is never asked for again: it goes.
        assert_eq!(store.prune(&live, "b1", later).unwrap(), 1);
        assert!(store.get("run:live/prompt/auto-1").unwrap().is_none());
        let kept = store.get("run:live/prompt/1").unwrap().unwrap();
        assert_eq!(
            (kept.state.as_str(), kept.compacted_ms, kept.receipts.len()),
            ("delivered", Some(later), 0)
        );
        // The same key gets the recorded stage, and is not done again.
        assert!(matches!(
            store.admit(&named("1"), json!({}), later + 1).unwrap(),
            Admission::Recorded(record) if record.state == "delivered"
        ));
        // An unknown outcome keeps its receipts for `operation resolve`.
        let unknown = store.get("run:live/prompt/2").unwrap().unwrap();
        assert_eq!(unknown.compacted_ms, None);
        assert!(!unknown.receipts.is_empty());
        // A retry after a proven no-op is a whole record again.
        dispatch(store.admit(&named("3"), json!({}), later + 1).unwrap());
        assert_eq!(
            store
                .get("run:live/prompt/3")
                .unwrap()
                .unwrap()
                .compacted_ms,
            None
        );
        // Once the run ends, compacted records go like the rest (with the
        // unknown outcome, past retention too).
        assert_eq!(store.prune(&HashSet::new(), "b1", later + 2).unwrap(), 2);
        assert!(store.get("run:live/prompt/1").unwrap().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compacted_records_have_their_own_capacity() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let fill = |store: &Store, tag: &str, count: i64, compacted: Option<i64>| {
            store
                .conn
                .execute(
                    "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
                     INSERT INTO operations (key, namespace, action, client_id, explicit, target,
                       run, boot, digest, payload_bytes, state, ticket, attempts, lease_until_ms,
                       owner_pid, created_ms, updated_ms, store_seq, compacted_ms)
                     SELECT 'run:live/prompt/f' || ?2 || '-' || i, 'run:live', 'prompt',
                       'f' || i, 1, '%1', 'live', 'b1', 'd', 1, 'delivered', 't', 1, 0, 1, 1, 1,
                       1, ?3 FROM n",
                    params![count, tag, compacted],
                )
                .unwrap();
        };
        let full = |store: &mut Store| {
            store
                .admit(&request("d"), json!({}), 100)
                .err()
                .is_some_and(|error| error.starts_with("operation_store_full"))
        };
        fill(&store, "a", CAPACITY - 1, None);
        // A compacted no-op made whole again needs room too.
        let ticket = dispatch(store.admit(&request("d"), json!({}), 100).unwrap());
        store
            .finish(&ticket, "not_applied", "test", None, 100)
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE operations SET compacted_ms = 1 WHERE key = 'run:r1/prompt/1'",
                [],
            )
            .unwrap();
        fill(&store, "b", 1, None);
        assert!(full(&mut store));
        store
            .conn
            .execute("DELETE FROM operations WHERE key = 'run:r1/prompt/1'", [])
            .unwrap();
        assert!(full(&mut store));
        store
            .conn
            .execute("UPDATE operations SET compacted_ms = 1", [])
            .unwrap();
        assert!(!full(&mut store));
        store
            .conn
            .execute("DELETE FROM operations WHERE key = 'run:r1/prompt/1'", [])
            .unwrap();
        fill(&store, "c", COMPACTED_CAPACITY - CAPACITY, Some(1));
        assert!(full(&mut store));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn age_prunes_are_spaced_out() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let ticket = dispatch(store.admit(&request("d"), json!({}), 100).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 100).unwrap();
        let later = 100 + RETENTION_MS;
        assert!(!store.needs_prune(200).unwrap());
        assert!(store.needs_prune(later + 1).unwrap());
        // A live run's unknown outcome stays past every limit.
        let live = HashSet::from(["r1".to_owned()]);
        store.prune(&live, "b1", later).unwrap();
        assert!(!store.needs_prune(later + PRUNE_EVERY_MS - 1).unwrap());
        assert!(store.needs_prune(later + PRUNE_EVERY_MS).unwrap());
        // A prune stamped ahead of a clock set back does not hold off the next.
        store
            .prune(&live, "b1", later + 100 * PRUNE_EVERY_MS)
            .unwrap();
        assert!(store.needs_prune(later + 1).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsafe_files_and_newer_schemas_are_refused() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        fs::write(&path, b"").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Store::open_path(&path).is_err());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/tmp", &path).unwrap();
        assert!(Store::open_path(&path).is_err());
        fs::remove_file(&path).unwrap();

        let store = Store::open_path(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        store
            .conn
            .execute("UPDATE meta SET value = 9 WHERE name = 'min_reader'", [])
            .unwrap();
        drop(store);
        assert!(
            Store::open_path(&path)
                .unwrap_err()
                .starts_with(STORE_NEWER)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_reports_the_durability_profile() {
        let dir = temp();
        let store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let status = store.status().unwrap();
        assert_eq!(status["journal_mode"], "wal");
        assert_eq!(status["synchronous"], 2);
        assert_eq!(status["fullfsync"], 0);
        assert!(rusqlite::version_number() >= MIN_SQLITE);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A store as the version 1 binary left it, with one resolved record.
    fn version_one(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute("INSERT INTO meta VALUES ('instance', 7)", [])
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        // Written as that binary did: its schema has no later columns.
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO operations (key, namespace, action, client_id, explicit, target, run,
               boot, digest, payload_bytes, state, ticket, attempts, lease_until_ms, owner_pid,
               created_ms, updated_ms, store_seq)
             VALUES ('run:r1/prompt/1', 'run:r1', 'prompt', '1', 1, '%1', 'r1', 'b1', 'd1', 5,
               'delivered', 't', 1, 30100, 1, 100, 101, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO receipts VALUES (last_insert_rowid(), 1, 'delivered', 'test', NULL, 101, 1)",
            [],
        )
        .unwrap();
        conn.execute("UPDATE meta SET value = 1 WHERE name = 'store_seq'", [])
            .unwrap();
    }

    #[test]
    fn a_new_store_starts_at_version_two_without_a_backup() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        let store = Store::open_path(&path).unwrap();
        assert_eq!(Store::user_version(&store.conn).unwrap(), 2);
        assert!(!backup_path(&path).exists());
        let status = store.status().unwrap();
        assert_eq!(status["min_reader"], 2);
        assert_eq!(
            status["features"],
            json!([
                "arenas",
                "cache_warmth",
                "circuit_breakers",
                "collision_snapshots",
                "composer_drafts",
                "dvr_turns",
                "extensions",
                "focus_shield",
                "inbox",
                "notify",
                "operations_compaction",
                "permission_audit_log",
                "permission_policies",
                "prompt_queue",
                "provider_secrets",
                "remote_links",
                "restore_plans",
                "schedules",
                "turn_audits",
                "view_preferences",
                "workspace_closures"
            ])
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn version_one_upgrades_and_keeps_a_private_backup_of_the_old_store() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        version_one(&path);
        let store = Store::open_path(&path).unwrap();
        assert_eq!(Store::user_version(&store.conn).unwrap(), 2);
        assert_eq!(store.instance().unwrap(), 7);
        assert!(store.get("run:r1/prompt/1").unwrap().is_some());
        let backup = backup_path(&path);
        let mode = fs::metadata(&backup).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // The backup is the version 1 store a downgrade can open.
        let old = Connection::open(&backup).unwrap();
        assert_eq!(Store::user_version(&old).unwrap(), 1);
        let rows: i64 = old
            .query_row("SELECT COUNT(*) FROM operations", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_upgrade_leaves_version_one_and_no_backup() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        version_one(&path);
        // The version 2 schema cannot create a table that already exists.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE schema_features (x)")
            .unwrap();
        drop(conn);
        assert!(Store::open_path(&path).is_err());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(Store::user_version(&conn).unwrap(), 1);
        assert!(!backup_path(&path).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_backup_expires_after_the_keep_period() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        version_one(&path);
        drop(Store::open_path(&path).unwrap());
        let backup = backup_path(&path);
        expire_backup(&path, now_ms());
        assert!(backup.exists());
        expire_backup(&path, now_ms() + BACKUP_KEEP_MS + 1000);
        assert!(!backup.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_first_opens_upgrade_once() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        version_one(&path);
        let openers: Vec<_> = (0..6)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || Store::open_path(&path).map(drop))
            })
            .collect();
        for opener in openers {
            opener.join().unwrap().unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert_eq!(Store::user_version(&conn).unwrap(), 2);
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'schema_features'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
        assert!(backup_path(&path).exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_raised_min_reader_stops_an_open_writer() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        let mut store = Store::open_path(&path).unwrap();
        let other = Connection::open(&path).unwrap();
        other
            .execute("UPDATE meta SET value = 3 WHERE name = 'min_reader'", [])
            .unwrap();
        let error = store.admit(&request("d1"), json!({}), 100).unwrap_err();
        assert!(error.starts_with(STORE_NEWER), "{error}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_newer_additive_schema_still_opens() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        drop(Store::open_path(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
        conn.execute_batch(
            "CREATE TABLE later (x); INSERT INTO schema_features VALUES ('later', 1);",
        )
        .unwrap();
        drop(conn);
        let store = Store::open_path(&path).unwrap();
        assert_eq!(
            store.status().unwrap()["features"],
            json!([
                "arenas",
                "cache_warmth",
                "circuit_breakers",
                "collision_snapshots",
                "composer_drafts",
                "dvr_turns",
                "extensions",
                "focus_shield",
                "inbox",
                "later",
                "notify",
                "operations_compaction",
                "permission_audit_log",
                "permission_policies",
                "prompt_queue",
                "provider_secrets",
                "remote_links",
                "restore_plans",
                "schedules",
                "turn_audits",
                "view_preferences",
                "workspace_closures"
            ])
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn phase0_additive_migrations_upgrade_existing_v2_store_without_raising_min_reader() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        // Simulate an existing pre-Phase-0 v2 database containing only the original 10 features.
        let store = Store::open_path(&path).unwrap();
        drop(store);
        let conn = Connection::open(&path).unwrap();
        for table in [
            "turn_audits",
            "collision_snapshots",
            "circuit_breakers",
            "cache_warmth",
            "focus_held_events",
            "focus_shield",
            "permission_policies",
            "permission_audit_log",
            "arena_racers",
            "arenas",
            "dvr_turns",
        ] {
            conn.execute(&format!("DROP TABLE {table}"), []).unwrap();
        }
        conn.execute(
            "DELETE FROM schema_features WHERE name IN (
                'turn_audits', 'collision_snapshots', 'circuit_breakers', 'cache_warmth',
                'focus_shield', 'permission_policies', 'permission_audit_log', 'arenas', 'dvr_turns'
            )",
            [],
        )
        .unwrap();
        drop(conn);

        // Re-opening must cleanly apply all 9 additive migrations while keeping min_reader = 2.
        let mut reopened = Store::open_path(&path).unwrap();
        let status = reopened.status().unwrap();
        assert_eq!(status["schema_version"], json!(2));
        assert_eq!(status["min_reader"], json!(2));
        assert_eq!(status["reader_generation"], json!(READER_GENERATION));
        let features = status["features"].as_array().unwrap();
        for expected in [
            "turn_audits",
            "collision_snapshots",
            "circuit_breakers",
            "cache_warmth",
            "focus_shield",
            "permission_policies",
            "permission_audit_log",
            "arenas",
            "dvr_turns",
        ] {
            assert!(
                features.iter().any(|v| v == expected),
                "missing schema feature {expected}"
            );
        }

        // Coordinator feature registration & removal work idempotently.
        assert!(reopened.enable_coordinator_feature("audit", 100).unwrap());
        assert!(!reopened.enable_coordinator_feature("audit", 200).unwrap());
        assert!(reopened.disable_coordinator_feature("audit").unwrap());
        assert!(!reopened.disable_coordinator_feature("audit").unwrap());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn view_preferences_write_one_column_and_keep_the_newest_rows() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        let mut store = Store::open_path(&path).unwrap();
        let profile = "0123456789abcdef";
        assert_eq!(store.view_preference(profile).unwrap(), None);
        store
            .set_view_preference(
                profile,
                &ViewChange::Ui(r#"{"filter":"attention"}"#.into()),
                10,
            )
            .unwrap();
        assert_eq!(
            store.view_preference(profile).unwrap(),
            Some(ViewPreference {
                view: None,
                ui: r#"{"filter":"attention"}"#.into()
            })
        );
        // A view write keeps the UI state; a UI write keeps the view.
        store
            .set_view_preference(profile, &ViewChange::View(Some("v".into())), 11)
            .unwrap();
        store
            .set_view_preference(profile, &ViewChange::Ui("{}".into()), 12)
            .unwrap();
        assert_eq!(
            store.view_preference(profile).unwrap(),
            Some(ViewPreference {
                view: Some("v".into()),
                ui: "{}".into()
            })
        );
        store
            .set_view_preference(profile, &ViewChange::View(None), 13)
            .unwrap();
        assert_eq!(store.view_preference(profile).unwrap().unwrap().view, None);

        // 64 rows at most: the 65th write drops the least recently used.
        for index in 0..VIEW_PREFERENCES_MAX {
            let other = format!("{index:016x}");
            store
                .set_view_preference(&other, &ViewChange::Ui("{}".into()), 100 + index as u64)
                .unwrap();
        }
        let count = |store: &Store| -> i64 {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM view_preferences", [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        assert_eq!(count(&store), VIEW_PREFERENCES_MAX);
        assert_eq!(store.view_preference(profile).unwrap(), None);
        assert!(
            store
                .view_preference(&format!("{:016x}", 0))
                .unwrap()
                .is_some()
        );

        // A row unused for 90 days goes with the next write.
        let later = 200 + VIEW_PREFERENCES_KEEP_MS;
        store
            .set_view_preference(profile, &ViewChange::Ui("{}".into()), later)
            .unwrap();
        assert_eq!(count(&store), 1);
        drop(store);

        // The read-only path needs no socket store; a missing file is None.
        assert_eq!(
            Store::view_preference_readonly(&dir.join("no-such.sock"), profile).unwrap(),
            None
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn draft_owner(run: &str) -> super::super::composer_drafts::Owner {
        super::super::composer_drafts::Owner {
            endpoint_key: "local".into(),
            pane: "%4".into(),
            boot: "b1".into(),
            generation: "1".into(),
            run: run.into(),
            provider: "codex".into(),
            label: "builder".into(),
        }
    }

    fn kept(saved: super::super::composer_drafts::Saved) -> (String, u64) {
        match saved {
            super::super::composer_drafts::Saved::Kept { id, revision } => (id, revision),
            other => panic!("expected a kept draft, got {other:?}"),
        }
    }

    #[test]
    fn composer_drafts_refuse_stale_writes_and_hold_text_across_runs() {
        use super::super::composer_drafts::{Base, Drafts, Saved};
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let profile = "0123456789abcdef";
        let other = "fedcba9876543210";
        let owner = draft_owner("run-1");
        assert_eq!(store.composer_drafts(profile).unwrap(), Drafts::default());
        assert_eq!(
            store
                .save_composer_draft(profile, &owner, None, " \n", &[], 1)
                .unwrap(),
            Saved::Cleared
        );
        let (id, revision) = kept(
            store
                .save_composer_draft(profile, &owner, None, "첫 줄", &["/tmp/a.png".into()], 2)
                .unwrap(),
        );
        assert_eq!(revision, 1);
        // A second composer that opened without this draft cannot add another.
        let taken = store
            .save_composer_draft(profile, &owner, None, "other", &[], 3)
            .unwrap_err();
        assert!(taken.starts_with("draft_conflict:"), "{taken}");
        // Another terminal keeps its own draft for the same run.
        kept(
            store
                .save_composer_draft(other, &owner, None, "theirs", &[], 3)
                .unwrap(),
        );

        let first = Base {
            id: &id,
            revision: 1,
        };
        assert_eq!(
            kept(
                store
                    .save_composer_draft(profile, &owner, Some(first), "첫 줄\n둘째 줄", &[], 4)
                    .unwrap()
            ),
            (id.clone(), 2)
        );
        // A composer still at revision 1 changes nothing.
        let stale = store
            .save_composer_draft(profile, &owner, Some(first), "stale", &[], 5)
            .unwrap_err();
        assert!(stale.starts_with("draft_conflict:"), "{stale}");
        let stale = store.discard_composer_draft(profile, first).unwrap_err();
        assert!(stale.starts_with("draft_conflict:"), "{stale}");
        // Another terminal cannot reach this draft by its ID.
        let foreign = store
            .save_composer_draft(
                other,
                &owner,
                Some(Base {
                    id: &id,
                    revision: 2,
                }),
                "x",
                &[],
                5,
            )
            .unwrap_err();
        assert!(foreign.starts_with("draft_conflict:"), "{foreign}");
        let drafts = store.composer_drafts(profile).unwrap();
        assert_eq!(drafts.damaged, []);
        assert_eq!(drafts.drafts.len(), 1);
        let row = &drafts.drafts[0];
        assert_eq!(
            (
                row.body.as_str(),
                row.revision,
                row.created_ms,
                row.updated_ms
            ),
            ("첫 줄\n둘째 줄", 2, 2, 4)
        );
        assert!(row.attachments.is_empty());
        assert_eq!(row.owner, owner);

        // After a restart the run is new, and a save names the old draft's
        // run only through adoption.
        let next = draft_owner("run-2");
        let second = Base {
            id: &id,
            revision: 2,
        };
        let moved = store
            .save_composer_draft(profile, &next, Some(second), "x", &[], 6)
            .unwrap_err();
        assert!(moved.starts_with("draft_conflict:"), "{moved}");
        let (fresh, fresh_revision) = kept(
            store
                .save_composer_draft(profile, &next, None, "new run", &[], 7)
                .unwrap(),
        );
        let busy = store
            .adopt_composer_draft(profile, second, &next, 8)
            .unwrap_err();
        assert!(busy.starts_with("draft_conflict:"), "{busy}");
        let fresh_base = Base {
            id: &fresh,
            revision: fresh_revision,
        };
        store.discard_composer_draft(profile, fresh_base).unwrap();
        store.discard_composer_draft(profile, fresh_base).unwrap();
        assert!(
            store
                .adopt_composer_draft(profile, first, &next, 9)
                .unwrap_err()
                .starts_with("draft_conflict:")
        );
        assert_eq!(
            kept(
                store
                    .adopt_composer_draft(profile, second, &next, 9)
                    .unwrap()
            ),
            (id.clone(), 3)
        );
        let third = Base {
            id: &id,
            revision: 3,
        };
        assert_eq!(
            kept(
                store
                    .adopt_composer_draft(profile, third, &next, 10)
                    .unwrap()
            ),
            (id.clone(), 3)
        );
        let adopted = &store.composer_drafts(profile).unwrap().drafts[0];
        assert_eq!(
            (adopted.owner.run.as_str(), adopted.body.as_str()),
            ("run-2", "첫 줄\n둘째 줄")
        );

        // Emptying the composer removes its draft and only that one.
        assert_eq!(
            store
                .save_composer_draft(profile, &next, Some(third), "", &[], 11)
                .unwrap(),
            Saved::Cleared
        );
        assert!(store.composer_drafts(profile).unwrap().drafts.is_empty());
        assert_eq!(store.composer_drafts(other).unwrap().drafts.len(), 1);
        let gone = store
            .save_composer_draft(profile, &next, Some(third), "late", &[], 12)
            .unwrap_err();
        assert!(gone.starts_with("draft_conflict:"), "{gone}");
        // Emptying a composer whose draft went elsewhere leaves nothing to keep.
        assert_eq!(
            store
                .save_composer_draft(profile, &next, Some(third), "", &[], 12)
                .unwrap(),
            Saved::Cleared
        );
        drop(store);
        // The read-only path finds the drafts in a real store, reads no table
        // as none, and reports a store it cannot open or a missing socket.
        let path = dir.join("ops.sqlite3");
        let read = |path: &Path| {
            let metadata = fs::symlink_metadata(path).unwrap();
            Store::composer_drafts_in(Store::readonly_at(path.to_owned(), &metadata)?, other)
        };
        assert_eq!(read(&path).unwrap().drafts[0].body, "theirs");
        Store::open_path(&path)
            .unwrap()
            .conn
            .execute_batch("DROP TABLE composer_drafts")
            .unwrap();
        assert_eq!(read(&path).unwrap(), Drafts::default());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(read(&path).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let missing =
            Store::composer_drafts_readonly(&dir.join("no-such.sock"), profile).unwrap_err();
        assert!(missing.starts_with("server socket"), "{missing}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn composer_drafts_refuse_past_quota_and_report_damaged_rows() {
        use super::super::composer_drafts::{BODY_BYTES, Base};
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let profile = "0123456789abcdef";
        for index in 0..DRAFTS_PROFILE_ITEMS {
            let owner = draft_owner(&format!("run-{index}"));
            kept(
                store
                    .save_composer_draft(profile, &owner, None, "x", &[], 1)
                    .unwrap(),
            );
        }
        let full = store
            .save_composer_draft(profile, &draft_owner("run-extra"), None, "x", &[], 2)
            .unwrap_err();
        assert!(full.starts_with("draft_quota:"), "{full}");
        let count = |store: &Store| -> i64 {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM composer_drafts", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count(&store), DRAFTS_PROFILE_ITEMS);

        // Bytes count too: 15 full bodies fit in 2 MiB, a 16th does not, and
        // growing a kept draft past the quota is refused.
        let heavy = "fedcba9876543210";
        let body = "x".repeat(BODY_BYTES);
        let mut last = None;
        for index in 0..15 {
            let owner = draft_owner(&format!("heavy-{index}"));
            last = Some(kept(
                store
                    .save_composer_draft(heavy, &owner, None, &body, &[], 3)
                    .unwrap(),
            ));
        }
        let over = store
            .save_composer_draft(heavy, &draft_owner("heavy-15"), None, &body, &[], 4)
            .unwrap_err();
        assert!(over.starts_with("draft_quota:"), "{over}");
        let small = kept(
            store
                .save_composer_draft(heavy, &draft_owner("heavy-15"), None, "x", &[], 4)
                .unwrap(),
        );
        let grow = store
            .save_composer_draft(
                heavy,
                &draft_owner("heavy-15"),
                Some(Base {
                    id: &small.0,
                    revision: small.1,
                }),
                &body,
                &[],
                5,
            )
            .unwrap_err();
        assert!(grow.starts_with("draft_quota:"), "{grow}");
        // Replacing a full draft with one of the same size fits.
        let (id, revision) = last.unwrap();
        kept(
            store
                .save_composer_draft(
                    heavy,
                    &draft_owner("heavy-14"),
                    Some(Base { id: &id, revision }),
                    &body,
                    &[],
                    6,
                )
                .unwrap(),
        );

        // A row this reader cannot read is reported apart, not overwritten.
        store
            .conn
            .execute("UPDATE composer_drafts SET attachments = 'not json' WHERE profile = ?1 AND run = 'run-0'", [profile])
            .unwrap();
        let drafts = store.composer_drafts(profile).unwrap();
        assert_eq!(drafts.drafts.len() as i64, DRAFTS_PROFILE_ITEMS - 1);
        assert_eq!(drafts.damaged.len(), 1);
        let damaged = &drafts.damaged[0];
        assert!(damaged.error.contains("attachments"), "{}", damaged.error);
        let taken = store
            .save_composer_draft(profile, &draft_owner("run-0"), None, "x", &[], 7)
            .unwrap_err();
        assert!(taken.starts_with("draft_conflict:"), "{taken}");
        store
            .discard_composer_draft(
                profile,
                Base {
                    id: &damaged.id,
                    revision: damaged.revision,
                },
            )
            .unwrap();
        assert!(store.composer_drafts(profile).unwrap().damaged.is_empty());

        // A column of the wrong type or an impossible revision damages only
        // its own row, and no save or adoption writes over it.
        store
            .conn
            .execute(
                "UPDATE composer_drafts SET body = X'ff' WHERE profile = ?1 AND run = 'run-1'",
                [profile],
            )
            .unwrap();
        store
            .conn
            .execute(
                "UPDATE composer_drafts SET revision = -1 WHERE profile = ?1 AND run = 'run-2'",
                [profile],
            )
            .unwrap();
        let drafts = store.composer_drafts(profile).unwrap();
        assert_eq!(drafts.drafts.len() as i64, DRAFTS_PROFILE_ITEMS - 3);
        assert_eq!(drafts.damaged.len(), 2);
        let errors: Vec<&str> = drafts
            .damaged
            .iter()
            .map(|row| row.error.as_str())
            .collect();
        assert!(
            errors
                .iter()
                .any(|error| error.contains("body is not text")),
            "{errors:?}"
        );
        assert!(
            errors.iter().any(|error| error.contains("revision")),
            "{errors:?}"
        );
        // The row is refused before its run is compared, so any owner shows it.
        let owner = draft_owner("run-1");
        for damaged in &drafts.damaged {
            let base = Base {
                id: &damaged.id,
                revision: damaged.revision,
            };
            let save = store
                .save_composer_draft(profile, &owner, Some(base), "new", &[], 8)
                .unwrap_err();
            assert!(save.starts_with("draft_damaged:"), "{save}");
            let adopt = store
                .adopt_composer_draft(profile, base, &draft_owner("run-new"), 8)
                .unwrap_err();
            assert!(adopt.starts_with("draft_damaged:"), "{adopt}");
            store.discard_composer_draft(profile, base).unwrap();
        }
        assert!(store.composer_drafts(profile).unwrap().damaged.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn feature_migrations_apply_once_in_any_order() {
        let dir = temp();
        let path = dir.join("ops.sqlite3");
        let mut store = Store::open_path(&path).unwrap();
        let first = [
            ("alpha", "CREATE TABLE alpha (x)"),
            ("beta", "CREATE TABLE beta (x)"),
        ];
        apply_features(&mut store.conn, &first, 1).unwrap();
        let second = [
            ("gamma", "CREATE TABLE gamma (x)"),
            ("beta", "CREATE TABLE beta (x)"),
            ("alpha", "CREATE TABLE alpha (x)"),
        ];
        apply_features(&mut store.conn, &second, 2).unwrap();
        apply_features(&mut store.conn, &second, 3).unwrap();
        assert_eq!(
            store.status().unwrap()["features"],
            json!([
                "alpha",
                "arenas",
                "beta",
                "cache_warmth",
                "circuit_breakers",
                "collision_snapshots",
                "composer_drafts",
                "dvr_turns",
                "extensions",
                "focus_shield",
                "gamma",
                "inbox",
                "notify",
                "operations_compaction",
                "permission_audit_log",
                "permission_policies",
                "prompt_queue",
                "provider_secrets",
                "remote_links",
                "restore_plans",
                "schedules",
                "turn_audits",
                "view_preferences",
                "workspace_closures"
            ])
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_bytes_counts_pages_in_use() {
        let dir = temp();
        let store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let live = live_bytes(&store.conn).unwrap();
        assert!(live > 0 && live < SOFT_BYTES);
        store.check_wal_pressure().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    fn event<'a>(source_ref: &'a str, run: &'a str, kind: &'a str, at: u64) -> InboxEvent<'a> {
        InboxEvent {
            source: "hook:opencode",
            source_ref,
            provider: "opencode",
            pane: "%1",
            run,
            revision: None,
            kind,
            native_ref: Some(source_ref),
            summary: Some(json!({"tool": "bash"})),
            observed_ms: at,
        }
    }

    fn unread(store: &Store) -> Vec<String> {
        store.inbox(false, 100).unwrap()["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["native_ref"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    #[test]
    fn the_inbox_records_nothing_until_enabled_and_each_key_once() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        assert_eq!(
            store
                .record_event(&event("p1", "r1", "approval_requested", 10))
                .unwrap(),
            None
        );
        store.set_inbox_enabled(true).unwrap();
        let first = store
            .record_event(&event("p1", "r1", "approval_requested", 10))
            .unwrap();
        assert!(first.is_some());
        assert_eq!(
            store
                .record_event(&event("p1", "r1", "approval_requested", 11))
                .unwrap(),
            None
        );
        assert_eq!(unread(&store), ["p1"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_resolution_before_its_request_makes_the_request_arrive_resolved() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        store
            .resolve_event("hook:opencode", "p2", "replied", 5)
            .unwrap();
        store
            .record_event(&event("p2", "r1", "approval_requested", 6))
            .unwrap();
        store
            .record_event(&event("p3", "r1", "approval_requested", 7))
            .unwrap();
        assert_eq!(unread(&store), ["p3"]);
        store
            .resolve_event("hook:opencode", "p3", "replied", 8)
            .unwrap();
        assert!(unread(&store).is_empty());
        let all = store.inbox(true, 100).unwrap();
        assert_eq!(all["events"][0]["resolution"], "replied");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reading_all_keeps_later_events_unread_and_runs_ack_through_a_revision() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        store.record_event(&event("a", "r1", "blocked", 1)).unwrap();
        let fence = store.read_all(None).unwrap();
        store.record_event(&event("b", "r1", "blocked", 2)).unwrap();
        assert_eq!(unread(&store), ["b"]);
        // A stale reader cannot move the fence backwards.
        assert_eq!(store.read_all(Some(1)).unwrap(), fence);
        let screen = |source_ref, revision, at| InboxEvent {
            source: "screen",
            revision: Some(revision),
            ..event(source_ref, "r2", "blocked", at)
        };
        store.record_event(&screen("r2:9", 9, 3)).unwrap();
        store.record_event(&screen("r2:10", 10, 4)).unwrap();
        assert_eq!(store.ack_run("r2", Through::Before(3), 5).unwrap(), 1);
        assert_eq!(unread(&store), ["b", "r2:10"]);
        let missing = store.ack_events(&[999], 6).unwrap();
        assert_eq!(missing, [999]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn instance_bound_read_all_refuses_a_replacement_without_moving_its_fence() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        store
            .record_event(&event("result", "run-1", "error", 10))
            .unwrap();
        let captured = store.instance().unwrap();
        let seq = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap()
            .events[0]
            .seq;
        store
            .conn
            .execute(
                "UPDATE meta SET value = ?1 WHERE name = 'instance'",
                [captured + 1],
            )
            .unwrap();

        assert!(
            store
                .read_all_in_instance(captured, seq)
                .unwrap_err()
                .starts_with("store_replaced:")
        );
        let fence: i64 = store
            .conn
            .query_row(
                "SELECT value FROM meta WHERE name = 'inbox_fence'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fence, 0);
        let replacement = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert_eq!(replacement.unseen, 1);
        assert_eq!(replacement.total, 1);
        assert_eq!(store.read_all_in_instance(captured + 1, seq).unwrap(), seq);
        let read = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert_eq!(read.unseen, 0);
        assert_eq!(read.total, 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attention_keeps_read_requests_but_removes_read_results_and_includes_unknowns() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        for (key, run, kind) in [
            ("request", "request-run", "approval_requested"),
            ("result", "result-run", "turn_completed"),
            ("returned", "returned-run", "returned_idle"),
            ("unknown", "unknown-run", "operation_unknown"),
        ] {
            let mut observed = event(key, run, kind, 10);
            if kind == "operation_unknown" {
                observed.source = "operation";
                observed.provider = "";
            }
            store.record_event(&observed).unwrap();
        }
        let instance = store.instance().unwrap();
        let page = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert_eq!(page.instance, Some(instance));
        assert_eq!(page.total, 4);
        assert_eq!(page.unseen, 4);
        assert_eq!(
            page.events
                .iter()
                .map(|item| item.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "approval_requested",
                "turn_completed",
                "returned_idle",
                "operation_unknown"
            ]
        );
        assert!(
            page.events.iter().all(|item| item.kind != "idle"),
            "ordinary idle is not inferred as an attention event"
        );
        let request = page.events[0].target(instance);
        let result = page.events[1].target(instance);
        let returned = page.events[2].target(instance);
        let unknown = page.events[3].target(instance);
        for target in [&request, &result, &returned, &unknown] {
            store.ack_inbox_target(target, 20).unwrap();
        }

        let read = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert_eq!(read.unseen, 0);
        assert_eq!(read.total, 1);
        assert_eq!(read.events[0].kind, "approval_requested");
        store.verify_inbox_target(&request, true).unwrap();
        assert!(
            store
                .verify_inbox_target(&result, true)
                .unwrap_err()
                .starts_with("target_absent:")
        );
        store.verify_inbox_target(&result, false).unwrap();
        store
            .record_event(&event("request-2", "request-run-2", "question_asked", 30))
            .unwrap();
        store
            .record_event(&event("result-2", "result-run-2", "error", 30))
            .unwrap();
        store.read_all(None).unwrap();
        let fenced = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert_eq!(fenced.unseen, 0);
        assert_eq!(
            fenced
                .events
                .iter()
                .map(|item| item.kind.as_str())
                .collect::<Vec<_>>(),
            ["approval_requested", "question_asked"]
        );
        assert_eq!(
            store.inbox(true, 100).unwrap()["events"]
                .as_array()
                .unwrap()
                .len(),
            6
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn attention_pages_more_than_one_hundred_under_a_fixed_ceiling() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        for index in 0..250 {
            store
                .record_event(&event(
                    &format!("result-{index}"),
                    &format!("run-{index}"),
                    "error",
                    10,
                ))
                .unwrap();
        }
        let first = store
            .inbox_attention_page(&AttentionQuery {
                limit: 100,
                ..AttentionQuery::default()
            })
            .unwrap();
        assert_eq!(first.events.len(), 100);
        assert_eq!(first.total, 250);
        assert_eq!(first.unseen, 250);
        assert!(!first.has_before && first.has_after);
        let instance = first.instance.unwrap();
        let ceiling = first.ceiling;

        let late = store
            .record_event(&event("late", "late-run", "error", 11))
            .unwrap()
            .unwrap();
        let mut collected = first.events.clone();
        let mut after = collected.last().unwrap().seq;
        loop {
            let page = store
                .inbox_attention_page(&AttentionQuery {
                    after: Some(after),
                    limit: 100,
                    ceiling: Some(ceiling),
                    instance: Some(instance),
                    ..AttentionQuery::default()
                })
                .unwrap();
            assert_eq!(page.ceiling, ceiling);
            assert_eq!(page.total, 250);
            assert_eq!(page.unseen, 251);
            collected.extend(page.events.clone());
            if !page.has_after {
                break;
            }
            after = page.events.last().unwrap().seq;
        }
        assert_eq!(collected.len(), 250);
        assert!(!collected.iter().any(|item| item.id == late));
        assert!(collected.windows(2).all(|pair| pair[0].seq < pair[1].seq));

        let third_page_start = collected[200].seq;
        let previous = store
            .inbox_attention_page(&AttentionQuery {
                before: Some(third_page_start),
                limit: 100,
                ceiling: Some(ceiling),
                instance: Some(instance),
                ..AttentionQuery::default()
            })
            .unwrap();
        assert_eq!(previous.events, collected[100..200]);
        assert!(previous.has_before && previous.has_after);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rearmed_incidents_and_store_replacements_refuse_old_targets() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let end = |at| InboxEvent {
            source: "hook:claude",
            ..event("turn_completed:r1:p1", "r1", "turn_completed", at)
        };
        store.record_event(&end(10)).unwrap();
        let instance = store.instance().unwrap();
        let old = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap()
            .events[0]
            .target(instance);
        store
            .resolve_run("r1", &["turn_completed"], "next_turn", 20)
            .unwrap();
        store.record_event(&end(30)).unwrap();
        let fresh = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap()
            .events[0]
            .target(instance);
        assert_eq!(fresh.id, old.id);
        assert!(fresh.seq > old.seq);
        assert!(
            store
                .verify_inbox_target(&old, false)
                .unwrap_err()
                .starts_with("identity_mismatch:")
        );
        assert!(
            store
                .ack_inbox_target(&old, 40)
                .unwrap_err()
                .starts_with("identity_mismatch:")
        );
        assert_eq!(
            store
                .inbox_attention_page(&AttentionQuery::default())
                .unwrap()
                .unseen,
            1
        );
        store.ack_inbox_target(&fresh, 41).unwrap();
        assert_eq!(
            store
                .inbox_attention_page(&AttentionQuery::default())
                .unwrap()
                .total,
            0
        );

        let replaced = InboxTarget {
            instance: instance + 1,
            ..fresh
        };
        assert!(
            store
                .verify_inbox_target(&replaced, false)
                .unwrap_err()
                .starts_with("store_replaced:")
        );
        assert!(
            store
                .ack_inbox_target(&replaced, 42)
                .unwrap_err()
                .starts_with("store_replaced:")
        );
        assert!(
            store
                .inbox_attention_page(&AttentionQuery {
                    instance: Some(instance + 1),
                    ..AttentionQuery::default()
                })
                .unwrap_err()
                .starts_with("store_replaced:")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disabled_attention_reads_are_empty_and_do_not_change_siblings() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let before = store.status().unwrap();
        let page = store
            .inbox_attention_page(&AttentionQuery::default())
            .unwrap();
        assert!(!page.enabled);
        assert_eq!(page.instance, Some(store.instance().unwrap()));
        assert_eq!(page.total, 0);
        assert_eq!(page.unseen, 0);
        assert!(page.events.is_empty());
        assert_eq!(store.status().unwrap(), before);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_inbox_keeps_its_cap_and_counts_dropped_unread_events() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        for index in 0..(INBOX_KEEP + 3) {
            let key = format!("k{index}");
            store
                .record_event(&event(&key, "r1", "blocked", 100))
                .unwrap();
        }
        let inbox = store.inbox(true, 10).unwrap();
        assert_eq!(inbox["dropped"], 3);
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM inbox_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, INBOX_KEEP);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unknown_outcome_becomes_an_inbox_event() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 101).unwrap();
        let inbox = store.inbox(false, 10).unwrap();
        assert_eq!(inbox["events"][0]["kind"], "operation_unknown");
        assert_eq!(inbox["events"][0]["native_ref"], "run:r1/prompt/1");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn settling_an_unknown_outcome_resolves_its_event_and_inbox_failures_never_fail_it() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 100).unwrap());
        let unknown = store.finish(&ticket, UNKNOWN, "test", None, 101).unwrap();
        assert_eq!(unread(&store), ["run:r1/prompt/1"]);
        store
            .settle_unknown(&unknown, "user_confirmed_delivered", "user", None, 102)
            .unwrap();
        assert!(unread(&store).is_empty());
        assert_eq!(
            store.inbox(true, 10).unwrap()["events"][0]["resolution"],
            "settled"
        );

        store.conn.execute("DROP TABLE inbox_events", []).unwrap();
        let other = NewOperation {
            id: "2",
            ..request("d2")
        };
        let ticket = dispatch(store.admit(&other, json!({}), 200).unwrap());
        let record = store.finish(&ticket, UNKNOWN, "test", None, 201).unwrap();
        assert_eq!(record.state, UNKNOWN);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_hook_turn_end_resolves_the_run_and_replaces_screen_returns_to_idle() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let screen = |source_ref, kind, at| InboxEvent {
            source: "screen",
            ..event(source_ref, "r1", kind, at)
        };
        store
            .record_event(&event("ask", "r1", "approval_requested", 1))
            .unwrap();
        store
            .record_event(&screen("r1:4", "returned_idle", 2))
            .unwrap();
        store
            .record_event(&event("turn-1", "r1", "turn_completed", 3))
            .unwrap();
        assert_eq!(unread(&store), ["turn-1"]);
        // Without a time window: the run's turn ends come from the hook.
        assert_eq!(
            store
                .record_event(&screen("r1:6", "returned_idle", 600_000))
                .unwrap(),
            None
        );
        // The same turn ending again still resolves what it raised since.
        store
            .record_event(&event("ask-2", "r1", "approval_requested", 600_000))
            .unwrap();
        store
            .record_event(&event("turn-1", "r1", "turn_completed", 600_001))
            .unwrap();
        assert_eq!(unread(&store), ["turn-1"]);
        // Another run still gets screen events.
        assert!(
            store
                .record_event(&InboxEvent {
                    source: "screen",
                    ..event("r2:1", "r2", "returned_idle", 600_001)
                })
                .unwrap()
                .is_some()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn notifications_claim_each_new_event_once_per_route() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let kinds = ["approval_requested".to_owned(), "turn_completed".to_owned()];
        let routes = ["tmux".to_owned(), "hook".to_owned()];
        // A run per event: a turn's end resolves what the same run asked.
        let record = |store: &mut Store, key: &str, kind: &str, at: u64| {
            store
                .record_event(&event(key, key, kind, at))
                .unwrap()
                .unwrap()
        };
        // Notifications need the inbox, and the inbox stays while they are on.
        assert!(
            store
                .set_notify(true, &[])
                .unwrap_err()
                .starts_with("inbox_in_use")
        );
        store.set_inbox_enabled(true).unwrap();
        record(&mut store, "before", "approval_requested", 1_000);
        store
            .set_notify(true, &[("PATH".into(), "/bin".into())])
            .unwrap();
        assert!(
            store
                .set_inbox_enabled(false)
                .unwrap_err()
                .starts_with("inbox_in_use")
        );
        // Nothing recorded before they were switched on is sent.
        let claim = store.notify_claim(&kinds, &routes, 0, 2_000).unwrap();
        assert!(claim.events.is_empty() && claim.stale == 0);
        let fresh = record(&mut store, "fresh", "approval_requested", 10_000);
        record(&mut store, "other", "error", 10_000);
        record(&mut store, "old", "turn_completed", 100);
        let read = record(&mut store, "read", "approval_requested", 10_000);
        store.ack_events(&[read], 10_001).unwrap();
        let claim = store.notify_claim(&kinds, &routes, 5_000, 20_000).unwrap();
        assert_eq!(claim.events.len(), 1);
        assert_eq!(claim.events[0].id, fresh);
        let rows: Vec<&str> = claim.events[0]
            .rows
            .iter()
            .map(|(route, _)| route.as_str())
            .collect();
        assert_eq!(rows, ["tmux", "hook"]);
        assert_eq!(claim.stale, 1);
        // Claimed once: a second pass finds nothing.
        let again = store.notify_claim(&kinds, &routes, 5_000, 20_000).unwrap();
        assert!(again.events.is_empty() && again.stale == 0);
        // The cursor reaches `store_seq`, so the next pass reads only meta.
        let seqs = |store: &Store| -> (i64, i64) {
            store
                .conn
                .query_row(
                    "SELECT (SELECT value FROM meta WHERE name = 'notify_seq'),
                            (SELECT value FROM meta WHERE name = 'store_seq')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
        };
        let (cursor, latest) = seqs(&store);
        assert_eq!(cursor, latest);
        store
            .notify_outcome(&[claim.events[0].rows[0].1], "sent")
            .unwrap();
        let status = store.notify_status().unwrap();
        assert_eq!(status["interrupted"], 1);
        assert_eq!(status["recent"].as_array().unwrap().len(), 4);
        // Switched on again: the cursor stays, the environment is replaced.
        store
            .set_notify(true, &[("HOME".into(), "/h".into())])
            .unwrap();
        assert_eq!(
            store.notify_env().unwrap(),
            [("HOME".to_owned(), "/h".to_owned())]
        );
        // Off: nothing is claimed and the cursor does not move.
        store.set_notify(false, &[]).unwrap();
        record(&mut store, "while-off", "approval_requested", 30_000);
        assert!(
            store
                .notify_claim(&kinds, &routes, 0, 30_000)
                .unwrap()
                .events
                .is_empty()
        );
        store.set_notify(true, &[]).unwrap();
        assert!(
            store
                .notify_claim(&kinds, &routes, 0, 30_000)
                .unwrap()
                .events
                .is_empty()
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_due_time_is_claimed_once_and_a_late_one_is_missed() {
        use crate::schedule::Missed;
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let action = json!({"kind": "start"});
        let row = store
            .schedule_add("nightly", "every:60", &action, 1_000)
            .unwrap();
        assert!(
            store
                .schedule_add("nightly", "every:60", &action, 1_000)
                .unwrap_err()
                .starts_with("schedule_exists")
        );
        let claim = store
            .schedule_record(row.id, row.changed_ms, None, Some(61_000), 61_500)
            .unwrap();
        assert_eq!(
            claim,
            ScheduleClaim {
                run: Some(61_000),
                event: false
            }
        );
        // Another look, or another process, finds it taken.
        let again = store
            .schedule_record(row.id, row.changed_ms, None, Some(61_000), 61_600)
            .unwrap();
        assert_eq!(again.run, None);
        store
            .schedule_finish(row.id, 61_000, "done", &json!({"ok": true}), 62_000)
            .unwrap();
        // Past the grace when claimed: missed, with an inbox event.
        let late = store
            .schedule_record(
                row.id,
                row.changed_ms,
                Some(Missed {
                    due_ms: 121_000,
                    count: 1,
                    at_least: false,
                }),
                Some(181_000),
                181_000 + 60_001,
            )
            .unwrap();
        assert_eq!(
            late,
            ScheduleClaim {
                run: None,
                event: true
            }
        );
        let runs = store.schedule_runs("nightly", 10).unwrap();
        let states: Vec<(i64, &str)> = runs
            .iter()
            .map(|run| {
                (
                    run["due_ms"].as_i64().unwrap(),
                    run["state"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(states, [(181_000, "missed"), (61_000, "done")]);
        assert_eq!(runs[0]["result"]["missed"], 2);
        let events = store.inbox(false, 10).unwrap();
        assert_eq!(events["events"][0]["kind"], "missed_schedule");
        // Switched off and on: what was read before applies to nothing.
        store
            .schedule_set_enabled("nightly", false, 200_000)
            .unwrap();
        store
            .schedule_set_enabled("nightly", true, 200_001)
            .unwrap();
        let stale = store
            .schedule_record(row.id, row.changed_ms, None, Some(241_000), 241_000)
            .unwrap();
        assert_eq!(stale, ScheduleClaim::default());
        // A run a coordinator left behind is unknown, never run again.
        let fresh = store.schedules().unwrap().remove(0);
        store
            .schedule_record(fresh.id, fresh.changed_ms, None, Some(241_000), 241_000)
            .unwrap();
        assert_eq!(store.schedule_settle(241_001, 250_000).unwrap(), 1);
        store
            .schedule_finish(fresh.id, 241_000, "done", &json!({}), 251_000)
            .unwrap();
        assert_eq!(
            store.schedule_runs("nightly", 1).unwrap()[0]["state"],
            "unknown"
        );
        store.schedule_remove("nightly").unwrap();
        assert!(
            store
                .schedule_runs("nightly", 1)
                .unwrap_err()
                .starts_with("schedule_absent")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn merged_endpoint_events_follow_the_endpoint_and_the_link() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let link = store
            .link_set("build", true, Some("/agent.sock"), None, 1)
            .unwrap();
        let item = |id: i64, seq: i64, kind: &str| {
            json!({"id": id, "seq": seq, "kind": kind, "provider": "codex", "pane": "%3",
                   "run": "r1", "observed_ms": 1000, "read": false, "resolution": null,
                   "agent": "reviewer", "summary": {"tool": "Bash"}})
        };
        let merged = |store: &Store, all: bool| -> Vec<(String, Option<String>)> {
            store.inbox(all, 100).unwrap()["events"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|event| event["source"] == "endpoint:build")
                .map(|event| {
                    (
                        event["pane"].as_str().unwrap().to_owned(),
                        event["resolution"].as_str().map(str::to_owned),
                    )
                })
                .collect()
        };
        let added = store
            .link_merge(
                "build",
                link.revision,
                7,
                &[item(1, 10, "blocked")],
                10,
                0,
                true,
                2,
            )
            .unwrap();
        assert_eq!(added, Some(1));
        assert_eq!(merged(&store, false), [("build::%3".to_owned(), None)]);
        let event = store.inbox(false, 10).unwrap()["events"][0].clone();
        assert_eq!(event["summary"]["endpoint_agent"], "build::reviewer");
        // The same rows again (a reconnect's seed) add nothing.
        assert_eq!(
            store
                .link_merge(
                    "build",
                    link.revision,
                    7,
                    &[item(1, 10, "blocked")],
                    10,
                    0,
                    true,
                    3
                )
                .unwrap(),
            Some(0)
        );
        // An older connection's batch never moves the cursor back.
        assert_eq!(
            store
                .link_merge("build", link.revision, 7, &[], 5, 0, false, 3)
                .unwrap(),
            Some(0)
        );
        // A re-armed event: the earlier copy is superseded.
        store
            .link_merge(
                "build",
                link.revision,
                7,
                &[item(1, 12, "blocked")],
                12,
                0,
                false,
                4,
            )
            .unwrap();
        let all = merged(&store, true);
        assert_eq!(all.len(), 2);
        assert!(all.contains(&("build::%3".to_owned(), Some("superseded".to_owned()))));
        // Settled there: settled here.
        assert_eq!(store.link_open("build", 7, 12, &[], 5).unwrap(), 1);
        assert_eq!(merged(&store, false), []);
        // Down long enough: settled; a later seed reopens what is still open.
        store
            .link_merge(
                "build",
                link.revision,
                7,
                &[item(2, 13, "approval_requested")],
                13,
                0,
                false,
                6,
            )
            .unwrap();
        store
            .link_settle("build", "remote_disconnected", 7)
            .unwrap();
        assert_eq!(merged(&store, false), []);
        store
            .link_merge(
                "build",
                link.revision,
                7,
                &[item(2, 13, "approval_requested")],
                13,
                0,
                true,
                8,
            )
            .unwrap();
        assert_eq!(merged(&store, false).len(), 1);
        // A new store there settles what came from the old one.
        store
            .link_merge(
                "build",
                link.revision,
                8,
                &[item(1, 2, "error")],
                2,
                0,
                true,
                9,
            )
            .unwrap();
        let resolutions: Vec<Option<String>> =
            merged(&store, true).into_iter().map(|(_, r)| r).collect();
        assert!(resolutions.contains(&Some("remote_replaced".to_owned())));
        // Another revision (disconnect, connect) refuses the old work.
        let link = store.link_set("build", false, None, None, 10).unwrap();
        assert_eq!(
            store
                .link_merge(
                    "build",
                    link.revision - 1,
                    8,
                    &[item(3, 3, "error")],
                    3,
                    0,
                    false,
                    11
                )
                .unwrap(),
            None
        );
        assert_eq!(merged(&store, false), []);
        // Disconnecting keeps the recorded agent socket; connecting replaces it.
        assert_eq!(
            store.links().unwrap()[0].ssh_auth_sock.as_deref(),
            Some("/agent.sock")
        );
        store.link_set("build", true, None, None, 12).unwrap();
        assert_eq!(store.links().unwrap()[0].ssh_auth_sock, None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolutions_are_kept_only_for_requests_not_seen_yet() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        let resolutions = |store: &Store| -> i64 {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM inbox_resolutions", [], |row| {
                    row.get(0)
                })
                .unwrap()
        };
        store
            .resolve_event("hook:opencode", "off", "replied", 1)
            .unwrap();
        assert_eq!(resolutions(&store), 0);
        store.set_inbox_enabled(true).unwrap();
        store
            .record_event(&event("p1", "r1", "approval_requested", 2))
            .unwrap();
        store
            .resolve_run("r1", &["approval_requested"], "left_blocked", 3)
            .unwrap();
        store
            .resolve_event("hook:opencode", "p1", "replied", 4)
            .unwrap();
        assert_eq!(resolutions(&store), 0);
        for index in 0..(INBOX_KEEP + 2) {
            store
                .resolve_event("hook:opencode", &format!("early{index}"), "replied", 5)
                .unwrap();
        }
        assert_eq!(resolutions(&store), INBOX_KEEP);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_ended_run_resolves_only_events_seen_before_it_ended() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        store
            .record_event(&event("a", "r1", "blocked", 10))
            .unwrap();
        store
            .record_event(&event("b", "r1", "blocked", 30))
            .unwrap();
        store
            .record_event(&event("c", "r2", "blocked", 10))
            .unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 5).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 6).unwrap();
        let mut runs = store.open_runs().unwrap();
        runs.sort();
        assert_eq!(runs, ["r1", "r2"]);
        assert_eq!(store.resolve_ended_run("r1", 20, 40).unwrap(), 1);
        assert_eq!(unread(&store), ["b", "c", "run:r1/prompt/1"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn run_reads_stop_at_what_was_shown_and_skip_unknown_outcomes() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        store
            .record_event(&event("p1", "r1", "approval_requested", 10))
            .unwrap();
        store
            .record_event(&event("p2", "r1", "approval_requested", 20))
            .unwrap();
        let ticket = dispatch(store.admit(&request("d1"), json!({}), 5).unwrap());
        store.finish(&ticket, UNKNOWN, "test", None, 6).unwrap();
        assert_eq!(store.inbox_unseen_count().unwrap(), 3);
        // A client that showed only p1 (seq 1) reads only p1.
        let p1_seq: i64 = store
            .conn
            .query_row(
                "SELECT store_seq FROM inbox_events WHERE source_ref = 'p1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(store.ack_run("r1", Through::Seq(p1_seq), 30).unwrap(), 1);
        assert_eq!(unread(&store), ["p2", "run:r1/prompt/1"]);
        // A command that read the agent at 15 leaves p2 (recorded at 20).
        assert_eq!(store.ack_run("r1", Through::Before(15), 31).unwrap(), 0);
        assert_eq!(store.ack_run("r1", Through::Before(25), 32).unwrap(), 1);
        // The unknown outcome stays for its own read.
        assert_eq!(unread(&store), ["run:r1/prompt/1"]);
        assert_eq!(store.inbox_unseen_count().unwrap(), 1);
        store.read_all(None).unwrap();
        assert_eq!(store.inbox_unseen_count().unwrap(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_turn_that_ends_again_after_going_on_is_unseen_again() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();
        store.set_inbox_enabled(true).unwrap();
        let end = |at| InboxEvent {
            source: "hook:claude",
            ..event("turn_completed:r1:p1", "r1", "turn_completed", at)
        };
        store.record_event(&end(10)).unwrap();
        store
            .resolve_run("r1", &["turn_completed"], "next_turn", 20)
            .unwrap();
        assert!(unread(&store).is_empty());
        // Another Stop hook made the turn go on; it ends again, same key.
        assert!(store.record_event(&end(30)).unwrap().is_some());
        assert_eq!(unread(&store), ["turn_completed:r1:p1"]);
        // A plain duplicate stays one event.
        assert_eq!(store.record_event(&end(31)).unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ids_are_short_printable_tokens() {
        assert!(valid_id("abc-1.2:3_x"));
        assert!(!valid_id(""));
        assert!(!valid_id("a/b"));
        assert!(!valid_id(&"a".repeat(65)));
        assert!(!valid_id("한"));
    }

    #[test]
    fn phase1_tables_crud_roundtrip_and_cooldown_preservation() {
        let dir = temp();
        let mut store = Store::open_path(&dir.join("ops.sqlite3")).unwrap();

        // turn_audits
        let audit = TurnAuditRecord {
            id: 0,
            pane_id: "%1".into(),
            run_id: "r1".into(),
            checkpoint_id: Some("2".into()),
            prev_checkpoint_id: Some("1".into()),
            verdict: "flagged".into(),
            risk_score: 85,
            claim_verified: Some(false),
            findings_json: r#"[{"id":"f1","rule_id":"T01"}]"#.into(),
            hunks_json: r#"[]"#.into(),
            created_ms: 1000,
        };
        let audit_id = store.record_turn_audit(&audit).unwrap();
        assert!(audit_id > 0);
        let fetched = store.turn_audit_by_id(audit_id).unwrap().unwrap();
        assert_eq!(fetched.verdict, "flagged");
        assert_eq!(fetched.risk_score, 85);
        assert_eq!(fetched.claim_verified, Some(false));
        let latest = store
            .latest_turn_audit(Some("r1"), Some("%1"))
            .unwrap()
            .unwrap();
        assert_eq!(latest.id, audit_id);
        let history = store.list_turn_audits(Some("r1"), Some("%1"), 10).unwrap();
        assert_eq!(history.len(), 1);

        // collision_snapshots (canonical pair ordering + preserves last_warned_ms)
        let snap = CollisionSnapshotRecord {
            repo_key: "/tmp/repo".into(),
            agent_a: "wt-b".into(),
            agent_b: "wt-a".into(),
            severity: "hard".into(),
            files_json: r#"["src/lib.rs"]"#.into(),
            details_json: r#"{"lines":3}"#.into(),
            last_warned_ms: None,
            computed_ms: 2000,
        };
        store.upsert_collision_snapshot(&snap).unwrap();
        let list = store.list_collision_snapshots(Some("/tmp/repo")).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].agent_a, "wt-a");
        assert_eq!(list[0].agent_b, "wt-b");
        assert_eq!(list[0].last_warned_ms, None);

        store
            .mark_collision_warned("/tmp/repo", "wt-b", "wt-a", 2500)
            .unwrap();
        // Upsert again with last_warned_ms: None should preserve 2500.
        store
            .upsert_collision_snapshot(&CollisionSnapshotRecord {
                computed_ms: 3000,
                ..snap.clone()
            })
            .unwrap();
        let list2 = store.list_collision_snapshots(Some("/tmp/repo")).unwrap();
        assert_eq!(list2[0].last_warned_ms, Some(2500));
        assert_eq!(list2[0].computed_ms, 3000);
        store.prune_collisions_for_repo("/tmp/repo", &[]).unwrap();
        assert!(
            store
                .list_collision_snapshots(Some("/tmp/repo"))
                .unwrap()
                .is_empty()
        );

        // circuit_breakers
        let cb = CircuitBreakerRecord {
            run_id: "r1".into(),
            pane_id: "%1".into(),
            recent_trees_json: r#"["h1","h2","h1"]"#.into(),
            last_error_hash: Some("deadbeef".into()),
            same_error_streak: 4,
            no_progress_streak: 2,
            tripped_reason: Some("same_error".into()),
            tripped_at_ms: Some(5000),
            bypass_until_turn: 0,
            updated_ms: 5000,
        };
        store.upsert_circuit_breaker(&cb).unwrap();
        let got_cb = store.get_circuit_breaker("r1").unwrap().unwrap();
        assert_eq!(got_cb.same_error_streak, 4);
        assert_eq!(got_cb.tripped_reason.as_deref(), Some("same_error"));
        assert_eq!(store.list_circuit_breakers().unwrap().len(), 1);

        // cache_warmth
        let cw = CacheWarmthRecord {
            run_id: "r1".into(),
            pane_id: "%1".into(),
            provider: "claude".into(),
            ttl_secs: 300,
            last_turn_at_ms: 6000,
            est_context_tokens: 45_000,
            updated_ms: 6000,
        };
        store.upsert_cache_warmth(&cw).unwrap();
        let got_cw = store.get_cache_warmth("r1").unwrap().unwrap();
        assert_eq!(got_cw.est_context_tokens, 45_000);
        assert_eq!(got_cw.ttl_secs, 300);
        assert_eq!(store.list_cache_warmth().unwrap().len(), 1);

        // focus_shield & focus_held_events (Phase 2B)
        let default_focus = store.get_focus_shield().unwrap();
        assert!(!default_focus.active);
        store
            .set_focus_shield(&FocusShieldRecord {
                active: true,
                started_ms: Some(10_000),
                until_ms: Some(100_000),
                reason: Some("deep work".into()),
                updated_ms: 10_000,
            })
            .unwrap();
        let got_focus = store.get_focus_shield().unwrap();
        assert!(got_focus.active);
        assert_eq!(got_focus.until_ms, Some(100_000));
        assert_eq!(got_focus.reason.as_deref(), Some("deep work"));

        let held_id = store
            .record_focus_held_event(
                "%1",
                "r1",
                "turn_completed",
                Some(r#"{"agent":"builder"}"#),
                12_000,
            )
            .unwrap();
        assert!(held_id > 0);
        assert_eq!(store.count_focus_held_events(Some(10_000)).unwrap(), 1);
        assert_eq!(
            store
                .list_focus_held_events(Some(10_000), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(store.clear_focus_held_events().unwrap(), 1);
        assert_eq!(store.count_focus_held_events(None).unwrap(), 0);

        // Phase 3A: permission_policies & permission_audit_log
        store
            .upsert_permission_policy(&PermissionPolicyRecord {
                id: "allow-tests".into(),
                scope: "global".into(),
                match_json: r#"{"match_command":["cargo test*"]}"#.into(),
                max_risk: "low".into(),
                action: "auto_approve".into(),
                enabled: true,
                source: "user".into(),
                created_ms: 20_000,
                updated_ms: 20_000,
            })
            .unwrap();
        assert_eq!(store.list_permission_policies().unwrap().len(), 1);
        let audit_entry_id = store
            .record_permission_audit(&PermissionAuditRecord {
                id: 0,
                run_id: "r1".into(),
                pane_id: "%1".into(),
                rule_id: Some("allow-tests".into()),
                provider: "claude".into(),
                command: "cargo test".into(),
                risk_tier: "low".into(),
                decision: "auto_approved".into(),
                prompt_digest: "abc123".into(),
                screen_excerpt: Some("Allow cargo test?".into()),
                revoked_ms: None,
                created_ms: 21_000,
            })
            .unwrap();
        assert!(audit_entry_id > 0);
        assert_eq!(
            store
                .list_permission_audit_log(Some("r1"), 10)
                .unwrap()
                .len(),
            1
        );
        assert!(
            store
                .set_permission_policy_enabled("allow-tests", false, 22_000)
                .unwrap()
        );
        assert_eq!(
            store
                .revoke_permission_rule_audit("allow-tests", 22_000)
                .unwrap(),
            1
        );
        assert_eq!(
            store.list_permission_audit_log(Some("r1"), 10).unwrap()[0].revoked_ms,
            Some(22_000)
        );
        assert!(store.remove_permission_policy("allow-tests").unwrap());

        // Phase 3B: arenas & arena_racers
        store
            .upsert_arena(&ArenaRecord {
                id: "arena-1".into(),
                repo_key: "repo1".into(),
                base_commit: "deadbeef".into(),
                base_tree_oid: Some("cafebabe".into()),
                prompt: "Implement feature X".into(),
                verify_cmd: Some("cargo test".into()),
                status: "running".into(),
                winner_racer: None,
                created_ms: 30_000,
                updated_ms: 30_000,
            })
            .unwrap();
        store
            .upsert_arena_racer(&ArenaRacerRecord {
                arena_id: "arena-1".into(),
                racer_name: "claude".into(),
                provider: "claude".into(),
                model: Some("opus".into()),
                worktree_id: "/tmp/wt-claude".into(),
                pane_id: "%2".into(),
                run_id: "r-claude".into(),
                status: "completed".into(),
                elapsed_ms: Some(12_000),
                verify_exit_code: Some(0),
                audit_verdict: Some("verified".into()),
                files_changed: Some(3),
                insertions: Some(40),
                deletions: Some(5),
            })
            .unwrap();
        assert_eq!(store.list_arenas(10).unwrap().len(), 1);
        assert_eq!(
            store.get_arena("arena-1").unwrap().unwrap().status,
            "running"
        );
        assert_eq!(store.list_arena_racers("arena-1").unwrap().len(), 1);

        // Phase 3B: dvr_turns & pin protection during pruning
        for seq in 1..=5 {
            store
                .upsert_dvr_turn(&DvrTurnRecord {
                    id: 0,
                    run_id: "r-dvr".into(),
                    pane_id: "%3".into(),
                    turn_seq: seq,
                    provider: "codex".into(),
                    prompt_preview: Some(format!("Turn {seq}")),
                    checkpoint_id: seq.to_string(),
                    tree_oid: format!("tree-{seq}"),
                    audit_verdict: Some("verified".into()),
                    files_changed: 1,
                    terminal_excerpt: Some("ok".into()),
                    pinned: false,
                    pin_note: None,
                    created_ms: 40_000 + seq * 1000,
                })
                .unwrap();
        }
        assert!(
            store
                .set_dvr_turn_pin("r-dvr", 1, true, Some("clean baseline"))
                .unwrap()
        );
        let pruned = store.prune_unpinned_dvr_turns("r-dvr", 2).unwrap();
        assert_eq!(pruned, 2); // turns 2 & 3 pruned; turn 1 pinned, turns 4 & 5 newest unpinned
        let remaining = store.list_dvr_turns("r-dvr", 20).unwrap();
        let seqs: Vec<u64> = remaining.iter().map(|t| t.turn_seq).collect();
        assert_eq!(seqs, vec![1, 4, 5]);
        assert_eq!(store.count_dvr_turns("r-dvr").unwrap(), 3);

        fs::remove_dir_all(dir).unwrap();
    }
}
