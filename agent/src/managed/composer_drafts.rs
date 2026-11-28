//! Text a person writes in a Masil composer before sending it (M-13).
//!
//! A draft belongs to one terminal client profile and to the agent run its
//! composer was opened for: endpoint key, pane, boot, generation and run.
//! When that run is no longer listed the draft is held. A held draft is
//! never attached to another run by name, pane or cwd; it moves to a new
//! run only when the person adopts it. Every write names the revision it
//! read, and the store refuses a write over a newer one, so two composers
//! of one profile cannot overwrite each other. Nothing here sends a draft,
//! and nothing reads a provider's own input field.

use super::Agent;
use super::operations::Store;
use std::path::Path;

/// The longest draft body, in bytes.
pub(crate) const BODY_BYTES: usize = 128 * 1024;
/// Attachments one draft names, and the longest host path among them.
pub(crate) const ATTACHMENTS: usize = 16;
pub(crate) const ATTACHMENT_BYTES: usize = 4096;
/// The longest identity or label field of an owner.
const OWNER_FIELD_BYTES: usize = 256;

/// The agent run a draft was written for, and how to name it while held.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Owner {
    pub endpoint_key: String,
    pub pane: String,
    pub boot: String,
    pub generation: String,
    pub run: String,
    pub provider: String,
    pub label: String,
}

impl Owner {
    pub(crate) fn for_agent(agent: &Agent) -> Self {
        Self {
            endpoint_key: agent.endpoint_key.clone(),
            pane: agent.pane_id.clone(),
            boot: agent.boot.clone(),
            generation: agent.generation.clone(),
            run: agent.run.clone(),
            provider: agent.provider.clone(),
            label: super::find::agent_label(agent),
        }
    }

    /// Whether `agent` is the run this owner names. The name, cwd and
    /// provider do not count.
    pub(crate) fn is_run_of(&self, agent: &Agent) -> bool {
        agent.endpoint_key == self.endpoint_key
            && agent.pane_id == self.pane
            && agent.boot == self.boot
            && agent.generation == self.generation
            && agent.run == self.run
    }

    /// Whether `other` names the same run.
    pub(crate) fn same_run(&self, other: &Owner) -> bool {
        self.endpoint_key == other.endpoint_key
            && self.pane == other.pane
            && self.boot == other.boot
            && self.generation == other.generation
            && self.run == other.run
    }
}

/// One stored draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Draft {
    pub id: String,
    pub owner: Owner,
    pub body: String,
    /// Paths on the agent's host, as the composer names them.
    pub attachments: Vec<String>,
    pub revision: u64,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Set when the last send of this draft has an unknown outcome: the
    /// operation key to resolve, or empty when none was reported. It stays
    /// across restarts so the person is warned before sending again.
    pub send_unknown: Option<String>,
}

/// Whether a draft's run is still listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    /// Its run is listed: the composer for that run opens with it.
    Bound,
    /// Its run is gone: it is shown apart until adopted or discarded.
    Held,
}

impl Draft {
    pub(crate) fn binding<'a>(&self, agents: impl IntoIterator<Item = &'a Agent>) -> Binding {
        if agents.into_iter().any(|agent| self.owner.is_run_of(agent)) {
            Binding::Bound
        } else {
            Binding::Held
        }
    }
}

/// A stored row this reader cannot read. It stays in the store until the
/// person discards it; no save or adoption writes over it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Damaged {
    pub id: String,
    /// The stored revision, to discard the row at.
    pub revision: u64,
    pub error: String,
}

/// One profile's drafts, oldest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Drafts {
    pub drafts: Vec<Draft>,
    pub damaged: Vec<Damaged>,
}

/// The draft a composer last read: its ID and revision.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Base<'a> {
    pub id: &'a str,
    pub revision: u64,
}

/// What a save left in the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Saved {
    /// The draft and the revision the composer now holds.
    Kept { id: String, revision: u64 },
    /// The composer was empty, so no draft is kept.
    Cleared,
}

/// Refuses an owner, body or attachment list the store does not keep.
pub(super) fn check(owner: &Owner, body: &str, attachments: &[String]) -> Result<(), String> {
    for (name, value, required) in [
        ("endpoint key", &owner.endpoint_key, false),
        ("pane", &owner.pane, true),
        ("boot", &owner.boot, false),
        ("generation", &owner.generation, false),
        ("run", &owner.run, true),
        ("provider", &owner.provider, false),
        ("label", &owner.label, false),
    ] {
        if required && value.is_empty() {
            return Err(format!(
                "invalid_argument: a draft needs its agent's {name}"
            ));
        }
        if value.len() > OWNER_FIELD_BYTES || value.chars().any(char::is_control) {
            return Err(format!(
                "invalid_argument: the draft's agent {name} is malformed"
            ));
        }
    }
    if body.len() > BODY_BYTES {
        return Err(format!(
            "invalid_argument: a draft can be at most {} KiB",
            BODY_BYTES / 1024
        ));
    }
    if attachments.len() > ATTACHMENTS {
        return Err(format!(
            "invalid_argument: a draft can name at most {ATTACHMENTS} attachments"
        ));
    }
    if attachments.iter().any(|path| {
        path.is_empty() || path.len() > ATTACHMENT_BYTES || path.chars().any(char::is_control)
    }) {
        return Err("invalid_argument: a draft attachment path is empty, too long or has a control character".into());
    }
    Ok(())
}

/// Whether a composer holds nothing worth keeping.
pub(super) fn is_empty(body: &str, attachments: &[String]) -> bool {
    body.trim().is_empty() && attachments.is_empty()
}

fn profile(profile: &str) -> Result<&str, String> {
    super::view::stable_profile(profile)?.ok_or(super::view::UNSTABLE)?;
    Ok(profile)
}

/// A store failure, never read as "no drafts".
fn unavailable(error: String) -> String {
    if super::failure::has_registered_code(&error) {
        error
    } else {
        format!("store_unavailable: {error}")
    }
}

/// One profile's drafts, read without creating the store. No store file or
/// no table reads as no drafts; a store that cannot be read, or a server
/// socket that is gone, is an error.
pub(crate) fn load(socket: &Path, client: &str) -> Result<Drafts, String> {
    Store::composer_drafts_readonly(socket, profile(client)?).map_err(unavailable)
}

/// Saves what a composer holds. `base` is the draft it opened with (None
/// for a composer that had none). An empty composer removes its draft.
pub(crate) fn save(
    socket: &Path,
    client: &str,
    owner: &Owner,
    base: Option<Base<'_>>,
    body: &str,
    attachments: &[String],
) -> Result<Saved, String> {
    let client = profile(client)?;
    check(owner, body, attachments)?;
    let mut store = Store::open(socket)?;
    store
        .save_composer_draft(
            client,
            owner,
            base,
            body,
            attachments,
            crate::observation::now_ms(),
        )
        .map_err(unavailable)
}

/// Removes a draft at the revision the caller read. A draft already gone
/// is not an error.
pub(crate) fn discard(socket: &Path, client: &str, base: Base<'_>) -> Result<(), String> {
    let client = profile(client)?;
    Store::open(socket)?
        .discard_composer_draft(client, base)
        .map_err(unavailable)
}

/// Refuses a send mark the store does not keep.
pub(super) fn check_send_mark(key: &str) -> Result<(), String> {
    if key.len() > OWNER_FIELD_BYTES || key.chars().any(char::is_control) {
        return Err("invalid_argument: the draft's send mark is malformed".into());
    }
    Ok(())
}

/// Records that the last send of a draft has an unknown outcome, or clears
/// that record. A draft already gone is not an error.
pub(crate) fn mark_send(
    socket: &Path,
    client: &str,
    id: &str,
    unknown: Option<&str>,
) -> Result<(), String> {
    let client = profile(client)?;
    if let Some(key) = unknown {
        check_send_mark(key)?;
    }
    Store::open(socket)?
        .mark_composer_draft_send(client, id, unknown)
        .map_err(unavailable)
}

/// Moves a held draft to `owner`'s run, when that run has no draft yet.
pub(crate) fn adopt(
    socket: &Path,
    client: &str,
    base: Base<'_>,
    owner: &Owner,
) -> Result<Saved, String> {
    let client = profile(client)?;
    check(owner, "", &[])?;
    Store::open(socket)?
        .adopt_composer_draft(client, base, owner, crate::observation::now_ms())
        .map_err(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent(pane: &str, run: &str) -> Agent {
        serde_json::from_value(json!({
            "id": "builder", "name": "builder", "provider": "codex", "pane_id": pane,
            "window_id": "@1", "workspace": "main", "cwd": "/tmp", "boot": "b",
            "generation": "1", "run": run, "process": "running", "state": "idle",
            "evidence": {"state": "idle", "source": "screen"},
            "seen": false, "revision": "1", "returned_idle": false,
            "endpoint_key": "local",
        }))
        .unwrap()
    }

    fn draft(owner: Owner) -> Draft {
        Draft {
            id: "d".into(),
            owner,
            body: "hello".into(),
            attachments: Vec::new(),
            revision: 1,
            created_ms: 1,
            updated_ms: 1,
            send_unknown: None,
        }
    }

    #[test]
    fn a_draft_is_held_once_its_run_is_not_listed() {
        let first = agent("%4", "run-1");
        let stored = draft(Owner::for_agent(&first));
        assert_eq!(stored.owner.label, "builder");
        assert_eq!(stored.binding([&first]), Binding::Bound);
        // The same name and pane with a new run is another run.
        let restarted = agent("%4", "run-2");
        assert_eq!(stored.binding([&restarted]), Binding::Held);
        let mut moved = first.clone();
        moved.pane_id = "%5".into();
        assert_eq!(stored.binding([&moved]), Binding::Held);
        let mut regenerated = first.clone();
        regenerated.generation = "2".into();
        assert_eq!(stored.binding([&regenerated]), Binding::Held);
        let mut rebooted = first.clone();
        rebooted.boot = "b2".into();
        assert_eq!(stored.binding([&rebooted]), Binding::Held);
        let mut remote = first.clone();
        remote.endpoint_key = "fingerprint".into();
        assert_eq!(stored.binding([&remote]), Binding::Held);
        let mut renamed = first.clone();
        renamed.name = "other".into();
        renamed.cwd = "/elsewhere".into();
        assert_eq!(stored.binding([&renamed]), Binding::Bound);
        assert_eq!(stored.binding(std::iter::empty()), Binding::Held);
    }

    #[test]
    fn check_refuses_what_the_store_does_not_keep() {
        let owner = Owner::for_agent(&agent("%4", "run-1"));
        assert!(check(&owner, "한국어 초안\n둘째 줄", &["/tmp/a.png".into()]).is_ok());
        assert!(check(&owner, &"x".repeat(BODY_BYTES), &[]).is_ok());
        let too_long = check(&owner, &"x".repeat(BODY_BYTES + 1), &[]).unwrap_err();
        assert!(too_long.starts_with("invalid_argument:"), "{too_long}");
        let many = vec!["/a".to_owned(); ATTACHMENTS + 1];
        assert!(
            check(&owner, "", &many)
                .unwrap_err()
                .starts_with("invalid_argument:")
        );
        for path in ["", "/a\nb", &"/".repeat(ATTACHMENT_BYTES + 1)] {
            assert!(check(&owner, "", &[path.to_owned()]).is_err(), "{path:?}");
        }
        let mut no_run = owner.clone();
        no_run.run.clear();
        assert!(check(&no_run, "x", &[]).unwrap_err().contains("run"));
        let mut bad_label = owner;
        bad_label.label = "a\u{1b}b".into();
        assert!(check(&bad_label, "x", &[]).is_err());
        assert!(is_empty(" \n\t", &[]));
        assert!(!is_empty(" ", &["/a".into()]));
    }

    #[test]
    fn an_unstable_or_malformed_profile_keeps_nothing() {
        let socket = Path::new("/nonexistent/masil.sock");
        let owner = Owner::for_agent(&agent("%4", "run-1"));
        let error = save(socket, "unstable", &owner, None, "x", &[]).unwrap_err();
        assert!(error.starts_with("client_profile_unstable:"), "{error}");
        assert!(
            load(socket, "unstable")
                .unwrap_err()
                .starts_with("client_profile_unstable:")
        );
        assert!(
            load(socket, "NOT-HEX")
                .unwrap_err()
                .starts_with("invalid_target:")
        );
    }
}
