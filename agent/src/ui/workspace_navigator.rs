//! Aliases for known projects and hosts; selecting one never launches work.
use super::{
    model::{Action, Language},
    palette::{Item, Kind, Target},
};
use crate::managed::{find::NavigationTarget, fleet::Fleet};
use std::{collections::HashSet, path::Path};

pub(super) struct Catalog {
    pub hosts: Vec<Item>,
    pub worktrees: Vec<crate::worktree::NavigationWorktree>,
    pub notice: Option<String>,
}

fn word(language: Language, english: &str, korean: &str) -> String {
    match language {
        Language::English => english,
        Language::Korean => korean,
    }
    .into()
}

pub(super) fn load(language: Language) -> Catalog {
    let mut hosts = vec![Item {
        kind: Kind::Host,
        label: word(language, "Local workspace", "로컬 작업 공간"),
        detail: "local".into(),
        hint: String::new(),
        enabled: true,
        target: Target::Host {
            id: "local".into(),
            key: "local".into(),
        },
    }];
    let mut notices = Vec::new();
    match Fleet::navigation_endpoints() {
        Ok(endpoints) => hosts.extend(endpoints.into_iter().map(|(endpoint, key)| Item {
            kind: Kind::Host,
            label: format!("{} · {}", endpoint.label, endpoint.id),
            detail: format!(
                "{} · {}",
                endpoint.host.as_deref().unwrap_or("local"),
                endpoint.socket
            ),
            hint: word(language, "Show agents", "에이전트 보기"),
            enabled: true,
            target: Target::Host {
                id: endpoint.id,
                key,
            },
        })),
        Err(_) => notices.push(word(
            language,
            "Host catalog unavailable",
            "호스트 목록을 읽을 수 없습니다",
        )),
    }
    let worktrees = match crate::worktree::navigation_catalog() {
        Ok((rows, truncated)) => {
            if truncated {
                notices.push(word(
                    language,
                    "Worktree list truncated",
                    "worktree 목록 일부만 표시",
                ));
            }
            rows
        }
        Err(_) => {
            notices.push(word(
                language,
                "Worktree catalog unavailable",
                "worktree 목록을 읽을 수 없습니다",
            ));
            Vec::new()
        }
    };
    Catalog {
        hosts,
        worktrees,
        notice: (!notices.is_empty()).then(|| notices.join(" · ")),
    }
}

fn live_target<'a>(path: &Path, targets: &'a [NavigationTarget]) -> Option<&'a NavigationTarget> {
    targets
        .iter()
        .filter(|target| !target.pane.dead && Path::new(&target.pane.path).starts_with(path))
        .max_by_key(|target| {
            (
                target.active_window,
                target.active_pane,
                target.pane.activity,
            )
        })
}

pub(super) fn project_items(
    catalog: &Catalog,
    targets: &[NavigationTarget],
    language: Language,
) -> Vec<Item> {
    let mut items = Vec::new();
    let mut projects = HashSet::new();
    for worktree in &catalog.worktrees {
        let target = live_target(&worktree.path, targets);
        let item = |kind, label, path: &Path, target: Option<&NavigationTarget>| Item {
            kind,
            label,
            detail: path.to_string_lossy().into_owned(),
            hint: if target.is_some() {
                String::new()
            } else {
                word(language, "No live pane", "열린 pane 없음")
            },
            enabled: target.is_some(),
            target: target.map_or(Target::Action(Action::GoToPane), |target| {
                Target::Navigation(Box::new(target.clone()))
            }),
        };
        items.push(item(
            Kind::Worktree,
            format!("{} · {}", worktree.name, worktree.branch),
            &worktree.path,
            target,
        ));
        if projects.insert(worktree.repo_root.clone()) {
            let root = &worktree.repo_root;
            let name = root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy()
                .into_owned();
            let project_target = live_target(root, targets).or_else(|| {
                catalog
                    .worktrees
                    .iter()
                    .filter(|row| row.repo_root == *root)
                    .filter_map(|row| live_target(&row.path, targets))
                    .max_by_key(|target| {
                        (
                            target.active_window,
                            target.active_pane,
                            target.pane.activity,
                        )
                    })
            });
            items.push(item(Kind::Project, name, root, project_target));
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::find::PaneTarget;

    fn pane(path: &str) -> NavigationTarget {
        NavigationTarget {
            pane: PaneTarget {
                pane_id: "%1".into(),
                session: "work".into(),
                window_index: "0".into(),
                window_name: "shell".into(),
                title: String::new(),
                command: "sh".into(),
                path: path.into(),
                activity: 1,
                boot: "01234567-89ab-cdef-0123-456789abcdef".into(),
                generation: "1".into(),
                dead: false,
            },
            session_id: "$0".into(),
            window_id: "@0".into(),
            window_link_id: "l1".into(),
            active_window: true,
            active_pane: true,
        }
    }

    #[test]
    fn project_uses_live_external_worktree_without_matching_sibling_prefixes() {
        let catalog = Catalog {
            hosts: Vec::new(),
            notice: None,
            worktrees: vec![crate::worktree::NavigationWorktree {
                id: 1,
                repo_key: "repo".into(),
                registry_id: "a".repeat(32),
                name: "task".into(),
                path: "/trees/task".into(),
                repo_root: "/repo".into(),
                branch: "fix".into(),
                state: "ready".into(),
            }],
        };
        let absent = project_items(&catalog, &[pane("/trees/task-other")], Language::English);
        assert!(absent.iter().all(|item| !item.enabled));
        let live = project_items(&catalog, &[pane("/trees/task/src")], Language::English);
        assert_eq!(live.len(), 2);
        assert!(live.iter().all(|item| item.enabled));
        assert!(
            live.iter()
                .all(|item| matches!(&item.target, Target::Navigation(target)
            if target.window_link_id == "l1"))
        );
    }
}
