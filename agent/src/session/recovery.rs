//! Durable native resume into an explicitly reserved pane. Layout restoration
//! uses the same entry point as a retry of an individual failed restore slot.

use super::*;
use crate::managed::RestorePlacement;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Serializes recovery's load-and-pin with autosave's pin-check-and-prune.
/// A busy writer can defer pruning; a resume retries before any effect.
pub(super) fn storage_lock(socket: &str) -> Result<Option<File>, String> {
    private_lock(socket, "storage")
}

/// Held by the startup helper and by a layout resume for their whole run, so
/// a resume cannot run beside a helper that is still placing or launching.
pub(super) fn startup_lock(socket: &str) -> Result<Option<File>, String> {
    private_lock(socket, "startup")
}

fn private_lock(socket: &str, kind: &str) -> Result<Option<File>, String> {
    let source = Source::current(socket)?;
    let path = snapshot_dir()?.join(format!(".workspace-{kind}-{}.lock", source.server_key));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    // SAFETY: geteuid has no preconditions; file owns the descriptor used below.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(format!(
            "workspace {kind} lock must be a private regular file you own"
        ));
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        return if error.kind() == ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(error.to_string())
        };
    }
    Ok(Some(file))
}

pub(super) fn snapshot(name: &str, socket: &str) -> Result<(PathBuf, Snapshot, String), String> {
    let path = snapshot_dir()?.join(format!("{}.json", valid_name(name)?));
    let snapshot = load(&path)?;
    let path = path.canonicalize().map_err(|error| error.to_string())?;
    if snapshot.source.as_ref() != Some(&Source::current(socket)?) {
        return Err("snapshot belongs to another server or has no verified source; use manual layout restore".into());
    }
    let bytes = serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?;
    let digest = format!("{:x}", Sha256::digest(bytes));
    Ok((path, snapshot, digest))
}

pub(super) fn slot_id(digest: &str, index: usize) -> String {
    format!("workspace.{digest}.{index}")
}

pub(super) fn operation_id(digest: &str, index: usize) -> String {
    format!("workspace.{}.{index}", &digest[..32])
}

pub(super) fn protected_snapshots(socket: &str) -> Result<HashSet<PathBuf>, String> {
    let manager = Manager::new(PathBuf::from(socket), None)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime
        .block_on(manager.workspace_recovery_snapshots())
        .map(|paths| {
            paths
                .into_iter()
                .map(PathBuf::from)
                .map(|path| path.canonicalize().unwrap_or(path))
                .collect()
        })
}

pub(super) fn entries(socket: &str) -> Result<Vec<Value>, String> {
    let manager = Manager::new(PathBuf::from(socket), None)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    runtime.block_on(manager.workspace_recovery_entries())
}

/// Retain the expected native reference while its reserved pane is empty or
/// its resumed process has not yet reported a verified session. Identity and
/// reservation checks prevent carrying it into a user-replaced pane.
pub(super) fn held_native(socket: &str) -> Result<HashMap<String, (NativeResume, String)>, String> {
    let server = Server::locate(Some(socket))?;
    let boot = masil(&server, &["display-message", "-p", "#{masil_core_boot_id}"])?;
    let source = Source::current(socket)?;
    let mut held = HashMap::new();
    let panes = masil(
        &server,
        &[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\u{1f}#{masil_pty_generation}\u{1f}#{@masil-restore-slot}\u{1f}#{@masil-managed-agent}",
        ],
    )?;
    let current: HashMap<_, _> = panes
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(SEP).collect();
            (fields.len() == 4).then(|| (fields[0], fields))
        })
        .collect();
    for entry in entries(socket)? {
        if entry["boot"].as_str() != Some(boot.trim()) {
            continue;
        }
        let (Some(path), Some(index), Some(pane), Some(detail)) = (
            entry["path"].as_str(),
            entry["index"].as_u64(),
            entry["pane_id"].as_str(),
            entry["detail"].as_str(),
        ) else {
            continue;
        };
        if index >= MAX_PANES as u64 || crate::pane_id(pane).is_err() {
            continue;
        }
        let Ok(detail) = serde_json::from_str::<Value>(detail) else {
            continue;
        };
        let Some(slot) = detail["restore_slot"].as_str() else {
            continue;
        };
        let generation = detail["outcome"]["generation"]
            .as_str()
            .or_else(|| detail["generation"].as_str())
            .unwrap_or_default();
        let Some(fields) = current.get(pane) else {
            continue;
        };
        if fields[2] != slot {
            continue;
        }
        let metadata: Value = serde_json::from_str(fields[3]).unwrap_or(Value::Null);
        let same_run = entry["run"]
            .as_str()
            .is_some_and(|run| metadata["run"].as_str() == Some(run))
            && metadata["boot"].as_str() == Some(boot.trim())
            && metadata["generation"].as_str() == Some(fields[1]);
        if fields[1] != generation && !same_run {
            continue;
        }
        let Ok(saved) = load(Path::new(path)) else {
            continue;
        };
        if saved.source.as_ref() != Some(&source) {
            continue;
        }
        let Some(saved_pane) = saved
            .sessions
            .iter()
            .flat_map(|s| &s.windows)
            .flat_map(|w| &w.panes)
            .nth(index as usize)
        else {
            continue;
        };
        let Some(mut native) = saved_pane.native.clone() else {
            continue;
        };
        native.pending = true;
        if same_run {
            if let Some(name) = metadata["name"].as_str() {
                native.name = name.to_owned();
            }
            native.boot = boot.trim().to_owned();
            native.generation = fields[1].to_owned();
            native.run = entry["run"].as_str().unwrap_or_default().to_owned();
        }
        held.entry(pane.to_owned())
            .or_insert((native, saved_pane.cwd.clone()));
    }
    Ok(held)
}

pub(super) fn slots(name: &str, socket: &str) -> Result<Value, String> {
    let (_, snapshot, digest) = snapshot(name, socket)?;
    let entries: Vec<_> = snapshot
        .sessions
        .iter()
        .flat_map(|session| &session.windows)
        .flat_map(|window| &window.panes)
        .enumerate()
        .filter_map(|(index, pane)| {
            pane.native.as_ref().map(|native| {
                json!({
                    "index": index, "restore_slot": slot_id(&digest, index),
                    "name": native.name, "provider": native.provider,
                    "native_session_ref": native.session_ref, "cwd": pane.cwd,
                })
            })
        })
        .collect();
    Ok(json!({"snapshot": name, "snapshot_digest": digest, "slots": entries}))
}

pub(super) fn resume_slot(
    server: &Server,
    socket: &str,
    name: &str,
    index: usize,
    pane_id: &str,
    generation: &str,
) -> Result<Value, String> {
    resume_slot_checked(server, socket, name, index, pane_id, generation, None)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resume_slot_checked(
    server: &Server,
    socket: &str,
    name: &str,
    index: usize,
    pane_id: &str,
    generation: &str,
    expected: Option<(&str, &str)>,
) -> Result<Value, String> {
    if policy::restore_mode(policy_value(server, policy::RESTORE_KEY)?.as_deref())?
        != policy::RestoreMode::Agents
    {
        return Err("native agent restore is disabled by the workspace policy".into());
    }
    let storage_guard =
        storage_lock(socket)?.ok_or("workspace storage is busy; retry before launching")?;
    let (path, snapshot, digest) = snapshot(name, socket)?;
    if expected.is_some_and(|(expected_digest, _)| digest != expected_digest) {
        return Err("identity_mismatch: the selected workspace snapshot changed".into());
    }
    let pane = snapshot
        .sessions
        .iter()
        .flat_map(|session| &session.windows)
        .flat_map(|window| &window.panes)
        .nth(index)
        .ok_or("snapshot has no such restore slot")?;
    let native = pane
        .native
        .as_ref()
        .ok_or("this slot has no structured native session; restore its layout only")?;
    policy::Exclusions::read(server)?;
    let placement = RestorePlacement {
        pane_id: pane_id.to_owned(),
        pty_generation: generation.to_owned(),
        restore_slot: slot_id(&digest, index),
    };
    placement.validate()?;
    let boot = masil(server, &["display-message", "-p", "#{masil_core_boot_id}"])?;
    let boot = boot.trim();
    if expected.is_some_and(|(_, expected_boot)| boot != expected_boot) {
        return Err("identity_mismatch: the workspace server restarted after selection".into());
    }
    let operation = operation_id(&digest, index);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let manager = Manager::new(PathBuf::from(socket), None)?;
    runtime.block_on(async {
        manager
            .record_workspace_restore(
                &digest,
                &path,
                index,
                &native.name,
                boot,
                &placement,
                &operation,
                None,
            )
            .await?;
        drop(storage_guard);
        // Re-read immediately before native admission. A policy hold is not a
        // failed launch and must not overwrite an existing receipt/run. The
        // pending claim still pins the original reference for future recovery.
        if let Some(reason) = policy::Exclusions::read(server)?.reason(&pane.cwd, &native.name) {
            return Ok(json!({"stage":"excluded","reason":reason,"index":index}));
        }
        let result = manager
            .start_restored_in_pane(
                &native.name,
                &native.provider,
                Path::new(&pane.cwd),
                // Original argv may contain a one-shot prompt or --print.
                // Keep it in the snapshot for inspection, never replay it.
                &[],
                &native.session_ref,
                &placement,
                boot,
                &operation,
            )
            .await;
        let outcome = match &result {
            Ok(value) => {
                let mut value = value.clone();
                value["original_arguments_held"] =
                    json!(native.original_args.as_deref().unwrap_or_default());
                value
            }
            Err(error) => json!({"stage": "unknown", "error": error}),
        };
        manager
            .record_workspace_restore(
                &digest,
                &path,
                index,
                &native.name,
                boot,
                &placement,
                &operation,
                Some(&outcome),
            )
            .await?;
        result.map(|_| outcome)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_bounded_and_slots_are_not_interchangeable() {
        let digest = "a".repeat(64);
        assert!(slot_id(&digest, MAX_PANES).len() <= 128);
        assert!(operation_id(&digest, MAX_PANES).len() <= 64);
        assert_ne!(slot_id(&digest, 0), slot_id(&digest, 1));
        assert_ne!(operation_id(&digest, 0), operation_id(&digest, 1));
    }
}
