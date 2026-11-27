//! One source-bound attention traversal at a time. Preflight cancellation never
//! changes the cursor; a submitted focus is awaited and never blindly retried.
use super::{inbox::InboxSelection, model::Language, navigation_history};
use crate::managed::{
    Agent,
    fleet::Fleet,
    inbox::{AttentionQuery, InboxTarget},
};
use crate::native_ui::FocusGuard;
use std::collections::HashSet;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone)]
pub(super) enum Request {
    Step {
        backward: bool,
    },
    Focus {
        selection: InboxSelection,
        require_attention: bool,
    },
}

pub(super) struct Navigation {
    generation: Arc<AtomicU64>,
    serial: u64,
    active: Option<u64>,
    cursor: Option<InboxSelection>,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            serial: 0,
            active: None,
            cursor: None,
        }
    }
}

pub(super) struct Operation {
    id: u64,
    generation: u64,
    guard: FocusGuard,
    cursor: Option<InboxSelection>,
    request: Request,
}

pub(super) struct Focused {
    pub selection: InboxSelection,
    pub receipt: String,
    pub attention: bool,
}

pub(super) struct Completion {
    id: u64,
    generation: u64,
    pub result: Result<Focused, String>,
}

impl Navigation {
    pub(super) fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub(super) fn invalidate(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
    pub(super) fn select(&mut self, selection: InboxSelection) {
        self.cursor = Some(selection);
    }

    pub(super) fn begin(&mut self, request: Request) -> Result<Operation, String> {
        if self.busy() {
            return Err("attention_busy: an attention navigation is pending".into());
        }
        self.serial = self
            .serial
            .checked_add(1)
            .ok_or("attention operation counter exhausted")?;
        self.active = Some(self.serial);
        let generation = self.generation.load(Ordering::SeqCst);
        Ok(Operation {
            id: self.serial,
            generation,
            guard: FocusGuard::new(self.generation.clone(), generation),
            cursor: self.cursor.clone(),
            request,
        })
    }

    /// False means a later explicit selection owns the cursor and receipt UI.
    pub(super) fn finish(&mut self, completion: &Completion) -> bool {
        if self.active != Some(completion.id) {
            return false;
        }
        self.active = None;
        if self.generation.load(Ordering::SeqCst) != completion.generation {
            return false;
        }
        match &completion.result {
            Ok(focused) => self.cursor = Some(focused.selection.clone()),
            Err(error) if error.starts_with("store_replaced:") => self.cursor = None,
            _ => {}
        }
        true
    }
}

impl Operation {
    pub(super) async fn run(
        self,
        fleet: Arc<Fleet>,
        agents: Vec<Agent>,
        history: navigation_history::Navigation,
        origin: Option<String>,
        language: Language,
    ) -> Completion {
        let result = self
            .execute(&fleet, &agents, &history, origin.as_deref(), language)
            .await;
        Completion {
            id: self.id,
            generation: self.generation,
            result,
        }
    }

    async fn execute(
        &self,
        fleet: &Fleet,
        agents: &[Agent],
        history: &navigation_history::Navigation,
        origin: Option<&str>,
        language: Language,
    ) -> Result<Focused, String> {
        self.guard.check()?;
        if let Request::Focus {
            selection,
            require_attention,
        } = &self.request
        {
            let agent = self
                .preflight(fleet, agents, selection, *require_attention)
                .await?;
            return self
                .focus(
                    fleet,
                    history,
                    selection.clone(),
                    agent,
                    origin,
                    language,
                    *require_attention,
                    0,
                )
                .await?
                .ok_or_else(|| "target_absent: the incident changed before focus".into());
        }
        let Request::Step { backward } = self.request else {
            unreachable!()
        };
        let cursor = self.cursor.as_ref().map(|selection| &selection.target);
        let mut query = AttentionQuery {
            after: if backward {
                None
            } else {
                cursor.map(|target| target.seq)
            },
            before: if backward {
                Some(cursor.map_or(i64::MAX, |target| target.seq))
            } else {
                None
            },
            instance: cursor.map(|target| target.instance),
            ..AttentionQuery::default()
        };
        let mut wrapped = false;
        let mut visited = HashSet::new();
        let mut skipped = 0usize;
        // One retained inbox has at most 4096 events. The extra page budget
        // tolerates removals while paging, without chasing arrivals forever.
        for _ in 0..128 {
            self.guard.check()?;
            let page = fleet.local.attention_page(query.clone()).await?;
            self.guard.check()?;
            if !page.enabled {
                return Err("inbox_off: enable the inbox to collect attention".into());
            }
            let instance = page
                .instance
                .ok_or("store_replaced: attention store is absent")?;
            query.instance = Some(instance);
            query.ceiling = Some(page.ceiling);
            let mut events = page.events.iter().collect::<Vec<_>>();
            if backward {
                events.reverse();
            }
            let mut boundary = false;
            for event in events {
                if wrapped
                    && cursor.is_some_and(|cursor| {
                        if backward {
                            event.seq < cursor.seq
                        } else {
                            event.seq > cursor.seq
                        }
                    })
                {
                    boundary = true;
                    break;
                }
                if !visited.insert((event.id, event.seq)) {
                    continue;
                }
                let target = event.target(instance);
                let selection = selection_for(target, agents);
                let agent = match self.preflight(fleet, agents, &selection, true).await {
                    Ok(agent) => agent,
                    Err(error) if stale_candidate(&error) => {
                        skipped += 1;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                match self
                    .focus(
                        fleet, history, selection, agent, origin, language, true, skipped,
                    )
                    .await?
                {
                    Some(focused) => return Ok(focused),
                    None => {
                        skipped += 1;
                        continue;
                    }
                }
            }
            if boundary {
                break;
            }
            let more = if backward {
                page.has_before
            } else {
                page.has_after
            };
            if more && !page.events.is_empty() {
                if backward {
                    query.before = page.events.first().map(|event| event.seq);
                } else {
                    query.after = page.events.last().map(|event| event.seq);
                }
                continue;
            }
            if cursor.is_some() && !wrapped {
                wrapped = true;
                query.after = None;
                query.before = backward.then_some(i64::MAX);
            } else {
                break;
            }
        }
        Err(match language {
            Language::English => {
                format!("No current attention target; skipped {skipped} unavailable incidents")
            }
            Language::Korean => {
                format!("이동할 주의 항목이 없습니다. 사용할 수 없는 사건 {skipped}개 건너뜀")
            }
        })
    }

    async fn preflight(
        &self,
        fleet: &Fleet,
        agents: &[Agent],
        selection: &InboxSelection,
        require_attention: bool,
    ) -> Result<Agent, String> {
        self.guard.check()?;
        fleet
            .local
            .verify_inbox_target(&selection.target, require_attention)
            .await?;
        self.guard.check()?;
        let target = &selection.target;
        let agent = if let Some((endpoint, pane)) = target.pane.split_once("::") {
            let key = selection
                .endpoint_key
                .as_deref()
                .ok_or("target_absent: the endpoint agent is unavailable")?;
            let agent = agents
                .iter()
                .find(|agent| {
                    agent.endpoint_id == endpoint
                        && agent.endpoint_key == key
                        && agent.pane_id == pane
                        && agent.run == target.run
                        && !agent.stale
                        && agent.process == "running"
                })
                .cloned()
                .ok_or("identity_mismatch: the endpoint agent changed")?;
            // Existing authenticated remote verification may record provider
            // observations, but never approves, acknowledges or sends input.
            fleet.read(&agent, false).await?;
            agent
        } else {
            if target.source.starts_with("endpoint:")
                || !target.pane.starts_with('%')
                || target.run.is_empty()
            {
                return Err("target_absent: the incident has no local agent target".into());
            }
            let agent = fleet.local.get_identity(&target.pane).await?;
            if agent.run != target.run || agent.pane_id != target.pane || agent.process != "running"
            {
                return Err("identity_mismatch: the incident's run is no longer active".into());
            }
            agent
        };
        self.guard.check()?;
        Ok(agent)
    }

    #[allow(clippy::too_many_arguments)]
    async fn focus(
        &self,
        fleet: &Fleet,
        history: &navigation_history::Navigation,
        selection: InboxSelection,
        agent: Agent,
        origin: Option<&str>,
        language: Language,
        attention: bool,
        skipped: usize,
    ) -> Result<Option<Focused>, String> {
        let operation = history.begin().await;
        self.guard.check()?;
        let from = navigation_history::current_visit(&fleet.local.native).await;
        match fleet
            .local
            .verify_inbox_target(&selection.target, attention)
            .await
        {
            Ok(()) => {}
            Err(error) if stale_candidate(&error) => return Ok(None),
            Err(error) => return Err(error),
        }
        self.guard.check()?;
        fleet
            .focus_from_guarded(&agent, origin, &self.guard)
            .await?;
        // An admitted effect is awaited even if later UI input changed the
        // generation. Its actual history is recorded, but finish fences cursor UI.
        let saved = operation
            .record(from, navigation_history::agent_visit(&agent))
            .await;
        let mut receipt = match language {
            Language::English => format!("Selected attention pane {}", agent.pane_id),
            Language::Korean => format!("주의 항목 pane {} 선택 완료", agent.pane_id),
        };
        if skipped > 0 {
            receipt.push_str(&match language {
                Language::English => format!("; skipped {skipped} unavailable incidents"),
                Language::Korean => format!("; 사용할 수 없는 사건 {skipped}개 건너뜀"),
            });
        }
        if let Err(error) = saved {
            receipt.push_str(&format!("; history: {error}"));
        }
        Ok(Some(Focused {
            selection,
            receipt,
            attention,
        }))
    }
}

fn stale_candidate(error: &str) -> bool {
    error.starts_with("identity_mismatch:")
        || error.starts_with("target_absent:")
        || error == "endpoint_unreachable: endpoint was removed or disabled"
}

fn selection_for(target: InboxTarget, agents: &[Agent]) -> InboxSelection {
    let endpoint_key = target.pane.split_once("::").and_then(|(endpoint, pane)| {
        agents
            .iter()
            .find(|agent| {
                agent.endpoint_id == endpoint
                    && agent.pane_id == pane
                    && agent.run == target.run
                    && !agent.stale
            })
            .map(|agent| agent.endpoint_key.clone())
    });
    InboxSelection {
        target,
        endpoint_key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn selected(seq: i64) -> InboxSelection {
        InboxSelection {
            target: InboxTarget {
                instance: 1,
                id: 4,
                seq,
                source: "hook".into(),
                pane: "%1".into(),
                run: "r".into(),
            },
            endpoint_key: None,
        }
    }
    #[test]
    fn only_one_traversal_is_admitted_and_cancelled_receipts_cannot_replace_selection() {
        let mut navigation = Navigation::default();
        let operation = navigation.begin(Request::Step { backward: false }).unwrap();
        assert!(navigation.begin(Request::Step { backward: true }).is_err());
        navigation.invalidate();
        navigation.select(selected(8));
        assert!(operation.guard.check().is_err());
        let completion = Completion {
            id: operation.id,
            generation: operation.generation,
            result: Ok(Focused {
                selection: selected(2),
                receipt: String::new(),
                attention: true,
            }),
        };
        assert!(!navigation.finish(&completion));
        assert_eq!(navigation.cursor.as_ref().unwrap().target.seq, 8);
        assert!(!navigation.busy());
        assert!(navigation.begin(Request::Step { backward: true }).is_ok());
    }
    #[test]
    fn a_replaced_store_clears_only_the_current_cursor() {
        let mut navigation = Navigation::default();
        navigation.select(selected(2));
        let operation = navigation.begin(Request::Step { backward: false }).unwrap();
        let completion = Completion {
            id: operation.id,
            generation: operation.generation,
            result: Err("store_replaced: changed".into()),
        };
        assert!(navigation.finish(&completion));
        assert!(navigation.cursor.is_none());
    }
    #[test]
    fn only_known_preflight_absence_is_skippable() {
        assert!(stale_candidate("target_absent: closed"));
        assert!(stale_candidate(
            "endpoint_unreachable: endpoint was removed or disabled"
        ));
        assert!(!stale_candidate(
            "endpoint_unreachable: connection timed out"
        ));
        assert!(stale_candidate("identity_mismatch: rearmed"));
        for error in [
            "outcome_unknown",
            "server_unreachable: down",
            "navigation_cancelled",
            "store_replaced: new",
        ] {
            assert!(!stale_candidate(error));
        }
    }
}
