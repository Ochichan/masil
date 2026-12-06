//! Profile-scoped presentation groups, joined only to known local registry paths.
use super::model::{Group, GroupAction, Language};
use crate::managed::{
    Agent,
    workspace_groups::{GroupMode, State},
};
use crate::worktree::NavigationWorktree;
use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Coverage {
    Complete,
    Truncated,
    Unavailable,
}

pub(super) struct Catalog {
    rows: Vec<NavigationWorktree>,
    coverage: Coverage,
    endpoints: Vec<CatalogEndpoint>,
    endpoint_coverage: Coverage,
    pub error: Option<String>,
}

#[derive(Clone)]
struct CatalogEndpoint {
    id: String,
    label: String,
    key: String,
}

pub(super) fn load_catalog() -> Catalog {
    let (rows, coverage, worktree_error) = match crate::worktree::grouping_catalog() {
        Ok((rows, truncated)) => (
            rows,
            if truncated {
                Coverage::Truncated
            } else {
                Coverage::Complete
            },
            None,
        ),
        Err(error) => (Vec::new(), Coverage::Unavailable, Some(error)),
    };
    let (endpoints, endpoint_coverage, endpoint_error) =
        match crate::managed::fleet::Fleet::navigation_endpoints() {
            Ok(endpoints) => (
                endpoints
                    .into_iter()
                    .map(|(endpoint, key)| CatalogEndpoint {
                        id: endpoint.id,
                        label: endpoint.label,
                        key,
                    })
                    .collect(),
                Coverage::Complete,
                None,
            ),
            Err(error) => (Vec::new(), Coverage::Unavailable, Some(error)),
        };
    Catalog {
        rows,
        coverage,
        endpoints,
        endpoint_coverage,
        error: [worktree_error, endpoint_error]
            .into_iter()
            .flatten()
            .reduce(|left, right| format!("{left} · {right}")),
    }
}

pub(super) async fn load_catalog_async() -> Catalog {
    tokio::task::spawn_blocking(load_catalog)
        .await
        .unwrap_or_else(|error| Catalog {
            rows: Vec::new(),
            coverage: Coverage::Unavailable,
            endpoints: Vec::new(),
            endpoint_coverage: Coverage::Unavailable,
            error: Some(error.to_string()),
        })
}

pub(super) struct Grouping {
    socket: PathBuf,
    profile: Option<String>,
    pub state: Result<State, String>,
    catalog: Catalog,
    catalog_received: bool,
    pub saving: bool,
}

pub(super) struct Save {
    socket: PathBuf,
    profile: Option<String>,
    revision: u64,
    next: State,
    reveal_key: Option<String>,
}

pub(super) struct Saved {
    pub state: Option<State>,
    pub error: Option<String>,
    pub reveal_key: Option<String>,
}

pub(super) enum Change {
    Mode(GroupMode),
    Action { key: String, action: GroupAction },
    Label { key: String, label: Option<String> },
}

impl Grouping {
    pub(super) async fn open(socket: PathBuf, profile: Option<String>) -> Self {
        let state = if let Some(profile) = profile.clone() {
            let socket = socket.clone();
            tokio::task::spawn_blocking(move || {
                crate::managed::load_workspace_groups(&socket, &profile)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
        } else {
            Ok(State::default())
        };
        Self {
            socket,
            profile,
            state,
            catalog: Catalog {
                rows: Vec::new(),
                coverage: Coverage::Unavailable,
                endpoints: Vec::new(),
                endpoint_coverage: Coverage::Unavailable,
                error: None,
            },
            catalog_received: false,
            saving: false,
        }
    }

    pub(super) fn catalog(&mut self, mut catalog: Catalog) {
        if catalog.coverage == Coverage::Unavailable {
            // Preserve known labels during a transient read failure, but never
            // treat these cached records as current proof of orphan status.
            catalog.rows = std::mem::take(&mut self.catalog.rows);
        }
        if catalog.endpoint_coverage == Coverage::Unavailable {
            catalog.endpoints = std::mem::take(&mut self.catalog.endpoints);
        }
        self.catalog = catalog;
        self.catalog_received = true;
    }

    pub(super) fn catalog_settled(&self) -> bool {
        self.catalog_received
            || self
                .state
                .as_ref()
                .map_or(true, |state| state.mode == GroupMode::Off)
    }

    pub(super) fn anchor_absence_confirmed(&self, anchor: Option<&str>) -> bool {
        if self
            .state
            .as_ref()
            .map_or(true, |state| state.mode == GroupMode::Off)
        {
            return true;
        }
        match anchor {
            Some(anchor) if anchor.starts_with("group:endpoint/") => {
                self.catalog.endpoint_coverage == Coverage::Complete
            }
            Some(anchor) if anchor.starts_with("group:local/") && anchor != "group:local/other" => {
                self.catalog.coverage == Coverage::Complete
            }
            _ => true,
        }
    }

    pub(super) fn project(
        &self,
        agents: &std::collections::HashMap<String, Agent>,
        language: Language,
    ) -> Option<Vec<Group>> {
        let state = self.state.as_ref().ok()?;
        if state.mode == GroupMode::Off {
            return None;
        }
        let rows = project(state, &self.catalog, agents.values(), language);
        // Keep the ordinary flat desk when the untouched default has only
        // unregistered local work. Real project/host groups still appear.
        if state.revision == 0
            && rows
                .iter()
                .filter(|group| {
                    !group.agent_ids.is_empty() || group.pinned || group.orphan || group.unresolved
                })
                .all(|group| group.key == "local/other")
        {
            return None;
        }
        Some(rows)
    }

    pub(super) fn prepare(&mut self, revision: u64, change: Change) -> Result<Save, String> {
        if self.saving {
            return Err("workspace_groups_busy: a display change is being saved".into());
        }
        let mut next = self.state.as_ref().map_err(Clone::clone)?.clone();
        let mut reveal_key = None;
        match change {
            Change::Mode(mode) => next.set_mode(revision, mode)?,
            Change::Label { key, label } => next.rename(revision, &key, label)?,
            Change::Action { key, action } => match action {
                GroupAction::SetCollapsed(value) => {
                    next.set_collapsed(revision, &key, value)?;
                    reveal_key = Some(key);
                }
                GroupAction::SetPinned(value) => next.pin(revision, &key, value)?,
                GroupAction::MoveUp | GroupAction::MoveDown => {
                    let position = next
                        .pinned_rank(&key)
                        .ok_or("workspace_groups_invalid: group is not pinned")?;
                    let position = if action == GroupAction::MoveUp {
                        position.saturating_sub(1)
                    } else {
                        (position + 1).min(next.pinned.len().saturating_sub(1))
                    };
                    next.move_pin(revision, &key, position)?;
                }
                GroupAction::Forget => next.forget(revision, &key)?,
                GroupAction::Rename => {
                    return Err("workspace_groups_invalid: a display name is required".into());
                }
            },
        }
        self.saving = true;
        Ok(Save {
            socket: self.socket.clone(),
            profile: self.profile.clone(),
            revision,
            next,
            reveal_key,
        })
    }

    pub(super) fn finish(&mut self, result: &Saved) {
        self.saving = false;
        if let Some(state) = &result.state {
            self.state = Ok(state.clone());
        }
    }
}

impl Save {
    pub(super) fn run(self) -> Saved {
        let result = self.profile.as_ref().map_or(Ok(()), |profile| {
            crate::managed::save_workspace_groups(&self.socket, profile, self.revision, &self.next)
        });
        match result {
            Ok(()) => Saved {
                state: Some(self.next),
                error: None,
                reveal_key: self.reveal_key,
            },
            Err(error) => {
                let current = self.profile.as_ref().and_then(|profile| {
                    crate::managed::load_workspace_groups(&self.socket, profile).ok()
                });
                Saved {
                    state: current,
                    error: Some(error),
                    reveal_key: None,
                }
            }
        }
    }
}

fn word(language: Language, en: &str, ko: &str) -> String {
    match language {
        Language::English => en,
        Language::Korean => ko,
    }
    .into()
}

fn safe(value: &str) -> String {
    let mut output = String::new();
    for ch in value.chars().filter(|ch| !ch.is_control()) {
        if output.len() + ch.len_utf8() > 512 {
            break;
        }
        output.push(ch);
    }
    output
}

fn active(row: &NavigationWorktree) -> bool {
    matches!(
        row.state.as_str(),
        "reserved" | "creating" | "ready" | "removing" | "deleting"
    )
}

fn project_key(row: &NavigationWorktree) -> String {
    format!("local/project/{}", row.repo_key)
}
fn worktree_key(row: &NavigationWorktree) -> String {
    format!("local/worktree/{}/{}", row.registry_id, row.id)
}

fn group(key: String, label: String, detail: String, state: &State) -> Group {
    let preference = state.preference(&key);
    Group {
        label: preference
            .and_then(|p| p.label.clone())
            .unwrap_or_else(|| safe(&label)),
        detail: safe(&detail),
        agent_ids: Vec::new(),
        collapsed: preference.is_some_and(|p| p.collapsed),
        pinned: state.pinned_rank(&key).is_some(),
        orphan: false,
        unresolved: false,
        revision: state.revision,
        key,
    }
}

enum Association<'a> {
    Worktree(&'a NavigationWorktree),
    Project(&'a NavigationWorktree),
}

fn association<'a>(path: &Path, rows: &'a [NavigationWorktree]) -> Option<Association<'a>> {
    let mut best: Option<(usize, bool, Association<'a>)> = None;
    for row in rows {
        for (candidate, worktree) in [(&row.repo_root, false), (&row.path, true)] {
            if (worktree && !active(row)) || !path.starts_with(candidate) {
                continue;
            }
            let specificity = candidate.components().count();
            if best.as_ref().is_none_or(|(length, is_worktree, _)| {
                (specificity, worktree) > (*length, *is_worktree)
            }) {
                best = Some((
                    specificity,
                    worktree,
                    if worktree {
                        Association::Worktree(row)
                    } else {
                        Association::Project(row)
                    },
                ));
            }
        }
    }
    best.map(|(_, _, association)| association)
}

fn project<'a>(
    state: &State,
    catalog: &Catalog,
    agents: impl Iterator<Item = &'a Agent>,
    language: Language,
) -> Vec<Group> {
    let other = "local/other".to_owned();
    let mut known = HashSet::from([other.clone()]);
    let mut groups = BTreeMap::new();
    let mut projects = BTreeMap::new();
    let mut removed = BTreeMap::new();
    let mut endpoint_keys = HashSet::new();
    for row in &catalog.rows {
        let project_key = project_key(row);
        known.insert(project_key.clone());
        let name = row
            .repo_root
            .file_name()
            .unwrap_or(row.repo_root.as_os_str())
            .to_string_lossy();
        projects.entry(project_key.clone()).or_insert_with(|| {
            group(
                project_key,
                name.into_owned(),
                row.repo_root.to_string_lossy().into_owned(),
                state,
            )
        });
        let key = worktree_key(row);
        known.insert(key.clone());
        let mut worktree = group(
            key.clone(),
            row.name.clone(),
            format!("{} · {}", row.branch, row.path.display()),
            state,
        );
        if active(row) {
            if state.mode == GroupMode::Worktree {
                groups.insert(key, worktree);
            }
        } else {
            worktree.orphan = catalog.coverage != Coverage::Unavailable;
            worktree.unresolved = !worktree.orphan;
            removed.insert(key, worktree);
        }
    }
    if state.mode == GroupMode::Project {
        groups.extend(projects.clone());
    }
    for endpoint in &catalog.endpoints {
        let key = format!("endpoint/{}", endpoint.key);
        known.insert(key.clone());
        endpoint_keys.insert(key.clone());
        groups.entry(key.clone()).or_insert_with(|| {
            group(
                key,
                format!("{} · {}", endpoint.label, endpoint.id),
                word(
                    language,
                    "Remote host; local worktree paths are not used",
                    "원격 호스트; 로컬 worktree 경로와 연결하지 않음",
                ),
                state,
            )
        });
    }
    groups.insert(
        other.clone(),
        group(
            other.clone(),
            word(language, "Other local work", "기타 로컬 작업"),
            "local".into(),
            state,
        ),
    );
    for agent in agents {
        let key = if !(agent.endpoint_id.is_empty() || agent.endpoint_id == "local") {
            let key = format!("endpoint/{}", agent.endpoint_key);
            groups.entry(key.clone()).or_insert_with(|| {
                group(
                    key.clone(),
                    format!("{} · {}", agent.endpoint_label, agent.endpoint_id),
                    word(
                        language,
                        "Remote host; local worktree paths are not used",
                        "원격 호스트; 로컬 worktree 경로와 연결하지 않음",
                    ),
                    state,
                )
            });
            key
        } else {
            let path = Path::new(&agent.cwd);
            match association(path, &catalog.rows) {
                Some(Association::Worktree(row)) if state.mode == GroupMode::Worktree => {
                    worktree_key(row)
                }
                Some(Association::Worktree(row) | Association::Project(row)) => {
                    let key = project_key(row);
                    if let Some(project) = projects.get(&key) {
                        groups.entry(key.clone()).or_insert_with(|| project.clone());
                    }
                    key
                }
                None => other.clone(),
            }
        };
        if let Some(group) = groups.get_mut(&key) {
            group.agent_ids.push(agent.id.clone());
        }
    }
    for key in state.keys() {
        if groups.contains_key(&key) {
            continue;
        }
        if let Some(removed) = removed.get(&key) {
            groups.insert(key, removed.clone());
            continue;
        }
        if known.contains(&key) {
            continue;
        } // A valid group in another mode.
        let orphan = (key.starts_with("local/") && catalog.coverage == Coverage::Complete)
            || (key.starts_with("endpoint/") && catalog.endpoint_coverage == Coverage::Complete);
        let mut missing = group(
            key.clone(),
            word(
                language,
                if orphan {
                    "Missing group"
                } else {
                    "Unresolved group"
                },
                if orphan {
                    "사라진 묶음"
                } else {
                    "확인되지 않은 묶음"
                },
            ),
            key.clone(),
            state,
        );
        missing.orphan = orphan;
        missing.unresolved = !orphan;
        groups.insert(key, missing);
    }
    let mut rows = groups.into_values().collect::<Vec<_>>();
    for row in &mut rows {
        row.agent_ids.sort();
        if row.key.starts_with("local/")
            && row.key != other
            && catalog.coverage == Coverage::Unavailable
        {
            row.unresolved = true;
            row.orphan = false;
        }
        if row.key.starts_with("endpoint/") {
            if catalog.endpoint_coverage != Coverage::Complete {
                row.unresolved = true;
                row.orphan = false;
            } else if !endpoint_keys.contains(&row.key) {
                row.orphan = true;
                row.unresolved = false;
            }
        }
    }
    rows.sort_by(|left, right| {
        state
            .pinned_rank(&left.key)
            .unwrap_or(usize::MAX)
            .cmp(&state.pinned_rank(&right.key).unwrap_or(usize::MAX))
            .then_with(|| left.label.cmp(&right.label))
            .then_with(|| left.key.cmp(&right.key))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row() -> NavigationWorktree {
        NavigationWorktree {
            id: 1,
            repo_key: "repo".into(),
            registry_id: "a".repeat(32),
            name: "task".into(),
            path: "/repo/task".into(),
            repo_root: "/repo".into(),
            branch: "fix".into(),
            state: "ready".into(),
        }
    }
    fn agent(id: &str, cwd: &str, remote: bool) -> Agent {
        serde_json::from_value(json!({"id":id,"name":id,"provider":"codex","pane_id":"%1",
            "window_id":"@1","workspace":"not-a-project","cwd":cwd,"boot":"boot","generation":"1",
            "run":"run","process":"running","state":"idle","seen":false,"revision":"1","returned_idle":false,
            "endpoint_id":if remote {"host"} else {""},"endpoint_key":if remote {"fingerprint"} else {""},
            "endpoint_label":"Host","evidence":{}})).unwrap()
    }
    fn catalog(rows: Vec<NavigationWorktree>, coverage: Coverage) -> Catalog {
        Catalog {
            rows,
            coverage,
            endpoints: Vec::new(),
            endpoint_coverage: Coverage::Complete,
            error: None,
        }
    }
    fn endpoint(id: &str, label: &str, key: &str) -> CatalogEndpoint {
        CatalogEndpoint {
            id: id.into(),
            label: label.into(),
            key: key.into(),
        }
    }
    fn with_endpoints(endpoints: Vec<CatalogEndpoint>, endpoint_coverage: Coverage) -> Catalog {
        Catalog {
            rows: Vec::new(),
            coverage: Coverage::Complete,
            endpoints,
            endpoint_coverage,
            error: None,
        }
    }

    #[test]
    fn path_association_is_boundary_aware_and_never_uses_remote_paths() {
        let row = row();
        let key = worktree_key(&row);
        let mut state = State::default();
        state.set_mode(0, GroupMode::Worktree).unwrap();
        let agents = [
            agent("inside", "/repo/task/src", false),
            agent("sibling", "/repo/task-other", false),
            agent("remote", "/repo/task", true),
        ];
        let groups = project(
            &state,
            &catalog(vec![row], Coverage::Complete),
            agents.iter(),
            Language::English,
        );
        assert_eq!(
            groups.iter().find(|g| g.key == key).unwrap().agent_ids,
            ["inside"]
        );
        assert_eq!(
            groups
                .iter()
                .find(|g| g.key == "local/project/repo")
                .unwrap()
                .agent_ids,
            ["sibling"]
        );
        assert_eq!(
            groups
                .iter()
                .find(|g| g.key == "endpoint/fingerprint")
                .unwrap()
                .agent_ids,
            ["remote"]
        );
    }

    #[test]
    fn registry_replacement_never_rebinds_an_old_worktree_pin() {
        let old = row();
        let key = worktree_key(&old);
        let mut state = State::default();
        state.set_mode(0, GroupMode::Worktree).unwrap();
        state.pin(1, &key, true).unwrap();
        let mut replacement = old;
        replacement.registry_id = "b".repeat(32);
        let replacement_key = worktree_key(&replacement);
        let groups = project(
            &state,
            &catalog(vec![replacement], Coverage::Complete),
            std::iter::empty(),
            Language::English,
        );
        assert!(groups.iter().find(|g| g.key == key).unwrap().orphan);
        assert!(
            !groups
                .iter()
                .find(|g| g.key == replacement_key)
                .unwrap()
                .pinned
        );
    }

    #[test]
    fn incomplete_catalog_is_unresolved_until_absence_is_confirmed() {
        let row = row();
        let key = worktree_key(&row);
        let mut state = State::default();
        state.set_mode(0, GroupMode::Worktree).unwrap();
        state.pin(1, &key, true).unwrap();
        for coverage in [Coverage::Unavailable, Coverage::Truncated] {
            let groups = project(
                &state,
                &catalog(Vec::new(), coverage),
                std::iter::empty(),
                Language::English,
            );
            let group = groups.iter().find(|g| g.key == key).unwrap();
            assert!(group.unresolved);
            assert!(!group.orphan);
        }
        let missing = project(
            &state,
            &catalog(Vec::new(), Coverage::Complete),
            std::iter::empty(),
            Language::English,
        );
        assert!(missing.iter().find(|g| g.key == key).unwrap().orphan);
        let recovered = project(
            &state,
            &catalog(vec![row], Coverage::Complete),
            std::iter::empty(),
            Language::English,
        );
        let group = recovered.iter().find(|g| g.key == key).unwrap();
        assert!(!group.orphan && !group.unresolved && group.pinned);
    }

    #[test]
    fn a_known_key_in_another_grouping_mode_is_not_an_orphan() {
        let row = row();
        let key = worktree_key(&row);
        let mut state = State::default();
        state.pin(0, &key, true).unwrap();
        let groups = project(
            &state,
            &catalog(vec![row], Coverage::Complete),
            std::iter::empty(),
            Language::English,
        );
        assert!(groups.iter().all(|g| g.key != key));
    }

    #[test]
    fn longest_boundary_match_wins_across_projects_and_worktrees_in_both_modes() {
        let outer = NavigationWorktree {
            id: 1,
            repo_key: "outer".into(),
            registry_id: "a".repeat(32),
            name: "outer-task".into(),
            path: "/repos/outer/tasks/one".into(),
            repo_root: "/repos/outer".into(),
            branch: "outer-fix".into(),
            state: "ready".into(),
        };
        let nested = NavigationWorktree {
            id: 2,
            repo_key: "nested".into(),
            registry_id: "a".repeat(32),
            name: "nested-task".into(),
            path: "/elsewhere/nested".into(),
            repo_root: "/repos/outer/tasks/one/vendor/nested".into(),
            branch: "nested-fix".into(),
            state: "ready".into(),
        };
        let agents = [agent(
            "nested-agent",
            "/repos/outer/tasks/one/vendor/nested/src",
            false,
        )];
        for mode in [GroupMode::Project, GroupMode::Worktree] {
            let mut state = State::default();
            state.set_mode(0, mode).unwrap();
            let groups = project(
                &state,
                &catalog(vec![outer.clone(), nested.clone()], Coverage::Complete),
                agents.iter(),
                Language::English,
            );
            assert_eq!(
                groups
                    .iter()
                    .find(|group| group.key == "local/project/nested")
                    .unwrap()
                    .agent_ids,
                ["nested-agent"],
                "{mode:?}"
            );
            assert!(
                groups
                    .iter()
                    .find(|group| group.key == worktree_key(&outer))
                    .is_none_or(|group| group.agent_ids.is_empty()),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn configured_empty_endpoint_is_known_and_reconfigured_fingerprint_is_orphaned() {
        let configured = endpoint("build", "Build Host", "new-fingerprint");
        let mut state = State::default();
        state.pin(0, "endpoint/old-fingerprint", true).unwrap();
        let groups = project(
            &state,
            &with_endpoints(vec![configured], Coverage::Complete),
            std::iter::empty(),
            Language::English,
        );
        let current = groups
            .iter()
            .find(|group| group.key == "endpoint/new-fingerprint")
            .unwrap();
        assert_eq!(current.label, "Build Host · build");
        assert!(current.agent_ids.is_empty());
        assert!(!current.orphan && !current.unresolved);
        let old = groups
            .iter()
            .find(|group| group.key == "endpoint/old-fingerprint")
            .unwrap();
        assert!(old.orphan && !old.unresolved && old.pinned);
    }

    #[test]
    fn endpoint_read_failure_keeps_known_label_but_marks_it_unresolved() {
        let key = "endpoint/stable-fingerprint";
        let mut state = State::default();
        state.pin(0, key, true).unwrap();
        let mut grouping = Grouping {
            socket: "/tmp/unused.sock".into(),
            profile: None,
            state: Ok(state),
            catalog: with_endpoints(
                vec![endpoint("build", "Remembered Host", "stable-fingerprint")],
                Coverage::Complete,
            ),
            catalog_received: false,
            saving: false,
        };
        grouping.catalog(Catalog {
            rows: Vec::new(),
            coverage: Coverage::Complete,
            endpoints: Vec::new(),
            endpoint_coverage: Coverage::Unavailable,
            error: Some("read failed".into()),
        });
        let groups = grouping
            .project(&std::collections::HashMap::new(), Language::English)
            .unwrap();
        let remembered = groups.iter().find(|group| group.key == key).unwrap();
        assert_eq!(remembered.label, "Remembered Host · build");
        assert!(remembered.unresolved && !remembered.orphan);
    }

    #[test]
    fn local_and_endpoint_catalog_coverage_are_independent() {
        let mut state = State::default();
        state.pin(0, "local/project/missing", true).unwrap();
        state.pin(1, "endpoint/missing-fingerprint", true).unwrap();
        for (worktrees, endpoints, local_orphan, endpoint_orphan) in [
            (Coverage::Complete, Coverage::Unavailable, true, false),
            (Coverage::Unavailable, Coverage::Complete, false, true),
        ] {
            let groups = project(
                &state,
                &Catalog {
                    rows: Vec::new(),
                    coverage: worktrees,
                    endpoints: Vec::new(),
                    endpoint_coverage: endpoints,
                    error: None,
                },
                std::iter::empty(),
                Language::English,
            );
            let local = groups
                .iter()
                .find(|group| group.key == "local/project/missing")
                .unwrap();
            let endpoint = groups
                .iter()
                .find(|group| group.key == "endpoint/missing-fingerprint")
                .unwrap();
            assert_eq!(
                (local.orphan, local.unresolved),
                (local_orphan, !local_orphan)
            );
            assert_eq!(
                (endpoint.orphan, endpoint.unresolved),
                (endpoint_orphan, !endpoint_orphan)
            );
        }
    }
}
