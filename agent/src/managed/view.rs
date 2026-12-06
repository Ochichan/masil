//! Saved filters and deterministic ordering for agent list presentation.

use super::desk_state::DeskState;
use super::navigation_history::History;
use super::operations::{Store, ViewChange, ViewPreference};
use super::workspace_groups::State;
use super::{Agent, Manager};
use crate::providers;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::Path;

pub(super) const OPTION: &str = "@masil-agent-view";
const USAGE: &str = "usage: view requires get, clear, or set [--provider ID] [--state STATE] [--workspace NAME] [--sort ORDER], and --client-view for one terminal client's view";
const VERSION: u32 = 1;
const MAX_WORKSPACES: usize = 64;
const STATES: [&str; 5] = ["idle", "working", "blocked", "unknown", "exited"];
/// Selects the per-client view in `view` and `list` (D1, RL-12).
pub(crate) const CLIENT_FLAG: &str = "--client-view";
/// The longest agent UI state a client row keeps.
const MAX_UI: usize = super::operations::VIEW_UI_MAX;
const NAVIGATION_HISTORY: &str = "navigation_history";
const WORKSPACE_GROUPS: &str = "workspace_groups";
const DESK_STATE: &str = "desk_state";
pub(super) const UNSTABLE: &str = "client_profile_unstable: this terminal gives masil no stable identity; set MASIL_CLIENT_KEY in it before attaching";

/// The client a `--client-view` command or the agent UI acts for, and what
/// the operation store keeps for it.
#[derive(Clone, Debug)]
pub(crate) struct ClientView {
    /// The client's terminal profile; None when its terminal gives no
    /// stable identity (`unstable`), and nothing is kept for it.
    pub(crate) profile: Option<String>,
    stored: Option<ViewPreference>,
}

impl ClientView {
    /// The client's own saved view as stored, when it has one.
    pub(crate) fn view_text(&self) -> Option<&str> {
        self.stored.as_ref()?.view.as_deref()
    }

    /// The agent UI state the client last left, when there is one.
    pub(crate) fn ui(&self) -> Option<&str> {
        self.stored.as_ref().map(|row| row.ui.as_str())
    }

    /// Fails for a damaged saved view; a client without one passes.
    pub(crate) fn check(&self) -> Result<(), String> {
        self.view_text()
            .map_or(Ok(()), |text| client_view_from_text(text).map(drop))
    }
}

/// `profile` when it is a stable `masil_client_profile`; None for
/// `unstable`.
pub(super) fn stable_profile(profile: &str) -> Result<Option<String>, String> {
    if profile == "unstable" {
        return Ok(None);
    }
    if (16..=128).contains(&profile.len())
        && profile
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        Ok(Some(profile.to_owned()))
    } else {
        Err("invalid_target: the client's profile is malformed".into())
    }
}

/// The client view of a server, read without creating the store.
pub(super) async fn resolve_client(
    native: &crate::native_ui::Context,
) -> Result<ClientView, String> {
    let profile = stable_profile(&native.client_profile().await?)?;
    let stored = match &profile {
        Some(profile) => Store::view_preference_readonly(&native.socket, profile)?,
        None => None,
    };
    Ok(ClientView { profile, stored })
}

/// A client's saved view; a damaged one names its own way out.
fn client_view_from_text(encoded: &str) -> Result<SavedView, String> {
    view_from_text(encoded).map_err(|_| {
        "invalid client agent view; clear it with agent view clear --client-view".into()
    })
}

/// Reads one terminal's durable desk state without creating or changing the store.
pub(crate) fn load_desk_state(socket: &Path, profile: &str) -> Result<DeskState, String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let stored = Store::view_preference_readonly(socket, profile)?;
    match stored {
        Some(stored) => DeskState::parse_ui(&stored.ui),
        None => Ok(DeskState::default()),
    }
}

/// Replaces only the authoritative desk namespace when its revision still
/// matches `expected_revision`.
pub(crate) fn save_desk_state(
    socket: &Path,
    profile: &str,
    expected_revision: u64,
    next: &DeskState,
) -> Result<(), String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let mut store = Store::open(socket)?;
    save_desk_state_in(
        &mut store,
        profile,
        expected_revision,
        next,
        crate::observation::now_ms(),
    )
}

fn save_desk_state_in(
    store: &mut Store,
    profile: &str,
    expected_revision: u64,
    next: &DeskState,
    now: u64,
) -> Result<(), String> {
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or("revision_mismatch: desk state revision overflow")?;
    next.validate()?;
    if next.revision != next_revision {
        return Err("revision_mismatch: desk state next revision is invalid".into());
    }
    let encoded = next.encode();
    store.merge_view_ui(profile, now, move |stored| {
        let current = DeskState::from_ui(stored)?;
        if current.revision != expected_revision {
            return Err("revision_mismatch: desk state changed".into());
        }
        stored.insert(DESK_STATE.into(), encoded);
        Ok(())
    })
}

pub(crate) fn load_navigation_history(socket: &Path, profile: &str) -> Result<History, String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let stored = Store::view_preference_readonly(socket, profile)?;
    navigation_history_from_preference(stored.as_ref())
}

pub(crate) fn save_navigation_history(
    socket: &Path,
    profile: &str,
    expected_revision: u64,
    history: &History,
) -> Result<(), String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let mut store = Store::open(socket)?;
    save_navigation_history_in(
        &mut store,
        profile,
        expected_revision,
        history,
        crate::observation::now_ms(),
    )
}

fn save_navigation_history_in(
    store: &mut Store,
    profile: &str,
    expected_revision: u64,
    history: &History,
    now: u64,
) -> Result<(), String> {
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or("revision_mismatch: navigation history revision overflow")?;
    let validated = History::parse(history.encode())?;
    if validated.revision != next_revision {
        return Err("revision_mismatch: navigation history next revision is invalid".into());
    }
    store.merge_view_ui(profile, now, move |ui| {
        let current = History::parse(ui.get(NAVIGATION_HISTORY).cloned().unwrap_or(Value::Null))?;
        if current.revision != expected_revision {
            return Err("revision_mismatch: navigation history changed".into());
        }
        ui.insert(NAVIGATION_HISTORY.into(), validated.encode());
        Ok(())
    })
}

fn navigation_history_from_preference(stored: Option<&ViewPreference>) -> Result<History, String> {
    let Some(stored) = stored else {
        return Ok(History::default());
    };
    let ui = parse_ui_object(&stored.ui)?;
    History::parse(ui.get(NAVIGATION_HISTORY).cloned().unwrap_or(Value::Null))
}

pub(crate) fn load_workspace_groups(socket: &Path, profile: &str) -> Result<State, String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let stored = Store::view_preference_readonly(socket, profile)?;
    workspace_groups_from_preference(stored.as_ref())
}

pub(crate) fn save_workspace_groups(
    socket: &Path,
    profile: &str,
    expected_revision: u64,
    state: &State,
) -> Result<(), String> {
    stable_profile(profile)?.ok_or(UNSTABLE)?;
    let mut store = Store::open(socket)?;
    save_workspace_groups_in(
        &mut store,
        profile,
        expected_revision,
        state,
        crate::observation::now_ms(),
    )
}

fn save_workspace_groups_in(
    store: &mut Store,
    profile: &str,
    expected_revision: u64,
    state: &State,
    now: u64,
) -> Result<(), String> {
    let next_revision = expected_revision
        .checked_add(1)
        .ok_or("revision_mismatch: workspace groups revision overflow")?;
    let validated = State::parse(state.encode())?;
    if validated.revision != next_revision {
        return Err("revision_mismatch: workspace groups next revision is invalid".into());
    }
    store.merge_view_ui(profile, now, move |ui| {
        let current = State::parse(ui.get(WORKSPACE_GROUPS).cloned().unwrap_or(Value::Null))?;
        if current.revision != expected_revision {
            return Err("revision_mismatch: workspace groups changed".into());
        }
        ui.insert(WORKSPACE_GROUPS.into(), validated.encode());
        Ok(())
    })
}

fn workspace_groups_from_preference(stored: Option<&ViewPreference>) -> Result<State, String> {
    let Some(stored) = stored else {
        return Ok(State::default());
    };
    let ui = parse_ui_object(&stored.ui)?;
    State::parse(ui.get(WORKSPACE_GROUPS).cloned().unwrap_or(Value::Null))
}

fn parse_ui_object(encoded: &str) -> Result<serde_json::Map<String, Value>, String> {
    if encoded.len() > MAX_UI {
        return Err(format!("agent UI state exceeds {MAX_UI} bytes"));
    }
    serde_json::from_str::<Value>(encoded)
        .map_err(|error| format!("invalid client UI state: {error}"))?
        .as_object()
        .cloned()
        .ok_or("invalid client UI state: expected an object".into())
}

/// `args` without `CLIENT_FLAG`, and whether it was there once. Twice is a
/// usage error.
pub(super) fn take_client_flag(args: &[String]) -> Result<(bool, Vec<String>), String> {
    let rest: Vec<String> = args
        .iter()
        .filter(|arg| *arg != CLIENT_FLAG)
        .cloned()
        .collect();
    match args.len() - rest.len() {
        0 => Ok((false, rest)),
        1 => Ok((true, rest)),
        _ => Err(format!("usage: repeated {CLIENT_FLAG}")),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedView {
    version: u32,
    providers: Vec<String>,
    states: Vec<String>,
    workspaces: Vec<String>,
    sort: SortOrder,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SortOrder {
    #[default]
    Priority,
    Name,
    Provider,
    Workspace,
}

impl Manager {
    pub async fn view(&self, args: &[String]) -> Result<Value, String> {
        let (client, args) = take_client_flag(args)?;
        if client {
            return self.client_view_command(&args).await;
        }
        match args.first().map(String::as_str) {
            Some("get") if args.len() == 1 => {
                let view = self.load_view().await?;
                Ok(json!({"stage":"view_loaded", "view":view}))
            }
            Some("clear") if args.len() == 1 => {
                self.command(&["set-option", "-gu", OPTION]).await?;
                Ok(json!({"stage":"view_cleared", "view":default_view()}))
            }
            Some("set") => {
                let view = parse_set(&args[1..])?;
                let encoded = super::encode(&view)?;
                self.command(&["set-option", "-g", OPTION, &encoded])
                    .await?;
                Ok(json!({"stage":"view_saved", "view":view}))
            }
            _ => Err(USAGE.into()),
        }
    }

    /// `view get|clear|set --client-view`: the view of one terminal client.
    async fn client_view_command(&self, args: &[String]) -> Result<Value, String> {
        // A usage error is reported before any client is looked up.
        let set = match args.first().map(String::as_str) {
            Some("get" | "clear") if args.len() == 1 => None,
            Some("set") => Some(parse_set(&args[1..])?),
            _ => return Err(USAGE.into()),
        };
        let client = resolve_client(&self.native).await?;
        let stable = if client.profile.is_some() {
            "stable"
        } else {
            "unstable"
        };
        if let Some(view) = set {
            let profile = client.profile.as_deref().ok_or(UNSTABLE)?;
            let encoded = super::encode(&view)?;
            Store::open(&self.native.socket)?.set_view_preference(
                profile,
                &ViewChange::View(Some(encoded)),
                crate::observation::now_ms(),
            )?;
            return Ok(
                json!({"stage":"view_saved","view":view,"source":"client","profile":stable}),
            );
        }
        match args.first().map(String::as_str) {
            Some("get") => {
                let (view, source) = match client.view_text() {
                    Some(text) => (client_view_from_text(text)?, "client"),
                    None => self.server_view().await?,
                };
                Ok(json!({"stage":"view_loaded","view":view,"source":source,"profile":stable}))
            }
            _ => {
                let profile = client.profile.as_deref().ok_or(UNSTABLE)?;
                // A client without a view of its own has nothing to clear,
                // and no store is created for it.
                if client.view_text().is_some() {
                    Store::open(&self.native.socket)?.set_view_preference(
                        profile,
                        &ViewChange::View(None),
                        crate::observation::now_ms(),
                    )?;
                }
                let (view, source) = self.server_view().await?;
                Ok(json!({"stage":"view_cleared","view":view,"source":source,"profile":stable}))
            }
        }
    }

    /// The server's view and where it comes from (`server`, or `default`
    /// when none is saved).
    async fn server_view(&self) -> Result<(SavedView, &'static str), String> {
        let encoded = self.command(&["show-options", "-gqv", OPTION]).await?;
        let source = if encoded.trim().is_empty() {
            "default"
        } else {
            "server"
        };
        Ok((view_from_text(&encoded)?, source))
    }

    /// The client view of the `--client` client, or of the one attached
    /// client when no client is named.
    pub(crate) async fn client_view(&self) -> Result<ClientView, String> {
        resolve_client(&self.native).await
    }

    /// The agents under a client's saved view (as stored), or under the
    /// server's view when the client has none.
    pub(crate) async fn list_view_for(&self, view: Option<&str>) -> Result<Vec<Agent>, String> {
        match view {
            Some(text) => Ok(apply_view(
                &client_view_from_text(text)?,
                self.list().await?,
            )),
            None => self.list_view().await,
        }
    }

    /// Reads the server boot ID, active saved view, and pane inventory in one
    /// atomic tmux invocation when possible, reducing steady-state polling to a
    /// single subprocess spawn. If follow-up commands (captures or tracked
    /// writes) ran, verifies the server boot ID again afterwards and rejects on
    /// restart.
    pub(crate) async fn list_view_with_boot(
        &self,
        view: Option<&str>,
    ) -> Result<(String, Vec<Agent>), String> {
        let (before, saved_view, initial) = match view {
            Some(text) => {
                let parsed_view = client_view_from_text(text)?;
                let output = self
                    .command(&[
                        "display-message",
                        "-p",
                        "#{masil_core_boot_id}",
                        ";",
                        "list-panes",
                        "-a",
                        "-F",
                        super::FORMAT,
                    ])
                    .await?;
                let (header, listing) = split_header_line(&output)?;
                let before = super::valid_boot(header.trim())?.to_owned();
                let initial = super::Manager::parse_inventory_text(listing)?;
                (before, parsed_view, initial)
            }
            None => {
                let sentinel = format!("==masil-view-end-{}==", super::nonce()?);
                let output = self
                    .command(&[
                        "display-message",
                        "-p",
                        "#{masil_core_boot_id}",
                        ";",
                        "show-options",
                        "-gqv",
                        OPTION,
                        ";",
                        "display-message",
                        "-p",
                        &sentinel,
                        ";",
                        "list-panes",
                        "-a",
                        "-F",
                        super::FORMAT,
                    ])
                    .await?;
                let (boot_part, rest) = split_header_line(&output)?;
                let before = super::valid_boot(boot_part.trim())?.to_owned();
                let (view_part, listing) = split_sentinel_section(rest, &sentinel)?;
                let parsed_view = view_from_text(view_part)?;
                let initial = super::Manager::parse_inventory_text(listing)?;
                (before, parsed_view, initial)
            }
        };
        let (agents, inventory_boot, multi_command) =
            self.collect_with_initial_inventory(initial).await?;
        let after = if multi_command {
            Some(self.boot().await?)
        } else {
            None
        };
        verify_boot_unchanged(&before, inventory_boot.as_deref(), after.as_deref())?;
        Ok((before, apply_view(&saved_view, agents)))
    }

    pub async fn list_view(&self) -> Result<Vec<Agent>, String> {
        let (_, agents) = self.list_view_with_boot(None).await?;
        Ok(agents)
    }

    async fn load_view(&self) -> Result<SavedView, String> {
        let encoded = self.command(&["show-options", "-gqv", OPTION]).await?;
        view_from_text(&encoded)
    }
}

fn split_header_line(output: &str) -> Result<(&str, &str), String> {
    match output.split_once('\n') {
        Some((header, rest)) => Ok((header, rest)),
        None => Ok((output, "")),
    }
}

fn split_sentinel_section<'a>(
    output: &'a str,
    sentinel: &str,
) -> Result<(&'a str, &'a str), String> {
    if let Some(rest) = output.strip_prefix(sentinel) {
        if rest.is_empty() {
            return Ok(("", ""));
        }
        if let Some(after) = rest.strip_prefix('\n') {
            return Ok(("", after));
        }
    }
    let marker = format!("\n{sentinel}");
    let mut search_start = 0;
    while let Some(rel) = output[search_start..].find(&marker) {
        let idx = search_start + rel;
        let tail = &output[idx + marker.len()..];
        if tail.is_empty() {
            return Ok((&output[..idx], ""));
        }
        if let Some(after) = tail.strip_prefix('\n') {
            return Ok((&output[..idx], after));
        }
        search_start = idx + 1;
    }
    Err("invalid native view section header".to_owned())
}

pub(crate) fn verify_boot_unchanged(
    before: &str,
    inventory_boot: Option<&str>,
    after: Option<&str>,
) -> Result<(), String> {
    if inventory_boot.is_some_and(|boot| boot != before) || after.is_some_and(|boot| boot != before)
    {
        return Err("native server restarted during inventory".to_owned());
    }
    Ok(())
}

/// The saved view an option value holds; the default view when it is empty.
pub(super) fn view_from_text(encoded: &str) -> Result<SavedView, String> {
    if encoded.trim().is_empty() {
        return Ok(default_view());
    }
    let view = super::decode::<SavedView>(encoded.trim())
        .ok_or("invalid saved agent view; clear it before listing agents")?;
    validate_view(&view)?;
    Ok(view)
}

/// The agents a view shows, in its order.
pub(super) fn apply_view(view: &SavedView, agents: Vec<Agent>) -> Vec<Agent> {
    let mut agents: Vec<_> = agents
        .into_iter()
        .filter(|agent| matches_view(view, &agent.provider, &agent.state, &agent.workspace))
        .collect();
    agents.sort_by(|left, right| compare_agents(&view.sort, left, right));
    agents
}

fn default_view() -> SavedView {
    SavedView {
        version: VERSION,
        ..SavedView::default()
    }
}

fn parse_set(args: &[String]) -> Result<SavedView, String> {
    let mut providers = BTreeSet::new();
    let mut states = BTreeSet::new();
    let mut workspaces = BTreeSet::new();
    let mut sort = None;
    let mut index = 0;
    while index < args.len() {
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("invalid_argument: missing value for {}", args[index]))?;
        match args[index].as_str() {
            "--provider" => {
                let provider = providers::find(value)
                    .ok_or_else(|| format!("unknown_provider: unknown agent provider: {value}"))?;
                providers.insert(provider.id.to_owned());
            }
            "--state" => {
                if !STATES.contains(&value.as_str()) {
                    return Err(format!(
                        "invalid_argument: unsupported agent state: {value}"
                    ));
                }
                states.insert(value.clone());
            }
            "--workspace" => {
                validate_workspace(value).map_err(|error| format!("invalid_argument: {error}"))?;
                if workspaces.len() >= MAX_WORKSPACES && !workspaces.contains(value) {
                    return Err(format!(
                        "invalid_argument: view supports at most {MAX_WORKSPACES} workspaces"
                    ));
                }
                workspaces.insert(value.clone());
            }
            "--sort" if sort.is_none() => {
                sort = Some(match value.as_str() {
                    "priority" => SortOrder::Priority,
                    "name" => SortOrder::Name,
                    "provider" => SortOrder::Provider,
                    "workspace" => SortOrder::Workspace,
                    _ => {
                        return Err(format!(
                            "invalid_argument: unsupported agent view sort: {value}"
                        ));
                    }
                });
            }
            option => {
                return Err(format!(
                    "invalid_argument: unknown or repeated view option: {option}"
                ));
            }
        }
        index += 2;
    }
    let view = SavedView {
        version: VERSION,
        providers: providers.into_iter().collect(),
        states: states.into_iter().collect(),
        workspaces: workspaces.into_iter().collect(),
        sort: sort.unwrap_or_default(),
    };
    validate_view(&view)?;
    Ok(view)
}

fn validate_view(view: &SavedView) -> Result<(), String> {
    if view.version != VERSION {
        return Err(format!(
            "unsupported saved agent view version: {}",
            view.version
        ));
    }
    if view.providers.len() > providers::all().len()
        || view.states.len() > STATES.len()
        || view.workspaces.len() > MAX_WORKSPACES
    {
        return Err("saved agent view exceeds its filter bounds".into());
    }
    validate_unique(&view.providers, "providers")?;
    validate_unique(&view.states, "states")?;
    validate_unique(&view.workspaces, "workspaces")?;
    for provider in &view.providers {
        if providers::find(provider).is_none_or(|found| found.id != provider) {
            return Err("unknown_provider: saved agent view contains an unknown provider".into());
        }
    }
    if view
        .states
        .iter()
        .any(|state| !STATES.contains(&state.as_str()))
    {
        return Err("saved agent view contains an unsupported state".into());
    }
    for workspace in &view.workspaces {
        validate_workspace(workspace)?;
    }
    Ok(())
}

fn validate_unique(values: &[String], label: &str) -> Result<(), String> {
    if values.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(format!(
            "saved agent view {label} must be sorted and unique"
        ));
    }
    Ok(())
}

fn validate_workspace(workspace: &str) -> Result<(), String> {
    if workspace.is_empty() || workspace.len() > 128 || workspace.chars().any(char::is_control) {
        return Err(
            "invalid_argument: workspace must contain 1–128 bytes without control characters"
                .into(),
        );
    }
    Ok(())
}

fn matches_view(view: &SavedView, provider: &str, state: &str, workspace: &str) -> bool {
    (view.providers.is_empty() || view.providers.iter().any(|value| value == provider))
        && (view.states.is_empty() || view.states.iter().any(|value| value == state))
        && (view.workspaces.is_empty() || view.workspaces.iter().any(|value| value == workspace))
}

fn compare_agents(sort: &SortOrder, left: &Agent, right: &Agent) -> Ordering {
    match sort {
        SortOrder::Priority => priority(&left.state)
            .cmp(&priority(&right.state))
            .then_with(|| left.workspace.cmp(&right.workspace))
            .then_with(|| left.name.cmp(&right.name)),
        SortOrder::Name => left
            .name
            .cmp(&right.name)
            .then_with(|| left.workspace.cmp(&right.workspace)),
        SortOrder::Provider => left
            .provider
            .cmp(&right.provider)
            .then_with(|| left.workspace.cmp(&right.workspace))
            .then_with(|| left.name.cmp(&right.name)),
        SortOrder::Workspace => left
            .workspace
            .cmp(&right.workspace)
            .then_with(|| left.name.cmp(&right.name)),
    }
    .then_with(|| pane_number(&left.pane_id).cmp(&pane_number(&right.pane_id)))
    .then_with(|| left.pane_id.cmp(&right.pane_id))
}

fn priority(state: &str) -> u8 {
    match state {
        "blocked" => 0,
        "working" => 1,
        "idle" => 2,
        "unknown" => 3,
        "exited" => 4,
        _ => 3,
    }
}

fn pane_number(pane: &str) -> u64 {
    pane.strip_prefix('%')
        .and_then(|value| value.parse().ok())
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::super::desk_state::{Density, DeskFilter};
    use super::super::workspace_groups::GroupMode;
    use super::*;

    fn ui_store() -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!(
            "masil-navigation-view-{}",
            super::super::nonce().unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let store =
            Store::open_path(&dir.canonicalize().unwrap().join("operations.sqlite3")).unwrap();
        (dir, store)
    }

    fn history(revision: u64) -> History {
        History {
            revision,
            ..History::default()
        }
    }

    fn groups() -> State {
        let mut state = State::default();
        state.set_mode(0, GroupMode::Worktree).unwrap();
        state
    }

    fn desk(revision: u64, filter: DeskFilter, density: Density) -> DeskState {
        DeskState {
            revision,
            filter,
            selected: Some("agent:chosen".into()),
            scroll: 7,
            scroll_anchor: Some("group:repo/worktree".into()),
            density,
            ..DeskState::default()
        }
    }

    #[test]
    fn desk_navigation_and_group_merges_preserve_every_namespace_and_view() {
        let (dir, mut store) = ui_store();
        let first = "0123456789abcdef";
        store
            .set_view_preference(first, &ViewChange::View(Some("saved-view".into())), 1)
            .unwrap();
        store
            .set_view_preference(
                first,
                &ViewChange::Ui(
                    r#"{"filter":"attention","selected":"legacy","scroll":2,"unknown":{"future":true}}"#
                        .into(),
                ),
                2,
            )
            .unwrap();
        save_desk_state_in(
            &mut store,
            first,
            0,
            &desk(1, DeskFilter::Working, Density::Comfortable),
            3,
        )
        .unwrap();
        save_navigation_history_in(&mut store, first, 0, &history(1), 4).unwrap();
        save_workspace_groups_in(&mut store, first, 0, &groups(), 5).unwrap();
        let row = store.view_preference(first).unwrap().unwrap();
        assert_eq!(row.view.as_deref(), Some("saved-view"));
        let ui = parse_ui_object(&row.ui).unwrap();
        assert_eq!(ui["filter"], "attention");
        assert_eq!(ui["selected"], "legacy");
        assert_eq!(ui["scroll"], 2);
        assert_eq!(ui["unknown"]["future"], true);
        assert_eq!(DeskState::from_ui(&ui).unwrap().revision, 1);
        assert_eq!(
            DeskState::from_ui(&ui).unwrap().density,
            Density::Comfortable
        );
        assert_eq!(
            History::parse(ui[NAVIGATION_HISTORY].clone())
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            State::parse(ui[WORKSPACE_GROUPS].clone()).unwrap().mode,
            GroupMode::Worktree
        );

        let second = "1123456789abcdef";
        save_workspace_groups_in(&mut store, second, 0, &groups(), 6).unwrap();
        save_navigation_history_in(&mut store, second, 0, &history(1), 7).unwrap();
        save_desk_state_in(
            &mut store,
            second,
            0,
            &desk(1, DeskFilter::Unavailable, Density::Dense),
            8,
        )
        .unwrap();
        let second_ui =
            parse_ui_object(&store.view_preference(second).unwrap().unwrap().ui).unwrap();
        assert_eq!(
            DeskState::from_ui(&second_ui).unwrap().filter,
            DeskFilter::Unavailable
        );
        assert_eq!(
            DeskState::from_ui(&second_ui).unwrap().density,
            Density::Dense
        );
        assert_eq!(
            History::parse(second_ui[NAVIGATION_HISTORY].clone())
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            State::parse(second_ui[WORKSPACE_GROUPS].clone())
                .unwrap()
                .mode,
            GroupMode::Worktree
        );
        assert_eq!(
            History::parse(
                parse_ui_object(&store.view_preference(first).unwrap().unwrap().ui).unwrap()
                    [NAVIGATION_HISTORY]
                    .clone()
            )
            .unwrap()
            .revision,
            1
        );
        assert_eq!(
            DeskState::from_ui(
                &parse_ui_object(&store.view_preference(first).unwrap().unwrap().ui).unwrap()
            )
            .unwrap()
            .filter,
            DeskFilter::Working
        );
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_cas_and_invalid_next_revision_leave_desk_unchanged() {
        let (dir, mut store) = ui_store();
        let profile = "0123456789abcdef";
        let first = desk(1, DeskFilter::Attention, Density::Auto);
        save_desk_state_in(&mut store, profile, 0, &first, 1).unwrap();
        let before = store.view_preference(profile).unwrap().unwrap().ui;

        assert!(
            save_desk_state_in(
                &mut store,
                profile,
                0,
                &desk(1, DeskFilter::Working, Density::Dense),
                2,
            )
            .unwrap_err()
            .starts_with("revision_mismatch:")
        );
        assert!(
            save_desk_state_in(
                &mut store,
                profile,
                1,
                &desk(3, DeskFilter::Working, Density::Dense),
                3,
            )
            .unwrap_err()
            .starts_with("revision_mismatch:")
        );
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, before);

        let corrupt = r#"{"desk_state":{"version":2,"revision":1,"filter":"attention","selected":null,"scroll":0,"scroll_anchor":null,"density":"auto"},"future":true}"#;
        store
            .set_view_preference(profile, &ViewChange::Ui(corrupt.into()), 4)
            .unwrap();
        assert!(
            save_desk_state_in(
                &mut store,
                profile,
                1,
                &desk(2, DeskFilter::Working, Density::Dense),
                5,
            )
            .unwrap_err()
            .starts_with("desk_state_corrupt:")
        );
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, corrupt);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_flat_key_patch_cannot_change_authoritative_desk_state() {
        let (dir, mut store) = ui_store();
        let profile = "0123456789abcdef";
        let authoritative = desk(1, DeskFilter::Working, Density::Dense);
        save_desk_state_in(&mut store, profile, 0, &authoritative, 1).unwrap();

        store
            .merge_view_ui(profile, 2, |ui| {
                ui.insert("filter".into(), json!("unavailable"));
                ui.insert("selected".into(), Value::Null);
                ui.insert("scroll".into(), json!(99));
                Ok(())
            })
            .unwrap();
        let row = store.view_preference(profile).unwrap().unwrap();
        let ui = parse_ui_object(&row.ui).unwrap();
        assert_eq!(ui["filter"], "unavailable");
        assert_eq!(ui["scroll"], 99);
        assert_eq!(DeskState::from_ui(&ui).unwrap(), authoritative);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_or_corrupt_navigation_state_is_never_overwritten() {
        let (dir, mut store) = ui_store();
        let profile = "0123456789abcdef";
        save_navigation_history_in(&mut store, profile, 0, &history(1), 1).unwrap();
        let before = store.view_preference(profile).unwrap().unwrap().ui;
        assert!(
            save_navigation_history_in(&mut store, profile, 0, &history(1), 2)
                .unwrap_err()
                .starts_with("revision_mismatch:")
        );
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, before);

        let corrupt = r#"{"navigation_history":{"version":2}}"#;
        store
            .set_view_preference(profile, &ViewChange::Ui(corrupt.into()), 3)
            .unwrap();
        assert!(save_navigation_history_in(&mut store, profile, 0, &history(1), 4).is_err());
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, corrupt);

        store
            .set_view_preference(profile, &ViewChange::Ui("not-json".into()), 5)
            .unwrap();
        assert!(
            save_desk_state_in(
                &mut store,
                profile,
                0,
                &desk(1, DeskFilter::All, Density::Auto),
                6,
            )
            .is_err()
        );
        assert_eq!(
            store.view_preference(profile).unwrap().unwrap().ui,
            "not-json"
        );
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_or_corrupt_group_state_is_preserved_while_other_namespaces_merge() {
        let (dir, mut store) = ui_store();
        let profile = "0123456789abcdef";
        save_workspace_groups_in(&mut store, profile, 0, &groups(), 1).unwrap();
        let before = store.view_preference(profile).unwrap().unwrap().ui;
        assert!(
            save_workspace_groups_in(&mut store, profile, 0, &groups(), 2)
                .unwrap_err()
                .starts_with("revision_mismatch:")
        );
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, before);

        let mut malformed = groups();
        malformed.version = 99;
        assert!(save_workspace_groups_in(&mut store, profile, 1, &malformed, 3).is_err());
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, before);

        let corrupt = r#"{"workspace_groups":{"version":99},"future":true}"#;
        store
            .set_view_preference(profile, &ViewChange::Ui(corrupt.into()), 4)
            .unwrap();
        assert!(save_workspace_groups_in(&mut store, profile, 0, &groups(), 5).is_err());
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, corrupt);

        store
            .merge_view_ui(profile, 6, |ui| {
                ui.insert("filter".into(), json!("working"));
                ui.insert("selected".into(), Value::Null);
                ui.insert("scroll".into(), json!(1));
                Ok(())
            })
            .unwrap();
        save_navigation_history_in(&mut store, profile, 0, &history(1), 7).unwrap();
        let ui = parse_ui_object(&store.view_preference(profile).unwrap().unwrap().ui).unwrap();
        assert_eq!(ui["workspace_groups"]["version"], 99);
        assert_eq!(ui["future"], true);
        assert_eq!(ui["filter"], "working");
        assert_eq!(
            History::parse(ui[NAVIGATION_HISTORY].clone())
                .unwrap()
                .revision,
            1
        );
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_desk_merge_fails_atomically() {
        let (dir, mut store) = ui_store();
        let profile = "0123456789abcdef";
        let empty = serde_json::to_string(&json!({"unknown": ""}))
            .unwrap()
            .len();
        let encoded =
            serde_json::to_string(&json!({"unknown": "x".repeat(MAX_UI - empty - 1)})).unwrap();
        assert!(encoded.len() < MAX_UI);
        store
            .set_view_preference(profile, &ViewChange::Ui(encoded.clone()), 1)
            .unwrap();
        assert!(
            save_desk_state_in(
                &mut store,
                profile,
                0,
                &desk(1, DeskFilter::All, Density::Comfortable),
                2,
            )
            .is_err()
        );
        assert_eq!(store.view_preference(profile).unwrap().unwrap().ui, encoded);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_ui_is_rejected_before_json_parsing() {
        let encoded = "!".repeat(MAX_UI + 1);
        assert_eq!(
            parse_ui_object(&encoded).unwrap_err(),
            format!("agent UI state exceeds {MAX_UI} bytes")
        );
    }

    #[test]
    fn set_errors_carry_an_argument_code() {
        let args = |line: &[&str]| line.iter().map(|word| word.to_string()).collect::<Vec<_>>();
        for line in [&["--state", "bogus"][..], &["--sort", "x"], &["--provider"]] {
            let error = parse_set(&args(line)).unwrap_err();
            assert!(error.starts_with("invalid_argument:"), "{error}");
        }
    }

    #[test]
    fn empty_filters_match_all_and_exact_filters_intersect() {
        let mut view = default_view();
        assert!(matches_view(&view, "codex", "idle", "work"));
        view.providers.push("codex".into());
        view.states.push("blocked".into());
        view.workspaces.push("work".into());
        assert!(matches_view(&view, "codex", "blocked", "work"));
        assert!(!matches_view(&view, "codex", "idle", "work"));
        assert!(!matches_view(&view, "claude", "blocked", "work"));
        assert!(!matches_view(&view, "codex", "blocked", "other"));
    }

    #[test]
    fn set_deduplicates_filters_and_rejects_unsafe_values() {
        let args: Vec<String> = [
            "--provider",
            "codex",
            "--provider",
            "codex",
            "--state",
            "idle",
            "--state",
            "idle",
            "--workspace",
            "work",
            "--workspace",
            "work",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let view = parse_set(&args).unwrap();
        assert_eq!(view.providers, ["codex"]);
        assert_eq!(view.states, ["idle"]);
        assert_eq!(view.workspaces, ["work"]);
        assert!(parse_set(&["--state".into(), "running".into()]).is_err());
        assert!(parse_set(&["--workspace".into(), "bad\nvalue".into()]).is_err());
        assert!(
            parse_set(&[
                "--sort".into(),
                "name".into(),
                "--sort".into(),
                "name".into()
            ])
            .is_err()
        );
    }

    #[test]
    fn client_profiles_are_hex_or_unstable() {
        assert_eq!(stable_profile("unstable").unwrap(), None);
        assert_eq!(
            stable_profile("0123456789abcdef").unwrap().as_deref(),
            Some("0123456789abcdef")
        );
        assert!(stable_profile("0123456789abcde").is_err());
        assert!(stable_profile("0123456789ABCDEF").is_err());
        assert!(stable_profile(&"a".repeat(129)).is_err());
        assert!(stable_profile("").is_err());
    }

    #[test]
    fn the_client_flag_is_taken_once() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert_eq!(
            take_client_flag(&args(&["set", "--client-view", "--sort", "name"])).unwrap(),
            (true, args(&["set", "--sort", "name"]))
        );
        assert_eq!(
            take_client_flag(&args(&["get"])).unwrap(),
            (false, args(&["get"]))
        );
        assert!(take_client_flag(&args(&["get", "--client-view", "--client-view"])).is_err());
    }

    #[test]
    fn a_client_view_reads_its_own_view_or_reports_damage() {
        let own = ClientView {
            profile: Some("0123456789abcdef".into()),
            stored: Some(ViewPreference {
                view: Some(super::super::encode(&default_view()).unwrap()),
                ui: "{}".into(),
            }),
        };
        assert!(own.check().is_ok());
        assert_eq!(own.ui(), Some("{}"));
        let damaged = ClientView {
            profile: Some("0123456789abcdef".into()),
            stored: Some(ViewPreference {
                view: Some("zz".into()),
                ui: "{}".into(),
            }),
        };
        assert!(
            damaged
                .check()
                .unwrap_err()
                .contains("view clear --client-view")
        );
        let none = ClientView {
            profile: None,
            stored: None,
        };
        assert_eq!(none.view_text(), None);
        assert!(none.check().is_ok());
    }

    #[test]
    fn priority_and_pane_order_are_stable() {
        assert!(priority("blocked") < priority("working"));
        assert!(priority("working") < priority("idle"));
        assert!(priority("idle") < priority("unknown"));
        assert!(priority("unknown") < priority("exited"));
        assert!(pane_number("%9") < pane_number("%10"));
        assert_eq!(pane_number("bad"), u64::MAX);
    }

    #[test]
    fn sentinel_section_splits_empty_and_encoded_views() {
        assert_eq!(
            split_sentinel_section("==end==\n%1\tline\n", "==end==").unwrap(),
            ("", "%1\tline\n")
        );
        assert_eq!(
            split_sentinel_section("hexview\n==end==\n%1\tline\n", "==end==").unwrap(),
            ("hexview", "%1\tline\n")
        );
        assert_eq!(
            split_sentinel_section("==end==\n", "==end==").unwrap(),
            ("", "")
        );
        assert!(split_sentinel_section("no marker here", "==end==").is_err());
    }
}
