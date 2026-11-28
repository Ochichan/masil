//! Display-only workspace context. These labels never identify an action target.
mod cache;
mod format;

use super::{Agent, Manager};
use crate::native_ui::{self, GuardedGroup};
pub(crate) use format::DisplayContext;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const PREFIX: &str = "@masil-location-";
const VARIANTS: [(&str, usize); 4] = [("compact", 16), ("normal", 40), ("wide", 80), ("full", 120)];

pub(crate) struct Publisher {
    pub(crate) cache: cache::Cache,
    pub(crate) wake: Arc<Notify>,
    published: Mutex<HashMap<String, String>>,
    enabled: Mutex<Option<(Instant, bool)>>,
}

impl Default for Publisher {
    fn default() -> Self {
        let cache = cache::Cache::new();
        let wake = Arc::new(Notify::new());
        cache.set_wake(wake.clone());
        Self {
            cache,
            wake,
            published: Mutex::new(HashMap::new()),
            enabled: Mutex::new(None),
        }
    }
}

impl Publisher {
    /// Remote paths remain display strings. Only the local branch can ask Git.
    pub(crate) fn context(&self, agent: &Agent, discover: bool) -> DisplayContext {
        if !agent.endpoint_id.is_empty() && agent.endpoint_id != "local" {
            return remote_context(agent);
        }
        let git = if discover {
            self.cache.lookup(&agent.cwd)
        } else {
            self.cache.peek(&agent.cwd)
        };
        let project = git
            .as_ref()
            .and_then(|git| git.root.file_name())
            .and_then(|name| name.to_str())
            .map(str::to_owned)
            .or_else(|| {
                Path::new(&agent.cwd)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
            });
        let branch = git.and_then(|git| {
            if git.detached {
                Some("detached".into())
            } else {
                git.branch
            }
        });
        DisplayContext {
            agent: agent.name.clone(),
            host: "local".into(),
            project,
            branch,
            cwd: agent.cwd.clone(),
        }
    }

    async fn enabled(&self, manager: &Manager) -> bool {
        if let Some((at, enabled)) = self.enabled.lock().ok().and_then(|value| *value)
            && at.elapsed() < Duration::from_secs(5)
        {
            return enabled;
        }
        let enabled = manager
            .command(&["show-options", "-gwv", "pane-border-status"])
            .await
            .is_ok_and(|value| matches!(value.trim(), "top" | "bottom"));
        if let Ok(mut cached) = self.enabled.lock() {
            *cached = Some((Instant::now(), enabled));
        }
        enabled
    }

    /// Best effort: display failure must never turn a successful agent observation
    /// into a failure. The boolean records native command attempts for diagnostics.
    pub(crate) async fn publish(&self, manager: &Manager, agents: &[Agent]) -> bool {
        if !self.enabled(manager).await {
            if manager.is_resident() {
                self.cache.retain_cwds(&[]);
            }
            if let Ok(mut saved) = self.published.lock() {
                saved.clear();
            }
            return false;
        }
        let mut prepared = Vec::new();
        for agent in agents {
            if agent.process != "running" || agent.foreground_group <= 0 || agent.stale {
                continue;
            }
            // Short-lived CLI runtimes must never wait for background filesystem
            // discovery on drop. Only the resident admits enrichment here;
            // the desk explicitly requests its own bounded-lifetime cache.
            let context = self.context(agent, manager.is_resident());
            let group = local_group(agent, &context);
            let signature = serde_json::to_string(&group.2).unwrap_or_default();
            let key = format!("{}:{}", agent.boot, agent.pane_id);
            if self
                .published
                .lock()
                .ok()
                .is_some_and(|saved| saved.get(&key) == Some(&signature))
            {
                continue;
            }
            if native_ui::guarded_group_script_bytes(&group) <= native_ui::MAX_SCRIPT {
                prepared.push((key, signature, group));
            }
        }
        let attempted = !prepared.is_empty();
        let mut start = 0;
        while start < prepared.len() {
            let mut end = start;
            let mut bytes = 0;
            while end < prepared.len() {
                let size = native_ui::guarded_group_script_bytes(&prepared[end].2);
                if bytes + size > native_ui::MAX_SCRIPT {
                    break;
                }
                bytes += size;
                end += 1;
            }
            let groups: Vec<_> = prepared[start..end]
                .iter()
                .map(|item| item.2.clone())
                .collect();
            let Ok(output) = manager.native.guarded_groups(&groups).await else {
                break;
            };
            let refused = String::from_utf8_lossy(&output.stdout);
            if let Ok(mut saved) = self.published.lock() {
                for (key, signature, group) in &prepared[start..end] {
                    if !refused.lines().any(|line| line == group.3) {
                        if saved.len() >= 128 && !saved.contains_key(key) {
                            saved.clear();
                        }
                        saved.insert(key.clone(), signature.clone());
                    }
                }
            }
            start = end;
        }
        attempted
    }
}

pub(crate) fn remote_context(agent: &Agent) -> DisplayContext {
    DisplayContext {
        agent: agent.name.clone(),
        host: if agent.endpoint_label.is_empty() {
            agent.endpoint_id.clone()
        } else {
            agent.endpoint_label.clone()
        },
        project: None,
        branch: None,
        cwd: agent.cwd.clone(),
    }
}

/// Literal content of a nested tmux format expression, not shell quoting.
/// The surrounding native command still uses Context's argv/source quoting.
fn literal(value: &str) -> String {
    format!(
        "#{{l:{}}}",
        value
            .replace('#', "##")
            .replace('}', "#}")
            .replace(',', "#,")
    )
}

fn equal_value(field: &str, value: &str) -> String {
    format!("#{{==:#{{{field}}},{}}}", literal(value))
}

fn option(pane: &str, key: &str, value: String) -> Vec<String> {
    vec![
        "set-option".into(),
        "-p".into(),
        "-t".into(),
        pane.into(),
        format!("{PREFIX}{key}"),
        value,
    ]
}

fn display_options(pane: &str, context: &DisplayContext) -> Vec<Vec<String>> {
    let mut values = Vec::new();
    for (name, width) in VARIANTS {
        values.push(option(pane, name, context.render(width)));
    }
    // The manual-title branch retains host identity without substituting an
    // automatic agent name for the user's pane title.
    values.push(option(pane, "host", context.render_host(16)));
    values
}

fn local_group(agent: &Agent, context: &DisplayContext) -> GuardedGroup {
    let guard = super::and(&[
        super::identity_guard(agent),
        equal_value("pane_current_path", &agent.cwd),
        equal_value("pane_current_command", &agent.foreground_command),
        equal_value("masil_pane_agent_id", &agent.provider),
        "#{==:#{pane_dead},0}".into(),
    ]);
    let pane = &agent.pane_id;
    let mut commands = vec![option(pane, "kind", String::new())];
    for (key, value) in [
        ("boot", agent.boot.clone()),
        ("generation", agent.generation.clone()),
        ("foreground", agent.foreground_group.to_string()),
        ("command", agent.foreground_command.clone()),
        ("metadata", agent.encoded.clone()),
        ("provider", agent.provider.clone()),
        ("cwd", agent.cwd.clone()),
    ] {
        commands.push(option(pane, key, value));
    }
    commands.extend(display_options(pane, context));
    commands.push(option(pane, "kind", "local".into()));
    (
        pane.clone(),
        guard,
        commands,
        format!("masil-location-refused-{}", pane.trim_start_matches('%')),
    )
}

/// Publish remote text only under a verified local connection marker.
/// No remote cwd reaches local path or Git discovery.
pub(crate) async fn publish_remote(
    manager: &Manager,
    agent: &Agent,
    local_boot: &str,
    pane: &str,
    generation: &str,
    marker: &str,
) {
    let guard = super::and(&[
        equal_value("masil_core_boot_id", local_boot),
        equal_value("masil_pty_generation", generation),
        equal_value("@masil-agent-connection", marker),
        "#{==:#{pane_dead},0}".into(),
    ]);
    let mut commands = vec![option(pane, "kind", String::new())];
    commands.push(option(pane, "boot", local_boot.into()));
    commands.push(option(pane, "generation", generation.into()));
    commands.push(option(pane, "connection", marker.into()));
    commands.extend(display_options(pane, &remote_context(agent)));
    commands.push(option(pane, "kind", "remote".into()));
    let _ = manager
        .native
        .guarded_group(pane, &guard, &commands, "masil-location-connection-changed")
        .await;
}

impl Manager {
    /// A location-only refresh: current identity inventory, no screen capture,
    /// tracked-state write, inbox resolution, provider query or launch.
    pub(crate) async fn refresh_location_titles(&self) -> Result<(), String> {
        let mut inventory = self.inventory().await?;
        super::validate_inventory(&inventory)?;
        if self
            .resident
            .as_ref()
            .is_some_and(super::resident::Resident::answers_only)
        {
            inventory.retain(|fields| super::answer::requested_in(fields));
        }
        let identified = super::identify_foregrounds(&inventory).await;
        super::bound_agent_panes(&inventory, &identified)?;
        let mut agents = Vec::new();
        for fields in &inventory {
            let detected = identified.get(&fields[0]).copied();
            if let Some((provider, metadata)) = super::resolve_pane(fields, detected) {
                agents.push(super::identity_agent(fields, provider, metadata, detected)?);
            }
        }
        self.locations.cache.retain_cwds(
            &agents
                .iter()
                .filter(|agent| agent.process == "running")
                .map(|agent| agent.cwd.clone())
                .collect::<Vec<_>>(),
        );
        self.locations.publish(self, &agents).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn agent() -> Agent {
        serde_json::from_value(json!({
            "id": "builder", "name": "builder", "provider": "codex", "pane_id": "%3",
            "window_id": "@1", "workspace": "main", "cwd": "/repo,#{literal}%Y",
            "boot": "00000000-0000-0000-0000-000000000001", "generation": "2", "run": "run",
            "process": "running", "state": "idle", "evidence": {"state": "idle"},
            "seen": true, "revision": "1", "returned_idle": false
        }))
        .unwrap()
    }

    #[test]
    fn remote_context_keeps_paths_as_text_and_never_supplies_local_project_metadata() {
        let publisher = Publisher::default();
        let mut remote = agent();
        remote.endpoint_id = "edge".into();
        remote.endpoint_label = "빌드 서버".into();
        remote.cwd = "/remote/#(touch marker)".into();
        let context = publisher.context(&remote, true);
        assert_eq!(context.host, "빌드 서버");
        assert_eq!(context.cwd, remote.cwd);
        assert_eq!(context.project, None);
        assert_eq!(context.branch, None);
        assert_eq!(publisher.cache.next_deadline(), None);
        assert!(!publisher.cache.take_dirty());
    }

    #[test]
    fn local_publication_binds_provider_process_cwd_and_native_identity() {
        let publisher = Publisher::default();
        let mut local = agent();
        local.foreground_group = 73;
        local.foreground_command = "node".into();
        local.encoded = "6162".into();
        let group = local_group(&local, &publisher.context(&local, false));
        for field in [
            "masil_core_boot_id",
            "masil_pty_generation",
            "masil_foreground_pgid",
            "masil_pane_agent_id",
            "pane_current_command",
            "pane_current_path",
            "@masil-managed-agent",
        ] {
            assert!(group.1.contains(field), "missing {field}");
        }
        assert!(group.1.contains(&literal(&local.cwd)));
        assert!(group.2.iter().any(
            |command| command.last().is_some_and(|value| value == "codex")
                && command.contains(&"@masil-location-provider".to_owned())
        ));
        assert_eq!(group.2.first().unwrap().last().unwrap(), "");
        assert_eq!(group.2.last().unwrap().last().unwrap(), "local");
        assert!(
            group
                .2
                .iter()
                .all(|command| command.first().is_some_and(|value| value == "set-option"))
        );
    }

    #[test]
    fn core_canonical_provider_ids_cover_the_rust_registry_and_compiled_kilo_child() {
        let source = include_str!("../../../core/masil-agent-name.c");
        let table = source
            .split("masil_agent_executables[] = {")
            .nth(1)
            .unwrap()
            .split("};")
            .next()
            .unwrap();
        let mut first = HashMap::new();
        let mut aliases = HashMap::new();
        for line in table.lines() {
            let pieces: Vec<_> = line.split('"').collect();
            if pieces.len() >= 5 {
                first.entry(pieces[3]).or_insert(pieces[1]);
                aliases.insert(pieces[1], pieces[3]);
            }
        }
        for provider in crate::providers::all() {
            assert!(
                first.values().any(|id| *id == provider.id),
                "missing canonical {}",
                provider.id
            );
        }
        assert_eq!(first[aliases[".kilo"]], "kilo");
    }
}
