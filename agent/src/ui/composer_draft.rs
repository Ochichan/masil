//! The drafts the desk's composers keep (M-13). The prompt and draft
//! dialogs of one agent run share one stored draft. A composer saves what it
//! holds a moment after the last edit and when it closes; a send removes the
//! draft only after delivery is confirmed, and only at the revision it sent,
//! so text written while the send was in flight stays. Store calls run off
//! the UI thread, one at a time, in the order the desk asked for them.

use crate::managed::Agent;
use crate::managed::composer_drafts::{self, Base, Damaged, Draft, Drafts, Owner, Saved};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long a composer waits after the last edit before it saves.
pub(super) const SAVE_DELAY: Duration = Duration::from_millis(700);

static NEXT: AtomicU64 = AtomicU64::new(1);

const UNKEPT: &str = "client_profile_unstable: this terminal gives masil no stable identity, so it keeps no drafts; set MASIL_CLIENT_KEY in it before attaching";

/// A number later than every one handed out before it. Saves of one run
/// apply in this order whatever order their threads run in.
pub(super) fn next_serial() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The store calls a book makes, so tests can use a store file directly.
pub(super) trait Backend: Send + Sync {
    fn load(&self) -> Result<Drafts, String>;
    fn save(
        &self,
        owner: &Owner,
        base: Option<Base<'_>>,
        body: &str,
        attachments: &[String],
    ) -> Result<Saved, String>;
    fn discard(&self, base: Base<'_>) -> Result<(), String>;
    fn adopt(&self, base: Base<'_>, owner: &Owner) -> Result<Saved, String>;
    fn mark(&self, id: &str, unknown: Option<&str>) -> Result<(), String>;
}

struct Local {
    socket: PathBuf,
    profile: String,
}

impl Backend for Local {
    fn load(&self) -> Result<Drafts, String> {
        composer_drafts::load(&self.socket, &self.profile)
    }
    fn save(
        &self,
        owner: &Owner,
        base: Option<Base<'_>>,
        body: &str,
        attachments: &[String],
    ) -> Result<Saved, String> {
        composer_drafts::save(&self.socket, &self.profile, owner, base, body, attachments)
    }
    fn discard(&self, base: Base<'_>) -> Result<(), String> {
        composer_drafts::discard(&self.socket, &self.profile, base)
    }
    fn adopt(&self, base: Base<'_>, owner: &Owner) -> Result<Saved, String> {
        composer_drafts::adopt(&self.socket, &self.profile, base, owner)
    }
    fn mark(&self, id: &str, unknown: Option<&str>) -> Result<(), String> {
        composer_drafts::mark_send(&self.socket, &self.profile, id, unknown)
    }
}

type RunKey = (String, String, String, String, String);

fn run_key(owner: &Owner) -> RunKey {
    (
        owner.endpoint_key.clone(),
        owner.pane.clone(),
        owner.boot.clone(),
        owner.generation.clone(),
        owner.run.clone(),
    )
}

fn is_conflict(error: &str) -> bool {
    error.starts_with("draft_conflict:")
}

#[derive(Default)]
struct State {
    drafts: Vec<Draft>,
    damaged: Vec<Damaged>,
    /// Why the last read of the store failed.
    error: Option<String>,
    /// The latest save serial each run's draft has taken.
    applied: HashMap<RunKey, u64>,
    /// The draft and revision each open or closing composer last read or
    /// wrote, by its `Link::serial`. A save checks against this, not
    /// against the book's newest copy, so two composers of one desk cannot
    /// write over each other either.
    composers: HashMap<u64, (String, u64)>,
}

/// What one save did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Saving {
    /// The store keeps this text at this revision.
    Kept {
        id: String,
        revision: u64,
    },
    /// The composer was empty; the run has no draft now.
    Cleared,
    /// A later save of this run was already applied; nothing was written.
    Superseded,
    /// This terminal keeps no drafts (no stable client profile).
    Off,
    /// Another composer changed the draft. The book has re-read the store.
    Conflict(String),
    Failed(String),
}

/// One terminal profile's drafts: a copy of the store for the UI thread to
/// read, and the store calls that change it.
pub(super) struct Book {
    backend: Option<Box<dyn Backend>>,
    /// Held across a store call so calls run one at a time.
    io: Mutex<()>,
    state: Mutex<State>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Book {
    /// A book for `profile` on this server; None keeps nothing. Reads the
    /// store, so call it off the UI thread.
    pub(super) fn open(socket: PathBuf, profile: Option<String>) -> Self {
        Self::with(profile.map(|profile| Box::new(Local { socket, profile }) as Box<dyn Backend>))
    }

    pub(super) fn with(backend: Option<Box<dyn Backend>>) -> Self {
        let book = Self {
            backend,
            io: Mutex::new(()),
            state: Mutex::new(State::default()),
        };
        if let Some(backend) = &book.backend {
            let _io = lock(&book.io);
            book.reload(backend.as_ref());
        }
        book
    }

    fn reload(&self, backend: &dyn Backend) {
        let loaded = backend.load();
        let mut state = lock(&self.state);
        match loaded {
            Ok(drafts) => {
                state.drafts = drafts.drafts;
                state.damaged = drafts.damaged;
                state.error = None;
            }
            Err(error) => state.error = Some(error),
        }
    }

    /// Whether this terminal keeps drafts at all.
    pub(super) fn keeps(&self) -> bool {
        self.backend.is_some()
    }

    /// Why the store could not be read, if it could not.
    pub(super) fn error(&self) -> Option<String> {
        lock(&self.state).error.clone()
    }

    /// The draft of `agent`'s run.
    pub(super) fn bound(&self, agent: &Agent) -> Option<Draft> {
        lock(&self.state)
            .drafts
            .iter()
            .find(|draft| draft.owner.is_run_of(agent))
            .cloned()
    }

    /// Drafts whose run is not among `agents`, oldest first.
    pub(super) fn held<'a>(
        &self,
        agents: impl IntoIterator<Item = &'a Agent> + Clone,
    ) -> Vec<Draft> {
        lock(&self.state)
            .drafts
            .iter()
            .filter(|draft| draft.binding(agents.clone()) == composer_drafts::Binding::Held)
            .cloned()
            .collect()
    }

    pub(super) fn damaged(&self) -> Vec<Damaged> {
        lock(&self.state).damaged.clone()
    }

    /// Records in the store that the last send of a draft has an unknown
    /// outcome (with its operation key, or empty), or clears that record.
    pub(super) fn set_unknown(&self, id: &str, unknown: Option<&str>) -> Result<(), String> {
        let Some(backend) = &self.backend else {
            return Ok(());
        };
        let _io = lock(&self.io);
        backend.mark(id, unknown)?;
        if let Some(draft) = lock(&self.state)
            .drafts
            .iter_mut()
            .find(|draft| draft.id == id)
        {
            draft.send_unknown = unknown.map(str::to_owned);
        }
        Ok(())
    }

    /// Records the draft a composer opened with (None for none).
    pub(super) fn open_composer(&self, composer: u64, read: Option<&Draft>) {
        let mut state = lock(&self.state);
        match read {
            Some(draft) => {
                state
                    .composers
                    .insert(composer, (draft.id.clone(), draft.revision));
            }
            None => {
                state.composers.remove(&composer);
            }
        }
    }

    /// Saves `body` as `owner`'s draft over the revision `composer` last
    /// read or wrote. A save with a serial older than one already applied to
    /// the run writes nothing. Stored attachments are kept as they are.
    pub(super) fn save(&self, serial: u64, composer: u64, owner: &Owner, body: &str) -> Saving {
        let Some(backend) = &self.backend else {
            return Saving::Off;
        };
        let _io = lock(&self.io);
        let key = run_key(owner);
        let (base, attachments) = {
            let state = lock(&self.state);
            if state
                .applied
                .get(&key)
                .is_some_and(|applied| *applied >= serial)
            {
                return Saving::Superseded;
            }
            let base = state.composers.get(&composer).cloned();
            let attachments = base
                .as_ref()
                .and_then(|(id, _)| state.drafts.iter().find(|draft| &draft.id == id))
                .map(|draft| draft.attachments.clone())
                .unwrap_or_default();
            (base, attachments)
        };
        let result = backend.save(
            owner,
            base.as_ref().map(|(id, revision)| Base {
                id,
                revision: *revision,
            }),
            body,
            &attachments,
        );
        match result {
            Ok(saved) => {
                let mut state = lock(&self.state);
                state.applied.insert(key, serial);
                match &saved {
                    Saved::Kept { id, revision } => {
                        state.composers.insert(composer, (id.clone(), *revision));
                    }
                    Saved::Cleared => {
                        state.composers.remove(&composer);
                    }
                }
                let now = crate::observation::now_ms();
                match saved {
                    Saved::Kept { id, revision } => {
                        if let Some(draft) = state.drafts.iter_mut().find(|draft| draft.id == id) {
                            draft.body = body.to_owned();
                            draft.revision = revision;
                            draft.updated_ms = now;
                        } else {
                            state.drafts.push(Draft {
                                id: id.clone(),
                                owner: owner.clone(),
                                body: body.to_owned(),
                                attachments,
                                revision,
                                created_ms: now,
                                updated_ms: now,
                                send_unknown: None,
                            });
                        }
                        Saving::Kept { id, revision }
                    }
                    Saved::Cleared => {
                        if let Some((id, _)) = &base {
                            state.drafts.retain(|draft| &draft.id != id);
                        }
                        Saving::Cleared
                    }
                }
            }
            Err(error) if is_conflict(&error) => {
                self.reload(backend.as_ref());
                Saving::Conflict(error)
            }
            Err(error) => Saving::Failed(error),
        }
    }

    /// Removes a draft at `revision`. A newer revision is kept and reads as
    /// a conflict; a draft already gone is not an error.
    pub(super) fn discard(&self, id: &str, revision: u64) -> Result<(), String> {
        let Some(backend) = &self.backend else {
            return Ok(());
        };
        let _io = lock(&self.io);
        match backend.discard(Base { id, revision }) {
            Ok(()) => {
                let mut state = lock(&self.state);
                state.drafts.retain(|draft| draft.id != id);
                state.damaged.retain(|damaged| damaged.id != id);
                Ok(())
            }
            Err(error) => {
                if is_conflict(&error) {
                    self.reload(backend.as_ref());
                }
                Err(error)
            }
        }
    }

    /// Moves a held draft to `owner`'s run and returns it as stored.
    pub(super) fn adopt(&self, id: &str, revision: u64, owner: &Owner) -> Result<Draft, String> {
        let Some(backend) = &self.backend else {
            return Err(UNKEPT.into());
        };
        let _io = lock(&self.io);
        let result = backend.adopt(Base { id, revision }, owner);
        let adopted = match result {
            Ok(Saved::Kept { id, revision }) => {
                let mut state = lock(&self.state);
                let key = run_key(owner);
                // Saves serialled before the adoption belong to no composer
                // of the new run.
                state.applied.insert(key, next_serial());
                state
                    .drafts
                    .iter_mut()
                    .find(|draft| draft.id == id)
                    .map(|draft| {
                        draft.owner = owner.clone();
                        draft.revision = revision;
                        draft.clone()
                    })
            }
            Ok(Saved::Cleared) => None,
            Err(error) => {
                if is_conflict(&error) {
                    self.reload(backend.as_ref());
                }
                return Err(error);
            }
        };
        match adopted {
            Some(draft) => Ok(draft),
            None => {
                self.reload(backend.as_ref());
                lock(&self.state)
                    .drafts
                    .iter()
                    .find(|draft| draft.owner.same_run(owner))
                    .cloned()
                    .ok_or_else(|| {
                        "draft_conflict: the held draft is gone; nothing was moved".into()
                    })
            }
        }
    }
}

/// A dialog's tie to its run's draft.
pub(super) struct Link {
    pub owner: Owner,
    /// The text the store last took from this composer.
    pub saved: String,
    pub edited: Option<Instant>,
    pub in_flight: bool,
    /// Another composer changed the draft: this one stops saving, so it
    /// cannot write over that text.
    pub conflict: bool,
    /// Ties a save's result to this composer.
    pub serial: u64,
}

impl Link {
    pub(super) fn new(owner: Owner, saved: String) -> Self {
        Self {
            owner,
            saved,
            edited: None,
            in_flight: false,
            conflict: false,
            serial: next_serial(),
        }
    }

    /// Whether `text` should be saved now: it differs from what the store
    /// has, the last edit is `SAVE_DELAY` old and no save is running.
    pub(super) fn due(&self, text: &str, now: Instant) -> bool {
        !self.conflict
            && !self.in_flight
            && text != self.saved
            && self
                .edited
                .is_some_and(|edited| now.saturating_duration_since(edited) >= SAVE_DELAY)
    }

    /// Whether closing with `text` leaves something unsaved.
    pub(super) fn unsaved(&self, text: &str) -> bool {
        !self.conflict && text != self.saved
    }

    /// Records what a save of `text` did. Returns the outcome to show.
    pub(super) fn settle(&mut self, text: &str, saving: &Saving) {
        self.in_flight = false;
        match saving {
            Saving::Kept { .. } | Saving::Cleared => self.saved = text.to_owned(),
            Saving::Conflict(_) => self.conflict = true,
            // Retried after the next edit or on close, not on every pass.
            Saving::Failed(_) => self.edited = None,
            Saving::Superseded | Saving::Off => {}
        }
    }
}

/// How a send ended, for its draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sent {
    /// Delivery is confirmed: the draft goes, at the revision sent.
    Delivered,
    /// Not delivered: the draft stays.
    NotDelivered,
    /// Delivery may or may not have happened: the draft stays, marked, and
    /// nothing sends it again by itself.
    Unknown,
}

/// What a prompt receipt's stage says about delivery.
pub(super) fn sent_stage(stage: &str) -> Sent {
    match stage {
        "delivered" | "user_confirmed_delivered" | "native_accepted" => Sent::Delivered,
        "not_delivered" | "user_confirmed_not_delivered" => Sent::NotDelivered,
        _ => Sent::Unknown,
    }
}

/// The first line of a draft, for a list.
pub(super) fn preview(body: &str) -> String {
    let line = body
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let line: String = line
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    super::view::ellipsize(line.trim(), 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::Store;
    use serde_json::json;
    use std::path::Path;

    struct File {
        path: PathBuf,
        profile: &'static str,
    }

    impl Backend for File {
        fn load(&self) -> Result<Drafts, String> {
            Store::open_path(&self.path)?.composer_drafts(self.profile)
        }
        fn save(
            &self,
            owner: &Owner,
            base: Option<Base<'_>>,
            body: &str,
            attachments: &[String],
        ) -> Result<Saved, String> {
            if body.len() > composer_drafts::BODY_BYTES {
                return Err("invalid_argument: too long".into());
            }
            Store::open_path(&self.path)?.save_composer_draft(
                self.profile,
                owner,
                base,
                body,
                attachments,
                1,
            )
        }
        fn discard(&self, base: Base<'_>) -> Result<(), String> {
            Store::open_path(&self.path)?.discard_composer_draft(self.profile, base)
        }
        fn adopt(&self, base: Base<'_>, owner: &Owner) -> Result<Saved, String> {
            Store::open_path(&self.path)?.adopt_composer_draft(self.profile, base, owner, 1)
        }
        fn mark(&self, id: &str, unknown: Option<&str>) -> Result<(), String> {
            Store::open_path(&self.path)?.mark_composer_draft_send(self.profile, id, unknown)
        }
    }

    fn temp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "masil-ui-drafts-{}-{}",
            std::process::id(),
            next_serial()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        // The store refuses symlinks anywhere in the path (/var on macOS).
        dir.canonicalize().unwrap().join("ops.sqlite3")
    }

    fn open(path: &Path) -> Book {
        Book::with(Some(Box::new(File {
            path: path.to_owned(),
            profile: "0123456789abcdef",
        })))
    }

    fn agent(run: &str) -> Agent {
        serde_json::from_value(json!({
            "id": "builder", "name": "builder", "provider": "codex", "pane_id": "%4",
            "window_id": "@1", "workspace": "main", "cwd": "/tmp", "boot": "b",
            "generation": "1", "run": run, "process": "running", "state": "idle",
            "evidence": {"state": "idle", "source": "screen"},
            "seen": false, "revision": "1", "returned_idle": false,
            "endpoint_key": "local",
        }))
        .unwrap()
    }

    /// A composer opened on `agent` as `attach_draft` opens one.
    fn composer(book: &Book, agent: &Agent) -> u64 {
        let serial = next_serial();
        book.open_composer(serial, book.bound(agent).as_ref());
        serial
    }

    fn kept(saving: Saving) -> (String, u64) {
        match saving {
            Saving::Kept { id, revision } => (id, revision),
            other => panic!("not kept: {other:?}"),
        }
    }

    #[test]
    fn a_draft_survives_reopening_and_an_older_save_never_wins() {
        let path = temp();
        let first = open(&path);
        let builder = agent("run-1");
        let owner = Owner::for_agent(&builder);
        let c = composer(&first, &builder);
        let early = next_serial();
        let late = next_serial();
        assert_eq!(kept(first.save(late, c, &owner, "두 번째")).1, 1);
        // A save asked for before it, whose thread ran after it, is dropped.
        assert_eq!(first.save(early, c, &owner, "첫 번째"), Saving::Superseded);
        // A new desk reads the text back for the same run only.
        let reopened = open(&path);
        assert_eq!(reopened.bound(&builder).unwrap().body, "두 번째");
        assert!(reopened.bound(&agent("run-2")).is_none());
        assert_eq!(reopened.held([&agent("run-2")]).len(), 1);
        assert!(reopened.held([&builder]).is_empty());
        // Emptying the composer removes the draft.
        let c = composer(&reopened, &builder);
        assert_eq!(
            reopened.save(next_serial(), c, &owner, " "),
            Saving::Cleared
        );
        assert!(open(&path).bound(&builder).is_none());
    }

    #[test]
    fn another_composer_s_change_is_a_conflict_not_an_overwrite() {
        let path = temp();
        let mine = open(&path);
        let theirs = open(&path);
        let builder = agent("run-1");
        let owner = Owner::for_agent(&builder);
        let c = composer(&theirs, &builder);
        kept(theirs.save(next_serial(), c, &owner, "theirs"));
        // This desk has not seen their draft; it cannot add a second one.
        let c = composer(&mine, &builder);
        let mut link = Link::new(owner.clone(), String::new());
        let saving = mine.save(next_serial(), c, &owner, "mine");
        assert!(
            matches!(&saving, Saving::Conflict(error) if is_conflict(error)),
            "{saving:?}"
        );
        link.settle("mine", &saving);
        assert!(link.conflict);
        assert!(!link.due("mine more", Instant::now() + SAVE_DELAY * 2));
        assert!(!link.unsaved("mine more"));
        // The desk re-read the store, so it shows their text; a later save
        // of this composer still conflicts instead of writing over it.
        assert_eq!(mine.bound(&builder).unwrap().body, "theirs");
        assert!(matches!(
            mine.save(next_serial(), c, &owner, "mine again"),
            Saving::Conflict(_)
        ));
        assert_eq!(open(&path).bound(&builder).unwrap().body, "theirs");
    }

    #[test]
    fn two_composers_of_one_desk_check_the_revision_each_read() {
        let path = temp();
        let book = open(&path);
        let builder = agent("run-1");
        let owner = Owner::for_agent(&builder);
        // Both opened before either saved.
        let a = composer(&book, &builder);
        let b = composer(&book, &builder);
        kept(book.save(next_serial(), a, &owner, "a"));
        assert!(matches!(
            book.save(next_serial(), b, &owner, "b"),
            Saving::Conflict(_)
        ));
        // One opened on "a", then "a" moved on: its save is refused.
        let c = composer(&book, &builder);
        kept(book.save(next_serial(), a, &owner, "a2"));
        assert!(matches!(
            book.save(next_serial(), c, &owner, "c"),
            Saving::Conflict(_)
        ));
        assert_eq!(open(&path).bound(&builder).unwrap().body, "a2");
        // The composer that wrote last goes on from its own revision.
        kept(book.save(next_serial(), a, &owner, "a3"));
        assert_eq!(open(&path).bound(&builder).unwrap().body, "a3");
    }

    #[test]
    fn a_send_removes_only_the_revision_it_sent() {
        let path = temp();
        let book = open(&path);
        let builder = agent("run-1");
        let owner = Owner::for_agent(&builder);
        let c = composer(&book, &builder);
        let (id, revision) = kept(book.save(next_serial(), c, &owner, "sent text"));
        // Written while the send was in flight.
        kept(book.save(next_serial(), c, &owner, "newer text"));
        let late = book.discard(&id, revision).unwrap_err();
        assert!(is_conflict(&late), "{late}");
        assert_eq!(book.bound(&builder).unwrap().body, "newer text");
        let current = book.bound(&builder).unwrap();
        // The unknown-outcome mark outlives this desk, and keeps the revision.
        book.set_unknown(&current.id, Some("op-1")).unwrap();
        let marked = open(&path).bound(&builder).unwrap();
        assert_eq!(marked.send_unknown.as_deref(), Some("op-1"));
        assert_eq!(marked.revision, current.revision);
        book.set_unknown(&current.id, None).unwrap();
        assert_eq!(open(&path).bound(&builder).unwrap().send_unknown, None);
        book.discard(&current.id, current.revision).unwrap();
        assert!(book.bound(&builder).is_none());
        // Already gone is not an error, for a discard or a mark.
        book.discard(&current.id, current.revision).unwrap();
        book.set_unknown(&current.id, Some("")).unwrap();
    }

    #[test]
    fn a_held_draft_moves_only_when_adopted_and_keeps_its_warning() {
        let path = temp();
        let book = open(&path);
        let old = agent("run-1");
        let new = agent("run-2");
        let c = composer(&book, &old);
        let (id, revision) = kept(book.save(next_serial(), c, &Owner::for_agent(&old), "keep me"));
        book.set_unknown(&id, Some("op-7")).unwrap();
        assert!(book.bound(&new).is_none());
        assert_eq!(book.held([&new]).len(), 1);
        let adopted = book.adopt(&id, revision, &Owner::for_agent(&new)).unwrap();
        assert_eq!(adopted.body, "keep me");
        assert!(adopted.owner.is_run_of(&new));
        // The old run may have received it: the warning moves with it.
        assert_eq!(adopted.send_unknown.as_deref(), Some("op-7"));
        let stored = open(&path).bound(&new).unwrap();
        assert_eq!(stored.body, "keep me");
        assert_eq!(stored.send_unknown.as_deref(), Some("op-7"));
        // The new run has a draft now; a second held draft cannot join it.
        let c = composer(&book, &old);
        let (other, other_revision) =
            kept(book.save(next_serial(), c, &Owner::for_agent(&old), "second"));
        let refused = book
            .adopt(&other, other_revision, &Owner::for_agent(&new))
            .unwrap_err();
        assert!(is_conflict(&refused), "{refused}");
        assert_eq!(book.bound(&old).unwrap().body, "second");
    }

    #[test]
    fn an_unkept_profile_and_an_unreadable_store_say_so() {
        let off = Book::open(PathBuf::from("/nonexistent/masil.sock"), None);
        assert!(!off.keeps());
        let owner = Owner::for_agent(&agent("run-1"));
        assert_eq!(off.save(next_serial(), 1, &owner, "x"), Saving::Off);
        let broken = Book::with(Some(Box::new(File {
            path: PathBuf::from("/nonexistent/dir/ops.sqlite3"),
            profile: "0123456789abcdef",
        })));
        assert!(broken.keeps());
        assert!(broken.error().is_some());
        assert!(matches!(
            broken.save(next_serial(), 1, &owner, "x"),
            Saving::Failed(_)
        ));
    }

    #[test]
    fn link_saves_after_the_delay_and_stage_reads_delivery() {
        let owner = Owner::for_agent(&agent("run-1"));
        let mut link = Link::new(owner, "a".into());
        let start = Instant::now();
        assert!(!link.due("ab", start));
        link.edited = Some(start);
        assert!(!link.due("ab", start + SAVE_DELAY / 2));
        assert!(link.due("ab", start + SAVE_DELAY));
        assert!(!link.due("a", start + SAVE_DELAY));
        link.in_flight = true;
        assert!(!link.due("ab", start + SAVE_DELAY));
        // A failed save waits for the next edit instead of retrying at once.
        link.settle("ab", &Saving::Failed("store_unavailable: x".into()));
        assert!(!link.in_flight);
        assert!(!link.due("ab", start + SAVE_DELAY * 4));
        assert!(link.unsaved("ab"));
        link.settle("ab", &Saving::Cleared);
        assert!(!link.unsaved("ab"));
        assert_eq!(sent_stage("delivered"), Sent::Delivered);
        assert_eq!(sent_stage("native_accepted"), Sent::Delivered);
        assert_eq!(sent_stage("not_delivered"), Sent::NotDelivered);
        assert_eq!(sent_stage("pending"), Sent::Unknown);
        assert_eq!(sent_stage(""), Sent::Unknown);
        assert_eq!(preview("\n  첫 줄  \n둘째"), "첫 줄");
    }
}
