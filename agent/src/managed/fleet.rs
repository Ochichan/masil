//! Opt-in aggregation. Each endpoint refreshes independently while a view is open.
use super::{
    Agent, Manager,
    endpoints::{self, Action, Endpoint, Expected, Request},
};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};

#[derive(Clone, Serialize)]
pub(crate) struct EndpointStatus {
    pub id: String,
    pub label: String,
    pub connected: bool,
    pub error: Option<String>,
}
pub(crate) struct FleetSnapshot {
    pub epoch: String,
    pub agents: Vec<Agent>,
    pub endpoints: Vec<EndpointStatus>,
}
struct Cached {
    key: String,
    boot: String,
    agents: Vec<Agent>,
    error: Option<String>,
    updated: Instant,
}
pub(crate) type PollResult = (String, String, Result<(String, Vec<Agent>), String>);

fn check_focus_guard(guard: Option<&crate::native_ui::FocusGuard>) -> Result<(), String> {
    guard.map_or(Ok(()), crate::native_ui::FocusGuard::check)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PathStamp {
    dev: u64,
    ino: u64,
    mode: u32,
    uid: u32,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl PathStamp {
    fn of(path: &Path) -> Option<Self> {
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            uid: meta.uid(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        })
    }
}

struct EndpointsCache {
    path: PathBuf,
    dir_stamp: Option<PathStamp>,
    file_stamp: Option<PathStamp>,
    endpoints: Vec<Endpoint>,
}

struct CompletionSender {
    id: String,
    fingerprint: String,
    tx: mpsc::UnboundedSender<PollResult>,
    cancelled: Arc<AtomicBool>,
    sent: bool,
}

impl CompletionSender {
    fn send(mut self, result: Result<(String, Vec<Agent>), String>) {
        self.sent = true;
        if !self.cancelled.load(Ordering::Acquire) {
            let _ = self.tx.send((
                std::mem::take(&mut self.id),
                std::mem::take(&mut self.fingerprint),
                result,
            ));
        }
    }
}

impl Drop for CompletionSender {
    fn drop(&mut self) {
        if !self.sent && !self.cancelled.load(Ordering::Acquire) {
            let _ = self.tx.send((
                std::mem::take(&mut self.id),
                std::mem::take(&mut self.fingerprint),
                Err("job_failed: inventory task panicked".to_owned()),
            ));
        }
    }
}

struct State {
    cache: HashMap<String, Cached>,
    pending: HashMap<String, (String, AbortHandle, Arc<AtomicBool>)>,
    work: JoinSet<()>,
    completed_tx: mpsc::UnboundedSender<PollResult>,
    completed_rx: Option<mpsc::UnboundedReceiver<PollResult>>,
    endpoints_cache: Option<EndpointsCache>,
}

impl Default for State {
    fn default() -> Self {
        let (completed_tx, completed_rx) = mpsc::unbounded_channel();
        Self {
            cache: HashMap::new(),
            pending: HashMap::new(),
            work: JoinSet::new(),
            completed_tx,
            completed_rx: Some(completed_rx),
            endpoints_cache: None,
        }
    }
}
impl State {
    /// Applies one completed poll result if it still matches an active endpoint.
    fn apply_result(&mut self, done: PollResult, endpoints: &[Endpoint]) {
        let (id, fingerprint, result) = done;
        if id != "local" && !endpoints.iter().any(|e| e.enabled && key(e) == fingerprint) {
            return;
        }
        // Drop stale results from an aborted earlier generation of this endpoint.
        if self
            .pending
            .get(&id)
            .is_some_and(|(expected, _, _)| *expected != fingerprint)
        {
            return;
        }
        self.pending.remove(&id);
        match result {
            Ok((boot, agents)) => {
                self.cache.insert(
                    id,
                    Cached {
                        key: fingerprint,
                        boot,
                        agents,
                        error: None,
                        updated: Instant::now(),
                    },
                );
            }
            Err(error) => {
                let entry = self.cache.entry(id).or_insert_with(|| Cached {
                    key: fingerprint.clone(),
                    boot: String::new(),
                    agents: Vec::new(),
                    error: None,
                    updated: Instant::now(),
                });
                if entry.key != fingerprint {
                    entry.agents.clear();
                    entry.boot.clear();
                    entry.key = fingerprint;
                }
                entry.error = Some(error);
                entry.updated = Instant::now();
            }
        }
    }

    /// Ends the pending poll of the task that died without a result, and
    /// keeps `error` as that endpoint's error.
    #[cfg(test)]
    fn task_failed(&mut self, task: tokio::task::Id, error: String) {
        let Some(id) = self
            .pending
            .iter()
            .find(|(_, (_, handle, _))| handle.id() == task)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let Some((fingerprint, _, _)) = self.pending.remove(&id) else {
            return;
        };
        let entry = self.cache.entry(id).or_insert_with(|| Cached {
            key: fingerprint.clone(),
            boot: String::new(),
            agents: Vec::new(),
            error: None,
            updated: Instant::now(),
        });
        if entry.key != fingerprint {
            entry.agents.clear();
            entry.boot.clear();
            entry.key = fingerprint;
        }
        entry.error = Some(error);
        entry.updated = Instant::now();
    }
}
pub(crate) struct Fleet {
    pub local: Arc<Manager>,
    /// The terminal client's saved view (as stored) the local list follows
    /// instead of the server's (D1).
    local_view: Option<Arc<str>>,
    state: Mutex<State>,
}
pub(super) fn key(endpoint: &Endpoint) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(endpoint).expect("endpoint serializes"))
    )
}
impl Fleet {
    pub fn new(local: Manager) -> Result<Self, String> {
        endpoints::load()?;
        Ok(Self {
            local: Arc::new(local),
            local_view: None,
            state: Mutex::new(State::default()),
        })
    }
    /// The local list follows this client view rather than the server's.
    pub fn with_local_view(mut self, view: Option<String>) -> Self {
        self.local_view = view.map(Arc::from);
        self
    }
    pub(crate) fn navigation_endpoints() -> Result<Vec<(Endpoint, String)>, String> {
        Ok(endpoints::load()?
            .into_iter()
            .filter(|endpoint| endpoint.enabled)
            .map(|endpoint| {
                let identity = key(&endpoint);
                (endpoint, identity)
            })
            .collect())
    }
    pub fn endpoint_ids(&self) -> Result<Vec<String>, String> {
        let mut ids = vec!["local".into()];
        ids.extend(
            endpoints::load()?
                .into_iter()
                .filter(|e| e.enabled)
                .map(|e| e.id),
        );
        Ok(ids)
    }
    pub fn endpoint_key(&self, id: &str) -> Result<String, String> {
        if id == "local" {
            return Ok("local".into());
        }
        let endpoint = endpoints::load()?
            .into_iter()
            .find(|e| e.id == id && e.enabled)
            .ok_or("target_absent: unknown or disabled endpoint")?;
        Ok(key(&endpoint))
    }
    /// Hands off the completion stream so the management desk wakes the instant
    /// any local or remote poll finishes instead of waiting for the next 1 s tick.
    pub(crate) fn take_updates(&self) -> Option<mpsc::UnboundedReceiver<PollResult>> {
        self.state.lock().ok()?.completed_rx.take()
    }

    /// Loads endpoints, skipping file open and JSON parse when the config file
    /// and its parent directory stat stamps are unchanged.
    fn load_endpoints(&self) -> Result<Vec<Endpoint>, String> {
        let path = endpoints::config_root().map(|root| root.join("masil/endpoints.json"));
        if let Some(ref path) = path {
            let dir_stamp = path.parent().and_then(PathStamp::of);
            let file_stamp = PathStamp::of(path);
            if let Ok(state) = self.state.lock()
                && let Some(cached) = &state.endpoints_cache
                && cached.path == *path
                && cached.dir_stamp == dir_stamp
                && cached.file_stamp == file_stamp
            {
                return Ok(cached.endpoints.clone());
            }
            let loaded = endpoints::load()?;
            if let Ok(mut state) = self.state.lock() {
                state.endpoints_cache = Some(EndpointsCache {
                    path: path.clone(),
                    dir_stamp,
                    file_stamp,
                    endpoints: loaded.clone(),
                });
            }
            return Ok(loaded);
        }
        endpoints::load()
    }

    /// Applies one completed poll result immediately and builds an updated snapshot.
    pub(crate) fn finish_poll(&self, done: PollResult) -> Result<FleetSnapshot, String> {
        let endpoints = self.load_endpoints()?;
        let mut state = self.state.lock().map_err(|_| "fleet state unavailable")?;
        // Reap finished JoinSet handles without blocking.
        while state.work.try_join_next().is_some() {}
        state.apply_result(done, &endpoints);
        Self::build_snapshot(&state, &endpoints)
    }

    pub async fn poll(&self) -> Result<FleetSnapshot, String> {
        let endpoints = self.load_endpoints()?;
        {
            let mut state = self.state.lock().map_err(|_| "fleet state unavailable")?;
            state
                .cache
                .retain(|id, _| id == "local" || endpoints.iter().any(|e| e.id == *id));
            state.pending.retain(|id, (old, handle, cancelled)| {
                let keep = id == "local"
                    || endpoints
                        .iter()
                        .any(|e| e.id == *id && e.enabled && key(e) == *old);
                if !keep {
                    cancelled.store(true, Ordering::Release);
                    handle.abort();
                }
                keep
            });
            while state.work.try_join_next().is_some() {}
            let mut ready = Vec::new();
            if let Some(rx) = &mut state.completed_rx {
                while let Ok(done) = rx.try_recv() {
                    ready.push(done);
                }
            }
            for done in ready {
                state.apply_result(done, &endpoints);
            }
            for endpoint in &endpoints {
                if endpoint.enabled && !state.pending.contains_key(&endpoint.id) {
                    let request_endpoint = endpoint.clone();
                    let local = self.local.native.socket.clone();
                    let fingerprint = key(endpoint);
                    let cancelled = Arc::new(AtomicBool::new(false));
                    let sender = CompletionSender {
                        id: request_endpoint.id.clone(),
                        fingerprint: fingerprint.clone(),
                        tx: state.completed_tx.clone(),
                        cancelled: cancelled.clone(),
                        sent: false,
                    };
                    let handle = state.work.spawn(async move {
                        let result = request_endpoint
                            .call_through(&Request::List, Some(&local))
                            .await
                            .and_then(parse_inventory);
                        sender.send(result);
                    });
                    state
                        .pending
                        .insert(endpoint.id.clone(), (fingerprint, handle, cancelled));
                }
            }
            if !state.pending.contains_key("local") {
                let local = self.local.clone();
                let view = self.local_view.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                let sender = CompletionSender {
                    id: "local".to_owned(),
                    fingerprint: "local".to_owned(),
                    tx: state.completed_tx.clone(),
                    cancelled: cancelled.clone(),
                    sent: false,
                };
                let handle = state.work.spawn(async move {
                    let result = local.list_view_with_boot(view.as_deref()).await;
                    sender.send(result);
                });
                state
                    .pending
                    .insert("local".into(), ("local".into(), handle, cancelled));
            }
        }
        let state = self.state.lock().map_err(|_| "fleet state unavailable")?;
        Self::build_snapshot(&state, &endpoints)
    }

    fn build_snapshot(state: &State, endpoints: &[Endpoint]) -> Result<FleetSnapshot, String> {
        let mut agents = Vec::new();
        let mut statuses = Vec::new();
        let mut epoch = Vec::new();
        let mut sources = vec![(
            "local".to_owned(),
            "Local".to_owned(),
            true,
            "local".to_owned(),
        )];
        sources.extend(
            endpoints
                .iter()
                .map(|e| (e.id.clone(), e.label.clone(), e.enabled, key(e))),
        );
        for (id, label, enabled, fingerprint) in sources {
            let cached = state.cache.get(&id).filter(|c| c.key == fingerprint);
            let error = if !enabled {
                Some("disabled".to_owned())
            } else {
                cached.map_or_else(
                    || Some("connecting".to_owned()),
                    |c| {
                        c.error.clone().or_else(|| {
                            (c.updated.elapsed() > Duration::from_secs(5))
                                .then(|| "refresh overdue".to_owned())
                        })
                    },
                )
            };
            let connected = error.is_none();
            epoch.push(json!([id, fingerprint, cached.map(|c| &c.boot), connected]));
            if let Some(cached) = cached {
                for mut agent in cached.agents.clone() {
                    agent.endpoint_id = id.clone();
                    agent.endpoint_key = fingerprint.clone();
                    agent.stale = !connected;
                    if !endpoints.is_empty() {
                        agent.id = format!("{id}::{}", agent.name);
                        agent.endpoint_label = label.clone();
                    }
                    agents.push(agent);
                }
            }
            statuses.push(EndpointStatus {
                id,
                label,
                connected,
                error,
            });
        }
        Ok(FleetSnapshot {
            epoch: serde_json::to_string(&epoch).map_err(|e| e.to_string())?,
            agents,
            endpoints: statuses,
        })
    }
    fn remote(&self, agent: &Agent) -> Result<Option<Endpoint>, String> {
        if agent.stale {
            return Err(
                "endpoint_unreachable: endpoint is unavailable; refresh before acting".into(),
            );
        }
        if agent.endpoint_id.is_empty() || agent.endpoint_id == "local" {
            return Ok(None);
        }
        let endpoint = endpoints::load()?
            .into_iter()
            .find(|e| e.id == agent.endpoint_id && e.enabled)
            .ok_or("endpoint_unreachable: endpoint was removed or disabled")?;
        if key(&endpoint) != agent.endpoint_key {
            return Err(
                "identity_mismatch: endpoint connection changed; refresh before acting".into(),
            );
        }
        Ok(Some(endpoint))
    }
    async fn action(
        &self,
        endpoint: Endpoint,
        agent: &Agent,
        action: Action,
    ) -> Result<Value, String> {
        // Reads may go through this server's link; the rest call.
        endpoint
            .call_through(
                &Request::Action {
                    expected: Expected::from(agent),
                    action,
                },
                Some(&self.local.native.socket),
            )
            .await
    }
    pub async fn read(&self, agent: &Agent, history: bool) -> Result<String, String> {
        if let Some(e) = self.remote(agent)? {
            let value = self.action(e, agent, Action::Read { history }).await?;
            value["text"]
                .as_str()
                .map(str::to_owned)
                .ok_or("invalid remote screen response".into())
        } else {
            self.local.read(agent, history).await
        }
    }
    pub async fn rename(&self, agent: &Agent, name: &str) -> Result<(), String> {
        if let Some(e) = self.remote(agent)? {
            self.action(e, agent, Action::Rename { name: name.into() })
                .await
                .map(|_| ())
        } else {
            self.local.rename(agent, name).await
        }
    }
    pub async fn draft(&self, agent: &Agent, text: &str) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            self.action(e, agent, Action::Draft { text: text.into() })
                .await
        } else {
            self.local.draft(agent, text).await
        }
    }
    pub async fn prompt(&self, agent: &Agent, text: &str) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            self.action(
                e,
                agent,
                Action::Prompt {
                    text: text.into(),
                    operation: None,
                },
            )
            .await
        } else {
            self.local.prompt(agent, text).await
        }
    }
    /// Interrupts are durable operations here and on an endpoint.
    pub async fn interrupt(&self, agent: &Agent) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            match self
                .action(e.clone(), agent, Action::Interrupt { operation: None })
                .await
            {
                // An endpoint older than durable remote interrupts still
                // takes the key press: the provider's measured keys, while
                // it is listed as working.
                Err(error) if error.starts_with("remote_unsupported") => {
                    super::remote_cli::plain_interrupt(&e, agent).await
                }
                result => result,
            }
        } else {
            self.local.interrupt(agent, None).await
        }
    }
    /// This server's inbox for the management window; empty without a store
    /// read while the inbox is off.
    pub async fn inbox_view(&self, all: bool) -> Result<super::inbox::InboxView, String> {
        if !self.local.inbox_switch().await {
            return Ok(super::inbox::InboxView::default());
        }
        self.local.inbox_view(all, 100).await
    }

    /// The pending requests masil can answer for this agent.
    pub async fn requests(&self, agent: &Agent) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            return self.action(e, agent, Action::Requests).await;
        }
        let agent = self.answering(agent).await?;
        self.local.requests(&agent).await
    }

    pub async fn answer(
        &self,
        agent: &Agent,
        request: &str,
        reply: super::answer::Reply,
    ) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            let action = Action::Answer {
                request: request.into(),
                args: reply.words(),
            };
            return self.action(e, agent, action).await;
        }
        let agent = self.answering(agent).await?;
        self.local.answer(&agent, request, reply).await
    }

    /// The agent's prompt queue.
    pub async fn queue_view(&self, agent: &Agent) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            return self.action(e, agent, Action::Queue { args: vec![] }).await;
        }
        let agent = self.local.get(&agent.pane_id).await?;
        self.local.queue_view(&agent).await
    }

    pub async fn queue_op(
        &self,
        agent: &Agent,
        op: super::queue::QueueOp,
    ) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            // A path typed or dropped here names a file here: it is sent to
            // the agent's attachment directory there, and the item names
            // the copy.
            if let super::queue::QueueOp::Attach { id, path, revision } = &op {
                let local = std::path::PathBuf::from(super::queue::dropped_path(path));
                if !local.is_absolute() {
                    return Err("invalid_argument: for an endpoint's agent, drop the file or give its absolute path on this machine".into());
                }
                let receipt = super::transfer::send(
                    &e,
                    &local,
                    super::transfer::Destination::Attachment {
                        run: agent.run.clone(),
                    },
                )
                .await?;
                let remote = receipt["path"]
                    .as_str()
                    .ok_or("endpoint_unreachable: the receipt names no path")?
                    .to_owned();
                let args = vec![
                    "attach".into(),
                    id.to_string(),
                    remote,
                    "--revision".into(),
                    revision.to_string(),
                ];
                return self.action(e, agent, Action::Queue { args }).await;
            }
            return self
                .action(e, agent, Action::Queue { args: op.words() })
                .await;
        }
        self.local.queue_op(agent, op).await
    }

    /// Working tree changes, checkpoints and restore (P6). An endpoint's
    /// agent offers its changes and diffs only.
    pub async fn changes_op(
        &self,
        agent: &Agent,
        op: super::changes::ChangesOp,
    ) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            let args = match op {
                super::changes::ChangesOp::List => vec![],
                super::changes::ChangesOp::Diff { path } => vec!["--file".into(), path],
                _ => {
                    return Err("remote_unsupported: checkpoints of an endpoint's agent are made and restored on that host".into());
                }
            };
            return self.action(e, agent, Action::Changes { args }).await;
        }
        let agent = self.local.get(&agent.pane_id).await?;
        self.local.changes_op(&agent, op).await
    }

    /// The agent as its pane runs it now: answers find the provider's server
    /// through the pane's current processes, not a listed copy.
    async fn answering(&self, agent: &Agent) -> Result<Agent, String> {
        let current = self.local.get(&agent.pane_id).await?;
        if current.run != agent.run || current.generation != agent.generation {
            return Err("target_absent: the pane runs another agent now".into());
        }
        Ok(current)
    }

    /// Every local agent, whatever the saved view hides.
    pub async fn local_agents(&self) -> Result<Vec<Agent>, String> {
        self.local.list().await
    }

    pub async fn acknowledge_many(&self, agents: &[Agent]) -> Result<usize, String> {
        self.local.acknowledge_many(agents).await
    }

    /// `through` bounds the local inbox read to what the caller displayed; a
    /// remote server bounds it by when it read the agent.
    pub async fn acknowledge(&self, agent: &Agent, through: super::Through) -> Result<(), String> {
        if let Some(e) = self.remote(agent)? {
            self.action(e, agent, Action::Ack).await.map(|_| ())
        } else {
            self.local.acknowledge(agent, through).await
        }
    }
    pub async fn close(&self, agent: &Agent) -> Result<(), String> {
        if let Some(e) = self.remote(agent)? {
            self.action(e, agent, Action::Close).await.map(|_| ())
        } else {
            self.local.close(agent).await
        }
    }
    pub async fn resume(&self, agent: &Agent, name: &str) -> Result<Value, String> {
        if let Some(e) = self.remote(agent)? {
            self.action(e, agent, Action::Resume { name: name.into() })
                .await
        } else {
            let current = self.local.get(&agent.pane_id).await?;
            if current.run != agent.run
                || current.boot != agent.boot
                || current.session_id != agent.session_id
            {
                return Err("identity_mismatch: agent session changed before resume".into());
            }
            self.local
                .start(
                    name,
                    &agent.provider,
                    Path::new(&agent.cwd),
                    &[],
                    Some(self.local.resume_session(agent)?),
                    None,
                )
                .await
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn start_at(
        &self,
        endpoint: &str,
        expected_key: &str,
        name: &str,
        provider: &str,
        cwd: &Path,
        args: &[String],
        session: Option<&str>,
        split: Option<&str>,
    ) -> Result<Value, String> {
        if endpoint == "local" {
            if expected_key != "local" {
                return Err("identity_mismatch: local endpoint identity changed".into());
            }
            return self
                .local
                .start(name, provider, cwd, args, session, split)
                .await;
        }
        let e = endpoints::load()?
            .into_iter()
            .find(|e| e.id == endpoint && e.enabled)
            .ok_or("target_absent: unknown or disabled endpoint")?;
        if key(&e) != expected_key {
            return Err(
                "identity_mismatch: endpoint connection changed since the start dialog opened"
                    .into(),
            );
        }
        e.call(&Request::Start {
            name: name.into(),
            provider: provider.into(),
            cwd: cwd.to_string_lossy().into_owned(),
            args: args.to_vec(),
            session: session.map(str::to_owned),
            split: split.map(str::to_owned),
            boot: None,
            operation_id: None,
            worktree: None,
            answers: false,
        })
        .await
    }
    pub async fn focus_from(&self, agent: &Agent, origin: Option<&str>) -> Result<(), String> {
        self.focus_from_inner(agent, origin, None).await
    }

    pub async fn focus_from_guarded(
        &self,
        agent: &Agent,
        origin: Option<&str>,
        guard: &crate::native_ui::FocusGuard,
    ) -> Result<(), String> {
        self.focus_from_inner(agent, origin, Some(guard)).await
    }

    async fn focus_from_inner(
        &self,
        agent: &Agent,
        origin: Option<&str>,
        guard: Option<&crate::native_ui::FocusGuard>,
    ) -> Result<(), String> {
        check_focus_guard(guard)?;
        let Some(endpoint) = self.remote(agent)? else {
            return match guard {
                Some(guard) => self
                    .local
                    .focus_from_guarded(agent, origin, guard)
                    .await
                    .map(|_| ()),
                None => self.local.focus_from(agent, origin).await.map(|_| ()),
            };
        };
        // The identities go on a local command line below.
        if !endpoints::valid_agent(agent) {
            return Err("invalid endpoint agent identities".into());
        }
        // Revalidate before creating a connection window; no remote process is started by polling.
        check_focus_guard(guard)?;
        self.action(endpoint.clone(), agent, Action::Read { history: false })
            .await?;
        check_focus_guard(guard)?;
        let marker = format!(
            "{:x}",
            Sha256::digest(format!(
                "{}:{}:{}:{}",
                key(&endpoint),
                agent.boot,
                agent.pane_id,
                agent.run
            ))
        );
        // The management lock covers finding this agent's connection window
        // and creating one, so two desks cannot both create it. The calls
        // to the endpoint that verify the connection take seconds and are
        // made without the lock: a local start, rename or close would be
        // refused meanwhile.
        let (boot, pane, generation, lease) = {
            let _lock = self.local.lock()?;
            check_focus_guard(guard)?;
            let existing = self.connection_window(&marker).await?;
            check_focus_guard(guard)?;
            let boot = self.local.boot().await?;
            check_focus_guard(guard)?;
            match existing {
                Some((pane, generation, lease)) => (boot, pane, generation, lease),
                None => {
                    let lease = super::nonce()?;
                    let args = connection_command(&endpoint, agent, &lease)?;
                    check_focus_guard(guard)?;
                    let output = self
                        .local
                        .command(&args.iter().map(String::as_str).collect::<Vec<_>>())
                        .await?;
                    let fields: Vec<_> = output.trim().split('\t').collect();
                    if fields.len() != 2 {
                        return Err("connection window outcome unknown; inspect local panes".into());
                    }
                    // Creation has completed: retain its identity before
                    // honoring cancellation, so a later open can reuse it.
                    // The generation guard refuses a replaced pane.
                    if !fields[0]
                        .strip_prefix('%')
                        .is_some_and(|id| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
                    {
                        return Err("invalid connection pane identity".into());
                    }
                    let generation: u64 = fields[1]
                        .parse()
                        .map_err(|_| "invalid connection pane generation")?;
                    self.local
                        .command(&[
                            "if-shell", "-F", "-t", fields[0],
                            &format!("#{{&&:#{{==:#{{masil_core_boot_id}},{boot}}},#{{==:#{{masil_pty_generation}},{generation}}}}}"),
                            &format!("set-option -p -t {} @masil-agent-connection '{marker}:{generation}:{lease}'", fields[0]),
                            "",
                        ])
                        .await?;
                    (boot, fields[0].to_owned(), fields[1].to_owned(), lease)
                }
            }
        };
        super::location::publish_remote(
            &self.local,
            agent,
            &boot,
            &pane,
            &generation,
            &format!("{marker}:{generation}:{lease}"),
        )
        .await;
        // A window found may be one another open created a moment ago and
        // is still verifying: it gets the same wait as one created here.
        let verified = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                check_focus_guard(guard)?;
                match self
                    .action(
                        endpoint.clone(),
                        agent,
                        Action::ConnectionStatus {
                            lease: lease.clone(),
                        },
                    )
                    .await
                {
                    Ok(_) => return Ok::<(), String>(()),
                    Err(error) if error.contains("starting or no longer exists") => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await
        .map_err(|_| {
            "remote connection was not confirmed; inspect its local connection window".to_owned()
        })?;
        verified?;
        check_focus_guard(guard)?;
        match guard {
            Some(guard) => {
                self.local
                    .native
                    .navigate_guarded(
                        &boot,
                        &pane,
                        &generation,
                        origin,
                        &self.local.native.socket,
                        guard,
                    )
                    .await
            }
            None => {
                self.local
                    .native
                    .navigate(&boot, &pane, &generation, origin, &self.local.native.socket)
                    .await
            }
        }
        .map(|_| ())
    }

    /// The live local pane that holds the connection `marker` names: its
    /// pane ID, PTY generation and the lease it was opened with.
    async fn connection_window(
        &self,
        marker: &str,
    ) -> Result<Option<(String, String, String)>, String> {
        let panes = self
            .local
            .command(&[
                "list-panes",
                "-a",
                "-F",
                "#{pane_id}\t#{masil_pty_generation}\t#{pane_dead}\t#{@masil-agent-connection}",
            ])
            .await?;
        for line in panes.lines() {
            let f: Vec<_> = line.split('\t').collect();
            if f.len() != 4 || f[2] != "0" {
                continue;
            }
            let parts: Vec<_> = f[3].split(':').collect();
            if parts.len() == 3 && parts[0] == marker && parts[1] == f[1] {
                return Ok(Some((
                    f[0].to_owned(),
                    f[1].to_owned(),
                    parts[2].to_owned(),
                )));
            }
        }
        Ok(None)
    }
}

/// The local `new-window` command that opens the connection to `agent`:
/// `endpoint-connect` with the endpoint and the identities the agent was
/// listed with.
fn connection_command(
    endpoint: &Endpoint,
    agent: &Agent,
    lease: &str,
) -> Result<Vec<String>, String> {
    let name = window_name(&endpoint.id, &agent.name)?;
    let executable = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut args = vec![
        "new-window".to_owned(),
        "-d".into(),
        "-P".into(),
        "-F".into(),
        "#{pane_id}\t#{masil_pty_generation}".into(),
        "-n".into(),
        name,
    ];
    let config_root = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".config"))
        })
        .ok_or("endpoint configuration root unavailable")?;
    args.extend([
        "-e".into(),
        format!(
            "XDG_CONFIG_HOME={}",
            config_root
                .to_str()
                .ok_or("endpoint configuration root is not UTF-8")?
        ),
    ]);
    for name in ["HOME", "PATH", "SSH_AUTH_SOCK"] {
        if let Ok(value) = std::env::var(name) {
            args.extend(["-e".into(), format!("{name}={value}")]);
        } else if name == "SSH_AUTH_SOCK" {
            args.extend(["-e".into(), "SSH_AUTH_SOCK=".into()]);
        }
    }
    args.extend([
        "--".into(),
        executable.to_string_lossy().into_owned(),
        "agent".into(),
        "endpoint-connect".into(),
        endpoint.id.clone(),
        key(endpoint),
        agent.pane_id.clone(),
        agent.boot.clone(),
        agent.generation.clone(),
        agent.run.clone(),
        lease.to_owned(),
    ]);
    without_separator(args)
}

/// The connection window's name. The core expands `new-window -n` as a
/// format, so a name with '#' is refused here, whatever was checked before.
fn window_name(endpoint: &str, agent: &str) -> Result<String, String> {
    let name = format!("{endpoint}:{agent}");
    if name.contains('#') {
        return Err("invalid_argument: the connection window name contains '#'".into());
    }
    Ok(name)
}

/// tmux ends a command at an argument that ends in ';' and reads what
/// follows as another command, so a command built from an endpoint's or the
/// environment's text is refused when one of its arguments does.
fn without_separator(args: Vec<String>) -> Result<Vec<String>, String> {
    if args.iter().any(|arg| arg.ends_with(';')) {
        return Err("invalid_argument: an argument of the connection window ends in ';'".into());
    }
    Ok(args)
}

fn parse_inventory(value: Value) -> Result<(String, Vec<Agent>), String> {
    let boot = value["boot"]
        .as_str()
        .filter(|boot| super::valid_boot(boot).is_ok())
        .ok_or("invalid endpoint boot identity")?
        .to_owned();
    let agents: Vec<Agent> = serde_json::from_value(value["agents"].clone())
        .map_err(|e| format!("invalid endpoint inventory: {e}"))?;
    if agents.len() > 64
        || agents
            .iter()
            .any(|a| a.boot != boot || !endpoints::valid_agent(a))
    {
        return Err("invalid endpoint agent identities".into());
    }
    Ok((boot, agents))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";

    #[tokio::test]
    async fn a_panicked_poll_task_ends_its_pending_mark_with_an_error() {
        let mut state = State::default();
        let handle = state.work.spawn(async { panic!("poll task panic") });
        let task = handle.id();
        state.pending.insert(
            "edge".into(),
            ("key".into(), handle, Arc::new(AtomicBool::new(false))),
        );
        let (_, joined) = state
            .work
            .join_next_with_id()
            .await
            .map(|r| (0, r))
            .unwrap();
        let error = joined.unwrap_err();
        assert_eq!(error.id(), task);
        state.task_failed(error.id(), "job_failed: inventory task failed".into());
        assert!(state.pending.is_empty());
        let cached = &state.cache["edge"];
        assert_eq!(cached.key, "key");
        assert!(cached.error.as_deref().unwrap().starts_with("job_failed:"));
    }

    /// An inventory of one agent as an endpoint lists it, with `change`
    /// applied to the agent.
    fn inventory(change: impl FnOnce(&mut Value)) -> Value {
        let mut agent = json!({
            "id": "builder", "name": "builder", "provider": "claude", "pane_id": "%3",
            "window_id": "@1", "workspace": "main", "cwd": "/srv", "boot": BOOT,
            "generation": "2", "run": "0123456789abcdef0123456789abcdef",
            "process": "running", "state": "idle",
            "evidence": {"state": "idle", "source": "screen"},
            "seen": true, "revision": "1", "returned_idle": false,
        });
        change(&mut agent);
        json!({"boot": BOOT, "agents": [agent]})
    }

    #[test]
    fn an_inventory_with_listed_identities_is_taken() {
        let (boot, agents) = parse_inventory(inventory(|_| {})).unwrap();
        assert_eq!(boot, BOOT);
        assert_eq!(agents[0].name, "builder");
        // An agent masil did not start: its name and run come from the pane.
        let (_, agents) = parse_inventory(inventory(|agent| {
            agent["name"] = json!("claude-3");
            agent["run"] = json!(format!("{BOOT}-%3-2-4242"));
        }))
        .unwrap();
        assert_eq!(agents[0].run, format!("{BOOT}-%3-2-4242"));
    }

    #[test]
    fn an_inventory_with_identities_of_another_shape_is_refused() {
        // 35 characters and ';': the length a boot has, ending a tmux
        // command where it is an argument.
        let ending = format!("{};", &BOOT[..35]);
        let cases: [(&str, Value); 9] = [
            ("boot", json!(ending)),
            ("generation", json!("run-shell")),
            ("generation", json!("2;")),
            ("name", json!("builder;")),
            ("name", json!("Builder")),
            ("run", json!("touch /tmp/x")),
            ("run", json!("run;")),
            ("run", json!("")),
            ("pane_id", json!("%3;")),
        ];
        for (field, value) in cases {
            let error = parse_inventory(inventory(|agent| agent[field] = value.clone()))
                .err()
                .unwrap_or_else(|| panic!("{field} {value} was taken"));
            assert_eq!(
                error, "invalid endpoint agent identities",
                "{field} {value}"
            );
        }
        // The endpoint's own boot, ending the same way.
        let mut whole = inventory(|agent| agent["boot"] = json!(ending));
        whole["boot"] = json!(ending);
        assert_eq!(
            parse_inventory(whole).err().as_deref(),
            Some("invalid endpoint boot identity")
        );
    }

    #[test]
    fn a_command_argument_that_ends_a_tmux_command_is_refused() {
        let words = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
        let args: Vec<String> = words(&["new-window", "-n", "build:builder", "--", "/bin/a;b"]);
        assert_eq!(without_separator(args.clone()).unwrap(), args);
        for last in ["run;", ";", "run\\;"] {
            let error = without_separator(words(&["new-window", "--", "exe", last, "run-shell"]))
                .unwrap_err();
            assert!(error.starts_with("invalid_argument:"), "{error}");
        }
    }

    #[test]
    fn the_connection_command_refuses_an_identity_that_ends_a_tmux_command() {
        let (_, mut agents) = parse_inventory(inventory(|_| {})).unwrap();
        let mut agent = agents.remove(0);
        let endpoint = Endpoint {
            id: "build".into(),
            label: "Build".into(),
            enabled: true,
            socket: "/tmp/masil.sock".into(),
            host: None,
            binary: "masil-agent".into(),
        };
        let lease = "0".repeat(32);
        // Without HOME or XDG_CONFIG_HOME there is no command to check.
        if let Ok(args) = connection_command(&endpoint, &agent, &lease) {
            assert_eq!(args.last(), Some(&lease));
            assert!(args.contains(&"build:builder".to_owned()));
        }
        agent.run = "run;".into();
        assert!(connection_command(&endpoint, &agent, &lease).is_err());
        assert!(connection_command(&endpoint, &agent, "lease;").is_err());
    }

    #[test]
    fn a_window_name_the_core_would_expand_is_refused() {
        assert_eq!(window_name("build", "builder").unwrap(), "build:builder");
        for name in ["x#(id)", "v#{socket_path}", "#"] {
            assert_eq!(
                window_name("build", name).unwrap_err(),
                "invalid_argument: the connection window name contains '#'"
            );
        }
        // The name is checked before anything else of the command is read.
        let (_, mut agents) = parse_inventory(inventory(|_| {})).unwrap();
        let mut agent = agents.remove(0);
        agent.name = "x#(id)".into();
        let endpoint = Endpoint {
            id: "build".into(),
            label: "Build".into(),
            enabled: true,
            socket: "/tmp/masil.sock".into(),
            host: None,
            binary: "masil-agent".into(),
        };
        assert_eq!(
            connection_command(&endpoint, &agent, &"0".repeat(32)).unwrap_err(),
            "invalid_argument: the connection window name contains '#'"
        );
    }

    #[tokio::test]
    async fn completed_poll_delivers_immediately_via_update_channel() {
        let mut state = State::default();
        let mut rx = state.completed_rx.take().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let sender = CompletionSender {
            id: "local".into(),
            fingerprint: "local".into(),
            tx: state.completed_tx.clone(),
            cancelled: cancelled.clone(),
            sent: false,
        };
        let (_, agents) = parse_inventory(inventory(|_| {})).unwrap();
        let handle = state.work.spawn(async move {
            sender.send(Ok((BOOT.to_owned(), agents)));
        });
        state
            .pending
            .insert("local".into(), ("local".into(), handle, cancelled));
        // Receive directly from the channel without waiting for a second poll tick.
        let done = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("immediate update")
            .expect("channel open");
        state.apply_result(done, &[]);
        assert!(state.pending.is_empty());
        let cached = &state.cache["local"];
        assert_eq!(cached.boot, BOOT);
        assert_eq!(cached.agents.len(), 1);
        assert!(cached.error.is_none());
        let snapshot = Fleet::build_snapshot(&state, &[]).unwrap();
        assert_eq!(snapshot.agents.len(), 1);
        assert!(snapshot.endpoints[0].connected);
    }

    #[tokio::test]
    async fn a_panicked_completion_sender_reports_failure_and_clears_pending() {
        let mut state = State::default();
        let mut rx = state.completed_rx.take().unwrap();
        let cancelled = Arc::new(AtomicBool::new(false));
        let sender = CompletionSender {
            id: "edge".into(),
            fingerprint: "fp".into(),
            tx: state.completed_tx.clone(),
            cancelled: cancelled.clone(),
            sent: false,
        };
        let handle = state.work.spawn(async move {
            let _guard = sender;
            panic!("simulated poll panic");
        });
        state
            .pending
            .insert("edge".into(), ("fp".into(), handle, cancelled));
        let done = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("panic notification")
            .expect("channel open");
        assert_eq!(done.0, "edge");
        assert!(done.2.as_ref().unwrap_err().starts_with("job_failed:"));
        // A cancelled sender emits nothing when dropped.
        let cancelled = Arc::new(AtomicBool::new(true));
        drop(CompletionSender {
            id: "edge".into(),
            fingerprint: "fp".into(),
            tx: state.completed_tx.clone(),
            cancelled,
            sent: false,
        });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn server_restart_during_inventory_is_rejected() {
        let other = "ffffffff-ffff-ffff-ffff-ffffffffffff";
        assert!(super::super::view::verify_boot_unchanged(BOOT, Some(BOOT), None).is_ok());
        assert!(super::super::view::verify_boot_unchanged(BOOT, Some(BOOT), Some(BOOT)).is_ok());
        assert_eq!(
            super::super::view::verify_boot_unchanged(BOOT, Some(other), None).unwrap_err(),
            "native server restarted during inventory"
        );
        assert_eq!(
            super::super::view::verify_boot_unchanged(BOOT, Some(BOOT), Some(other)).unwrap_err(),
            "native server restarted during inventory"
        );
        // Applying a restart error marks local disconnected so stale rows cannot act.
        let mut state = State::default();
        let (_, agents) = parse_inventory(inventory(|_| {})).unwrap();
        state.apply_result(
            ("local".into(), "local".into(), Ok((BOOT.into(), agents))),
            &[],
        );
        state.apply_result(
            (
                "local".into(),
                "local".into(),
                Err("native server restarted during inventory".into()),
            ),
            &[],
        );
        let snapshot = Fleet::build_snapshot(&state, &[]).unwrap();
        assert!(!snapshot.endpoints[0].connected);
        assert_eq!(
            snapshot.endpoints[0].error.as_deref(),
            Some("native server restarted during inventory")
        );
        assert!(snapshot.agents.iter().all(|agent| agent.stale));
    }
}
