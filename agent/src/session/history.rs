//! Snapshot provenance and byte-bound previews for explicit manual restore.

use super::*;
use serde_json::{Value, json};

#[derive(Serialize)]
pub(super) struct Entry {
    pub name: String,
    pub kind: String,
    pub created_at_ms: Option<u64>,
    pub sessions: usize,
    pub panes: usize,
    pub source: String,
    pub digest: Option<String>,
    pub bytes: u64,
    pub error: Option<String>,
    #[serde(skip)]
    sort_ms: u64,
}

fn provenance(snapshot: &Snapshot, source: &Source) -> &'static str {
    match &snapshot.source {
        None => "legacy",
        Some(saved) if saved == source => "current",
        Some(_) => "foreign",
    }
}

pub(super) fn list(socket: &str) -> Result<Vec<Entry>, String> {
    let dir = snapshot_dir()?;
    let source = Source::current(socket)?;
    let mut entries = Vec::new();
    for name in list_snapshots(&dir)? {
        let path = dir.join(format!("{name}.json"));
        let metadata = fs::symlink_metadata(&path).ok();
        let bytes = metadata
            .as_ref()
            .filter(|m| m.is_file())
            .map_or(0, |m| m.len());
        let modified = metadata
            .and_then(|m| m.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_millis().min(u64::MAX as u128) as u64);
        let entry = match load_reviewed(&path) {
            Ok((snapshot, digest)) => {
                let (sessions, panes) = counts(&snapshot);
                Entry {
                    name,
                    kind: snapshot.kind.clone(),
                    created_at_ms: Some(snapshot.created_at_ms),
                    sessions,
                    panes,
                    source: provenance(&snapshot, &source).into(),
                    digest: Some(digest),
                    bytes,
                    error: None,
                    sort_ms: snapshot.created_at_ms,
                }
            }
            Err(error) => Entry {
                kind: if name.ends_with("-manual") {
                    "manual"
                } else {
                    "auto"
                }
                .into(),
                name,
                created_at_ms: None,
                sessions: 0,
                panes: 0,
                source: "unknown".into(),
                digest: None,
                bytes,
                error: Some(clean(&error)),
                sort_ms: modified,
            },
        };
        entries.push(entry);
    }
    entries.sort_by(|a, b| {
        b.sort_ms
            .cmp(&a.sort_ms)
            .then_with(|| order(&b.name).cmp(&order(&a.name)))
    });
    Ok(entries)
}

pub(super) fn usage(entries: &[Entry]) -> Value {
    let total = entries
        .iter()
        .fold(0u64, |sum, entry| sum.saturating_add(entry.bytes));
    let manual = entries
        .iter()
        .filter(|e| e.kind == "manual")
        .fold(0u64, |sum, entry| sum.saturating_add(entry.bytes));
    json!({"total_bytes":total,"manual_bytes":manual,"automatic_limit_bytes":retention::MAX_AUTO_BYTES,
        "warning":total > retention::MAX_AUTO_BYTES})
}

pub(super) fn load_checked(name: &str, expected: &str) -> Result<(String, Snapshot), String> {
    valid_name(name)?;
    let (snapshot, digest) = load_reviewed(&snapshot_dir()?.join(format!("{name}.json")))?;
    if digest != expected {
        return Err(
            "snapshot_changed: the selected snapshot changed; preview it again before restoring"
                .into(),
        );
    }
    Ok((name.to_owned(), snapshot))
}

pub(super) fn preview(
    server: &Server,
    socket: &str,
    name: &str,
    expected: Option<&str>,
) -> Result<Value, String> {
    valid_name(name)?;
    let (snapshot, digest) = load_reviewed(&snapshot_dir()?.join(format!("{name}.json")))?;
    if expected.is_some_and(|expected| expected != digest) {
        return Err(
            "snapshot_changed: the selected snapshot changed; return to the snapshot list".into(),
        );
    }
    let source = Source::current(socket)?;
    let plan = plan_restore(server, &snapshot)?;
    let native_resumes = plan
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .filter(|pane| pane.will_run && pane.resume.is_some())
        .count();
    Ok(json!({
        "stage":"preview","snapshot":name,"digest":digest,
        "source":provenance(&snapshot, &source),"source_identity":snapshot.source,
        "kind":snapshot.kind,"created_at_ms":snapshot.created_at_ms,
        "ordinary_commands":plan.counts.commands.saturating_sub(native_resumes),
        "counts":plan.counts,"native_resumes":native_resumes,"sessions":plan.sessions,
    }))
}
