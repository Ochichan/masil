//! Explicit deletion survives server shutdown. A core-owned helper writes
//! these records while the core keeps the server alive for the helper job.
use super::*;
use crate::managed::Store;

fn canonical_socket(socket: &str) -> Result<PathBuf, String> {
    Path::new(socket).canonicalize().map_err(|e| e.to_string())
}

pub(super) fn record(socket: &str, boot: &str, pairs: &[String]) -> Result<(), String> {
    if pairs.is_empty() || !pairs.len().is_multiple_of(3) || pairs.len() > 384 {
        return Err("record-close requires 1 to 128 kind/target/sequence triples".into());
    }
    let targets: Vec<_> = pairs
        .chunks_exact(3)
        .map(|p| {
            Store::workspace_object(&p[0], &p[1])?;
            let seq = p[2]
                .parse::<u64>()
                .map_err(|_| "invalid workspace close sequence")?;
            if seq == 0 || seq > i64::MAX as u64 {
                return Err("invalid workspace close sequence".into());
            }
            Ok((p[0].clone(), p[1].clone(), seq))
        })
        .collect::<Result<_, String>>()?;
    crate::managed::valid_boot(boot)?;
    let source = Source::current(socket)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let _guard = loop {
        if let Some(lock) = recovery::storage_lock(socket)? {
            break lock;
        }
        if std::time::Instant::now() >= deadline {
            return Err("workspace close storage is busy".into());
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    Store::open(&canonical_socket(socket)?)?.workspace_record_closures(
        &source.server_key,
        boot,
        &targets,
        now_ms(),
    )
}

/// Read boot and teardown state together; never commit a teardown capture.
pub(super) fn capture_fence(server: &Server) -> Result<(String, u64), String> {
    let state = masil(
        server,
        &[
            "display-message",
            "-p",
            "#{masil_core_boot_id}\u{1f}#{masil_workspace_exiting}\u{1f}#{masil_workspace_close_sequence}",
        ],
    )?;
    let values =
        fields(state.trim_end_matches('\n'), 3).ok_or("invalid workspace capture fence")?;
    if values[1] != "0" || values[0].is_empty() {
        return Err("workspace server is shutting down or lacks a capture fence".into());
    }
    crate::managed::valid_boot(values[0])?;
    let seq = values[2]
        .parse::<u64>()
        .map_err(|_| "invalid workspace close sequence")?;
    Ok((values[0].to_owned(), seq))
}

/// Whether the core still holds explicit closes it has not recorded, and the
/// last close sequence it assigned.
pub(super) fn close_state(server: &Server) -> Result<(bool, u64), String> {
    let state = masil(
        server,
        &[
            "display-message",
            "-p",
            "#{masil_workspace_closes_pending}\u{1f}#{masil_workspace_close_sequence}",
        ],
    )?;
    let values = fields(state.trim_end_matches('\n'), 2).ok_or("invalid workspace close state")?;
    let pending = match values[0] {
        "0" => false,
        "1" => true,
        // A server started by an older core cannot say; it is not waited for.
        "" => false,
        _ => return Err("invalid workspace close state".into()),
    };
    let seq = values[1]
        .parse::<u64>()
        .map_err(|_| "invalid workspace close sequence")?;
    Ok((pending, seq))
}

/// Wait until every close the core has queued is in the store, and return
/// the close sequence at that point. A close the store has not seen would
/// make a pane look missing rather than closed. Call it before taking the
/// storage lock: the helper that records closes needs that lock.
pub(super) fn settled_closes(server: &Server) -> Result<u64, String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let (pending, seq) = close_state(server)?;
        if !pending {
            return Ok(seq);
        }
        if std::time::Instant::now() >= deadline {
            return Err(
                "closes_pending: workspace closes are still being recorded; retry the layout resume"
                    .into(),
            );
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Bind every restored pane, not just native slots, to its immutable source.
/// A close before the next autosave must also exclude that source on restart.
pub(super) type Binding = (String, i64, String, String, String, String, String);

pub(super) struct BindingWriter {
    store: Store,
    source: String,
    digest: String,
    boot: String,
    slots: HashMap<(String, i64, String), usize>,
}

impl BindingWriter {
    pub(super) fn new(
        socket: &Path,
        snapshot: &Snapshot,
        digest: &str,
        boot: &str,
    ) -> Result<Self, String> {
        let slots = snapshot
            .sessions
            .iter()
            .flat_map(|s| {
                s.windows.iter().flat_map(move |w| {
                    w.panes
                        .iter()
                        .map(move |p| (s.name.clone(), w.index, p.origin.clone()))
                })
            })
            .enumerate()
            .map(|(i, key)| (key, i))
            .collect();
        Ok(Self {
            store: Store::open(socket)?,
            source: snapshot
                .source
                .as_ref()
                .ok_or("missing workspace source")?
                .server_key
                .clone(),
            digest: digest.to_owned(),
            boot: boot.to_owned(),
            slots,
        })
    }

    /// The saved pane's slot index in this snapshot.
    pub(super) fn slot(&self, session: &str, index: i64, origin: &str) -> Option<usize> {
        self.slots
            .get(&(session.to_owned(), index, origin.to_owned()))
            .copied()
    }

    /// The tag a created pane carries in `@masil-restore-binding`: its slot ID.
    pub(super) fn tag(&self, session: &str, index: i64, origin: &str) -> Option<String> {
        self.slot(session, index, origin)
            .map(|slot| recovery::slot_id(&self.digest, slot))
    }

    pub(super) fn record(&mut self, binding: Binding) -> Result<(), String> {
        let (session, index, origin, pane, session_id, window_id, link_id) = binding;
        let slot = *self
            .slots
            .get(&(session, index, origin))
            .ok_or("missing restored source slot")?;
        self.store.workspace_bind(
            &self.source,
            &self.digest,
            &self.boot,
            &[(slot, session_id, window_id, index, pane, link_id)],
        )
    }
}

/// Slots of `digest` a person closed in `boot`, bound or not, and the
/// session each slot bound in `boot` was created in.
pub(super) fn boot_closures(
    socket: &str,
    snapshot: &Snapshot,
    digest: &str,
    boot: &str,
) -> Result<
    (
        std::collections::HashSet<usize>,
        std::collections::HashMap<usize, String>,
    ),
    String,
> {
    let Some(source) = &snapshot.source else {
        return Ok(Default::default());
    };
    if crate::managed::operation_store_status(Path::new(socket))?.is_none() {
        return Ok(Default::default());
    }
    Store::open(&canonical_socket(socket)?)?.workspace_boot_closures(
        &source.server_key,
        digest,
        boot,
    )
}

pub(super) fn filtered(
    socket: &str,
    snapshot: &Snapshot,
    digest: &str,
) -> Result<Snapshot, String> {
    let mut filtered = snapshot.clone();
    let Some(source) = &snapshot.source else {
        return Ok(filtered);
    };
    if crate::managed::operation_store_status(Path::new(socket))?.is_none() {
        return Ok(filtered);
    }
    let store = Store::open(&canonical_socket(socket)?)?;
    let (closed, slots) = store.workspace_closed(
        &source.server_key,
        snapshot.boot.as_deref().unwrap_or(""),
        digest,
        snapshot.close_sequence,
    )?;
    // A tagged pane closed before it was bound. When it was the first pane
    // of its window, restore had just created that window and the person
    // closed it, so none of the window comes back.
    let tagged = store.workspace_closed_tags(&source.server_key, digest)?;
    // A person closed a session restore made. The slots of that saved
    // session the boot never created, such as windows an interrupted helper
    // had not reached, do not come back on their own.
    let (session_closed, bound) = store.workspace_closed_sessions(&source.server_key, digest)?;
    let mut unmade = std::collections::HashSet::new();
    let mut next = 0;
    for session in &snapshot.sessions {
        let count: usize = session.windows.iter().map(|w| w.panes.len()).sum();
        let range = next..next + count;
        let boots: std::collections::HashSet<&str> = session_closed
            .iter()
            .filter(|(_, slot)| range.contains(slot))
            .map(|(boot, _)| boot.as_str())
            .collect();
        unmade.extend(range.clone().filter(|&slot| {
            boots
                .iter()
                .any(|boot| !bound.contains(&((*boot).to_owned(), slot)))
        }));
        next += count;
    }
    let contains =
        |kind: &str, target: &str| closed.contains(&(kind.to_owned(), target.to_owned()));
    let mut slot = 0;
    for session in &mut filtered.sessions {
        for window in &mut session.windows {
            let window_closed = tagged.contains(&slot);
            let before = window.panes.len();
            window.panes.retain(|pane| {
                let keep = !window_closed
                    && !contains("pane", &pane.origin)
                    && !contains("linkpane", &format!("{}:{}", window.link, pane.origin))
                    && !slots.contains(&slot)
                    && !tagged.contains(&slot)
                    && !unmade.contains(&slot);
                slot += 1;
                keep
            });
            if window.panes.len() != before {
                window.layout.clear();
            }
        }
        session.windows.retain(|w| !w.panes.is_empty());
    }
    filtered.sessions.retain(|s| !s.windows.is_empty());
    Ok(filtered)
}
