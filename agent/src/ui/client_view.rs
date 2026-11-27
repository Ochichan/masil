//! Per-profile desk presentation with revision-fenced writes. An unavailable
//! profile keeps memory only; corrupt stored state is never replaced by defaults.
use super::model::{App, Filter, Language};
use crate::managed::{
    Manager,
    desk_state::{Density, DeskFilter, DeskState},
};
use crossterm::event::{Event, KeyEventKind, MouseEventKind};
use futures_util::FutureExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const SETTLE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(10);
const MAX_SELECTED: usize = 256;
const MAX_SCROLL: usize = 100_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct UiState {
    filter: Filter,
    selected: Option<String>,
    scroll: usize,
    scroll_anchor: Option<String>,
    density: Density,
}

impl UiState {
    fn from_stored(state: &DeskState) -> Self {
        Self {
            filter: match state.filter {
                DeskFilter::All => Filter::All,
                DeskFilter::Attention => Filter::Attention,
                DeskFilter::Working => Filter::Working,
                DeskFilter::Unavailable => Filter::Unavailable,
            },
            selected: state.selected.clone(),
            scroll: state.scroll,
            scroll_anchor: state.scroll_anchor.clone(),
            density: state.density,
        }
    }

    fn persisted(&self, revision: u64) -> DeskState {
        DeskState {
            version: 1,
            revision,
            filter: match self.filter {
                Filter::All => DeskFilter::All,
                Filter::Attention => DeskFilter::Attention,
                Filter::Working => DeskFilter::Working,
                Filter::Unavailable => DeskFilter::Unavailable,
            },
            selected: self.selected.clone(),
            scroll: self.scroll,
            scroll_anchor: self.scroll_anchor.clone(),
            density: self.density,
        }
    }

    fn of(app: &App) -> Self {
        Self {
            filter: app.filter,
            selected: app
                .selected_id
                .clone()
                .or_else(|| app.latent_selected_id.clone())
                .filter(|id| valid_selection(id)),
            scroll: app.list_scroll.min(MAX_SCROLL),
            scroll_anchor: app
                .visual_rows()
                .get(app.list_scroll)
                .map(|row| app.list_row_key(row)),
            density: app.density,
        }
    }
}

fn valid_selection(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_SELECTED && !id.chars().any(char::is_control)
}

fn text(language: Language, english: &str, korean: &str) -> String {
    match language {
        Language::English => english,
        Language::Korean => korean,
    }
    .to_owned()
}

#[derive(Debug)]
enum WriteOutcome {
    Saved(u64),
    Conflict(Result<DeskState, String>),
    Corrupt(String),
}

fn write_state(
    socket: &Path,
    profile: &str,
    revision: u64,
    state: &UiState,
) -> Result<WriteOutcome, String> {
    let next = revision.checked_add(1).ok_or("desk revision overflow")?;
    match crate::managed::save_desk_state(socket, profile, revision, &state.persisted(next)) {
        Ok(()) => Ok(WriteOutcome::Saved(next)),
        Err(error) if error.starts_with("revision_mismatch:") => Ok(WriteOutcome::Conflict(
            crate::managed::load_desk_state(socket, profile),
        )),
        Err(error)
            if error.starts_with("desk_state_corrupt:")
                || error.starts_with("invalid client UI state:") =>
        {
            Ok(WriteOutcome::Corrupt(error))
        }
        Err(error) => Err(error),
    }
}

pub(super) struct ClientView {
    socket: PathBuf,
    profile: Option<String>,
    stored: UiState,
    revision: u64,
    restore: Option<UiState>,
    restored: Option<UiState>,
    notice: Option<String>,
    seen: UiState,
    touched: bool,
    changed_at: Option<Instant>,
    writing: Option<(UiState, JoinHandle<Result<WriteOutcome, String>>)>,
    retry_at: Option<Instant>,
    warned: bool,
    write_disabled: Option<String>,
    conflict_blocked: bool,
    needs_reload: bool,
    reloading: Option<JoinHandle<Result<DeskState, String>>>,
    last_error: Option<String>,
}

impl ClientView {
    /// Bound once; sibling features must not discover another client later.
    pub(super) fn persistence_profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    pub(super) async fn open(
        manager: &Manager,
        language: Language,
        compact: bool,
    ) -> (Self, Option<String>, Option<String>) {
        let mut state = Self {
            socket: manager.native.socket.clone(),
            profile: None,
            stored: UiState::default(),
            revision: 0,
            restore: None,
            restored: None,
            notice: None,
            seen: UiState::default(),
            touched: false,
            changed_at: None,
            writing: None,
            retry_at: None,
            warned: false,
            write_disabled: None,
            conflict_blocked: false,
            needs_reload: false,
            reloading: None,
            last_error: None,
        };
        if compact {
            return (state, None, None);
        }
        let client = match manager.client_view().await {
            Ok(client) => client,
            Err(error) => {
                let notice = if error.contains("several clients") {
                    text(
                        language,
                        "Several clients are attached; this desk does not keep its view",
                        "client가 여럿이라 보기를 저장하지 않습니다",
                    )
                } else if error.starts_with("client_ambiguous") {
                    text(
                        language,
                        "No attached client; this desk does not keep its view",
                        "붙은 client가 없어 보기를 저장하지 않습니다",
                    )
                } else {
                    let error = crate::managed::failure::human(&error);
                    text(
                        language,
                        &format!("The desk view is not kept: {error}"),
                        &format!("보기를 저장하지 않습니다: {error}"),
                    )
                };
                state.notice = Some(notice.clone());
                return (state, None, Some(notice));
            }
        };
        let Some(profile) = client.profile.clone() else {
            let notice = text(
                language,
                "This terminal gives no stable identity; set MASIL_CLIENT_KEY to keep the desk view",
                "터미널을 구별할 수 없어 보기를 저장하지 않습니다 (MASIL_CLIENT_KEY)",
            );
            state.notice = Some(notice.clone());
            return (state, None, Some(notice));
        };
        let (view, mut notice) = match client.check() {
            Ok(()) => (client.view_text().map(str::to_owned), None),
            Err(_) => (
                None,
                Some(text(
                    language,
                    "This client's saved view is damaged; showing the server view (agent view clear --client-view)",
                    "이 client의 저장 보기가 손상되어 서버 보기를 보여 줍니다 (agent view clear --client-view)",
                )),
            ),
        };
        state.profile = Some(profile);
        match client
            .ui()
            .map(DeskState::parse_ui)
            .unwrap_or_else(|| Ok(DeskState::default()))
        {
            Ok(saved) => {
                state.revision = saved.revision;
                state.stored = UiState::from_stored(&saved);
                state.seen = state.stored.clone();
                state.restore = Some(state.stored.clone());
            }
            Err(error) => {
                state.write_disabled = Some(error);
                notice = Some(text(
                    language,
                    "Saved desk state is damaged; this desk will not replace it",
                    "저장된 화면 상태가 손상되어 덮어쓰지 않습니다",
                ));
            }
        }
        state.notice.clone_from(&notice);
        (state, view, notice)
    }

    pub(super) fn restore_filter(&self, app: &mut App) {
        if let Some(restore) = &self.restore {
            app.filter = restore.filter;
            app.density = restore.density;
            app.filter_focus = Filter::ALL
                .iter()
                .position(|filter| *filter == restore.filter)
                .unwrap_or_default();
        }
        self.update_status(app);
    }

    pub(super) fn input(&mut self, app: &App, event: &Event) {
        let by_user = match event {
            Event::Key(key) => key.kind != KeyEventKind::Release,
            Event::Paste(_) => true,
            Event::Mouse(mouse) => mouse.kind != MouseEventKind::Moved || app.drag.is_some(),
            _ => false,
        };
        if by_user {
            if !self.touched {
                self.seen = UiState::of(app);
            }
            self.touched = true;
            self.restore = None;
            self.restored = None;
        }
    }

    pub(super) fn restore_selection(
        &mut self,
        app: &mut App,
        listed: impl Fn(&str) -> bool,
        local_ready: bool,
        connecting: bool,
    ) {
        if !local_ready {
            return;
        }
        let Some(restore) = &self.restore else {
            return;
        };
        match restore.selected.as_deref() {
            Some(id) if listed(id) => app.restore_agent_selection(id),
            Some(id) if connecting && !id.starts_with("local::") => return,
            _ => {}
        }
        self.restored = self.restore.take();
    }

    /// Called after current observations AND groups have been projected. A
    /// missing anchor during incomplete discovery stays pending until input.
    pub(super) fn rows_shown(
        &mut self,
        app: &mut App,
        local_ready: bool,
        catalog_settled: bool,
        anchor_absence_confirmed: bool,
        connecting: bool,
    ) {
        if !local_ready {
            return;
        }
        if let Some(notice) = self.notice.take()
            && app.toast.is_none()
        {
            app.notify(notice);
        }
        if !catalog_settled {
            return;
        }
        let Some(restored) = &self.restored else {
            return;
        };
        let scroll = match restored.scroll_anchor.as_deref() {
            Some(anchor) => {
                match app
                    .visual_rows()
                    .iter()
                    .position(|row| app.list_row_key(row) == anchor)
                {
                    Some(index) => index,
                    None if !anchor_absence_confirmed
                        || (connecting && anchor.starts_with("agent:")) =>
                    {
                        return;
                    }
                    None => restored.scroll,
                }
            }
            None => restored.scroll,
        };
        self.restored = None;
        app.restore_scroll(scroll);
        self.seen = UiState::of(app);
        self.touched = false;
        self.changed_at = None;
    }

    pub(super) fn pending_anchor(&self) -> Option<&str> {
        self.restored.as_ref()?.scroll_anchor.as_deref()
    }

    pub(super) fn tick(&mut self, app: &mut App, now: Instant) {
        self.note(&UiState::of(app), now);
        if self.profile.is_some() && self.restore.is_none() && self.restored.is_none() {
            if let Some((written, mut handle)) = self.writing.take() {
                if !handle.is_finished() {
                    self.writing = Some((written, handle));
                } else {
                    let completed = (&mut handle).now_or_never();
                    match completed {
                        Some(result) => {
                            if let Some(error) = self.complete(
                                written,
                                result
                                    .map_err(|error| error.to_string())
                                    .and_then(|result| result),
                                now,
                            ) {
                                if !self.warned {
                                    self.warned = true;
                                    app.notify(text(
                                        app.language,
                                        &format!("Could not keep the desk view: {error}"),
                                        &format!("보기를 저장하지 못했습니다: {error}"),
                                    ));
                                }
                            }
                        }
                        None => self.writing = Some((written, handle)),
                    }
                }
            }
            self.reload_if_due(now);
            if self.writing.is_none()
                && let Some(due) = self.due(UiState::of(app), now)
            {
                let socket = self.socket.clone();
                let profile = self.profile.clone().unwrap();
                let revision = self.revision;
                let saved = due.clone();
                self.writing = Some((
                    due,
                    tokio::task::spawn_blocking(move || {
                        write_state(&socket, &profile, revision, &saved)
                    }),
                ));
            }
        }
        self.update_status(app);
    }

    fn note(&mut self, current: &UiState, now: Instant) {
        if std::mem::take(&mut self.touched) && current != &self.seen {
            self.changed_at = Some(now);
            if self.conflict_blocked {
                self.conflict_blocked = false;
                self.last_error = None;
                self.retry_at = None;
                self.warned = false;
            }
        }
        self.seen = current.clone();
    }

    fn due(&mut self, current: UiState, now: Instant) -> Option<UiState> {
        if self.conflict_blocked || self.needs_reload || self.write_disabled.is_some() {
            return None;
        }
        let changed_at = self.changed_at?;
        if current == self.stored {
            self.changed_at = None;
            return None;
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        if current.filter != self.stored.filter
            || current.density != self.stored.density
            || now.duration_since(changed_at) >= SETTLE
        {
            self.changed_at = None;
            Some(current)
        } else {
            None
        }
    }

    fn complete(
        &mut self,
        written: UiState,
        result: Result<WriteOutcome, String>,
        now: Instant,
    ) -> Option<String> {
        match result {
            Ok(WriteOutcome::Saved(revision)) => {
                self.stored = written;
                self.revision = revision;
                self.last_error = None;
                self.retry_at = None;
                self.warned = false;
                None
            }
            Ok(WriteOutcome::Conflict(latest)) => {
                self.conflict_blocked = true;
                self.changed_at = None;
                let error = match latest {
                    Ok(latest) => {
                        self.revision = latest.revision;
                        // Only the comparison baseline changes. Never apply
                        // another desk's presentation to this live App.
                        self.stored = UiState::from_stored(&latest);
                        self.needs_reload = false;
                        "The view changed in another desk; change this view again to save"
                            .to_owned()
                    }
                    Err(error) => {
                        self.complete_reload(Err(error.clone()), now);
                        format!("The view changed and could not be reloaded: {error}")
                    }
                };
                self.last_error = Some(error.clone());
                Some(error)
            }
            Ok(WriteOutcome::Corrupt(error)) => {
                self.write_disabled = Some(error.clone());
                self.last_error = Some(error.clone());
                self.changed_at = None;
                Some(error)
            }
            Err(error) => {
                self.retry_at = Some(now + RETRY);
                self.changed_at = Some(now);
                self.last_error = Some(error.clone());
                Some(error)
            }
        }
    }

    fn complete_reload(&mut self, result: Result<DeskState, String>, now: Instant) {
        match result {
            Ok(latest) => {
                self.revision = latest.revision;
                self.stored = UiState::from_stored(&latest);
                self.needs_reload = false;
                self.retry_at = None;
                if !self.conflict_blocked {
                    self.last_error = None;
                    self.warned = false;
                }
            }
            Err(error) => {
                self.last_error = Some(error.clone());
                if error.starts_with("desk_state_corrupt:")
                    || error.starts_with("invalid client UI state:")
                {
                    self.write_disabled = Some(error);
                    self.needs_reload = false;
                } else {
                    self.needs_reload = true;
                    self.retry_at = Some(now + RETRY);
                }
            }
        }
    }

    /// Conflict recovery only reads. It cannot release the user-change barrier.
    fn reload_if_due(&mut self, now: Instant) {
        if let Some(mut handle) = self.reloading.take() {
            if handle.is_finished() {
                match (&mut handle).now_or_never() {
                    Some(result) => self.complete_reload(
                        result
                            .map_err(|error| error.to_string())
                            .and_then(|result| result),
                        now,
                    ),
                    None => self.reloading = Some(handle),
                }
            } else {
                self.reloading = Some(handle);
            }
        }
        if self.needs_reload
            && self.reloading.is_none()
            && self.write_disabled.is_none()
            && self.retry_at.is_none_or(|at| now >= at)
            && let Some(profile) = self.profile.clone()
        {
            let socket = self.socket.clone();
            self.reloading = Some(tokio::task::spawn_blocking(move || {
                crate::managed::load_desk_state(&socket, &profile)
            }));
        }
    }

    fn update_status(&self, app: &mut App) {
        let (status, warning) = if self.write_disabled.is_some() {
            (
                text(
                    app.language,
                    "View: saving unavailable",
                    "보기: 저장할 수 없음",
                ),
                true,
            )
        } else if self.conflict_blocked {
            (
                text(
                    app.language,
                    "View: changed in another desk",
                    "보기: 다른 창에서 변경됨",
                ),
                true,
            )
        } else if self.last_error.is_some() {
            (
                text(app.language, "View: save failed", "보기: 저장 실패"),
                true,
            )
        } else if let Some(profile) = &self.profile {
            if self.changed_at.is_some() || self.writing.is_some() {
                (
                    text(app.language, "View: unsaved changes", "보기: 저장 중"),
                    false,
                )
            } else {
                let short = &profile[..profile.len().min(8)];
                (
                    text(
                        app.language,
                        &format!("View: terminal {short}"),
                        &format!("보기: 터미널 {short}"),
                    ),
                    false,
                )
            }
        } else {
            (
                text(
                    app.language,
                    "View: this desk only",
                    "보기: 이 창에서만 유지",
                ),
                false,
            )
        };
        let status = Some((status, warning));
        if app.persistence_status != status {
            app.persistence_status = status;
            app.dirty = true;
        }
    }

    /// Quitting never clears the conflict barrier. An in-flight conflict must
    /// also be observed before considering one final write of a newer state.
    pub(super) async fn finish(&mut self, app: &App) -> Result<(), String> {
        self.finish_until(app, tokio::time::Instant::now() + Duration::from_secs(3))
            .await
    }

    async fn finish_until(
        &mut self,
        app: &App,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        let current = UiState::of(app);
        self.note(&current, Instant::now());
        if let Some((written, mut handle)) = self.writing.take() {
            let result = match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(result) => result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result),
                Err(_) => {
                    // A started blocking write cannot be cancelled. Report an
                    // unconfirmed outcome and never submit another write.
                    handle.abort();
                    return Err("Could not confirm the desk save before closing".into());
                }
            };
            self.complete(written, result, Instant::now());
        }
        let Some(profile) = self.profile.clone() else {
            return Ok(());
        };
        if self.conflict_blocked || self.needs_reload {
            return Err(self.last_error.clone().unwrap_or_else(|| {
                "Desk view changed elsewhere; local changes were not saved".into()
            }));
        }
        if let Some(error) = &self.write_disabled {
            return if self.changed_at.is_some() || self.last_error.is_some() {
                Err(error.clone())
            } else {
                Ok(())
            };
        }
        if self.restore.is_some()
            || self.restored.is_some()
            || self.changed_at.is_none()
            || current == self.stored
        {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Desk save deadline expired; local changes were not saved".into());
        }
        let socket = self.socket.clone();
        let revision = self.revision;
        let written = current.clone();
        let mut handle =
            tokio::task::spawn_blocking(move || write_state(&socket, &profile, revision, &current));
        let result = match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(result) => result
                .map_err(|error| error.to_string())
                .and_then(|result| result),
            Err(_) => {
                handle.abort();
                return Err("Could not confirm the desk save before closing".into());
            }
        };
        match self.complete(written, result, Instant::now()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_scroll_waits_for_populated_viewport_measurement() {
        let mut view = view();
        view.restored = Some(state(Filter::Attention, Some("second"), 0));
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        app.list_page = 1; // Empty frame before the first agent snapshot.
        app.list_scroll = 1;
        view.rows_shown(&mut app, true, true, true, false);
        assert_eq!(app.list_scroll, 0);
        assert_eq!(app.pending_scroll_restore, Some(0));
        assert!(!app.selection_needs_reveal);
    }

    fn state(filter: Filter, selected: Option<&str>, scroll: usize) -> UiState {
        UiState {
            filter,
            selected: selected.map(str::to_owned),
            scroll,
            scroll_anchor: None,
            density: Density::Auto,
        }
    }

    fn view() -> ClientView {
        ClientView {
            socket: PathBuf::new(),
            profile: Some("0123456789abcdef".into()),
            stored: UiState::default(),
            revision: 0,
            restore: None,
            restored: None,
            notice: None,
            seen: UiState::default(),
            touched: false,
            changed_at: None,
            writing: None,
            retry_at: None,
            warned: false,
            write_disabled: None,
            conflict_blocked: false,
            needs_reload: false,
            reloading: None,
            last_error: None,
        }
    }

    impl ClientView {
        /// A turn of the desk loop with no write in flight.
        fn turn(&mut self, current: UiState, now: Instant) -> Option<UiState> {
            self.note(&current, now);
            self.due(current, now)
        }
    }

    fn app() -> App {
        App::new(false, Language::English, super::super::model::Theme::Dark)
    }

    fn key(code: char) -> Event {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        Event::Key(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE))
    }

    #[test]
    fn visual_state_roundtrips_density_and_anchor_without_revision_affecting_equality() {
        let mut kept = state(Filter::Working, Some("%3"), 7);
        kept.density = Density::Comfortable;
        kept.scroll_anchor = Some("agent:%8".into());
        let encoded = serde_json::json!({"desk_state": kept.persisted(4).encode()}).to_string();
        let stored = DeskState::parse_ui(&encoded).unwrap();
        assert_eq!(stored.revision, 4);
        assert_eq!(UiState::from_stored(&stored), kept);
        assert!(DeskState::parse_ui("not json").is_err());
        assert!(
            DeskState::parse_ui(r#"{"filter":"later","selected":"a\nb","scroll":-1}"#).is_err()
        );
    }

    #[test]
    fn a_filter_is_written_at_once_and_a_selection_once_it_settles() {
        let mut view = view();
        let start = Instant::now();
        assert_eq!(view.turn(UiState::default(), start), None);
        let filtered = state(Filter::Attention, None, 0);
        view.touched = true;
        assert_eq!(view.turn(filtered.clone(), start), Some(filtered.clone()));
        view.stored = filtered;
        let selected = state(Filter::Attention, Some("%1"), 0);
        view.touched = true;
        assert_eq!(view.turn(selected.clone(), start), None);
        assert_eq!(view.turn(selected.clone(), start + SETTLE / 2), None);
        // Another move restarts the wait.
        let moved = state(Filter::Attention, Some("%2"), 1);
        view.touched = true;
        assert_eq!(view.turn(moved.clone(), start + SETTLE / 2), None);
        assert_eq!(view.turn(moved.clone(), start + SETTLE), None);
        assert_eq!(
            view.turn(moved.clone(), start + SETTLE / 2 + SETTLE),
            Some(moved.clone())
        );
        view.stored = moved.clone();
        assert_eq!(view.turn(moved, start + SETTLE * 4), None);
    }

    #[test]
    fn a_state_the_user_did_not_make_is_not_written() {
        let mut view = view();
        let start = Instant::now();
        view.stored = state(Filter::All, Some("%9"), 4);
        // After the restore the stored agent is gone and the desk chose %1.
        let chosen = state(Filter::All, Some("%1"), 0);
        view.seen = chosen.clone();
        assert_eq!(view.turn(chosen.clone(), start + SETTLE * 10), None);
        // The desk moves on its own (the selected agent exited, the list
        // grew): not written.
        let by_desk = state(Filter::All, Some("%3"), 2);
        assert_eq!(view.turn(by_desk.clone(), start), None);
        assert_eq!(view.turn(by_desk, start + SETTLE * 10), None);
        // A move by the user is written once it settles.
        let moved = state(Filter::All, Some("%2"), 0);
        view.touched = true;
        assert_eq!(view.turn(moved.clone(), start), None);
        assert_eq!(
            view.turn(moved.clone(), start + SETTLE),
            Some(moved.clone())
        );
        // Once it is written, a later move by the desk is not.
        view.stored = moved;
        let later = state(Filter::All, Some("%4"), 0);
        assert_eq!(view.turn(later.clone(), start + SETTLE * 3), None);
        assert_eq!(view.turn(later, start + SETTLE * 9), None);
    }

    #[test]
    fn input_drops_a_restore_that_still_waits() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent};
        let app = app();
        let mut view = view();
        view.restore = Some(state(Filter::All, Some("ep::delta"), 3));
        let mouse = |kind| {
            Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        };
        view.input(&app, &mouse(MouseEventKind::Moved));
        assert!(view.restore.is_some() && !view.touched);
        view.input(&app, &key('j'));
        assert!(view.restore.is_none() && view.touched);
        // The release of a click is input: the desk acts on it.
        view.touched = false;
        view.input(&app, &mouse(MouseEventKind::Up(MouseButton::Left)));
        assert!(view.touched);
    }

    #[test]
    fn what_the_desk_chose_while_a_restore_waited_is_not_written() {
        let mut app = app();
        let mut view = view();
        let saved = state(Filter::All, Some("ep::delta"), 5);
        view.stored = saved.clone();
        view.seen = saved.clone();
        view.restore = Some(saved);
        let start = Instant::now();
        // The endpoint still connects; the desk shows its own first row.
        app.selected_id = Some("local::a".into());
        app.list_scroll = 0;
        view.tick(&mut app, start);
        // A key that changes nothing drops the restore.
        view.input(&app, &key('?'));
        view.tick(&mut app, start);
        view.tick(&mut app, start + SETTLE * 10);
        assert!(view.restore.is_none());
        assert!(view.changed_at.is_none() && view.writing.is_none());
        // Before any turn too: the opening state is not the user's either.
        let mut view = self::view();
        view.stored = state(Filter::All, Some("ep::delta"), 5);
        view.seen = view.stored.clone();
        view.restore = Some(view.stored.clone());
        view.input(&app, &key('q'));
        view.note(&UiState::of(&app), start);
        assert!(view.changed_at.is_none());
    }

    #[test]
    fn input_in_a_turn_with_a_write_in_flight_is_settled_in_that_turn() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _guard = runtime.enter();
        let mut app = app();
        let mut view = view();
        let start = Instant::now();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let written = state(Filter::Attention, None, 0);
        let handle = tokio::task::spawn_blocking(move || {
            held.recv().ok();
            Ok(WriteOutcome::Saved(1))
        });
        view.writing = Some((written.clone(), handle));
        app.filter = Filter::Attention;
        view.seen = written.clone();
        // A key that changes nothing while the write is in flight.
        view.input(&app, &key('?'));
        view.tick(&mut app, start);
        assert!(!view.touched && view.writing.is_some());
        release.send(()).unwrap();
        while !view.writing.as_ref().unwrap().1.is_finished() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The desk then moves on its own: not the user's.
        app.selected_id = Some("%2".into());
        view.tick(&mut app, start + SETTLE * 10);
        assert_eq!(view.stored, written);
        assert!(view.changed_at.is_none() && view.writing.is_none());
    }

    #[test]
    fn a_restore_waits_only_for_an_endpoint_agent_not_listed_yet() {
        let mut app = App::new(false, Language::English, super::super::model::Theme::Dark);
        let mut view = view();
        view.restore = Some(state(Filter::All, Some("ep::delta"), 3));
        // This server's rows are not shown yet.
        view.restore_selection(&mut app, |_| false, false, true);
        assert!(view.restore.is_some());
        // The endpoint is still connecting.
        view.restore_selection(&mut app, |_| false, true, true);
        assert!(view.restore.is_some());
        // Listed now.
        view.restore_selection(&mut app, |id| id == "ep::delta", true, true);
        assert_eq!(app.selected_id.as_deref(), Some("ep::delta"));
        assert!(view.restore.is_none() && view.restored.is_some());
        // A local agent that is not listed is gone: no wait.
        let mut fresh = App::new(false, Language::English, super::super::model::Theme::Dark);
        view.restore = Some(state(Filter::All, Some("local::charlie"), 0));
        view.restore_selection(&mut fresh, |_| false, true, true);
        assert!(view.restore.is_none() && fresh.selected_id.is_none());
    }

    #[test]
    fn a_failed_write_waits_before_the_next() {
        let mut view = view();
        let start = Instant::now();
        view.retry_at = Some(start + RETRY);
        view.changed_at = Some(start);
        let filtered = state(Filter::Working, None, 0);
        assert_eq!(view.turn(filtered.clone(), start), None);
        assert_eq!(view.turn(filtered.clone(), start + RETRY), Some(filtered));
    }
    #[test]
    fn density_changes_save_immediately_and_corruption_disables_writes() {
        let mut view = view();
        let now = Instant::now();
        let mut dense = UiState::default();
        dense.density = Density::Dense;
        view.touched = true;
        assert_eq!(view.turn(dense.clone(), now), Some(dense.clone()));
        view.complete(
            dense.clone(),
            Ok(WriteOutcome::Corrupt(
                "desk_state_corrupt: future version".into(),
            )),
            now,
        );
        view.touched = true;
        assert!(view.turn(dense, now + RETRY).is_none());
        assert!(view.write_disabled.is_some());
    }

    #[test]
    fn conflict_preserves_live_view_and_only_a_new_state_change_releases_the_barrier() {
        let mut view = view();
        let mut app = app();
        app.selected_id = Some("local::chosen".into());
        let now = Instant::now();
        let current = UiState::of(&app);
        view.seen = current.clone();
        view.complete(
            current,
            Ok(WriteOutcome::Conflict(Ok(DeskState {
                revision: 7,
                filter: DeskFilter::Working,
                ..DeskState::default()
            }))),
            now,
        );
        view.update_status(&mut app);
        assert_eq!(app.selected_id.as_deref(), Some("local::chosen"));
        assert_eq!(view.revision, 7);
        assert!(view.conflict_blocked);
        view.input(&app, &key('q'));
        assert!(view.turn(UiState::of(&app), now + RETRY).is_none());
        assert!(view.conflict_blocked);
        view.input(&app, &key('2'));
        app.filter = Filter::Attention;
        assert!(view.turn(UiState::of(&app), now + RETRY).is_some());
        assert!(!view.conflict_blocked);
        assert_eq!(view.revision, 7);
    }

    #[tokio::test]
    async fn shutdown_never_replays_a_conflict_even_if_the_write_finishes_during_exit() {
        for in_flight in [false, true] {
            let mut view = view();
            // A regression must not create any real store while this test runs.
            view.profile = Some("invalid-profile".into());
            let mut app = app();
            app.filter = Filter::Working;
            let current = UiState::of(&app);
            view.seen = current.clone();
            if in_flight {
                view.writing = Some((
                    current,
                    tokio::spawn(async {
                        Ok(WriteOutcome::Conflict(Ok(DeskState {
                            revision: 9,
                            ..DeskState::default()
                        })))
                    }),
                ));
            } else {
                view.complete(
                    current,
                    Ok(WriteOutcome::Conflict(Ok(DeskState {
                        revision: 9,
                        ..DeskState::default()
                    }))),
                    Instant::now(),
                );
            }
            view.input(&app, &key('q'));
            let error = view.finish(&app).await.unwrap_err();
            assert!(error.contains("changed"), "{error}");
            assert!(view.conflict_blocked);
            assert_eq!(view.revision, 9);
            assert_eq!(app.filter, Filter::Working);
        }
    }

    #[test]
    fn scroll_anchor_waits_for_groups_and_restores_independently_of_selection() {
        use super::super::model::{Group, Observation};
        let mut app = app();
        app.rows = (0..10)
            .map(|i| {
                Observation::parse(&serde_json::json!({
                    "id": format!("a{i}"), "native": {}, "core": {}, "attention": {}
                }))
                .unwrap()
            })
            .collect();
        app.selected_id = Some("a0".into());
        let mut view = view();
        let mut saved = state(Filter::All, Some("a0"), 7);
        saved.scroll_anchor = Some("agent:a7".into());
        view.restored = Some(saved);
        view.rows_shown(&mut app, true, false, false, false);
        assert!(view.restored.is_some());
        app.set_groups(Some(vec![Group {
            key: "local/project/a".into(),
            label: "A".into(),
            detail: String::new(),
            agent_ids: (0..10).map(|i| format!("a{i}")).collect(),
            collapsed: false,
            pinned: false,
            orphan: false,
            unresolved: false,
            revision: 0,
        }]));
        view.rows_shown(&mut app, true, true, true, false);
        assert_eq!(app.list_scroll, 8);
        assert_eq!(app.pending_scroll_restore, Some(8));
        assert_eq!(app.selected_id.as_deref(), Some("a0"));
        assert!(view.restored.is_none());
    }

    #[test]
    fn missing_anchor_waits_for_catalog_recovery_but_user_input_cancels_it() {
        let mut view = view();
        let mut app = app();
        let mut saved = UiState::default();
        saved.scroll_anchor = Some("group:local/project/a".into());
        view.restored = Some(saved);
        view.rows_shown(&mut app, true, true, false, false);
        assert!(view.restored.is_some());
        view.input(&app, &key('j'));
        assert!(view.restored.is_none());
    }
    #[tokio::test]
    async fn returning_to_the_pre_conflict_choice_is_not_mistaken_for_a_saved_view() {
        for exiting in [false, true] {
            let mut view = view();
            view.profile = Some("invalid-profile".into()); // No real store mutation in this controller test.
            let mut app = app();
            app.filter = Filter::Attention;
            let now = Instant::now();
            view.complete(
                UiState::of(&app),
                Ok(WriteOutcome::Conflict(Ok(DeskState {
                    revision: 3,
                    filter: DeskFilter::Working,
                    ..DeskState::default()
                }))),
                now,
            );
            assert_eq!(app.filter, Filter::Attention);
            view.input(&app, &key('1'));
            app.filter = Filter::All;
            view.note(&UiState::of(&app), now);
            assert!(!view.conflict_blocked);
            if exiting {
                // An eligible attempt reaches validation, rather than silently
                // discarding the choice as equal to the obsolete All baseline.
                assert!(view.finish(&app).await.unwrap_err().contains("profile"));
            } else {
                assert!(view.due(UiState::of(&app), now).is_some());
            }
        }
    }

    #[test]
    fn transient_conflict_reload_recovers_without_replaying_the_failed_save() {
        let mut view = view();
        let now = Instant::now();
        view.complete(
            UiState::default(),
            Ok(WriteOutcome::Conflict(Err("database is locked".into()))),
            now,
        );
        assert!(view.needs_reload && view.conflict_blocked);
        assert!(view.write_disabled.is_none());
        assert_eq!(view.retry_at, Some(now + RETRY));
        view.complete_reload(
            Ok(DeskState {
                revision: 4,
                filter: DeskFilter::Working,
                ..DeskState::default()
            }),
            now + RETRY,
        );
        assert!(!view.needs_reload);
        assert!(view.conflict_blocked);
        assert_eq!(view.stored.filter, Filter::Working);
        assert!(view.due(UiState::default(), now + RETRY).is_none());
        let mut app = app();
        app.filter = Filter::Attention;
        view.input(&app, &key('1'));
        app.filter = Filter::All;
        view.note(&UiState::of(&app), now + RETRY);
        assert!(view.due(UiState::of(&app), now + RETRY).is_some());
        assert_eq!(view.revision, 4);
    }

    #[test]
    fn a_new_choice_waits_for_transient_reload_but_corruption_stops_it() {
        let mut view = view();
        let mut app = app();
        let now = Instant::now();
        view.complete(
            UiState::default(),
            Ok(WriteOutcome::Conflict(Err("read failed".into()))),
            now,
        );
        view.input(&app, &key('2'));
        app.filter = Filter::Attention;
        view.note(&UiState::of(&app), now);
        assert!(!view.conflict_blocked && view.needs_reload);
        assert!(view.due(UiState::of(&app), now + RETRY).is_none());
        view.complete_reload(
            Err("desk_state_corrupt: unsupported version".into()),
            now + RETRY,
        );
        assert!(view.write_disabled.is_some());
        assert!(view.due(UiState::of(&app), now + RETRY).is_none());
        assert_eq!(app.filter, Filter::Attention);
    }

    #[tokio::test]
    async fn shutdown_reports_an_unconfirmed_held_write_without_resubmitting() {
        let mut view = view();
        let app = app();
        view.profile = Some("invalid-profile".into());
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (started, start) = tokio::sync::oneshot::channel();
        view.writing = Some((
            UiState::default(),
            tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = held.recv();
                Ok(WriteOutcome::Saved(1))
            }),
        ));
        start.await.unwrap();
        let result = view
            .finish_until(
                &app,
                tokio::time::Instant::now() + Duration::from_millis(20),
            )
            .await;
        let _ = release.send(());
        assert!(result.unwrap_err().contains("confirm"));
        assert!(view.writing.is_none());
        assert_eq!(view.revision, 0);
    }
}
