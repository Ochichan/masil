//! Successful navigation receipts, scoped to one stable terminal profile.
use super::{
    model::Language,
    palette::{Item, Kind, Target},
};
use crate::managed::{
    Agent, Manager,
    fleet::Fleet,
    navigation_history::{History, Locator, Visit},
};
use crate::native_ui::{Context, ExactNavigationTarget};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{Mutex, OwnedMutexGuard};

#[derive(Clone)]
pub(super) struct Navigation {
    socket: PathBuf,
    profile: Option<String>,
    state: Arc<Mutex<Result<History, String>>>,
}

pub(super) struct Operation {
    navigation: Navigation,
    state: OwnedMutexGuard<Result<History, String>>,
}

#[derive(Clone)]
pub(super) enum Selection {
    Back,
    Forward,
    Entry {
        revision: u64,
        index: usize,
        locator: Locator,
    },
}

fn label(text: &str) -> String {
    let mut value = String::new();
    for character in text.chars().filter(|c| !c.is_control()) {
        if value.len() + character.len_utf8() > 128 {
            break;
        }
        value.push(character);
    }
    if value.is_empty() {
        "Workspace".into()
    } else {
        value
    }
}

pub(super) fn native_visit(target: &ExactNavigationTarget, title: &str) -> Visit {
    Visit {
        label: label(title),
        locator: Locator::Native {
            boot: target.core_boot_id.clone(),
            session_id: target.session_id.clone(),
            window_id: target.window_id.clone(),
            window_link_id: target.window_link_id.clone(),
            pane_id: target.pane_id.clone(),
            generation: target.pty_generation.clone(),
        },
    }
}

pub(super) fn agent_visit(agent: &Agent) -> Visit {
    Visit {
        label: label(&crate::managed::find::agent_label(agent)),
        locator: Locator::Agent {
            endpoint_key: if agent.endpoint_id.is_empty() || agent.endpoint_id == "local" {
                "local".into()
            } else {
                agent.endpoint_key.clone()
            },
            boot: agent.boot.clone(),
            pane_id: agent.pane_id.clone(),
            generation: agent.generation.clone(),
            run: agent.run.clone(),
        },
    }
}

pub(super) async fn current_visit(native: &Context) -> Option<Visit> {
    native.current_navigation_target().await.ok().map(|target| {
        let title = format!(
            "{} · {} · {}",
            target.session_id, target.window_id, target.pane_id
        );
        native_visit(&target, &title)
    })
}

impl Navigation {
    pub(super) async fn open(manager: &Manager, compact: bool) -> Self {
        let (profile, error) = if compact {
            (None, None)
        } else {
            match manager.client_view().await {
                Ok(client) => (client.profile, None),
                Err(error) => (None, Some(error)),
            }
        };
        let socket = manager.native.socket.clone();
        let history = if let Some(error) = error {
            Err(error)
        } else if let Some(profile) = profile.clone() {
            let socket = socket.clone();
            tokio::task::spawn_blocking(move || {
                crate::managed::load_navigation_history(&socket, &profile)
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
        } else {
            Ok(History::default())
        };
        Self {
            socket,
            profile,
            state: Arc::new(Mutex::new(history)),
        }
    }

    /// Drawing and input never wait for a store or network operation.
    pub(super) fn snapshot(&self) -> Option<History> {
        self.state.try_lock().ok()?.as_ref().ok().cloned()
    }

    pub(super) fn persistent(&self) -> bool {
        self.profile.is_some()
    }

    pub(super) fn items(&self, language: Language) -> Vec<Item> {
        let word = |english: &str, korean: &str| match language {
            Language::English => english.to_owned(),
            Language::Korean => korean.to_owned(),
        };
        let history = self.snapshot();
        let detail = if history.is_none() {
            word(
                "History unavailable or busy",
                "이력을 읽을 수 없거나 처리 중입니다",
            )
        } else if self.persistent() {
            word("Saved for this terminal", "이 터미널에 저장됨")
        } else {
            word(
                "This desk only; no stable saved profile",
                "이 화면에서만 유지; 영구 프로필 없음",
            )
        };
        let mut items = vec![
            Item {
                kind: Kind::Action,
                label: word("Back to previous location", "이전 작업으로 뒤로"),
                detail: detail.clone(),
                hint: "Alt-Left".into(),
                target: Target::HistoryBack,
                enabled: history
                    .as_ref()
                    .is_some_and(|h| !h.candidates(true).is_empty()),
            },
            Item {
                kind: Kind::Action,
                label: word("Forward to next location", "다음 작업으로 앞으로"),
                detail: detail.clone(),
                hint: "Alt-Right".into(),
                target: Target::HistoryForward,
                enabled: history
                    .as_ref()
                    .is_some_and(|h| !h.candidates(false).is_empty()),
            },
        ];
        if let Some(history) = history {
            for visit in history.recent() {
                let Some(&index) = history.recent_order.iter().find(|&&index| {
                    history
                        .entries
                        .get(index)
                        .is_some_and(|entry| entry.locator == visit.locator)
                }) else {
                    continue;
                };
                items.push(Item {
                    kind: Kind::Recent,
                    label: visit.label,
                    detail: detail.clone(),
                    hint: String::new(),
                    enabled: true,
                    target: Target::HistoryEntry {
                        revision: history.revision,
                        index,
                        locator: visit.locator,
                    },
                });
            }
        }
        items
    }

    async fn refresh(&self, state: &mut Result<History, String>) -> Result<(), String> {
        if let Some(profile) = self.profile.clone() {
            let socket = self.socket.clone();
            let loaded = tokio::task::spawn_blocking(move || {
                crate::managed::load_navigation_history(&socket, &profile)
            })
            .await
            .map_err(|error| error.to_string())?;
            *state = loaded;
        }
        state.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    async fn persist(&self, expected: u64, next: &History) -> Result<(), String> {
        let Some(profile) = self.profile.clone() else {
            return Ok(());
        };
        let socket = self.socket.clone();
        let next = next.clone();
        tokio::task::spawn_blocking(move || {
            crate::managed::save_navigation_history(&socket, &profile, expected, &next)
        })
        .await
        .map_err(|error| error.to_string())?
    }

    /// Hold the history state from before focus until its receipt is saved.
    /// Another desk is fenced by the revision read here and checked on save.
    pub(super) async fn begin(&self) -> Operation {
        let mut state = self.state.clone().lock_owned().await;
        if let Err(error) = self.refresh(&mut state).await {
            *state = Err(error);
        }
        Operation {
            navigation: self.clone(),
            state,
        }
    }

    pub(super) async fn navigate(
        &self,
        fleet: &Fleet,
        agents: &[Agent],
        selection: Selection,
        origin: Option<&str>,
        language: Language,
    ) -> Result<String, String> {
        let word = |english: String, korean: String| match language {
            Language::English => english,
            Language::Korean => korean,
        };
        let mut operation = self.begin().await;
        let history = operation.state.as_ref().map_err(Clone::clone)?;
        let revision = history.revision;
        let candidates = match selection {
            Selection::Back => history.candidates(true),
            Selection::Forward => history.candidates(false),
            Selection::Entry {
                revision: expected,
                index,
                locator,
            } => {
                if expected != revision {
                    return Err("revision_mismatch: recent locations changed; reopen Go To".into());
                }
                let visit = history
                    .entries
                    .get(index)
                    .filter(|entry| entry.locator == locator)
                    .ok_or("identity_mismatch: recent location changed")?;
                vec![(index, visit.clone())]
            }
        };
        if candidates.is_empty() {
            return Err(word(
                "No previous or next location".into(),
                "이전 또는 다음 작업이 없습니다".into(),
            ));
        }
        let needs_native = candidates
            .iter()
            .any(|(_, visit)| matches!(visit.locator, Locator::Native { .. }));
        let native = if needs_native {
            fleet.local.navigation_targets().await?.0
        } else {
            Vec::new()
        };
        let mut skipped = 0;
        for (index, visit) in candidates {
            match &visit.locator {
                Locator::Native {
                    boot,
                    session_id,
                    window_id,
                    window_link_id,
                    pane_id,
                    generation,
                } => {
                    if !native.iter().any(|row| {
                        !row.pane.dead
                            && &row.pane.boot == boot
                            && &row.session_id == session_id
                            && &row.window_id == window_id
                            && &row.window_link_id == window_link_id
                            && &row.pane.pane_id == pane_id
                            && &row.pane.generation == generation
                    }) {
                        skipped += 1;
                        continue;
                    }
                    fleet
                        .local
                        .native
                        .navigate_exact(
                            &ExactNavigationTarget {
                                core_boot_id: boot.clone(),
                                pane_id: pane_id.clone(),
                                pty_generation: generation.clone(),
                                session_id: session_id.clone(),
                                window_id: window_id.clone(),
                                window_link_id: window_link_id.clone(),
                            },
                            origin,
                            &fleet.local.native.socket,
                        )
                        .await?;
                }
                Locator::Agent { endpoint_key, .. } => {
                    // The desk's cached list can still hold a process that
                    // exited in the same PTY. Local focus itself guards pane
                    // identity, so resolve the native run again before it.
                    let fresh = if endpoint_key == "local" {
                        Some(fleet.local_agents().await?)
                    } else {
                        None
                    };
                    let candidates = fresh.as_deref().unwrap_or(agents);
                    let Some(agent) = candidates
                        .iter()
                        .find(|agent| !agent.stale && agent_visit(agent).locator == visit.locator)
                    else {
                        skipped += 1;
                        continue;
                    };
                    // Remote Fleet focus rechecks endpoint/run identity.
                    // Unknown/refused effects end traversal; they are not skipped.
                    fleet.focus_from(agent, origin).await?;
                }
            }
            let mut next = history.clone();
            next.traverse(revision, index, &visit.locator)?;
            let saved = self.persist(revision, &next).await;
            *operation.state = Ok(next);
            return Ok(match saved {
                Ok(()) => word(
                    format!(
                        "Selected {} (skipped {skipped} unavailable locations)",
                        visit.label
                    ),
                    format!(
                        "{} 선택 (사용할 수 없는 작업 {skipped}개 건너뜀)",
                        visit.label
                    ),
                ),
                Err(error) => word(
                    format!("Selected {}; history was not saved: {error}", visit.label),
                    format!(
                        "{} 선택; 방문 이력을 저장하지 못했습니다: {error}",
                        visit.label
                    ),
                ),
            });
        }
        Err(word(
            format!("No available location ({skipped} stale or missing)"),
            format!("이동할 작업이 없습니다 ({skipped}개 종료 또는 변경됨)"),
        ))
    }
}

impl Operation {
    pub(super) async fn record(mut self, from: Option<Visit>, visit: Visit) -> Result<(), String> {
        let previous = self.state.as_ref().map_err(Clone::clone)?;
        let revision = previous.revision;
        let mut next = previous.clone();
        next.append(from, visit)?;
        let saved = self.navigation.persist(revision, &next).await;
        // Focus already succeeded. Retain its local receipt, report a failed
        // durable save, and refresh the durable revision before any next move.
        *self.state = Ok(next);
        saved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn visit(pane: &str) -> Visit {
        native_visit(
            &ExactNavigationTarget {
                core_boot_id: "01234567-89ab-cdef-0123-456789abcdef".into(),
                pane_id: pane.into(),
                pty_generation: "1".into(),
                session_id: "$1".into(),
                window_id: "@1".into(),
                window_link_id: "l1".into(),
            },
            pane,
        )
    }

    #[tokio::test]
    async fn navigation_guard_spans_focus_and_record_and_releases_on_cancel() {
        let navigation = Navigation {
            socket: "/unused".into(),
            profile: None,
            state: Arc::new(Mutex::new(Ok(History::default()))),
        };
        let first = navigation.begin().await;
        assert!(navigation.snapshot().is_none());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), navigation.begin())
                .await
                .is_err()
        );
        first.record(Some(visit("%1")), visit("%2")).await.unwrap();
        let second = navigation.begin().await;
        assert_eq!(second.state.as_ref().unwrap().revision, 1);
        drop(second); // A cancelled/refused focus records no visit.
        let unchanged = navigation.snapshot().unwrap();
        assert_eq!(unchanged.entries.len(), 2);
        assert_eq!(unchanged.cursor, Some(1));
        navigation
            .begin()
            .await
            .record(None, visit("%3"))
            .await
            .unwrap();
        assert_eq!(navigation.snapshot().unwrap().revision, 2);
    }
}
