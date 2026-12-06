//! Recheck workspace recovery against durable admission and current native
//! identities. Reading a report never retries a launch or sends provider input.

use super::*;
use serde_json::{Value, json};

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn boot(server: &Server) -> Result<String, String> {
    masil(server, &["display-message", "-p", "#{masil_core_boot_id}"])
        .map(|boot| boot.trim().to_owned())
}

fn runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
}

/// A missing admission is proof only within the same verified store and boot,
/// with a valid deterministic start key and an unchanged reserved empty pane.
fn retryable(operation: Option<&str>, stage: &str, run: &str) -> bool {
    match operation {
        Some("rejected_before_effect" | "not_applied" | "cwd_rejected") => true,
        None => run.is_empty() && matches!(stage, "pending" | "unknown"),
        _ => false,
    }
}

pub(super) fn read(server: &Server, socket: &str) -> Result<Value, String> {
    let current_boot = boot(server)?;
    let manager = Manager::new(PathBuf::from(socket), None)?;
    let runtime = runtime()?;
    let records = runtime.block_on(manager.workspace_report_records())?;
    if records.is_empty() {
        return Ok(json!({"boot":current_boot,"targets":[],"layout_pending":false,"layout":null}));
    }
    let agents = runtime.block_on(manager.list())?;
    let mode = policy::restore_mode(policy_value(server, policy::RESTORE_KEY)?.as_deref())?;
    let exclusions = policy::Exclusions::read(server)?;
    let inventory = masil(
        server,
        &[
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\u{1f}#{masil_pty_generation}\u{1f}#{@masil-restore-slot}\u{1f}#{pane_pid}",
        ],
    )?;
    let panes: HashMap<_, _> = inventory
        .lines()
        .filter_map(|line| {
            let fields: Vec<_> = line.split(SEP).collect();
            (fields.len() == 4).then(|| (fields[0], fields))
        })
        .collect();
    let mut snapshots = HashMap::new();
    let mut targets = Vec::new();
    let mut layout_pending = false;
    let mut layout = Value::Null;
    for record in records {
        let Some(index) = record["index"].as_u64() else {
            continue;
        };
        if index == MAX_PANES as u64 {
            layout_pending |= record["stage"] == "layout_pending";
            let stage = string(&record, "stage");
            if layout.is_null()
                && string(&record, "boot") == current_boot
                && matches!(stage, "layout_pending" | "layout_partial")
            {
                let digest = string(&record, "snapshot_sha")
                    .strip_prefix("workspace:")
                    .unwrap_or_default();
                // A running startup helper or resume holds the startup lock.
                let idle = stage == "layout_pending"
                    && mode != policy::RestoreMode::Off
                    && recovery::startup_lock(socket).is_ok_and(|lock| lock.is_some());
                layout = json!({
                    "stage": stage,
                    "digest": digest,
                    "boot": current_boot,
                    "snapshot": Path::new(string(&record, "path"))
                        .file_stem()
                        .and_then(|v| v.to_str())
                        .unwrap_or_default(),
                    "can_resume": idle,
                });
            }
            continue;
        }
        let digest = string(&record, "snapshot_sha")
            .strip_prefix("workspace:")
            .unwrap_or_default();
        if index >= MAX_PANES as u64
            || digest.len() != 64
            || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("workspace recovery record has an invalid snapshot identity".into());
        }
        let index = index as usize;
        let name = Path::new(string(&record, "path"))
            .file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or_default();
        let mut target = json!({
            "snapshot":name,"digest":digest,"index":index,"boot":string(&record,"boot"),
            "name":record["name"],"provider":"","cwd":"","status":"missing",
            "reason":"snapshot_unavailable","can_retry":false,"can_open":false,
            "pane_id":record["pane_id"],"generation":null,"run":null,
        });
        let saved = snapshots
            .entry(name.to_owned())
            .or_insert_with(|| recovery::snapshot(name, socket));
        let (_, snapshot, actual_digest) = match saved {
            Ok(saved) if saved.2 == digest => saved,
            Ok(_) => {
                target["reason"] = json!("snapshot_changed");
                targets.push(target);
                continue;
            }
            Err(error) => {
                target["message"] = json!(clean(error));
                targets.push(target);
                continue;
            }
        };
        let Some(pane) = snapshot
            .sessions
            .iter()
            .flat_map(|s| &s.windows)
            .flat_map(|w| &w.panes)
            .nth(index)
        else {
            targets.push(target);
            continue;
        };
        let Some(native) = &pane.native else {
            targets.push(target);
            continue;
        };
        target["name"] = json!(native.name);
        target["provider"] = json!(native.provider);
        target["cwd"] = json!(pane.cwd);
        if string(&record, "boot") != current_boot {
            target["status"] = json!("stale");
            target["reason"] = json!("previous_server_boot");
            targets.push(target);
            continue;
        }
        let detail = record["detail"]
            .as_str()
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
            .unwrap_or(Value::Null);
        if record["stage"] == "layout_refused" {
            // A layout resume left this slot's window as a person changed it.
            target["status"] = json!("held");
            target["reason"] = json!(match string(&detail, "reason") {
                "session_changed" => "layout_session_changed",
                "window_index_in_use" => "layout_window_index_in_use",
                _ => "layout_window_changed",
            });
            targets.push(target);
            continue;
        }
        let generation = string(&detail, "generation");
        let slot = recovery::slot_id(actual_digest, index);
        let operation_key = format!(
            "boot:{current_boot}/start/{}",
            recovery::operation_id(actual_digest, index)
        );
        if string(&record, "start_key") != operation_key
            || string(&detail, "restore_slot") != slot
            || generation.parse::<u64>().is_err()
            || (record["operation_state"].is_string()
                && (record["operation_action"] != "start"
                    || record["operation_boot"] != current_boot))
        {
            target["status"] = json!("unknown");
            target["reason"] = json!("invalid_recovery_identity");
            targets.push(target);
            continue;
        }
        let expected_run = record["run"]
            .as_str()
            .or_else(|| record["operation_run"].as_str())
            .unwrap_or_default();
        let observed = agents.iter().find(|agent| {
            !expected_run.is_empty()
                && agent.run == expected_run
                && agent.boot == current_boot
                && !agent.stale
        });
        if let Some(agent) = observed {
            target["pane_id"] = json!(agent.pane_id);
            target["generation"] = json!(agent.generation);
            target["run"] = json!(agent.run);
            target["can_open"] = json!(true);
            if agent.process == "running"
                && agent.provider == native.provider
                && agent.binding.state == "reported"
                && agent.binding.session_id.as_deref() == Some(native.session_ref.as_str())
                && agent.session_id.as_deref() == Some(native.session_ref.as_str())
            {
                target["status"] = json!("ready");
                target["reason"] = json!("native_conversation_observed");
            } else {
                target["status"] = json!("unconfirmed");
                target["reason"] = json!(if agent.process == "running" {
                    "native_conversation_unconfirmed"
                } else {
                    "provider_not_running"
                });
            }
            targets.push(target);
            continue;
        }
        let held = if mode != policy::RestoreMode::Agents {
            Some("restore_policy_disabled")
        } else {
            exclusions.reason(&pane.cwd, &native.name)
        };
        let operation = record["operation_state"].as_str();
        let current = panes.get(string(&record, "pane_id"));
        // Native reserved panes have no PID, represented by an empty format
        // value. The durable core action still verifies PANE_EMPTY and fd.
        let reserved = current.is_some_and(|f| {
            f[1] == generation && f[2] == slot && (f[3].is_empty() || f[3] == "0")
        });
        target["generation"] = json!(generation);
        if let Some(reason) = held {
            target["status"] = json!("held");
            target["reason"] = json!(reason);
        } else if retryable(operation, string(&record, "stage"), string(&record, "run")) {
            target["status"] = json!(if reserved { "failed" } else { "stale" });
            target["reason"] = json!(if !reserved {
                "restore_target_changed"
            } else if !Path::new(&pane.cwd).is_dir() {
                "missing_working_directory"
            } else {
                "not_started"
            });
            target["can_retry"] = json!(reserved);
        } else {
            let unknown = matches!(operation, Some("dispatching" | "outcome_unknown") | None);
            target["status"] = json!(if unknown { "unknown" } else { "unconfirmed" });
            target["reason"] = json!(if unknown {
                "launch_outcome_unknown"
            } else {
                "launched_run_not_observed"
            });
        }
        if let Some(error) = detail["outcome"]["error"].as_str() {
            target["message"] = json!(clean(error));
        }
        target["operation_state"] = record["operation_state"].clone();
        targets.push(target);
    }
    if boot(server)? != current_boot {
        return Err("identity_mismatch: workspace server changed during report".into());
    }
    Ok(
        json!({"boot":current_boot,"targets":targets,"layout_pending":layout_pending,"layout":layout}),
    )
}

fn selected(
    report: &Value,
    digest: &str,
    index: usize,
    expected_boot: &str,
) -> Result<Value, String> {
    if report["boot"].as_str() != Some(expected_boot) {
        return Err("identity_mismatch: workspace server changed after selection".into());
    }
    report["targets"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|row| {
                row["digest"] == digest
                    && row["index"].as_u64() == Some(index as u64)
                    && row["boot"] == expected_boot
            })
        })
        .cloned()
        .ok_or_else(|| "target_absent: recovery target is no longer available".into())
}

pub(super) fn retry(
    server: &Server,
    socket: &str,
    digest: &str,
    index: usize,
    expected_boot: &str,
) -> Result<Value, String> {
    let target = selected(&read(server, socket)?, digest, index, expected_boot)?;
    if target["can_retry"] != true {
        return Err(format!(
            "retry_refused: {} ({})",
            string(&target, "status"),
            string(&target, "reason")
        ));
    }
    recovery::resume_slot_checked(
        server,
        socket,
        string(&target, "snapshot"),
        index,
        string(&target, "pane_id"),
        string(&target, "generation"),
        Some((digest, expected_boot)),
    )
}

pub(super) fn visit(
    server: &Server,
    socket: &str,
    client: &str,
    digest: &str,
    index: usize,
    expected_boot: &str,
) -> Result<(), String> {
    let target = selected(&read(server, socket)?, digest, index, expected_boot)?;
    if target["can_open"] != true {
        return Err("target_absent: the restored run is not currently observed".into());
    }
    let manager = Manager::new(PathBuf::from(socket), Some(client.to_owned()))?;
    runtime()?.block_on(async {
        let agent = manager.get(string(&target, "pane_id")).await?;
        if agent.boot != expected_boot
            || agent.run != string(&target, "run")
            || agent.generation != string(&target, "generation")
        {
            return Err("identity_mismatch: restored agent changed before navigation".into());
        }
        manager.focus(&agent).await.map(drop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_require_proven_non_admission_or_recorded_refusal() {
        assert!(retryable(None, "pending", ""));
        assert!(retryable(None, "unknown", ""));
        for state in ["not_applied", "rejected_before_effect", "cwd_rejected"] {
            assert!(retryable(Some(state), "unknown", ""));
        }
        for state in [
            "dispatching",
            "outcome_unknown",
            "process_started",
            "process_exited",
            "target_absent",
            "expired",
        ] {
            assert!(!retryable(Some(state), "pending", ""), "{state}");
        }
        assert!(!retryable(None, "process_started", ""));
        assert!(!retryable(None, "pending", "prior-run"));
    }

    #[test]
    fn report_selection_binds_boot_digest_and_slot() {
        let value = json!({"boot":"new","targets":[{"boot":"new","digest":"a","index":1}]});
        assert!(selected(&value, "a", 1, "new").is_ok());
        assert!(selected(&value, "a", 1, "old").is_err());
        assert!(selected(&value, "b", 1, "new").is_err());
        assert!(selected(&value, "a", 2, "new").is_err());
    }
}
