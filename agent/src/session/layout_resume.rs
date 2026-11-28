//! Finish a workspace layout whose startup helper stopped before it was
//! complete. The helper tags every pane it creates with its restore slot
//! (`@masil-restore-binding`), so this pass adopts those panes, creates only
//! the missing ones and leaves a window alone once a person has changed it.
//! It never selects, zooms or types into a window that existed before it ran.

use super::*;
use serde_json::{Value, json};

/// Refused windows listed in the result and the restore report.
const MAX_REFUSED: usize = 32;

#[derive(Clone, Debug, PartialEq)]
struct LivePane {
    pane: String,
    session: String,
    window: String,
    index: i64,
    link: String,
    tag: String,
    floating: bool,
    slot: String,
    generation: String,
    arranged: bool,
}

fn inventory(server: &Server) -> Result<Vec<LivePane>, String> {
    let output = masil(
        server,
        &[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\u{1f}#{session_id}\u{1f}#{window_id}\u{1f}#{window_index}\u{1f}#{masil_workspace_link_id}\u{1f}#{@masil-restore-binding}\u{1f}#{pane_floating_flag}\u{1f}#{@masil-restore-slot}\u{1f}#{masil_pty_generation}\u{1f}#{@masil-restore-arranged}",
        ],
    )?;
    output
        .lines()
        .map(|line| {
            let f = fields(line, 10).ok_or("invalid pane inventory")?;
            Ok(LivePane {
                pane: f[0].to_owned(),
                session: f[1].to_owned(),
                window: f[2].to_owned(),
                index: f[3].parse().map_err(|_| "invalid window index")?,
                link: f[4].to_owned(),
                tag: f[5].to_owned(),
                floating: f[6] == "1",
                slot: f[7].to_owned(),
                generation: f[8].to_owned(),
                arranged: f[9] == "1",
            })
        })
        .collect()
}

/// Where a saved window stands in the server.
#[derive(Debug, PartialEq)]
enum Placement {
    /// No pane of the window exists.
    Create,
    /// The window exists with its first `from` panes. `arrange` is set when
    /// panes are missing or the saved layout was never applied.
    Existing {
        window: String,
        index: i64,
        from: usize,
        arrange: bool,
    },
    Refused(&'static str),
}

/// The session holding a saved session's tagged panes. Tagged panes in more
/// than one session mean a person moved or linked them.
fn place_session(
    tags: &HashSet<String>,
    live: &[LivePane],
) -> Result<Option<String>, &'static str> {
    let sessions: HashSet<&str> = live
        .iter()
        .filter(|p| tags.contains(&p.tag))
        .map(|p| p.session.as_str())
        .collect();
    match sessions.len() {
        0 => Ok(None),
        1 => Ok(sessions.into_iter().next().map(str::to_owned)),
        _ => Err("session_changed"),
    }
}

/// `tags` are the window's slot tags in saved order. `layout` is false when
/// the saved layout is gone, as it is after a pane of the window was closed.
fn place_window(tags: &[String], layout: bool, session: &str, live: &[LivePane]) -> Placement {
    let tagged: Vec<&LivePane> = live.iter().filter(|p| tags.contains(&p.tag)).collect();
    let Some(first) = tagged.first() else {
        return Placement::Create;
    };
    if tagged
        .iter()
        .any(|p| p.window != first.window || p.session != session)
    {
        return Placement::Refused("window_changed");
    }
    let panes: Vec<&LivePane> = live.iter().filter(|p| p.window == first.window).collect();
    let from = panes.len();
    // The helper creates a window's panes in saved order, so only the first
    // ones can exist, each once, and nobody else's pane may be among them.
    let mut seen = HashSet::new();
    if from > tags.len()
        || panes.iter().any(|p| {
            p.session != session || !tags[..from].contains(&p.tag) || !seen.insert(p.tag.as_str())
        })
    {
        return Placement::Refused("window_changed");
    }
    // The helper had not finished the window: panes are missing, or it
    // stopped before applying the saved layout. A whole, arranged window is
    // left as it is, floating panes included.
    let arrange = from < tags.len() || panes.iter().any(|p| !p.arranged);
    // Missing panes cannot be placed without the saved layout, which is gone
    // once a pane of the window was closed. A whole window is tiled instead.
    if from < tags.len() && !layout {
        return Placement::Refused("window_changed");
    }
    Placement::Existing {
        window: first.window.clone(),
        index: first.index,
        from,
        arrange,
    }
}

/// The first slot of a session this boot created: every pane the helper made
/// is either bound or, when it closed before that, recorded by its tag.
fn first_created(
    range: std::ops::Range<usize>,
    closed: &HashSet<usize>,
    bound: &std::collections::HashMap<usize, String>,
) -> Option<usize> {
    range
        .into_iter()
        .find(|slot| closed.contains(slot) || bound.contains_key(slot))
}

fn free_name(name: &str, existing: &HashSet<String>) -> String {
    if !existing.contains(name) {
        return name.to_owned();
    }
    let mut candidate = format!("{name}-restored");
    let mut n = 2;
    while existing.contains(&candidate) {
        candidate = format!("{name}-restored{n}");
        n += 1;
    }
    candidate
}

/// The snapshot whose layout this boot's startup left pending.
fn pending_layout(socket: &str, boot: &str) -> Result<Option<String>, String> {
    for entry in recovery::entries(socket)? {
        if entry["index"].as_u64() != Some(MAX_PANES as u64)
            || entry["stage"] != "layout_pending"
            || entry["boot"].as_str() != Some(boot)
        {
            continue;
        }
        if let Some(name) = entry["path"]
            .as_str()
            .map(Path::new)
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
        {
            return Ok(Some(name.to_owned()));
        }
    }
    Ok(None)
}

/// Titles for panes this pass created, and the saved active pane and zoom for
/// a window it created whole.
fn finish_created(
    server: &Server,
    window: &RestoreWindowPlan,
    from: usize,
    ids: &[String],
    whole: bool,
) {
    let mut active = None;
    for (pane, id) in window.panes[from..].iter().zip(ids) {
        if !pane.title.is_empty() {
            let _ = masil(
                server,
                &["select-pane", "-t", id, "-T", &literal(&pane.title)],
            );
        }
        if pane.active {
            active = Some(id);
        }
    }
    if let Some(id) = active.filter(|_| whole) {
        let _ = masil(server, &["select-pane", "-t", id]);
        if window.zoomed && !window.columns {
            let _ = masil(server, &["resize-pane", "-Z", "-t", id]);
        }
    }
}

pub(super) fn run(
    server: &Server,
    socket: &str,
    digest: &str,
    expected_boot: &str,
) -> Result<Value, String> {
    let mode = policy::restore_mode(policy_value(server, policy::RESTORE_KEY)?.as_deref())?;
    if mode == policy::RestoreMode::Off
        || policy_value(server, "@masil-ui")?.as_deref() == Some("off")
    {
        return Err("layout_refused: workspace restore is off".into());
    }
    let _startup_guard = recovery::startup_lock(socket)?
        .ok_or("startup_running: workspace startup or another layout resume is still running")?;
    let closes = lifecycle::settled_closes(server)?;
    let storage_guard = recovery::storage_lock(socket)?
        .ok_or("workspace storage is busy; retry the layout resume")?;
    let boot = masil(server, &["display-message", "-p", "#{masil_core_boot_id}"])?;
    let boot = boot.trim().to_owned();
    if boot != expected_boot {
        return Err("identity_mismatch: workspace server changed after selection".into());
    }
    let name = pending_layout(socket, &boot)?
        .ok_or("layout_absent: no layout restore is pending in this server boot")?;
    let (path, snapshot, actual) = recovery::snapshot(&name, socket)?;
    if actual != digest {
        return Err("identity_mismatch: the pending workspace snapshot changed".into());
    }
    let store_socket = Path::new(socket)
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let filtered = lifecycle::filtered(socket, &snapshot, digest)?;
    let mut plan = plan_restore(server, &filtered)?;
    startup::prepare(&mut plan, &snapshot, mode, digest);
    let writer = lifecycle::BindingWriter::new(&store_socket, &snapshot, digest, &boot)?;
    // Slot index of every planned pane, by session and window.
    let mut slots: Vec<Vec<Vec<usize>>> = Vec::new();
    for session in &plan.sessions {
        let mut windows = Vec::new();
        for window in &session.windows {
            windows.push(
                window
                    .panes
                    .iter()
                    .map(|pane| writer.slot(&session.name, window.index, &pane.origin))
                    .collect::<Option<Vec<_>>>()
                    .ok_or("missing restored source slot")?,
            );
        }
        slots.push(windows);
    }
    let tag = |slot: usize| recovery::slot_id(digest, slot);
    // A session whose first pane was closed in this boot has no tagged pane
    // left. When the session that pane was created in is gone, the person
    // closed the session restore made, and its windows that were never
    // created do not bring it back. When it is still there, or nothing says
    // which session it was, the person changed it: its windows are refused.
    let (closed, bound_sessions) = lifecycle::boot_closures(socket, &snapshot, digest, &boot)?;
    // Each saved session's slot range. The helper builds from the filtered
    // plan, so the first pane it created can be a later slot.
    let mut ranges = std::collections::HashMap::new();
    let mut next = 0;
    for session in &snapshot.sessions {
        let count = session.windows.iter().map(|w| w.panes.len()).sum::<usize>();
        ranges.insert(session.name.as_str(), next..next + count);
        next += count;
    }
    let live = inventory(server)?;
    // A close after the wait is not in the store yet, and its pane is
    // already missing from the inventory: it would look never created.
    if lifecycle::close_state(server)? != (false, closes) {
        return Err(
            "closes_pending: a workspace close arrived during the layout resume; retry it".into(),
        );
    }
    let before: HashSet<String> = live.iter().map(|p| p.pane.clone()).collect();
    let mut names: HashSet<String> = masil(server, &["list-sessions", "-F", "#{session_name}"])?
        .lines()
        .map(str::to_owned)
        .collect();
    let mut report = Report {
        workspace: Some(writer),
        ..Report::default()
    };
    let mut refused: Vec<(usize, usize, &'static str)> = Vec::new();
    let mut origins = HashSet::new();
    for (s, session) in plan.sessions.iter_mut().enumerate() {
        let session_tags: HashSet<String> = slots[s].iter().flatten().map(|&i| tag(i)).collect();
        let sid = match place_session(&session_tags, &live) {
            Err(reason) => {
                refused.extend((0..session.windows.len()).map(|w| (s, w, reason)));
                continue;
            }
            Ok(None)
                if let Some(first) = ranges
                    .get(session.name.as_str())
                    .and_then(|range| first_created(range.clone(), &closed, &bound_sessions))
                    && closed.contains(&first) =>
            {
                match bound_sessions.get(&first) {
                    Some(id) if !live.iter().any(|p| &p.session == id) => {}
                    _ => refused
                        .extend((0..session.windows.len()).map(|w| (s, w, "session_changed"))),
                }
                continue;
            }
            Ok(None) => {
                session.target_name = free_name(&session.name, &names);
                names.insert(session.target_name.clone());
                if let Err(error) = restore_session(
                    server,
                    Path::new(socket),
                    session,
                    &mut origins,
                    &mut report,
                ) {
                    report.errors.push(format!("{}: {error}", session.name));
                }
                continue;
            }
            Ok(Some(sid)) => sid,
        };
        let session = &*session;
        let placements: Vec<Placement> = session
            .windows
            .iter()
            .zip(&slots[s])
            .map(|(window, slots)| {
                let tags: Vec<String> = slots.iter().map(|&i| tag(i)).collect();
                place_window(&tags, !window.layout.is_empty(), &sid, &live)
            })
            .collect();
        let mut used: HashSet<i64> = live
            .iter()
            .filter(|p| p.session == sid)
            .map(|p| p.index)
            .collect();
        // The helper moves a session's first window to its saved index right
        // after creating the session; finish that move when it was cut off,
        // which leaves the session with that one window.
        let windows: HashSet<&str> = live
            .iter()
            .filter(|p| p.session == sid)
            .map(|p| p.window.as_str())
            .collect();
        if let (
            Some(window),
            Some(Placement::Existing {
                window: id, index, ..
            }),
        ) = (session.windows.first(), placements.first())
            && windows.len() == 1
            && *index != window.index
            && !used.contains(&window.index)
        {
            match masil(
                server,
                &[
                    "move-window",
                    "-s",
                    id,
                    "-t",
                    &format!("{sid}:{}", window.index),
                ],
            ) {
                Ok(_) => {
                    used.remove(index);
                    used.insert(window.index);
                }
                Err(error) => report
                    .errors
                    .push(format!("{}:{}: {error}", session.name, window.index)),
            }
        }
        for (w, (window, placement)) in session.windows.iter().zip(&placements).enumerate() {
            let label = format!("{}:{}", session.target_name, window.index);
            let result = match placement {
                Placement::Refused(reason) => {
                    refused.push((s, w, reason));
                    continue;
                }
                Placement::Existing { arrange: false, .. } => continue,
                Placement::Create if used.contains(&window.index) => {
                    refused.push((s, w, "window_index_in_use"));
                    continue;
                }
                Placement::Create => {
                    used.insert(window.index);
                    let target = format!("{sid}:{}", window.index);
                    create_window(server, &target, session, window, &mut report).and_then(
                        |output| {
                            let id = output.split(SEP).next().unwrap_or_default().to_owned();
                            let mut ids = vec![id];
                            ids.extend(add_window_panes(
                                server,
                                &target,
                                session,
                                window,
                                1,
                                &mut report,
                            )?);
                            arrange_window(
                                server,
                                Path::new(socket),
                                &target,
                                &label,
                                window,
                                &mut report,
                            );
                            finish_created(server, window, 0, &ids, true);
                            Ok(())
                        },
                    )
                }
                Placement::Existing {
                    window: id, from, ..
                } => add_window_panes(server, id, session, window, *from, &mut report).map(|ids| {
                    arrange_window(server, Path::new(socket), id, &label, window, &mut report);
                    finish_created(server, window, *from, &ids, false);
                }),
            };
            if let Err(error) = result {
                report.errors.push(format!("{label}: {error}"));
            }
        }
    }
    // Bind, mark and pin every tagged pane of a window that was not refused.
    let live = inventory(server)?;
    let refused_windows: HashSet<(usize, usize)> =
        refused.iter().map(|&(s, w, _)| (s, w)).collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let manager = Manager::new(PathBuf::from(socket), None)?;
    let native: Vec<_> = snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .collect();
    // Slots this boot already placed, which the helper may have launched since:
    // a launch changes the pane's generation, so they are never pinned again.
    let shared = format!("workspace:{digest}");
    let placed: HashSet<u64> = runtime
        .block_on(manager.workspace_report_records())?
        .iter()
        .filter(|r| {
            r["snapshot_sha"] == shared.as_str()
                && r["boot"] == boot.as_str()
                && r["pane_id"].is_string()
        })
        .filter_map(|r| r["index"].as_u64())
        .collect();
    let mut allowed = HashSet::new();
    let mut refused_slots = 0;
    for (s, session) in plan.sessions.iter().enumerate() {
        for (w, window) in session.windows.iter().enumerate() {
            for (pane, &slot) in window.panes.iter().zip(&slots[s][w]) {
                let reference = native[slot].native.as_ref();
                if let Some(&(_, _, reason)) = refused.iter().find(|r| (r.0, r.1) == (s, w)) {
                    if let (Some(reference), Some(_)) = (reference, &pane.reservation) {
                        refused_slots += 1;
                        if let Err(error) = runtime.block_on(manager.record_workspace_refused(
                            digest,
                            &path,
                            slot,
                            &reference.name,
                            &boot,
                            reason,
                        )) {
                            report.errors.push(format!("slot {slot}: {error}"));
                        }
                    }
                    continue;
                }
                debug_assert!(!refused_windows.contains(&(s, w)));
                let wanted = tag(slot);
                let Some(found) = live.iter().find(|p| p.tag == wanted) else {
                    continue;
                };
                if let Some(writer) = &mut report.workspace
                    && let Err(error) = writer.record((
                        session.name.clone(),
                        window.index,
                        pane.origin.clone(),
                        found.pane.clone(),
                        found.session.clone(),
                        found.window.clone(),
                        found.link.clone(),
                    ))
                {
                    report.errors.push(format!("slot {slot}: {error}"));
                    continue;
                }
                let (Some(reference), Some((_, slot_id))) = (reference, &pane.reservation) else {
                    continue;
                };
                if placed.contains(&(slot as u64)) {
                    allowed.insert(slot as u64);
                    continue;
                }
                if found.slot.is_empty()
                    && let Err(error) = masil(
                        server,
                        &[
                            "set-option",
                            "-p",
                            "-t",
                            &found.pane,
                            "@masil-restore-slot",
                            slot_id,
                        ],
                    )
                {
                    report.errors.push(format!("slot {slot}: {error}"));
                    continue;
                }
                if !found.slot.is_empty() && &found.slot != slot_id {
                    report
                        .errors
                        .push(format!("slot {slot}: the pane holds another restore slot"));
                    continue;
                }
                let placement = crate::managed::RestorePlacement {
                    pane_id: found.pane.clone(),
                    pty_generation: found.generation.clone(),
                    restore_slot: slot_id.clone(),
                };
                match runtime.block_on(manager.record_workspace_restore(
                    digest,
                    &path,
                    slot,
                    &reference.name,
                    &boot,
                    &placement,
                    &recovery::operation_id(digest, slot),
                    None,
                )) {
                    Ok(()) => {
                        allowed.insert(slot as u64);
                    }
                    Err(error) => report.errors.push(format!("slot {slot}: {error}")),
                }
            }
        }
    }
    drop(storage_guard);
    let created = live.iter().filter(|p| !before.contains(&p.pane)).count();
    let layout_errors = report.errors.len();
    let mut resumed = 0;
    let mut failed = 0;
    let mut excluded = 0;
    if mode == policy::RestoreMode::Agents && !allowed.is_empty() {
        // Only slots no launch was ever admitted for: a launch with an unknown
        // outcome keeps its key and is left to the report.
        let current = report::read(server, socket)?;
        let open: Vec<(usize, String, String)> = current["targets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| {
                t["digest"] == digest
                    && t["boot"] == boot.as_str()
                    && t["can_retry"] == true
                    && t["operation_state"].is_null()
                    && t["index"].as_u64().is_some_and(|i| allowed.contains(&i))
            })
            .filter_map(|t| {
                Some((
                    t["index"].as_u64()? as usize,
                    t["pane_id"].as_str()?.to_owned(),
                    t["generation"].as_str()?.to_owned(),
                ))
            })
            .collect();
        for (slot, pane, generation) in &open {
            match recovery::resume_slot_checked(
                server,
                socket,
                &name,
                *slot,
                pane,
                generation,
                Some((digest, &boot)),
            ) {
                Ok(outcome)
                    if matches!(
                        outcome["stage"].as_str(),
                        Some("process_started" | "already_running")
                    ) =>
                {
                    resumed += 1
                }
                Ok(outcome) if outcome["stage"] == "excluded" => excluded += 1,
                Ok(outcome) => {
                    failed += 1;
                    report
                        .errors
                        .push(format!("slot {slot}: {}", outcome["stage"]));
                }
                Err(error) => {
                    failed += 1;
                    report.errors.push(format!("slot {slot}: {error}"));
                }
            }
        }
    }
    // A layout with errors stays pending, and autosave stays off, so the next
    // cold start or resume still works from the original snapshot.
    let stage = if layout_errors > 0 {
        "layout_pending"
    } else if refused.is_empty() {
        "ready"
    } else {
        "layout_partial"
    };
    if layout_errors == 0 {
        runtime.block_on(manager.record_workspace_layout(digest, &path, &boot, stage))?;
        masil(server, &["set-option", "-gq", startup::RESTORING, "off"])?;
    }
    let refused: Vec<Value> = refused
        .iter()
        .take(MAX_REFUSED)
        .map(|&(s, w, reason)| {
            json!({
                "session": plan.sessions[s].name,
                "window": plan.sessions[s].windows[w].index,
                "reason": reason,
            })
        })
        .collect();
    let result = json!({
        "stage": stage,
        "snapshot": name,
        "created": created,
        "refused": refused,
        "refused_slots": refused_slots,
        "resumed": resumed,
        "failed": failed,
        "excluded": excluded,
        "layout_complete": layout_errors == 0,
        "errors": report
            .errors
            .iter()
            .take(8)
            .map(|s| s.chars().take(200).collect::<String>())
            .collect::<Vec<_>>(),
    });
    masil(
        server,
        &["set-option", "-gq", startup::REPORT, &result.to_string()],
    )?;
    if layout_errors > 0 {
        return Err(format!(
            "layout_incomplete: {}",
            result["errors"][0].as_str().unwrap_or_default()
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: &str, session: &str, window: &str, tag: &str) -> LivePane {
        LivePane {
            pane: id.into(),
            session: session.into(),
            window: window.into(),
            index: 1,
            link: "@1".into(),
            tag: tag.into(),
            floating: false,
            slot: String::new(),
            generation: "1".into(),
            arranged: true,
        }
    }

    fn tags(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("t{i}")).collect()
    }

    #[test]
    fn a_window_without_tagged_panes_is_created() {
        let live = [pane("%0", "$0", "@0", "")];
        assert_eq!(place_window(&tags(2), true, "$1", &live), Placement::Create);
    }

    #[test]
    fn a_window_with_its_first_panes_is_completed() {
        let live = [pane("%1", "$1", "@1", "t0"), pane("%2", "$1", "@1", "t1")];
        assert_eq!(
            place_window(&tags(3), true, "$1", &live),
            Placement::Existing {
                window: "@1".into(),
                index: 1,
                from: 2,
                arrange: true
            }
        );
    }

    #[test]
    fn a_whole_window_is_kept_even_with_a_floating_pane() {
        let mut second = pane("%2", "$1", "@1", "t1");
        second.floating = true;
        let live = [pane("%1", "$1", "@1", "t0"), second];
        assert_eq!(
            place_window(&tags(2), true, "$1", &live),
            Placement::Existing {
                window: "@1".into(),
                index: 1,
                from: 2,
                arrange: false
            }
        );
    }

    #[test]
    fn a_whole_window_the_helper_never_arranged_is_arranged() {
        let mut second = pane("%2", "$1", "@1", "t1");
        second.arranged = false;
        let live = [pane("%1", "$1", "@1", "t0"), second];
        assert_eq!(
            place_window(&tags(2), true, "$1", &live),
            Placement::Existing {
                window: "@1".into(),
                index: 1,
                from: 2,
                arrange: true
            }
        );
    }

    #[test]
    fn a_whole_unarranged_window_without_its_saved_layout_is_tiled() {
        let mut second = pane("%2", "$1", "@1", "t1");
        second.arranged = false;
        let live = [pane("%1", "$1", "@1", "t0"), second];
        assert_eq!(
            place_window(&tags(2), false, "$1", &live),
            Placement::Existing {
                window: "@1".into(),
                index: 1,
                from: 2,
                arrange: true
            }
        );
    }

    #[test]
    fn the_first_created_slot_skips_slots_filtered_before_startup() {
        let closed: HashSet<usize> = [4].into();
        let bound = [(5, "$1".to_owned())].into();
        assert_eq!(first_created(3..7, &closed, &bound), Some(4));
        assert_eq!(first_created(5..7, &closed, &bound), Some(5));
        assert_eq!(first_created(0..3, &closed, &bound), None);
    }

    #[test]
    fn a_changed_window_is_refused() {
        let untagged = [pane("%1", "$1", "@1", "t0"), pane("%9", "$1", "@1", "")];
        let split = [pane("%1", "$1", "@1", "t0"), pane("%2", "$1", "@2", "t1")];
        let gap = [pane("%1", "$1", "@1", "t0"), pane("%3", "$1", "@1", "t2")];
        let twice = [pane("%1", "$1", "@1", "t0"), pane("%2", "$1", "@1", "t0")];
        let linked = [pane("%1", "$1", "@1", "t0"), pane("%1", "$2", "@1", "t0")];
        for live in [&untagged[..], &split, &gap, &twice, &linked] {
            assert_eq!(
                place_window(&tags(3), true, "$1", live),
                Placement::Refused("window_changed"),
                "{live:?}"
            );
        }
        // Missing panes without the saved layout would need tiling.
        let partial = [pane("%1", "$1", "@1", "t0")];
        assert_eq!(
            place_window(&tags(2), false, "$1", &partial),
            Placement::Refused("window_changed")
        );
    }

    #[test]
    fn a_session_is_found_by_its_tags() {
        let all: HashSet<String> = tags(2).into_iter().collect();
        assert_eq!(place_session(&all, &[pane("%0", "$0", "@0", "")]), Ok(None));
        assert_eq!(
            place_session(&all, &[pane("%1", "$1", "@1", "t1")]),
            Ok(Some("$1".into()))
        );
        assert_eq!(
            place_session(
                &all,
                &[pane("%1", "$1", "@1", "t0"), pane("%2", "$2", "@2", "t1")]
            ),
            Err("session_changed")
        );
    }

    #[test]
    fn a_created_session_never_takes_a_name_in_use() {
        let names: HashSet<String> = ["0", "0-restored"].map(String::from).into();
        assert_eq!(free_name("work", &names), "work");
        assert_eq!(free_name("0", &names), "0-restored2");
    }
}
