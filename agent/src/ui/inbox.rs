//! The management window's inbox view: this server's unseen attention
//! events, focus on an event's pane, and marking events read. It is a body
//! mode, not an overlay, so it stays open while polls change the selected
//! agent.

use super::model::{Action, App, Effect, HitRegion, HitTarget, Language, Overlay};
use super::view::{Palette, cell_width, clip_line, inset_x, pad};
use crate::managed::inbox::{AttentionPage, InboxItem, InboxView};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Block, Paragraph};
use std::time::{Duration, Instant};

/// How long the second `A` that confirms "mark all read" may wait.
const CONFIRM: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InboxSelection {
    pub target: crate::managed::inbox::InboxTarget,
    pub endpoint_key: Option<String>,
}

impl InboxSelection {
    pub(crate) fn click_key(&self) -> String {
        format!(
            "inbox:{}:{}:{}:{}",
            self.target.instance,
            self.target.id,
            self.target.seq,
            self.endpoint_key.as_deref().unwrap_or("local")
        )
    }
}

#[derive(Debug, Default)]
pub(crate) struct InboxState {
    pub(crate) open: bool,
    /// Recent events of every kind, not only unseen ones.
    pub(crate) all: bool,
    pub(crate) attention: bool,
    pub(crate) attention_busy: bool,
    pub(crate) attention_loading: bool,
    pub(crate) request_serial: u64,
    pub(crate) attention_ceiling: i64,
    pub(crate) attention_has_before: bool,
    pub(crate) attention_has_after: bool,
    pub(crate) view: InboxView,
    /// This window's state directory is not the server's: the inbox it
    /// could read is not the one the server writes.
    pub(crate) mismatch: bool,
    /// Exact selected incident and its route as presented to this desk.
    pub(crate) selected: Option<InboxSelection>,
    pub(crate) scroll: usize,
    pub(crate) page: usize,
    /// Until when a second `A` confirms, and the fence the first one took.
    pub(crate) confirm: Option<(Instant, i64, i64)>,
    /// Read the inbox again without waiting for the next poll.
    pub(crate) refresh: bool,
    /// (pane, run, name) of local agents, to name the event rows.
    pub(crate) names: Vec<(String, String, String)>,
    /// (qualified pane, run, captured endpoint fingerprint).
    pub(crate) routes: Vec<(String, String, String)>,
}

impl InboxState {
    /// Takes a newly read inbox. Returns whether anything shown changed.
    pub(crate) fn apply(&mut self, view: InboxView) -> bool {
        let before = self.selected.clone();
        let changed = view != self.view;
        if self.view.instance.is_some() && self.view.instance != view.instance {
            self.confirm = None;
        }
        self.view = view;
        // A vanished/re-armed incident stays selected but unavailable. Only
        // an initially empty or explicitly reset selection takes a fresh row.
        if self.selected.is_none() {
            self.select_position(0);
        }
        changed || before != self.selected
    }

    pub(crate) fn apply_attention(&mut self, page: AttentionPage) -> bool {
        let changed = self.attention_loading
            || !self.attention
            || self.attention_ceiling != page.ceiling
            || self.attention_has_before != page.has_before
            || self.attention_has_after != page.has_after;
        self.attention = true;
        self.attention_loading = false;
        self.attention_ceiling = page.ceiling;
        self.attention_has_before = page.has_before;
        self.attention_has_after = page.has_after;
        self.apply(InboxView {
            enabled: page.enabled,
            instance: page.instance,
            unseen: page.unseen,
            attention_total: page.total,
            events: page.events,
        }) || changed
    }

    pub(crate) fn begin_attention_page(&mut self) {
        self.attention_loading = true;
        self.view.events.clear();
        self.selected = None;
        self.scroll = 0;
        self.confirm = None;
        self.request_refresh();
    }

    pub(crate) fn request_refresh(&mut self) {
        self.request_serial = self.request_serial.wrapping_add(1);
        self.refresh = true;
    }

    /// Takes the local agents' names. Returns whether they changed.
    pub(crate) fn set_names(&mut self, names: Vec<(String, String, String)>) -> bool {
        if names == self.names {
            return false;
        }
        self.names = names;
        true
    }

    pub(crate) fn set_routes(&mut self, routes: Vec<(String, String, String)>) -> bool {
        if routes == self.routes {
            return false;
        }
        self.routes = routes;
        if self.selected.is_none() {
            self.select_position(0);
        }
        true
    }

    pub(crate) fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        if self.view.instance != Some(selected.target.instance) {
            return None;
        }
        self.view.events.iter().position(|event| {
            event.id == selected.target.id
                && event.seq == selected.target.seq
                && event.source == selected.target.source
                && event.pane == selected.target.pane
                && event.run == selected.target.run
        })
    }

    pub(crate) fn selected_item(&self) -> Option<&InboxItem> {
        self.selected_index()
            .and_then(|index| self.view.events.get(index))
    }

    pub(crate) fn selected_target(&self) -> Option<InboxSelection> {
        self.selected_index()?;
        self.selected.clone()
    }

    fn selected_focus_target(&self) -> Option<InboxSelection> {
        self.selected_target()
            .filter(|selection| self.route_matches(selection))
    }

    fn selection_for(&self, event: &InboxItem) -> Option<InboxSelection> {
        let instance = self.view.instance?;
        let endpoint_key = if event.pane.contains("::") {
            self.routes
                .iter()
                .find(|(pane, run, _)| pane == &event.pane && run == &event.run)
                .map(|(_, _, key)| key.clone())
        } else {
            None
        };
        Some(InboxSelection {
            target: event.target(instance),
            endpoint_key,
        })
    }

    fn route_matches(&self, selection: &InboxSelection) -> bool {
        match &selection.endpoint_key {
            Some(key) => self.routes.iter().any(|(pane, run, route)| {
                pane == &selection.target.pane && run == &selection.target.run && route == key
            }),
            None => !selection.target.pane.contains("::"),
        }
    }

    fn selection_is_current(&self, selection: &InboxSelection) -> bool {
        self.selected_index_for(selection).is_some()
    }

    fn selected_index_for(&self, selection: &InboxSelection) -> Option<usize> {
        if self.view.instance != Some(selection.target.instance) {
            return None;
        }
        self.view.events.iter().position(|event| {
            event.id == selection.target.id
                && event.seq == selection.target.seq
                && event.source == selection.target.source
                && event.pane == selection.target.pane
                && event.run == selection.target.run
        })
    }

    fn move_selection(&mut self, delta: isize) {
        let count = self.view.events.len();
        if count == 0 {
            return;
        }
        let current = self
            .selected_index()
            .map(|index| index as isize)
            .unwrap_or_else(|| if delta < 0 { count as isize } else { -1 });
        let index = (current + delta).clamp(0, count as isize - 1) as usize;
        self.selected = self.selection_for(&self.view.events[index]);
    }

    pub(crate) fn select_position(&mut self, index: usize) {
        if let Some(event) = self
            .view
            .events
            .get(index.min(self.view.events.len().saturating_sub(1)))
        {
            self.selected = self.selection_for(event);
        }
    }

    /// The newest sequence this window displayed.
    pub(crate) fn newest_seq(&self) -> Option<i64> {
        if self.attention {
            return (self.attention_ceiling > 0).then_some(self.attention_ceiling);
        }
        self.view.events.iter().map(|event| event.seq).max()
    }

    /// What the second `A` will do. Marking read goes up to the newest
    /// event shown, so it also covers unseen events the list leaves out
    /// (it holds the newest 100): the text then gives both counts.
    fn read_all_question(&self, language: Language) -> String {
        if self.attention {
            return word(
                language,
                "Press A again to mark events through this page's snapshot read",
                "A를 한 번 더 누르면 이 페이지를 조회한 시점까지의 사건을 읽음으로 바꿉니다",
            )
            .to_owned();
        }
        let listed = self
            .view
            .events
            .iter()
            .filter(|event| waiting(event))
            .count() as i64;
        let unseen = self.view.unseen;
        let unlisted = unseen - listed;
        if unlisted <= 0 {
            return word(
                language,
                "Press A again to mark every listed event read",
                "A를 한 번 더 누르면 보이는 사건을 모두 읽음으로 바꿉니다",
            )
            .to_owned();
        }
        match language {
            Language::English => format!(
                "Press A again to mark all {unseen} unseen events read, including {unlisted} not listed here"
            ),
            Language::Korean => format!(
                "A를 한 번 더 누르면 안 읽은 사건 {unseen}개를 모두 읽음으로 바꿉니다. 여기 없는 {unlisted}개도 포함합니다"
            ),
        }
    }

    /// The newest sequence displayed for a run, if any.
    pub(crate) fn newest_seq_of(&self, run: &str) -> Option<i64> {
        self.view
            .events
            .iter()
            .filter(|event| event.run == run)
            .map(|event| event.seq)
            .max()
    }
}

fn waiting(event: &InboxItem) -> bool {
    !event.read && event.resolution.is_none()
}

fn word(language: Language, english: &'static str, korean: &'static str) -> &'static str {
    match language {
        Language::English => english,
        Language::Korean => korean,
    }
}

/// When an event was seen, as this machine's date and wall-clock time. The
/// list keeps events of earlier days, so the date is part of it.
pub(super) fn local_stamp(milliseconds: u64) -> String {
    let at = crate::schedule::cron::system_local(milliseconds as i64);
    format!(
        "{:02}-{:02} {:02}:{:02}",
        at.month, at.day, at.hour, at.minute
    )
}

pub(crate) fn kind_label(language: Language, kind: &str) -> &'static str {
    match kind {
        "approval_requested" => word(language, "Approval", "승인 필요"),
        "question_asked" => word(language, "Question", "질문"),
        "blocked" => word(language, "Needs input", "입력 필요"),
        "turn_completed" => word(language, "Turn done", "턴 끝"),
        "returned_idle" => word(language, "Back to idle", "idle 복귀"),
        "operation_unknown" => word(language, "Outcome unknown", "결과 모름"),
        "error" => word(language, "Error", "오류"),
        "observation_lost" => word(language, "Not observed", "관찰 끊김"),
        "missed_schedule" => word(language, "Schedule missed", "예약 놓침"),
        _ => word(language, "Event", "사건"),
    }
}

fn resolution_label(language: Language, resolution: &str) -> &'static str {
    match resolution {
        "replied" => word(language, "answered", "응답함"),
        "answered" => word(language, "answered in masil", "masil에서 응답함"),
        "restored" => word(language, "observed again", "다시 관찰함"),
        "superseded" => word(language, "answered with another", "함께 처리됨"),
        "rejected" => word(language, "rejected", "거절함"),
        "decided" => word(language, "decided", "결정됨"),
        "left_blocked" => word(language, "no longer waiting", "대기 끝"),
        "turn_completed" | "next_turn" => word(language, "turn moved on", "턴 진행"),
        "covered" => word(language, "covered by a hook", "hook이 대신함"),
        "run_ended" => word(language, "run ended", "run 끝"),
        "settled" => word(language, "settled", "정함"),
        _ => word(language, "resolved", "해결됨"),
    }
}

/// Tool, command, path or permission: what the summary allowlist kept.
fn summary_text(event: &InboxItem) -> String {
    let Some(summary) = &event.summary else {
        return String::new();
    };
    let field = |name: &str| summary.get(name).and_then(|value| value.as_str());
    let detail = field("command")
        .or_else(|| field("file_path"))
        .or_else(|| field("url"))
        .or_else(|| field("permission"))
        .or_else(|| field("action"))
        .or_else(|| field("schedule"));
    match (field("tool"), detail) {
        (Some(tool), Some(detail)) => format!("{tool}: {detail}"),
        (Some(tool), None) => tool.to_owned(),
        (None, Some(detail)) => detail.to_owned(),
        (None, None) => String::new(),
    }
}

impl App {
    /// "Inbox N" for the header, while the inbox is on.
    pub(crate) fn inbox_label(&self) -> Option<String> {
        if !self.managed {
            return None;
        }
        if self.inbox.mismatch {
            return Some(
                word(
                    self.language,
                    "Inbox: other state dir",
                    "인박스: 다른 state 위치",
                )
                .to_owned(),
            );
        }
        self.inbox.view.enabled.then(|| {
            if self.inbox.open && self.inbox.attention {
                return format!(
                    "{} {}",
                    word(self.language, "Needs attention", "주의 필요"),
                    self.inbox.view.attention_total
                );
            }
            format!(
                "{} {}",
                word(self.language, "Inbox", "인박스"),
                self.inbox.view.unseen
            )
        })
    }

    pub(crate) fn toggle_inbox(&mut self) {
        self.inbox.open = !self.inbox.open;
        self.inbox.confirm = None;
        if self.inbox.open {
            self.inbox.attention = false;
            self.inbox.attention_loading = false;
            self.inbox.attention_busy = false;
            self.inbox.request_refresh();
            if self.inbox.selected_index().is_none() {
                self.inbox.selected = None;
                self.inbox.select_position(0);
            }
        } else {
            self.inbox.attention_busy = false;
            self.inbox.request_serial = self.inbox.request_serial.wrapping_add(1);
        }
        self.dirty = true;
    }

    /// Begin one forward attention traversal. It reads and approves nothing.
    pub(crate) fn next_unseen(&mut self) -> Vec<Effect> {
        self.navigate_attention(false)
    }

    pub(crate) fn previous_attention(&mut self) -> Vec<Effect> {
        self.navigate_attention(true)
    }

    fn navigate_attention(&mut self, backward: bool) -> Vec<Effect> {
        let unavailable = if self.inbox.mismatch {
            Some(word(
                self.language,
                "Attention uses another state directory",
                "주의 목록이 다른 state 위치를 사용합니다",
            ))
        } else if !self.inbox.view.enabled {
            Some(word(
                self.language,
                "The inbox is off",
                "인박스가 꺼져 있습니다",
            ))
        } else if self.inbox.attention_busy {
            Some(word(
                self.language,
                "Attention navigation is already running",
                "주의 항목 이동이 이미 진행 중입니다",
            ))
        } else if self.inbox.view.attention_total <= 0 {
            Some(word(
                self.language,
                "Nothing needs attention",
                "주의가 필요한 항목이 없습니다",
            ))
        } else {
            None
        };
        if let Some(message) = unavailable {
            self.toast = Some(message.to_owned());
            self.dirty = true;
            return Vec::new();
        }
        self.toast = None;
        self.dirty = true;
        vec![Effect::AttentionNavigate { backward }]
    }

    pub(crate) fn attention_page(&mut self, backward: bool) -> Vec<Effect> {
        let enabled = if backward {
            self.inbox.attention_has_before
        } else {
            self.inbox.attention_has_after
        };
        if !self.inbox.attention
            || self.inbox.attention_busy
            || self.inbox.attention_loading
            || !enabled
        {
            return Vec::new();
        }
        self.dirty = true;
        vec![Effect::AttentionPage { backward }]
    }

    pub(crate) fn inbox_actions(&self) -> Vec<Action> {
        let mut actions = vec![
            Action::Inbox,
            Action::Attention,
            Action::NextUnseen,
            Action::PreviousAttention,
        ];
        if self.inbox.attention && self.inbox.attention_has_before {
            actions.push(Action::AttentionPagePrevious);
        }
        if self.inbox.attention && self.inbox.attention_has_after {
            actions.push(Action::AttentionPageNext);
        }
        actions
    }

    pub(crate) fn handle_inbox_key(&mut self, key: KeyEvent) -> Vec<Effect> {
        let confirming = self
            .inbox
            .confirm
            .filter(|(until, _, _)| Instant::now() < *until)
            .map(|(_, through, instance)| (through, instance));
        if key.code != KeyCode::Char('A') && self.inbox.confirm.take().is_some() {
            self.toast = None;
            self.dirty = true;
        }
        let page = self.inbox.page.max(1) as isize;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.inbox.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.inbox.move_selection(1),
            KeyCode::PageUp => self.inbox.move_selection(-page),
            KeyCode::PageDown => self.inbox.move_selection(page),
            KeyCode::Home => self.inbox.select_position(0),
            KeyCode::End => self
                .inbox
                .select_position(self.inbox.view.events.len().saturating_sub(1)),
            KeyCode::Enter | KeyCode::Char('g') => {
                return self
                    .inbox
                    .selected_focus_target()
                    .map(|target| Effect::InboxFocus { target })
                    .into_iter()
                    .collect();
            }
            KeyCode::Char('y') => {
                return self
                    .inbox
                    .selected_focus_target()
                    .map(|target| Effect::InboxAnswer { target })
                    .into_iter()
                    .collect();
            }
            KeyCode::Char('a') => {
                return self
                    .inbox
                    .selected_item()
                    .filter(|event| !event.read)
                    .and_then(|_| self.inbox.selected_target())
                    .map(|target| Effect::InboxRead { target })
                    .into_iter()
                    .collect();
            }
            KeyCode::Char('A') => {
                if self.inbox.attention_loading {
                    return Vec::new();
                }
                // The fence is what the first press saw; events that arrive
                // before the second stay unread.
                if let Some((through, instance)) = confirming {
                    self.inbox.confirm = None;
                    self.toast = None;
                    self.dirty = true;
                    return vec![Effect::InboxReadAll { through, instance }];
                }
                let Some(through) = self.inbox.newest_seq() else {
                    return Vec::new();
                };
                let Some(instance) = self.inbox.view.instance else {
                    return Vec::new();
                };
                self.inbox.confirm = Some((Instant::now() + CONFIRM, through, instance));
                self.toast = Some(self.inbox.read_all_question(self.language));
            }
            KeyCode::Char('o') => {
                self.inbox.attention = false;
                self.inbox.attention_loading = false;
                self.inbox.attention_busy = false;
                self.inbox.all = !self.inbox.all;
                self.inbox.selected = None;
                self.inbox.request_refresh();
            }
            KeyCode::Char('u') => return self.next_unseen(),
            KeyCode::Char('U') => return self.previous_attention(),
            KeyCode::Char('[') if self.inbox.attention => return self.attention_page(true),
            KeyCode::Char(']') if self.inbox.attention => return self.attention_page(false),
            KeyCode::Char('i') | KeyCode::Esc => self.toggle_inbox(),
            KeyCode::Char('?') => {
                self.overlay = Some(Overlay::Help);
                self.help_scroll = 0;
            }
            KeyCode::Char('q') => return vec![Effect::Quit],
            KeyCode::Char('l') => return self.change_language(),
            KeyCode::Char('t') => return self.change_theme(),
            // Agent actions would act on a selection this view hides.
            _ => return Vec::new(),
        }
        self.dirty = true;
        Vec::new()
    }

    /// Clicking an event selects it; clicking it again focuses its pane.
    /// The mouse wheel moves the inbox selection.
    pub(crate) fn scroll_inbox(&mut self, delta: isize) {
        self.inbox.move_selection(delta);
        self.dirty = true;
    }

    pub(crate) fn click_inbox_row(
        &mut self,
        selection: InboxSelection,
        repeat: bool,
    ) -> Vec<Effect> {
        self.dirty = true;
        if !self.inbox.selection_is_current(&selection) {
            return Vec::new();
        }
        if repeat
            && self.inbox.selected.as_ref() == Some(&selection)
            && self.inbox.route_matches(&selection)
        {
            return vec![Effect::InboxFocus { target: selection }];
        }
        self.inbox.selected = Some(selection);
        Vec::new()
    }

    pub(super) fn draw_inbox(&mut self, frame: &mut Frame, area: Rect, palette: Palette) {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.canvas)),
            area,
        );
        let narrow = area.width < 60;
        let inner = inset_x(area, u16::from(!narrow));
        if inner.height == 0 {
            return;
        }
        let scope = if self.inbox.attention {
            let label = word(self.language, "Needs attention", "주의 필요");
            let shown = self.inbox.view.events.len();
            let total = self.inbox.view.attention_total.max(0);
            if self.inbox.attention_busy || self.inbox.attention_loading {
                format!(
                    "{label} {shown}/{total} · {}",
                    word(self.language, "loading", "불러오는 중")
                )
            } else {
                format!("{label} {shown}/{total}")
            }
        } else {
            word(
                self.language,
                if self.inbox.all {
                    "Recent events on this server"
                } else {
                    "Unseen events on this server"
                },
                if self.inbox.all {
                    "이 서버의 최근 사건"
                } else {
                    "이 서버의 안 읽은 사건"
                },
            )
            .to_owned()
        };
        let muted_style = palette.muted_style();
        let scope_width = cell_width(&scope);
        let rule_len = (inner.width as usize).saturating_sub(scope_width + 1);
        let mut header_spans = vec![Span::styled(
            scope,
            muted_style.add_modifier(Modifier::BOLD),
        )];
        if rule_len >= 3 {
            header_spans.push(Span::raw(" "));
            header_spans.push(Span::styled(
                "─".repeat(rule_len),
                Style::default().fg(palette.track),
            ));
        }
        frame.render_widget(
            Paragraph::new(clip_line(header_spans, inner.width as usize)),
            Rect::new(inner.x, inner.y, inner.width, 1),
        );
        if self.inbox.attention && inner.width >= 4 {
            for (enabled, x, label, action) in [
                (
                    self.inbox.attention_has_before,
                    inner.right().saturating_sub(4),
                    "[",
                    Action::AttentionPagePrevious,
                ),
                (
                    self.inbox.attention_has_after,
                    inner.right().saturating_sub(2),
                    "]",
                    Action::AttentionPageNext,
                ),
            ] {
                if enabled && !self.inbox.attention_loading {
                    let rect = Rect::new(x, inner.y, 1, 1);
                    frame.render_widget(
                        Paragraph::new(label).style(Style::default().fg(palette.accent)),
                        rect,
                    );
                    self.hits.push(HitRegion {
                        rect,
                        target: HitTarget::Action(action),
                        z: 1,
                    });
                }
            }
        }
        let list = Rect::new(
            inner.x,
            inner.y + 1,
            inner.width,
            inner.height.saturating_sub(1),
        );
        let message = if self.inbox.mismatch {
            Some(word(
                self.language,
                "This window uses another state directory than the server; run it with the server's XDG_STATE_HOME and HOME.",
                "이 창은 서버와 다른 state 위치를 씁니다. 서버의 XDG_STATE_HOME과 HOME으로 여세요.",
            ))
        } else if !self.inbox.view.enabled {
            Some(word(
                self.language,
                "The inbox is off. Turn it on with: masil-agent agent inbox enable",
                "인박스가 꺼져 있습니다. 켜기: masil-agent agent inbox enable",
            ))
        } else if self.inbox.attention_loading {
            Some(word(
                self.language,
                "Loading attention page…",
                "주의 목록을 불러오는 중…",
            ))
        } else if self.inbox.view.events.is_empty() {
            Some(word(
                self.language,
                if self.inbox.attention && self.inbox.view.attention_total > 0 {
                    "This page is empty. Use [ or ] to reach remaining attention."
                } else if self.inbox.attention {
                    "Nothing needs attention."
                } else {
                    "Nothing to see."
                },
                if self.inbox.attention && self.inbox.view.attention_total > 0 {
                    "이 페이지는 비었습니다. [ 또는 ]로 남은 주의 항목을 보세요."
                } else if self.inbox.attention {
                    "주의가 필요한 항목이 없습니다."
                } else {
                    "볼 사건이 없습니다."
                },
            ))
        } else {
            None
        };
        if let Some(message) = message {
            // Wrapped: on a narrow screen the command is on the next lines,
            // not cut off.
            frame.render_widget(
                Paragraph::new(Span::styled(
                    message.to_owned(),
                    Style::default().fg(palette.text),
                ))
                .wrap(ratatui::widgets::Wrap { trim: true }),
                list,
            );
            return;
        }
        let row_height: u16 = if narrow { 2 } else { 1 };
        let mut hits = Vec::new();
        let page = (list.height / row_height).max(1) as usize;
        self.inbox.page = page;
        let total = self.inbox.view.events.len();
        let has_scroll = total > page && list.width > 4;
        let content_width = list.width.saturating_sub(u16::from(has_scroll));
        let selected = self.inbox.selected_index().unwrap_or(0);
        if selected < self.inbox.scroll {
            self.inbox.scroll = selected;
        } else if selected >= self.inbox.scroll + page {
            self.inbox.scroll = selected + 1 - page;
        }
        self.inbox.scroll = self.inbox.scroll.min(total.saturating_sub(page));
        let names = &self.inbox.names;
        let language = self.language;
        let hover_selection = match &self.hover {
            Some(HitTarget::InboxRow(selection)) => Some(selection),
            _ => None,
        };
        for (offset, event) in self
            .inbox
            .view
            .events
            .iter()
            .skip(self.inbox.scroll)
            .take(page)
            .enumerate()
        {
            let y = list.y + offset as u16 * row_height;
            let rect = Rect::new(list.x, y, content_width, row_height);
            let selection = self.inbox.selection_for(event);
            let is_selected = selection.as_ref() == self.inbox.selected.as_ref();
            let is_hovered = selection.as_ref().is_some_and(|selection| {
                hover_selection.is_some_and(|hovered| hovered == selection)
            });
            let raised = is_selected || is_hovered;
            let base = if raised {
                Style::default().bg(palette.raised_fill()).fg(palette.text)
            } else {
                Style::default().fg(palette.text)
            };
            let dim = event.read || event.resolution.is_some();
            let row_muted = if raised {
                muted_style.bg(palette.raised_fill())
            } else {
                muted_style
            };
            let text_style = if dim {
                row_muted
            } else if is_selected {
                base.add_modifier(Modifier::BOLD)
            } else {
                base
            };
            let cue = if is_selected {
                Span::styled(
                    "›",
                    Style::default()
                        .fg(palette.accent)
                        .add_modifier(Modifier::BOLD),
                )
            } else if is_hovered {
                Span::styled("·", Style::default().fg(palette.accent))
            } else {
                Span::raw(" ")
            };
            let needs_attention = if self.inbox.attention {
                event.resolution.is_none()
            } else {
                waiting(event)
            };
            let mark = if needs_attention { "● " } else { "  " };
            let time = local_stamp(event.observed_ms);
            let kind = kind_label(language, &event.kind);
            let agent = names
                .iter()
                .find(|(pane, run, _)| *pane == event.pane && *run == event.run)
                .map_or(event.pane.as_str(), |(_, _, name)| name.as_str())
                .to_owned();
            let mut detail = summary_text(event);
            if let Some(resolution) = &event.resolution {
                let label = resolution_label(language, resolution);
                detail = if detail.is_empty() {
                    format!("({label})")
                } else {
                    format!("{detail} ({label})")
                };
            }
            let kind_style = if dim {
                text_style
            } else {
                text_style.fg(palette.warning).add_modifier(Modifier::BOLD)
            };
            let lines = if narrow {
                vec![
                    clip_line(
                        vec![
                            cue,
                            Span::styled(mark.to_owned(), kind_style),
                            Span::styled(format!("{kind}  "), kind_style),
                            Span::styled(agent, text_style),
                        ],
                        rect.width as usize,
                    ),
                    clip_line(
                        vec![Span::styled(
                            format!("   {}  {detail}", event.source),
                            row_muted,
                        )],
                        rect.width as usize,
                    ),
                ]
            } else {
                let kind_width = 16.min(rect.width as usize);
                vec![clip_line(
                    vec![
                        cue,
                        Span::styled(mark.to_owned(), kind_style),
                        Span::styled(format!("{time}  "), row_muted),
                        Span::styled(pad(kind, kind_width), kind_style),
                        Span::styled(format!(" {} ", pad(&agent, 16)), text_style),
                        Span::styled(format!("{} ", pad(&event.source, 14)), row_muted),
                        Span::styled(detail, text_style),
                    ],
                    rect.width as usize,
                )]
            };
            frame.render_widget(Paragraph::new(lines).style(base), rect);
            if raised {
                palette.raise(frame, rect);
            }
            if let Some(selection) = selection {
                hits.push(HitRegion {
                    rect,
                    target: HitTarget::InboxRow(selection),
                    z: 0,
                });
            }
        }
        self.hits.extend(hits);
        if has_scroll {
            self.draw_scrollbar(
                frame,
                Rect::new(list.right() - 1, list.y, 1, list.height),
                self.inbox.scroll,
                page,
                total,
                HitTarget::InboxTrack,
                HitTarget::InboxThumb,
                palette,
                2,
            );
        }
    }

    /// The key line for the inbox view.
    pub(crate) fn inbox_hint(&self) -> &'static str {
        if self.inbox.attention {
            word(
                self.language,
                "Enter/g focus · y answer · a read · [/] page · u/U next/previous · o unread/recent · i close",
                "Enter/g 이동 · y 응답 · a 읽음 · [/] 페이지 · u/U 다음/이전 · o 안 읽음/최근 · i 닫기",
            )
        } else {
            word(
                self.language,
                "Enter/g focus · y answer · a read · A all read · o all/unseen · u next attention · U previous · i close",
                "Enter/g 이동 · y 응답 · a 읽음 · A 모두 읽음 · o 전체/안 읽음 · u 다음 주의 · U 이전 · i 닫기",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, seq: i64, run: &str, kind: &str) -> InboxItem {
        InboxItem {
            id,
            seq,
            source: "screen".into(),
            pane: "%1".into(),
            run: run.into(),
            revision: Some(seq),
            kind: kind.into(),
            summary: None,
            observed_ms: 1_000,
            read: false,
            resolution: None,
        }
    }

    fn view(events: Vec<InboxItem>) -> InboxView {
        InboxView {
            enabled: true,
            instance: Some(1),
            unseen: events.len() as i64,
            attention_total: events.len() as i64,
            events,
        }
    }

    fn selection(event: &InboxItem, instance: i64) -> InboxSelection {
        InboxSelection {
            target: event.target(instance),
            endpoint_key: None,
        }
    }

    #[test]
    fn leaving_a_loading_attention_page_accepts_ordinary_rows_and_drops_the_old_serial() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.open = true;
        app.inbox.attention = true;
        app.inbox.begin_attention_page();
        let old_request = app.inbox.request_serial;
        app.handle_inbox_key(KeyEvent::new(
            KeyCode::Char('o'),
            crossterm::event::KeyModifiers::NONE,
        ));
        assert!(!app.inbox.attention_loading);
        assert!(!app.inbox.attention);
        assert_ne!(app.inbox.request_serial, old_request);
        app.inbox.apply(view(vec![item(2, 20, "recent", "error")]));
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 2);
    }

    #[test]
    fn entering_an_attention_page_cannot_act_on_the_previous_mode_rows() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.apply(view(vec![item(2, 20, "old", "error")]));
        app.inbox.attention = true;
        app.inbox.begin_attention_page();
        assert!(app.inbox.view.events.is_empty());
        assert!(app.inbox.selected_target().is_none());
        assert!(
            app.handle_inbox_key(KeyEvent::new(
                KeyCode::Char('a'),
                crossterm::event::KeyModifiers::NONE
            ))
            .is_empty()
        );
        app.inbox.apply_attention(AttentionPage {
            enabled: true,
            instance: Some(1),
            total: 1,
            events: vec![item(1, 10, "new", "blocked")],
            ..AttentionPage::default()
        });
        assert!(!app.inbox.attention_loading);
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 1);
    }

    #[test]
    fn attention_read_all_uses_the_captured_snapshot_instead_of_only_the_first_page() {
        let mut state = InboxState::default();
        state.apply(view(vec![item(1, 10, "r", "blocked")]));
        state.attention = true;
        state.attention_ceiling = 106;
        assert_eq!(state.newest_seq(), Some(106));
        assert!(
            state
                .read_all_question(Language::English)
                .contains("snapshot")
        );
    }

    #[test]
    fn the_same_inbox_changes_nothing_and_selection_follows_the_event() {
        let mut state = InboxState::default();
        assert!(state.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked")
        ])));
        state.selected = Some(selection(&item(2, 11, "r", "blocked"), 1));
        assert!(!state.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked")
        ])));
        // Event 1 resolved and left: the selection stays on event 2.
        assert!(state.apply(view(vec![
            item(2, 11, "r", "blocked"),
            item(3, 12, "r", "blocked")
        ])));
        assert_eq!(state.selected_target().unwrap().target.id, 2);
        // Event 2 left: its exact incident remains selected but unavailable.
        assert!(state.apply(view(vec![item(3, 12, "r", "blocked")])));
        assert_eq!(state.selected.as_ref().unwrap().target.id, 2);
        assert!(state.selected_target().is_none());
    }

    #[test]
    fn run_reads_cover_only_what_was_shown() {
        let mut state = InboxState::default();
        let mut operation = item(4, 14, "r", "operation_unknown");
        operation.source = "operation".into();
        state.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "other", "blocked"),
            operation,
        ]));
        assert_eq!(state.newest_seq_of("r"), Some(14));
        assert_eq!(state.newest_seq(), Some(14));
        state.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(5, 15, "r", "approval_requested"),
        ]));
        assert_eq!(state.selected_target().unwrap().target.id, 1);
    }

    #[test]
    fn mark_all_read_says_how_many_unlisted_events_it_covers() {
        let mut state = InboxState::default();
        state.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked"),
        ]));
        // Every unseen event is listed: the plain question.
        assert_eq!(
            state.read_all_question(Language::English),
            "Press A again to mark every listed event read"
        );
        // 130 unseen in the store, two of them listed.
        let mut more = view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked"),
        ]);
        more.unseen = 130;
        state.apply(more);
        let english = state.read_all_question(Language::English);
        assert!(
            english.contains("all 130 unseen") && english.contains("128 not listed"),
            "{english}"
        );
        let korean = state.read_all_question(Language::Korean);
        assert!(
            korean.contains("130개") && korean.contains("128개"),
            "{korean}"
        );
    }

    #[test]
    fn keys_in_the_inbox_act_on_events_and_ignore_agent_actions() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked"),
        ]));
        app.toggle_inbox();
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 1);
        app.handle_inbox_key(key(KeyCode::Down));
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 2);
        assert!(matches!(
            app.handle_inbox_key(key(KeyCode::Char('a'))).as_slice(),
            [Effect::InboxRead { target }] if target.target.id == 2 && target.target.seq == 11
        ));
        assert!(matches!(
            app.handle_inbox_key(key(KeyCode::Enter)).as_slice(),
            [Effect::InboxFocus { target }] if target.target.pane == "%1" && target.target.run == "r"
        ));
        // A once asks, twice confirms, with the fence of the first press.
        assert!(app.handle_inbox_key(key(KeyCode::Char('A'))).is_empty());
        app.inbox.apply(view(vec![
            item(1, 10, "r", "blocked"),
            item(2, 11, "r", "blocked"),
            item(3, 12, "r", "blocked"),
        ]));
        assert!(matches!(
            app.handle_inbox_key(key(KeyCode::Char('A'))).as_slice(),
            [Effect::InboxReadAll {
                through: 11,
                instance: 1
            }]
        ));
        assert!(app.handle_inbox_key(key(KeyCode::Char('X'))).is_empty());
        assert!(app.handle_inbox_key(key(KeyCode::Char('p'))).is_empty());
        app.handle_inbox_key(key(KeyCode::Esc));
        assert!(!app.inbox.open);
    }

    #[test]
    fn inbox_renders_scrollbar_on_overflow_and_raises_selected_row_in_terminal_theme() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new(
            false,
            Language::English,
            super::super::model::Theme::Terminal,
        );
        app.managed = true;
        let events = (1..=12)
            .map(|id| item(id, id, &format!("r{id}"), "blocked"))
            .collect();
        app.inbox.apply(view(events));
        app.toggle_inbox();
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(
            app.hits
                .iter()
                .any(|hit| hit.target == HitTarget::InboxTrack),
            "expected scrollbar track when inbox overflows"
        );
        assert!(
            app.hits
                .iter()
                .any(|hit| hit.target == HitTarget::InboxThumb),
            "expected scrollbar thumb when inbox overflows"
        );
        let buffer = terminal.backend().buffer();
        let selected_row = app
            .hits
            .iter()
            .find(|hit| {
                matches!(&hit.target, HitTarget::InboxRow(selection)
                if selection.target.id == 1 && selection.target.seq == 1)
            })
            .expect("selected row hit")
            .rect;
        assert!(
            buffer[(selected_row.x, selected_row.y)]
                .modifier
                .contains(Modifier::REVERSED),
            "expected REVERSED highlight for selected inbox row under Theme::Terminal"
        );
    }

    #[test]
    fn rearmed_or_replaced_storage_incident_never_replaces_selection() {
        let mut state = InboxState::default();
        state.apply(view(vec![item(1, 10, "r", "blocked")]));
        assert_eq!(state.selected_target().unwrap().target.seq, 10);

        state.apply(view(vec![item(1, 11, "r", "blocked")]));
        assert_eq!(state.selected.as_ref().unwrap().target.seq, 10);
        assert!(state.selected_target().is_none());

        let mut replaced = view(vec![item(1, 10, "r", "blocked")]);
        replaced.instance = Some(2);
        state.apply(replaced);
        assert_eq!(state.selected.as_ref().unwrap().target.instance, 1);
        assert!(state.selected_target().is_none());
    }

    #[test]
    fn remote_selection_keeps_the_presented_route_key() {
        let mut state = InboxState::default();
        let mut remote = item(1, 10, "run", "blocked");
        remote.pane = "edge::%3".into();
        state.set_routes(vec![(
            "edge::%3".into(),
            "run".into(),
            "fingerprint-one".into(),
        )]);
        state.apply(view(vec![remote]));
        assert_eq!(
            state.selected_target().unwrap().endpoint_key.as_deref(),
            Some("fingerprint-one")
        );

        state.set_routes(vec![(
            "edge::%3".into(),
            "run".into(),
            "fingerprint-two".into(),
        )]);
        assert_eq!(
            state.selected.as_ref().unwrap().endpoint_key.as_deref(),
            Some("fingerprint-one")
        );
        assert!(state.selected_target().is_some());
        assert!(state.selected_focus_target().is_none());
    }

    #[test]
    fn offline_remote_rows_remain_readable_and_do_not_trap_navigation() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        let mut remote = item(1, 10, "run", "error");
        remote.pane = "edge::%3".into();
        app.inbox
            .apply(view(vec![remote, item(2, 11, "local", "error")]));
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 1);
        assert!(app.inbox.selected_focus_target().is_none());
        assert!(
            matches!(app.handle_inbox_key(KeyEvent::new(KeyCode::Char('a'), crossterm::event::KeyModifiers::NONE)).as_slice(), [Effect::InboxRead { target }] if target.target.id == 1)
        );
        app.scroll_inbox(1);
        assert_eq!(app.inbox.selected_target().unwrap().target.id, 2);
        assert!(app.inbox.selected_focus_target().is_some());
    }

    #[test]
    fn incoming_items_do_not_move_an_existing_exact_selection() {
        let mut state = InboxState::default();
        state.apply(view(vec![item(2, 20, "r", "error")]));
        let selected = state.selected.clone();
        state.apply(view(vec![
            item(3, 21, "r", "approval_requested"),
            item(2, 20, "r", "error"),
        ]));
        assert_eq!(state.selected, selected);
        assert_eq!(state.selected_target().unwrap().target.seq, 20);
    }

    #[test]
    fn stale_mouse_hit_is_refused_without_retargeting() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.apply(view(vec![item(1, 11, "r", "blocked")]));
        let current = app.inbox.selected.clone();
        let stale = selection(&item(1, 10, "r", "blocked"), 1);
        assert!(app.click_inbox_row(stale, true).is_empty());
        assert_eq!(app.inbox.selected, current);
    }

    #[test]
    fn read_request_remains_in_attention_count_and_renders_as_waiting() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut request = item(1, 10, "r", "approval_requested");
        request.read = true;
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.open = true;
        app.inbox.apply_attention(AttentionPage {
            enabled: true,
            instance: Some(1),
            ceiling: 10,
            unseen: 0,
            total: 1,
            events: vec![request],
            has_before: false,
            has_after: false,
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..12)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Needs attention 1/1"), "{text}");
        assert!(text.contains('●'), "{text}");
        assert_eq!(app.inbox.view.attention_total, 1);
    }

    #[test]
    fn attention_paging_keys_and_mouse_actions_share_effects() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.open = true;
        app.inbox.attention = true;
        app.inbox.attention_has_before = true;
        app.inbox.attention_has_after = true;
        app.inbox.apply(view(vec![item(1, 10, "r", "error")]));

        let by_key = app.handle_inbox_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::NONE));
        assert_eq!(by_key, vec![Effect::AttentionPage { backward: false }]);
        app.inbox.attention_busy = false;
        let by_action = app
            .effect_for(Action::AttentionPageNext)
            .into_iter()
            .collect::<Vec<_>>();
        assert_eq!(by_action, by_key);

        app.inbox.attention_busy = false;
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(
            app.hits
                .iter()
                .any(|hit| { hit.target == HitTarget::Action(Action::AttentionPagePrevious) })
        );
        assert!(
            app.hits
                .iter()
                .any(|hit| { hit.target == HitTarget::Action(Action::AttentionPageNext) })
        );
    }

    #[test]
    fn busy_attention_navigation_does_not_queue_another_effect() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.view.enabled = true;
        app.inbox.view.attention_total = 1;
        app.inbox.attention_busy = true;
        assert!(app.next_unseen().is_empty());
        assert_eq!(
            app.toast.as_deref(),
            Some("Attention navigation is already running")
        );
    }

    #[test]
    fn store_replacement_cannot_confirm_an_old_read_all_fence() {
        use crossterm::event::{KeyEvent, KeyModifiers};
        let key = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::NONE);
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.managed = true;
        app.inbox.apply(view(vec![item(1, 10, "r", "error")]));
        assert!(app.handle_inbox_key(key).is_empty());
        assert!(matches!(app.inbox.confirm, Some((_, 10, 1))));

        let mut replacement = view(vec![item(1, 10, "r", "error")]);
        replacement.instance = Some(2);
        app.inbox.apply(replacement);
        assert!(app.inbox.confirm.is_none());

        assert!(app.handle_inbox_key(key).is_empty());
        assert!(matches!(app.inbox.confirm, Some((_, 10, 2))));
    }
}
