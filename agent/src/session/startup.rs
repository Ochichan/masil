//! Cold-server workspace restoration. The core holds implicit clients until
//! this helper returns; explicit core commands remain available to the helper.

use super::*;
use serde_json::{Value, json};

pub(super) const RESTORING: &str = "@masil-workspace-restoring";
const ATTEMPT_BOOT: &str = "@masil-workspace-startup-boot";
pub(super) const REPORT: &str = "@masil-workspace-restore-report";

fn set(server: &Server, key: &str, value: &str) -> Result<(), String> {
    masil(server, &["set-option", "-gq", key, value]).map(drop)
}

fn selected(socket: &str) -> Result<Option<String>, String> {
    let dir = snapshot_dir()?;
    let source = Source::current(socket)?;
    // A layout interrupted before completion must keep its original source.
    // Per-agent failures instead travel with their reserved pane in autosaves.
    for entry in recovery::entries(socket)? {
        if entry["stage"] != "layout_pending" {
            continue;
        }
        let Some(path) = entry["path"].as_str().map(Path::new) else {
            continue;
        };
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if valid_name(name).is_ok() && load(path).is_ok_and(|s| s.source.as_ref() == Some(&source))
        {
            return Ok(Some(name.to_owned()));
        }
    }
    let mut newest: Option<(u64, String)> = None;
    for name in list_snapshots(&dir)? {
        let Ok(snapshot) = load(&dir.join(format!("{name}.json"))) else {
            continue;
        };
        if snapshot.source.as_ref() != Some(&source) {
            continue;
        }
        if newest
            .as_ref()
            .is_none_or(|(time, _)| snapshot.created_at_ms > *time)
        {
            newest = Some((snapshot.created_at_ms, name));
        }
    }
    Ok(newest.map(|(_, name)| name))
}

pub(super) fn prepare(
    plan: &mut RestorePlan,
    snapshot: &Snapshot,
    mode: policy::RestoreMode,
    digest: &str,
) {
    let slots: HashMap<_, _> = snapshot
        .sessions
        .iter()
        .flat_map(|s| {
            s.windows.iter().flat_map(move |w| {
                w.panes.iter().map(move |p| {
                    (
                        (s.name.as_str(), w.index, p.origin.as_str()),
                        p.native.is_some(),
                    )
                })
            })
        })
        .enumerate()
        .map(|(index, (key, native))| (key, (index, native)))
        .collect();
    plan.counts.commands = 0;
    for session in &mut plan.sessions {
        for window in &mut session.windows {
            for pane in &mut window.panes {
                pane.command = None;
                pane.command_allowed = false;
                pane.will_run = false;
                pane.resume = None;
                if let Some((index, true)) =
                    slots.get(&(session.name.as_str(), window.index, pane.origin.as_str()))
                    && mode != policy::RestoreMode::Off
                {
                    pane.reservation = Some((*index, recovery::slot_id(digest, *index)));
                }
            }
        }
    }
}

pub(super) fn run(server: &Server, socket: &str) -> Result<Value, String> {
    let mode = policy::restore_mode(policy_value(server, policy::RESTORE_KEY)?.as_deref())?;
    if mode == policy::RestoreMode::Off
        || policy_value(server, "@masil-ui")?.as_deref() == Some("off")
    {
        return Ok(json!({"stage":"disabled"}));
    }
    // Reject invalid explicit exclusions before creating any layout or claims.
    // Each launch reads them again, so edits during startup also take effect.
    policy::Exclusions::read(server)?;
    let _startup_guard =
        recovery::startup_lock(socket)?.ok_or("workspace startup is already running")?;
    let storage_guard =
        recovery::storage_lock(socket)?.ok_or("workspace storage is busy; startup has not run")?;
    let boot = masil(server, &["display-message", "-p", "#{masil_core_boot_id}"])?;
    let boot = boot.trim();
    if policy_value(server, ATTEMPT_BOOT)?.as_deref() == Some(boot) {
        return Err(
            "workspace startup was already attempted in this boot; inspect its restore report"
                .into(),
        );
    }
    // Never replace a session created by a person or their configuration.
    if let Ok(existing) = masil(server, &["list-sessions", "-F", "#{session_id}"]) {
        if let Some(id) = existing.lines().next() {
            return Ok(json!({"stage":"restored","session_id":id}));
        }
    }
    let Some(name) = selected(socket)? else {
        return Ok(json!({"stage":"empty"}));
    };
    let (path, snapshot, digest) = recovery::snapshot(&name, socket)?;
    let store_socket = Path::new(socket)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let filtered = lifecycle::filtered(socket, &snapshot, &digest)?;
    if filtered.sessions.is_empty() {
        return Ok(json!({"stage":"empty","snapshot":name,"closed":true}));
    }
    let mut plan = plan_restore(server, &filtered)?;
    prepare(&mut plan, &snapshot, mode, &digest);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let manager = Manager::new(PathBuf::from(socket), None)?;
    runtime.block_on(manager.record_workspace_layout(&digest, &path, boot, "layout_pending"))?;
    set(server, ATTEMPT_BOOT, boot)?;
    set(server, RESTORING, "on")?;
    let mut report = Report {
        workspace: Some(lifecycle::BindingWriter::new(
            &store_socket,
            &snapshot,
            &digest,
            boot,
        )?),
        ..Report::default()
    };
    let mut origins = HashSet::new();
    for session in &plan.sessions {
        match restore_session(
            server,
            Path::new(socket),
            session,
            &mut origins,
            &mut report,
        ) {
            Ok(()) => report.restored.push(session.name.clone()),
            Err(error) => report.errors.push(format!("{}: {error}", session.name)),
        }
    }
    // No automatic shell commands or legacy resume strings may enter typing.
    debug_assert!(report.typing.is_empty());
    // Pin every reserved logical target before releasing the layout fence,
    // including layout-only slots and launches refused before admission.
    let native: Vec<_> = snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .collect();
    for (index, pane, generation) in &report.reservations {
        let placement = crate::managed::RestorePlacement {
            pane_id: pane.clone(),
            pty_generation: generation.clone(),
            restore_slot: recovery::slot_id(&digest, *index),
        };
        runtime.block_on(
            manager.record_workspace_restore(
                &digest,
                &path,
                *index,
                &native[*index]
                    .native
                    .as_ref()
                    .ok_or("missing native reservation")?
                    .name,
                boot,
                &placement,
                &recovery::operation_id(&digest, *index),
                None,
            ),
        )?;
    }
    drop(storage_guard);
    let mut failed = report.errors.len();
    let mut resumed = 0;
    let mut excluded = Vec::new();
    for (index, pane, generation) in &report.reservations {
        if mode != policy::RestoreMode::Agents {
            continue;
        }
        match recovery::resume_slot(server, socket, &name, *index, pane, generation) {
            Ok(outcome)
                if matches!(
                    outcome["stage"].as_str(),
                    Some("process_started" | "already_running")
                ) =>
            {
                resumed += 1
            }
            Ok(outcome) if outcome["stage"] == "excluded" => {
                excluded.push(json!({"index":index,"reason":outcome["reason"]}));
            }
            Ok(outcome) => {
                failed += 1;
                report
                    .errors
                    .push(format!("slot {index}: {}", outcome["stage"]));
            }
            Err(error) => {
                failed += 1;
                report.errors.push(format!("slot {index}: {error}"));
            }
        }
    }
    let layout_complete = report.restored.len() == plan.sessions.len();
    if layout_complete {
        runtime.block_on(manager.record_workspace_layout(&digest, &path, boot, "ready"))?;
        set(server, RESTORING, "off")?;
    }
    let preferred = plan
        .sessions
        .iter()
        .filter(|s| report.restored.contains(&s.name))
        .max_by_key(|s| s.last_attached);
    let id = preferred.and_then(|s| {
        masil(
            server,
            &[
                "display-message",
                "-p",
                "-t",
                &format!("={}:", s.target_name),
                "#{session_id}",
            ],
        )
        .ok()
    });
    let result = match id {
        Some(id) => json!({"stage":"restored","session_id":id.trim(),"snapshot":name,
            "resumed":resumed,"failed":failed,"excluded":excluded.len(),
            "layout_complete":layout_complete}),
        None => json!({"stage":"failed","snapshot":name,"failed":failed}),
    };
    let mut detail = result.clone();
    detail["excluded_slots"] = json!(excluded.iter().take(32).collect::<Vec<_>>());
    detail["errors"] = json!(
        report
            .errors
            .iter()
            .take(8)
            .map(|s| s.chars().take(200).collect::<String>())
            .collect::<Vec<_>>()
    );
    set(server, REPORT, &detail.to_string())?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_never_keeps_saved_shell_commands_or_legacy_resume_typing() {
        let mut window = super::super::tests::saved_window(false);
        window.panes[0].command = Some(vec!["dangerous-command".into()]);
        let snapshot = Snapshot {
            version: VERSION,
            boot: None,
            close_sequence: 0,
            source: None,
            created_at_ms: 0,
            kind: "auto".into(),
            sessions: vec![SavedSession {
                origin: String::new(),
                name: "work".into(),
                last_attached: 0,
                active_window: 1,
                windows: vec![window],
            }],
        };
        let mut plan = RestorePlan {
            counts: RestoreCounts {
                sessions: 1,
                panes: 1,
                commands: 1,
            },
            sessions: vec![RestoreSessionPlan {
                name: "work".into(),
                action: "create".into(),
                target_name: "work".into(),
                active_window: 1,
                last_attached: 0,
                windows: vec![RestoreWindowPlan {
                    index: 1,
                    name: "w".into(),
                    layout_fallback: false,
                    columns: false,
                    layout: String::new(),
                    zoomed: false,
                    width: 80,
                    height: 24,
                    panes: vec![RestorePanePlan {
                        cwd: "/tmp".into(),
                        cwd_exists: true,
                        command: Some(vec!["dangerous-command".into()]),
                        command_allowed: true,
                        will_run: true,
                        resume: Some(vec!["provider".into()]),
                        effective_cwd: "/tmp".into(),
                        title: String::new(),
                        active: true,
                        origin: "%0".into(),
                        reservation: None,
                    }],
                }],
            }],
        };
        prepare(
            &mut plan,
            &snapshot,
            policy::RestoreMode::Layout,
            &"a".repeat(64),
        );
        let pane = &plan.sessions[0].windows[0].panes[0];
        assert!(pane.command.is_none() && pane.resume.is_none() && pane.reservation.is_none());
        assert_eq!(plan.counts.commands, 0);
    }
}
