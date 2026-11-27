//! Explicit deletion survives server shutdown. A core-owned helper writes
//! these records while the core keeps the server alive for the helper job.
use super::*;
use crate::managed::Store;

fn canonical_socket(socket: &str) -> Result<PathBuf, String> {
    Path::new(socket).canonicalize().map_err(|e| e.to_string())
}

pub(super) fn record(socket: &str, boot: &str, pairs: &[String]) -> Result<(), String> {
    if pairs.is_empty() || pairs.len() % 3 != 0 || pairs.len() > 384 {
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
    let (closed, slots) = Store::open(&canonical_socket(socket)?)?.workspace_closed(
        &source.server_key,
        snapshot.boot.as_deref().unwrap_or(""),
        digest,
        snapshot.close_sequence,
    )?;
    let contains =
        |kind: &str, target: &str| closed.contains(&(kind.to_owned(), target.to_owned()));
    let mut slot = 0;
    for session in &mut filtered.sessions {
        for window in &mut session.windows {
            let before = window.panes.len();
            window.panes.retain(|pane| {
                let keep = !contains("pane", &pane.origin)
                    && !contains("linkpane", &format!("{}:{}", window.link, pane.origin))
                    && !slots.contains(&slot);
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
