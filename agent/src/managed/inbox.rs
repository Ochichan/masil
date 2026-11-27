//! Attention events written to the durable inbox by the processes that see
//! them: integration hooks, and management commands that move an agent's
//! tracked state. Writing is best-effort and never changes a command's
//! result. The inbox is switched on per store; the server option
//! `@masil-inbox` caches that switch so that, while it is off, no process
//! opens the store.

use super::Manager;
use super::operations::{InboxEvent, Store, Through};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// What one producer saw.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Effect {
    Event {
        source: String,
        source_ref: String,
        provider: String,
        pane: String,
        run: String,
        revision: Option<i64>,
        kind: &'static str,
        native_ref: Option<String>,
        summary: Option<Value>,
    },
    /// A request with this key was answered, rejected or replaced.
    Resolve {
        source: String,
        source_ref: String,
        resolution: &'static str,
    },
    /// The person acknowledged the run; events they cannot have seen yet
    /// stay unread.
    AckRun { run: String, through: Through },
    /// The run's open events of these kinds no longer need attention.
    ResolveRun {
        run: String,
        kinds: &'static [&'static str],
        resolution: &'static str,
    },
    /// The run's open request events from `source`, recorded before
    /// `before`, whose request is not in `present`: the provider no longer
    /// waits for them.
    ResolveAbsent {
        run: String,
        source: String,
        present: Vec<String>,
        before: u64,
        resolution: &'static str,
    },
}

/// Kinds that wait for the person until resolved.
pub(super) const WAITING: &[&str] = &["blocked", "approval_requested", "question_asked"];
/// Kinds that report a finished turn; the next turn resolves them.
pub(super) const TURN_ENDS: &[&str] = &["turn_completed", "returned_idle", "error"];
pub(super) const ALL: &[&str] = &[
    "blocked",
    "approval_requested",
    "question_asked",
    "turn_completed",
    "returned_idle",
    "error",
    "observation_lost",
];

const MAX_TARGET_SOURCE: usize = 256;
const MAX_TARGET_PANE: usize = 512;
const MAX_TARGET_RUN: usize = 128;

/// Durable identity of one presented inbox incident.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct InboxTarget {
    pub instance: i64,
    pub id: i64,
    pub seq: i64,
    pub source: String,
    pub pane: String,
    pub run: String,
}

impl InboxTarget {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.instance <= 0 || self.id <= 0 || self.seq <= 0 {
            return Err(
                "invalid_argument: inbox target instance, ID and sequence must be positive".into(),
            );
        }
        bounded_target(&self.source, MAX_TARGET_SOURCE, "source")?;
        bounded_target(&self.pane, MAX_TARGET_PANE, "pane")?;
        bounded_target(&self.run, MAX_TARGET_RUN, "run")
    }
}

fn bounded_target(value: &str, maximum: usize, field: &str) -> Result<(), String> {
    if value.len() > maximum || value.chars().any(char::is_control) {
        Err(format!(
            "invalid_argument: inbox target {field} must be at most {maximum} bytes without controls"
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AttentionQuery {
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub limit: usize,
    pub ceiling: Option<i64>,
    pub instance: Option<i64>,
}

impl Default for AttentionQuery {
    fn default() -> Self {
        Self {
            after: None,
            before: None,
            limit: 100,
            ceiling: None,
            instance: None,
        }
    }
}

impl AttentionQuery {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.after.is_some() && self.before.is_some() {
            return Err("invalid_argument: --after and --before are mutually exclusive".into());
        }
        if !(1..=100).contains(&self.limit) {
            return Err("invalid_argument: --limit must be 1-100".into());
        }
        if self.after.is_some_and(|value| value < 0)
            || self.before.is_some_and(|value| value < 0)
            || self.ceiling.is_some_and(|value| value < 0)
        {
            return Err(
                "invalid_argument: attention cursors and ceiling must be nonnegative".into(),
            );
        }
        if self.instance.is_some_and(|value| value <= 0) {
            return Err("invalid_argument: attention instance must be positive".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct AttentionPage {
    pub enabled: bool,
    pub instance: Option<i64>,
    pub ceiling: i64,
    pub unseen: i64,
    pub total: i64,
    pub events: Vec<InboxItem>,
    pub has_before: bool,
    pub has_after: bool,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Appends one line to a small log in the state directory; inbox writes
/// must not print, since a hook's output belongs to its provider. A
/// long-lived process logs each error code at most once a minute.
pub(super) fn log(name: &str, value: &Value) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    const LIMIT: u64 = 64 * 1024;
    static LAST: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, u64>>> =
        std::sync::OnceLock::new();
    if cfg!(test) {
        return;
    }
    let code = value["error"]
        .as_str()
        .map(|error| error.split(':').next().unwrap_or(error).to_owned())
        .unwrap_or_default();
    if let Ok(mut last) = LAST.get_or_init(Default::default).lock() {
        let now = now_ms();
        if last
            .get(&code)
            .is_some_and(|at| now.saturating_sub(*at) < 60_000)
        {
            return;
        }
        last.insert(code, now);
    }
    let Ok(base) = super::operations::state_base() else {
        return;
    };
    let directory = base.join("masil");
    if std::fs::create_dir_all(&directory).is_err() {
        return;
    }
    let path = directory.join(name);
    if std::fs::metadata(&path).is_ok_and(|metadata| metadata.len() > LIMIT) {
        let _ = std::fs::rename(&path, directory.join(format!("{name}.1")));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        let mut line = value.clone();
        line["at_ms"] = json!(now_ms());
        let _ = writeln!(file, "{line}");
    }
}

/// Applies every effect, past failures, so one pane's failed event does
/// not cost another pane its resolution; returns the first error.
fn apply(store: &mut Store, effects: &[Effect]) -> Result<(), String> {
    let now = now_ms();
    let mut first_error = None;
    for effect in effects {
        let applied = match effect {
            Effect::Event {
                source,
                source_ref,
                provider,
                pane,
                run,
                revision,
                kind,
                native_ref,
                summary,
            } => store
                .record_event(&InboxEvent {
                    source,
                    source_ref,
                    provider,
                    pane,
                    run,
                    revision: *revision,
                    kind,
                    native_ref: native_ref.as_deref(),
                    summary: summary.clone(),
                    observed_ms: now,
                })
                .map(drop),
            Effect::Resolve {
                source,
                source_ref,
                resolution,
            } => store.resolve_event(source, source_ref, resolution, now),
            Effect::ResolveRun {
                run,
                kinds,
                resolution,
            } => store.resolve_run(run, kinds, resolution, now).map(drop),
            Effect::AckRun { run, through } => store.ack_run(run, *through, now).map(drop),
            Effect::ResolveAbsent {
                run,
                source,
                present,
                before,
                resolution,
            } => store
                .resolve_absent(run, source, present, *before, resolution, now)
                .map(drop),
        };
        if let Err(error) = applied {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

impl Manager {
    /// The store instance to write to when the inbox is on. After a server
    /// start the server knows neither the switch nor the store, so the
    /// first producer fills both from the existing store.
    pub(super) async fn inbox_instance(&self) -> Option<String> {
        let text = self
            .command(&[
                "display-message",
                "-p",
                "#{@masil-inbox}\u{1f}#{@masil-operation-store}",
            ])
            .await
            .ok()?;
        let (flag, instance) = text.trim_end_matches('\n').split_once('\u{1f}')?;
        match flag {
            "on" if !instance.is_empty() => return Some(instance.to_owned()),
            "on" | "" => {}
            _ => return None,
        }
        let socket = self.native.socket.clone();
        let probe = tokio::task::spawn_blocking(move || Store::inbox_probe(&socket))
            .await
            .ok()
            .flatten();
        let enabled = probe.as_ref().is_some_and(|(enabled, _)| *enabled);
        // -o leaves a value another process set meanwhile.
        if flag.is_empty() {
            let _ = self
                .command(&[
                    "set-option",
                    "-gqo",
                    "@masil-inbox",
                    if enabled { "on" } else { "off" },
                ])
                .await;
        }
        let (true, stored) = probe? else {
            return None;
        };
        if instance.is_empty() {
            // As `operation_store` does on first use: the server adopts the
            // store that exists. Opening it checks the instance again.
            let _ = self
                .command(&["set-option", "-gqo", super::STORE_OPTION, &stored])
                .await;
            return Some(stored);
        }
        Some(instance.to_owned())
    }

    /// Writes the effects to the inbox if it is on, then nudges a running
    /// coordinator. Failures are logged and otherwise ignored.
    pub(super) async fn inbox_apply(&self, effects: Vec<Effect>) -> bool {
        if effects.is_empty() {
            return false;
        }
        // The coordinator keeps its connection and is the one poked.
        if self.is_resident() {
            let applied = match self
                .with_resident_store(move |store| apply(store, &effects))
                .await
            {
                Ok(Some(())) => true,
                Ok(None) => false,
                Err(error) => {
                    log("inbox.log", &json!({"error": error}));
                    false
                }
            };
            if applied && let Some(resident) = &self.resident {
                resident.mark_inbox_dirty();
            }
            return applied;
        }
        let Some(instance) = self.inbox_instance().await else {
            return false;
        };
        let socket: PathBuf = self.native.socket.clone();
        let written = tokio::task::spawn_blocking(move || {
            let mut store = Store::open_existing(&socket, &instance)?
                .ok_or("the operation store is missing or replaced")?;
            apply(&mut store, &effects)
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
        match written {
            Ok(()) => {
                crate::coordinator::poke(&self.native.socket);
                true
            }
            Err(error) => {
                log("inbox.log", &json!({"error": error}));
                false
            }
        }
    }
}

/// One inbox event as the management window lists it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct InboxItem {
    pub id: i64,
    pub seq: i64,
    pub source: String,
    pub pane: String,
    pub run: String,
    pub revision: Option<i64>,
    pub kind: String,
    pub summary: Option<Value>,
    pub observed_ms: u64,
    pub read: bool,
    pub resolution: Option<String>,
}

impl InboxItem {
    pub(crate) fn target(&self, instance: i64) -> InboxTarget {
        InboxTarget {
            instance,
            id: self.id,
            seq: self.seq,
            source: self.source.clone(),
            pane: self.pane.clone(),
            run: self.run.clone(),
        }
    }
}

/// The inbox as the management window shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct InboxView {
    pub enabled: bool,
    pub instance: Option<i64>,
    pub unseen: i64,
    pub attention_total: i64,
    pub events: Vec<InboxItem>,
}

impl InboxView {
    fn from_value(value: &Value) -> Self {
        let enabled = value["enabled"].as_bool().unwrap_or(false);
        let events = if enabled {
            value["events"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|event| {
                    Some(InboxItem {
                        id: event["id"].as_i64()?,
                        seq: event["seq"].as_i64()?,
                        source: event["source"].as_str()?.to_owned(),
                        pane: event["pane"].as_str()?.to_owned(),
                        run: event["run"].as_str()?.to_owned(),
                        revision: event["revision"].as_i64(),
                        kind: event["kind"].as_str()?.to_owned(),
                        summary: event
                            .get("summary")
                            .filter(|value| !value.is_null())
                            .cloned(),
                        observed_ms: event["observed_ms"].as_u64()?,
                        read: event["read"].as_bool().unwrap_or(false),
                        resolution: event["resolution"].as_str().map(str::to_owned),
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            enabled,
            instance: if enabled {
                value["instance"].as_i64()
            } else {
                None
            },
            unseen: if enabled {
                value["unseen"].as_i64().unwrap_or(0)
            } else {
                0
            },
            attention_total: if enabled {
                value["attention_total"].as_i64().unwrap_or(0)
            } else {
                0
            },
            events,
        }
    }
}

impl Manager {
    /// The server's cached inbox switch; one native command, no store.
    pub(crate) async fn inbox_switch(&self) -> bool {
        match self
            .command(&["display-message", "-p", "#{@masil-inbox}"])
            .await
            .as_deref()
            .map(str::trim)
        {
            Ok("on") => true,
            // Unknown after a server start: the store decides and fills it.
            Ok("") => self.inbox_instance().await.is_some(),
            _ => false,
        }
    }

    /// The inbox read-only, for the management window: unseen events, or
    /// the most recent ones when `all`.
    pub(crate) async fn inbox_view(&self, all: bool, limit: usize) -> Result<InboxView, String> {
        let socket = self.native.socket.clone();
        let value = tokio::task::spawn_blocking(move || read(&socket, all, limit))
            .await
            .map_err(|error| error.to_string())??;
        Ok(InboxView::from_value(&value))
    }

    /// One fixed-ceiling page of the shared attention set. This is read-only
    /// and does not create or migrate a store.
    pub(crate) async fn attention_page(
        &self,
        query: AttentionQuery,
    ) -> Result<AttentionPage, String> {
        query.validate()?;
        let socket = self.native.socket.clone();
        tokio::task::spawn_blocking(move || Store::inbox_attention_readonly(&socket, &query))
            .await
            .map_err(|error| error.to_string())?
    }

    /// Rechecks an incident's exact durable identity without changing it.
    pub(crate) async fn verify_inbox_target(
        &self,
        target: &InboxTarget,
        require_attention: bool,
    ) -> Result<(), String> {
        target.validate()?;
        let socket = self.native.socket.clone();
        let target = target.clone();
        tokio::task::spawn_blocking(move || {
            Store::verify_inbox_target_readonly(&socket, &target, require_attention)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Marks exactly the incident the UI presented read. Requests remain in
    /// the attention set until provider resolution.
    pub(crate) async fn inbox_mark_target_read(&self, target: &InboxTarget) -> Result<(), String> {
        target.validate()?;
        let socket = self.native.socket.clone();
        let target = target.clone();
        tokio::task::spawn_blocking(move || {
            let instance = target.instance.to_string();
            let mut store = Store::open_existing(&socket, &instance)?
                .ok_or("store_replaced: the operation store is missing or replaced")?;
            store.ack_inbox_target(&target, now_ms())
        })
        .await
        .map_err(|error| error.to_string())??;
        crate::coordinator::recount(&self.native.socket);
        Ok(())
    }

    /// Marks every event through `through` read only in the exact store
    /// instance whose rows the UI presented.
    pub(crate) async fn inbox_mark_read_in_instance(
        &self,
        through: i64,
        instance: i64,
    ) -> Result<(), String> {
        if through < 0 || instance <= 0 {
            return Err(
                "invalid_argument: inbox fence must be nonnegative and instance positive".into(),
            );
        }
        let socket = self.native.socket.clone();
        tokio::task::spawn_blocking(move || {
            let recorded = instance.to_string();
            let mut store = Store::open_existing(&socket, &recorded)?
                .ok_or("store_replaced: the operation store is missing or replaced")?;
            store.read_all_in_instance(instance, through).map(drop)
        })
        .await
        .map_err(|error| error.to_string())??;
        crate::coordinator::recount(&self.native.socket);
        Ok(())
    }
}

/// Switches the inbox on or off. Enable sets the cached switch first and
/// disable clears the store's switch first, so a failure part way leaves
/// the cache on, which only costs a store open per event.
///
/// The coordinator watches while the inbox is on: enable starts it, and
/// both tell a running one to read its features again. A coordinator that
/// does not start leaves the inbox on; commands still write their events.
pub(super) async fn set_enabled(manager: &Manager, enabled: bool) -> Result<Value, String> {
    // The store must be the server's: another state directory would switch
    // an inbox that no producer reads.
    let socket = manager.native.socket.clone();
    tokio::task::spawn_blocking(move || crate::coordinator::check_state(&socket))
        .await
        .map_err(|error| error.to_string())??;
    if enabled {
        manager
            .command(&["set-option", "-gq", "@masil-inbox", "on"])
            .await?;
    }
    let mut store = manager.operation_store().await?;
    store.set_inbox_enabled(enabled)?;
    if !enabled {
        // The badge goes with the switch, even with no coordinator to clear
        // it. On a core with summaries the coordinator holds the badge as a
        // summary that this process cannot clear, and it clears it when the
        // reload below stops its watch; the option is not touched there.
        if manager.summary_capable().await? {
            manager
                .command(&["set-option", "-gq", "@masil-inbox", "off"])
                .await?;
        } else {
            manager
                .command(&[
                    "set-option",
                    "-gq",
                    "@masil-inbox",
                    "off",
                    ";",
                    "set-option",
                    "-gqu",
                    crate::coordinator::BADGE_OPTION,
                ])
                .await?;
        }
    }
    let socket = manager.native.socket.clone();
    let coordinator = tokio::task::spawn_blocking(move || {
        if !enabled {
            crate::coordinator::reload(&socket);
            return None;
        }
        Some(match crate::coordinator::ensure(&socket) {
            Ok(_) => {
                crate::coordinator::reload(&socket);
                "running".to_owned()
            }
            Err(error) => format!("error: {error}"),
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    let mut value = json!({"inbox": if enabled { "on" } else { "off" }});
    if let Some(coordinator) = coordinator {
        value["coordinator"] = json!(coordinator);
    }
    Ok(value)
}

/// The inbox read-only: an absent store or table is an empty inbox.
pub(super) fn read(socket: &Path, all: bool, limit: usize) -> Result<Value, String> {
    match Store::inbox_readonly(socket, all, limit)? {
        Some(value) => Ok(value),
        None => Ok(json!({
            "events": [], "fence": 0, "dropped": 0, "enabled": false,
            "instance": null, "unseen": 0, "attention_total": 0
        })),
    }
}

fn usage() -> String {
    "usage: masil-agent agent inbox [list] [--all] [--limit N] | attention [--after SEQ | --before SEQ] [--limit 1-100] [--ceiling SEQ] [--instance ID] | ack ID... | read-all [--through SEQ] | enable | disable | status".into()
}

fn parse_attention_query(args: &[&str]) -> Result<AttentionQuery, String> {
    let mut query = AttentionQuery::default();
    let mut limit_seen = false;
    let mut index = 0;
    while index < args.len() {
        let value = args.get(index + 1).ok_or_else(usage)?;
        match args[index] {
            "--after" if query.after.is_none() => {
                query.after = Some(value.parse().map_err(
                    |_| "invalid_argument: --after takes a nonnegative sequence number",
                )?);
            }
            "--before" if query.before.is_none() => {
                query.before = Some(value.parse().map_err(
                    |_| "invalid_argument: --before takes a nonnegative sequence number",
                )?);
            }
            "--limit" if !limit_seen => {
                limit_seen = true;
                query.limit = value
                    .parse()
                    .map_err(|_| "invalid_argument: --limit must be 1-100")?;
            }
            "--ceiling" if query.ceiling.is_none() => {
                query.ceiling = Some(value.parse().map_err(
                    |_| "invalid_argument: --ceiling takes a nonnegative sequence number",
                )?);
            }
            "--instance" if query.instance.is_none() => {
                query.instance =
                    Some(value.parse().map_err(
                        |_| "invalid_argument: --instance takes a positive store instance",
                    )?);
            }
            _ => return Err(usage()),
        }
        index += 2;
    }
    query.validate()?;
    Ok(query)
}

/// `agent inbox ...`. Listing and status read the store without creating
/// it; ack and read-all write through the recorded store.
pub(super) async fn command(manager: &Manager, args: &[String]) -> Result<Value, String> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["attention", rest @ ..] => {
            let query = parse_attention_query(rest)?;
            let socket = manager.native.socket.clone();
            let page = tokio::task::spawn_blocking(move || {
                Store::inbox_attention_readonly(&socket, &query)
            })
            .await
            .map_err(|error| error.to_string())??;
            serde_json::to_value(page)
                .map_err(|error| format!("invalid inbox attention page: {error}"))
        }
        [] | ["list", ..] | ["--all", ..] | ["--limit", ..] => {
            let rest = if words.first() == Some(&"list") {
                &words[1..]
            } else {
                &words[..]
            };
            let mut all = false;
            let mut limit = 100usize;
            let mut index = 0;
            while index < rest.len() {
                match rest[index] {
                    "--all" => {
                        all = true;
                        index += 1;
                    }
                    "--limit" => {
                        limit = rest
                            .get(index + 1)
                            .and_then(|value| value.parse().ok())
                            .filter(|limit| (1..=1000).contains(limit))
                            .ok_or("invalid_argument: --limit must be 1-1000")?;
                        index += 2;
                    }
                    _ => return Err(usage()),
                }
            }
            let socket = manager.native.socket.clone();
            tokio::task::spawn_blocking(move || read(&socket, all, limit))
                .await
                .map_err(|error| error.to_string())?
        }
        ["ack", ids @ ..] if !ids.is_empty() => {
            let ids = ids
                .iter()
                .map(|id| id.parse::<i64>())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "invalid_argument: event IDs are integers")?;
            let mut store = manager.operation_store().await?;
            let missing = store.ack_events(&ids, now_ms())?;
            crate::coordinator::recount(&manager.native.socket);
            if !missing.is_empty() {
                return Err(format!("target_absent: no inbox event {missing:?}"));
            }
            Ok(json!({"acked": ids}))
        }
        ["read-all"] | ["read-all", "--through", _] => {
            let through = match words.as_slice() {
                [_, _, value] => Some(
                    value
                        .parse::<i64>()
                        .map_err(|_| "invalid_argument: --through takes a sequence number")?,
                ),
                _ => None,
            };
            let mut store = manager.operation_store().await?;
            let fence = store.read_all(through)?;
            crate::coordinator::recount(&manager.native.socket);
            Ok(json!({"fence": fence}))
        }
        ["enable"] => set_enabled(manager, true).await,
        ["disable"] => set_enabled(manager, false).await,
        ["status"] => {
            let socket = manager.native.socket.clone();
            let checked = tokio::task::spawn_blocking(move || Store::inbox_flag_checked(&socket))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            // A store that cannot be read now repairs nothing.
            let readable = checked.is_ok();
            let stored = checked.unwrap_or(false);
            let cached = manager
                .command(&["show-options", "-gqv", "@masil-inbox"])
                .await?
                .trim()
                .to_owned();
            let wanted = if stored { "on" } else { "off" };
            // The store decides; a stale cache is corrected here.
            let repaired = readable && cached != wanted;
            if repaired {
                manager
                    .command(&["set-option", "-gq", "@masil-inbox", wanted])
                    .await?;
            }
            // Also records the store in the server if nothing did yet. A
            // server that names a replaced store records nothing.
            let recording = match manager.inbox_instance().await {
                Some(instance) => {
                    let socket = manager.native.socket.clone();
                    tokio::task::spawn_blocking(move || Store::inbox_probe(&socket))
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|(enabled, stored)| enabled && stored == instance)
                }
                None => false,
            };
            // The badge shows the store's unseen count, or nothing. A failed
            // read repairs nothing.
            let unseen = if !readable {
                None
            } else if stored {
                manager
                    .inbox_view(false, 1)
                    .await
                    .ok()
                    .map(|view| view.unseen)
            } else {
                Some(0)
            };
            // A core with summaries shows the badge as a summary only the
            // coordinator can publish, so a stale one is repaired by asking
            // the coordinator to count again; the option is left alone.
            let summary = manager.summary_capable().await?;
            let shown = if summary {
                manager
                    .command(&["display-message", "-p", "#{masil_summary_inbox}"])
                    .await?
            } else {
                manager
                    .command(&["show-options", "-gqv", crate::coordinator::BADGE_OPTION])
                    .await?
            };
            let badge = shown.trim().parse::<i64>().unwrap_or(0);
            let repair = unseen.filter(|unseen| *unseen != badge);
            if let Some(unseen) = repair {
                if summary {
                    crate::coordinator::recount(&manager.native.socket);
                } else {
                    let value = unseen.to_string();
                    let args: &[&str] = if unseen == 0 {
                        &["set-option", "-gqu", crate::coordinator::BADGE_OPTION]
                    } else {
                        &[
                            "set-option",
                            "-gq",
                            crate::coordinator::BADGE_OPTION,
                            &value,
                        ]
                    };
                    manager.command(args).await?;
                }
            }
            let socket = manager.native.socket.clone();
            let coordinator =
                tokio::task::spawn_blocking(move || crate::coordinator::status(&socket))
                    .await
                    .map_err(|error| error.to_string())?
                    .map(|status| {
                        let watch = &status["coordinator"]["watch"];
                        json!({
                            "state": status["state"],
                            "last_tick_ms": watch["last_tick_ms"],
                            "last_error": watch["last_error"],
                        })
                    })
                    .unwrap_or_else(|error| json!({"state": "unknown", "last_error": error}));
            Ok(json!({
                "enabled": stored,
                "cache": cached,
                "repaired": repaired,
                "recording": recording,
                "unseen": unseen,
                "badge_repaired": repair.is_some(),
                "coordinator": coordinator,
            }))
        }
        _ => Err(usage()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_kinds_are_attention_kinds() {
        assert!(WAITING.iter().all(|kind| ALL.contains(kind)));
    }

    #[test]
    fn attention_query_validates_keyset_options() {
        assert_eq!(
            parse_attention_query(&[
                "--after",
                "4",
                "--limit",
                "20",
                "--ceiling",
                "99",
                "--instance",
                "7",
            ])
            .unwrap(),
            AttentionQuery {
                after: Some(4),
                before: None,
                limit: 20,
                ceiling: Some(99),
                instance: Some(7),
            }
        );
        for args in [
            &["--after", "1", "--before", "2"][..],
            &["--limit", "0"][..],
            &["--limit", "101"][..],
            &["--after", "-1"][..],
            &["--ceiling", "-1"][..],
            &["--instance", "0"][..],
            &["--limit", "2", "--limit", "3"][..],
        ] {
            assert!(parse_attention_query(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn inbox_items_build_bounded_exact_targets() {
        let item = InboxItem {
            id: 2,
            seq: 3,
            source: "hook:codex".into(),
            pane: "%1".into(),
            run: "run-1".into(),
            revision: None,
            kind: "error".into(),
            summary: None,
            observed_ms: 4,
            read: false,
            resolution: None,
        };
        let target = item.target(1);
        assert_eq!(target.id, item.id);
        assert_eq!(target.seq, item.seq);
        target.validate().unwrap();
        assert!(
            InboxTarget {
                source: "bad\nsource".into(),
                ..target.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            InboxTarget {
                instance: 0,
                ..target
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn disabled_inbox_values_expose_no_selectable_targets() {
        let view = InboxView::from_value(&json!({
            "enabled": false,
            "instance": 9,
            "unseen": 1,
            "attention_total": 1,
            "events": [{
                "id": 1,
                "seq": 2,
                "source": "hook:codex",
                "pane": "%1",
                "run": "run-1",
                "revision": null,
                "kind": "error",
                "summary": null,
                "observed_ms": 3,
                "read": false,
                "resolution": null
            }]
        }));
        assert!(!view.enabled);
        assert_eq!(view.instance, None);
        assert_eq!(view.unseen, 0);
        assert_eq!(view.attention_total, 0);
        assert!(view.events.is_empty());
    }
}
