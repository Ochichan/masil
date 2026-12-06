//! Search across managed agents and every pane of the local server.
use super::{Agent, Manager, records};
use crate::finder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PANE_FORMAT: &str = "#{q:pane_id}\t#{q:session_name}\t#{window_index}\t#{q:window_name}\t#{q:pane_title}\t#{q:pane_current_command}\t#{q:pane_current_path}\t#{window_activity}\t#{q:masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_dead}";
const NAVIGATION_FORMAT: &str = "#{q:session_id}\t#{q:window_id}\t#{q:masil_workspace_link_id}\t#{window_active}\t#{pane_active}\t#{q:pane_id}\t#{q:session_name}\t#{window_index}\t#{q:window_name}\t#{q:pane_title}\t#{q:pane_current_command}\t#{q:pane_current_path}\t#{window_activity}\t#{q:masil_core_boot_id}\t#{q:masil_pty_generation}\t#{pane_dead}\t#{q:@masil-managed-agent}";
/// Enough for any real workspace; beyond it the search reports truncation.
pub(crate) const MAX_PANES: usize = 2048;

/// A pane the user can jump to, with the identity navigation re-checks.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct PaneTarget {
    pub pane_id: String,
    pub session: String,
    pub window_index: String,
    pub window_name: String,
    pub title: String,
    pub command: String,
    pub path: String,
    pub activity: u64,
    pub boot: String,
    pub generation: String,
    pub dead: bool,
}

/// One pane in one native session/window/link membership. Display names and
/// indexes may change; these IDs support a later guarded navigation re-check.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct NavigationTarget {
    #[serde(flatten)]
    pub pane: PaneTarget,
    pub session_id: String,
    pub window_id: String,
    pub window_link_id: String,
    pub active_window: bool,
    pub active_pane: bool,
}

#[derive(Clone, Debug)]
struct NavigationEntry {
    target: NavigationTarget,
    name: Option<String>,
    provider: Option<String>,
}

#[derive(Deserialize)]
struct SearchMetadata {
    name: String,
    provider: String,
    boot: String,
    generation: String,
}

impl PaneTarget {
    pub(crate) fn label(&self) -> String {
        format!(
            "{}:{} {}",
            self.session, self.window_index, self.window_name
        )
    }

    /// Pane, command and directory. The title is left out: shells default
    /// it to the host name, which would match almost any query.
    pub(crate) fn detail(&self) -> String {
        join(&[&self.pane_id, &self.command, &home_relative(&self.path)])
    }
}

fn join(parts: &[&str]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" · ")
}

fn home_relative(path: &str) -> String {
    match std::env::var("HOME") {
        Ok(home) => relative_to(&home, path),
        Err(_) => path.to_owned(),
    }
}

/// `path` with `home` as a leading `~`, only at a path boundary.
fn relative_to(home: &str, path: &str) -> String {
    match path.strip_prefix(home) {
        Some(rest) if home.len() > 1 && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_owned(),
    }
}

pub(crate) fn agent_label(agent: &Agent) -> String {
    if agent.endpoint_id.is_empty() || agent.endpoint_id == "local" {
        agent.name.clone()
    } else {
        format!("{}::{}", agent.endpoint_id, agent.name)
    }
}

pub(crate) fn agent_detail(agent: &Agent) -> String {
    join(&[
        &agent.provider,
        &agent.workspace,
        &agent.pane_id,
        agent.session_id.as_deref().unwrap_or(""),
    ])
}

fn prefixed_u32(value: &str, prefix: char) -> bool {
    value.strip_prefix(prefix).is_some_and(|digits| {
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && digits.parse::<u32>().is_ok()
    })
}

fn link_id(value: &str) -> bool {
    value.strip_prefix('l').is_some_and(|digits| {
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && digits.parse::<u64>().is_ok_and(|id| id != 0)
    })
}

fn generation(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

fn search_metadata(value: &str, pane: &PaneTarget) -> (Option<String>, Option<String>) {
    let Some(metadata) = super::decode::<SearchMetadata>(value) else {
        return (None, None);
    };
    if metadata.boot != pane.boot
        || metadata.generation != pane.generation
        || metadata.name.is_empty()
        || metadata.provider.is_empty()
        || metadata.name.chars().any(char::is_control)
        || metadata.provider.chars().any(char::is_control)
    {
        return (None, None);
    }
    (Some(metadata.name), Some(metadata.provider))
}

fn parse_navigation(output: &str) -> Result<(Vec<NavigationEntry>, bool), String> {
    let rows = records(output)?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for fields in rows {
        if fields.len() != 17
            || !prefixed_u32(&fields[0], '$')
            || !prefixed_u32(&fields[1], '@')
            || !link_id(&fields[2])
            || !matches!(fields[3].as_str(), "0" | "1")
            || !matches!(fields[4].as_str(), "0" | "1")
            || crate::pane_id(&fields[5]).is_err()
            || super::valid_boot(&fields[13]).is_err()
            || !generation(&fields[14])
            || !matches!(fields[15].as_str(), "0" | "1")
        {
            continue;
        }
        if entries.len() == MAX_PANES {
            truncated = true;
            continue;
        }
        let pane = PaneTarget {
            pane_id: fields[5].clone(),
            session: fields[6].clone(),
            window_index: fields[7].clone(),
            window_name: fields[8].clone(),
            title: fields[9].clone(),
            command: fields[10].clone(),
            path: fields[11].clone(),
            activity: fields[12].parse().unwrap_or(0),
            boot: fields[13].clone(),
            generation: fields[14].clone(),
            dead: fields[15] == "1",
        };
        let (name, provider) = search_metadata(&fields[16], &pane);
        entries.push(NavigationEntry {
            target: NavigationTarget {
                pane,
                session_id: fields[0].clone(),
                window_id: fields[1].clone(),
                window_link_id: fields[2].clone(),
                active_window: fields[3] == "1",
                active_pane: fields[4] == "1",
            },
            name,
            provider,
        });
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.target.pane.activity));
    Ok((entries, truncated))
}

fn query_limit<'a>(
    args: &'a [String],
    optional_query: bool,
    command: &str,
) -> Result<(Option<&'a str>, usize), String> {
    let usage = || {
        if optional_query {
            format!("usage: {command} [QUERY] [--limit N]")
        } else {
            format!("usage: {command} QUERY [--limit N]")
        }
    };
    let parse_limit = |value: &str| {
        value
            .parse()
            .ok()
            .filter(|limit| (1..=200).contains(limit))
            .ok_or("invalid_argument: --limit must be 1–200")
    };
    let (query, limit) = match args {
        [] if optional_query => (None, 20usize),
        [query] if !optional_query || query != "--limit" => (Some(query.as_str()), 20usize),
        [flag, limit] if optional_query && flag == "--limit" => (None, parse_limit(limit)?),
        [query, flag, limit] if flag == "--limit" => (Some(query.as_str()), parse_limit(limit)?),
        _ => return Err(usage()),
    };
    if query.is_some_and(|query| query.chars().any(char::is_control) || query.len() > 1024) {
        return Err(
            "invalid_argument: query must be at most 1024 bytes without control characters".into(),
        );
    }
    Ok((query, limit))
}

fn locate_result(
    entries: Vec<NavigationEntry>,
    query: Option<&str>,
    limit: usize,
    inventory_truncated: bool,
    socket: &std::path::Path,
) -> Value {
    let mut matches = entries
        .into_iter()
        .filter_map(|entry| {
            let score = if let Some(query) = query {
                Some(finder::score(
                    query,
                    &[
                        entry.name.as_deref().unwrap_or(""),
                        entry.provider.as_deref().unwrap_or(""),
                        &entry.target.session_id,
                        &entry.target.window_id,
                        &entry.target.window_link_id,
                        &entry.target.pane.label(),
                        &entry.target.pane.title,
                        &entry.target.pane.detail(),
                    ],
                )?)
            } else {
                None
            };
            Some((score, entry))
        })
        .collect::<Vec<_>>();
    if query.is_some() {
        matches.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.target.pane.activity.cmp(&a.1.target.pane.activity))
        });
    }
    let total = matches.len();
    let truncated = inventory_truncated || total > limit;
    let memberships = matches
        .into_iter()
        .take(limit)
        .map(|(score, entry)| {
            let mut value = serde_json::to_value(entry.target)
                .expect("NavigationTarget serialization cannot fail");
            let object = value
                .as_object_mut()
                .expect("NavigationTarget serializes as an object");
            if let Some(name) = entry.name {
                object.insert("name".into(), json!(name));
            }
            if let Some(provider) = entry.provider {
                object.insert("provider".into(), json!(provider));
            }
            if let Some(score) = score {
                object.insert("score".into(), json!(score));
            }
            value
        })
        .collect::<Vec<_>>();
    json!({
        "query": query,
        "socket": socket,
        "total": total,
        "truncated": truncated,
        "inventory_truncated": inventory_truncated,
        "memberships": memberships,
    })
}

impl Manager {
    /// Every pane of this server, most recently active window first.
    pub(crate) async fn pane_targets(&self) -> Result<(Vec<PaneTarget>, bool), String> {
        let output = self
            .command(&["list-panes", "-a", "-F", PANE_FORMAT])
            .await?;
        let rows = records(&output)?;
        let mut seen = std::collections::HashSet::new();
        let mut panes = Vec::new();
        for fields in rows {
            if fields.len() != 11 || crate::pane_id(&fields[0]).is_err() {
                return Err("invalid native pane list".into());
            }
            // A linked window lists its panes once per session.
            if !seen.insert(fields[0].clone()) {
                continue;
            }
            panes.push(PaneTarget {
                pane_id: fields[0].clone(),
                session: fields[1].clone(),
                window_index: fields[2].clone(),
                window_name: fields[3].clone(),
                title: fields[4].clone(),
                command: fields[5].clone(),
                path: fields[6].clone(),
                activity: fields[7].parse().unwrap_or(0),
                boot: fields[8].clone(),
                generation: fields[9].clone(),
                dead: fields[10] == "1",
            });
        }
        // The limit counts distinct panes, not rows.
        let truncated = panes.len() > MAX_PANES;
        panes.truncate(MAX_PANES);
        panes.sort_by_key(|pane| std::cmp::Reverse(pane.activity));
        Ok((panes, truncated))
    }

    /// Every stable pane membership of this server from one native listing.
    pub(crate) async fn navigation_targets(&self) -> Result<(Vec<NavigationTarget>, bool), String> {
        let output = self
            .command(&["list-panes", "-a", "-F", NAVIGATION_FORMAT])
            .await?;
        let (entries, truncated) = parse_navigation(&output)?;
        Ok((
            entries.into_iter().map(|entry| entry.target).collect(),
            truncated,
        ))
    }

    /// `agent find QUERY [--limit N]`: agents and panes ranked by one matcher.
    pub(crate) async fn find(&self, args: &[String]) -> Result<Value, String> {
        let (query, limit) = query_limit(args, false, "find")?;
        let query = query.expect("find requires a query");
        let agents = self.list().await?;
        let (panes, truncated) = self.pane_targets().await?;
        let mut results = Vec::new();
        for agent in &agents {
            if let Some(score) = finder::score(query, &[&agent_label(agent), &agent_detail(agent)])
            {
                results.push((score, 0, json!({"kind":"agent","id":agent.id,"label":agent_label(agent),
                    "detail":agent_detail(agent),"pane_id":agent.pane_id,"state":agent.state,"score":score})));
            }
        }
        for pane in &panes {
            if agents.iter().any(|agent| agent.pane_id == pane.pane_id) {
                continue;
            }
            if let Some(score) = finder::score(query, &[&pane.label(), &pane.detail()]) {
                results.push((
                    score,
                    1,
                    json!({"kind":"pane","id":pane.pane_id,"label":pane.label(),
                    "detail":pane.detail(),"pane_id":pane.pane_id,"dead":pane.dead,"score":score}),
                ));
            }
        }
        results.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let total = results.len();
        Ok(json!({
            "query": query,
            "total": total,
            "panes_truncated": truncated,
            "results": results.into_iter().take(limit).map(|(_, _, row)| row).collect::<Vec<_>>(),
        }))
    }

    /// `agent locate [QUERY] [--limit N]`: stable local pane memberships.
    pub(crate) async fn locate(&self, args: &[String]) -> Result<Value, String> {
        let (query, limit) = query_limit(args, true, "locate")?;
        let (entries, inventory_truncated) = if query.is_none() {
            let (targets, truncated) = self.navigation_targets().await?;
            (
                targets
                    .into_iter()
                    .map(|target| NavigationEntry {
                        target,
                        name: None,
                        provider: None,
                    })
                    .collect(),
                truncated,
            )
        } else {
            let output = self
                .command(&["list-panes", "-a", "-F", NAVIGATION_FORMAT])
                .await?;
            parse_navigation(&output)?
        };
        Ok(locate_result(
            entries,
            query,
            limit,
            inventory_truncated,
            &self.native.socket,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";

    fn row(
        session_id: &str,
        window_id: &str,
        link_id: &str,
        pane_id: &str,
        session: &str,
        window_index: &str,
        window_name: &str,
    ) -> String {
        [
            session_id,
            window_id,
            link_id,
            "1",
            "0",
            pane_id,
            session,
            window_index,
            window_name,
            "title",
            "zsh",
            "/tmp",
            "9",
            BOOT,
            "2",
            "0",
            "",
        ]
        .join("\t")
            + "\n"
    }

    #[test]
    fn home_prefix_matches_only_at_a_path_boundary() {
        assert_eq!(relative_to("/Users/ochi", "/Users/ochi/x"), "~/x");
        assert_eq!(relative_to("/Users/ochi", "/Users/ochi"), "~");
        assert_eq!(
            relative_to("/Users/ochi", "/Users/ochi2/x"),
            "/Users/ochi2/x"
        );
        assert_eq!(relative_to("/", "/x"), "/x");
        assert_eq!(relative_to("", "/x"), "/x");
    }

    #[test]
    fn navigation_parser_accepts_strict_stable_ids_and_active_flags() {
        let (entries, truncated) = parse_navigation(&row(
            "$0",
            "@4294967295",
            "l18446744073709551615",
            "%7",
            "s",
            "1",
            "w",
        ))
        .unwrap();
        assert!(!truncated);
        assert_eq!(entries.len(), 1);
        let target = &entries[0].target;
        assert_eq!(target.session_id, "$0");
        assert_eq!(target.window_id, "@4294967295");
        assert_eq!(target.window_link_id, "l18446744073709551615");
        assert_eq!(target.pane.pane_id, "%7");
        assert!(target.active_window);
        assert!(!target.active_pane);
    }

    #[test]
    fn navigation_parser_skips_malformed_or_overflow_identities() {
        let mut output = row("$1", "@2", "l3", "%4", "ok", "0", "w");
        for (session, window, link, pane) in [
            ("1", "@2", "l3", "%4"),
            ("$4294967296", "@2", "l3", "%4"),
            ("$1", "@4294967296", "l3", "%4"),
            ("$1", "@2", "l0", "%4"),
            ("$1", "@2", "l18446744073709551616", "%4"),
            ("$1", "@2", "l3", "%4294967296"),
        ] {
            output.push_str(&row(session, window, link, pane, "bad", "0", "w"));
        }
        let mut bad_active = row("$1", "@2", "l3", "%5", "bad", "0", "w");
        bad_active = bad_active.replacen("\t1\t0\t", "\t2\t0\t", 1);
        output.push_str(&bad_active);
        let mut bad_boot = row("$1", "@2", "l3", "%6", "bad", "0", "w");
        bad_boot = bad_boot.replacen(BOOT, "not-a-boot", 1);
        output.push_str(&bad_boot);
        let mut bad_generation = row("$1", "@2", "l3", "%7", "bad", "0", "w");
        bad_generation = bad_generation.replacen("\t2\t0\t\n", "\tbad\t0\t\n", 1);
        output.push_str(&bad_generation);
        let (entries, _) = parse_navigation(&output).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target.pane.session, "ok");
    }

    #[test]
    fn duplicate_pane_in_different_links_keeps_both_memberships() {
        let output = row("$1", "@2", "l3", "%4", "one", "0", "old")
            + &row("$5", "@2", "l8", "%4", "two", "7", "new");
        let (entries, _) = parse_navigation(&output).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].target.pane.pane_id, "%4");
        assert_eq!(entries[1].target.pane.pane_id, "%4");
        assert_eq!(entries[0].target.window_link_id, "l3");
        assert_eq!(entries[1].target.window_link_id, "l8");
    }

    #[test]
    fn display_renames_and_reindexing_do_not_change_navigation_ids() {
        let first = parse_navigation(&row("$1", "@2", "l3", "%4", "before", "0", "old"))
            .unwrap()
            .0
            .remove(0)
            .target;
        let second = parse_navigation(&row("$1", "@2", "l3", "%4", "after", "9", "new"))
            .unwrap()
            .0
            .remove(0)
            .target;
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(first.window_id, second.window_id);
        assert_eq!(first.window_link_id, second.window_link_id);
        assert_eq!(first.pane.pane_id, second.pane.pane_id);
        assert_ne!(first.pane.label(), second.pane.label());
    }

    #[test]
    fn locate_query_and_limit_rules_match_find_caps() {
        let words = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(query_limit(&[], true, "locate").unwrap(), (None, 20));
        assert_eq!(
            query_limit(&words(&["한글", "--limit", "200"]), true, "locate").unwrap(),
            (Some("한글"), 200)
        );
        for args in [
            words(&["q", "--limit", "0"]),
            words(&["q", "--limit", "201"]),
            words(&["--limit"]),
            words(&["q", "--limit", "x"]),
        ] {
            assert!(query_limit(&args, true, "locate").is_err(), "{args:?}");
        }
        assert!(query_limit(&words(&["bad\nquery"]), true, "locate").is_err());
    }

    #[test]
    fn locate_uses_hangul_matching_and_reports_limit_truncation() {
        let output = row("$1", "@2", "l3", "%4", "서울", "0", "one")
            + &row("$5", "@6", "l7", "%8", "서울작업", "0", "two");
        let (entries, inventory_truncated) = parse_navigation(&output).unwrap();
        let value = locate_result(
            entries,
            Some("ㅅㅇ"),
            1,
            inventory_truncated,
            std::path::Path::new("/tmp/masil.sock"),
        );
        assert_eq!(value["socket"], "/tmp/masil.sock");
        assert_eq!(value["total"], 2);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["inventory_truncated"], false);
        assert_eq!(value["memberships"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn navigation_inventory_reports_truncation_at_the_bound() {
        let mut output = String::new();
        for pane in 0..=MAX_PANES {
            output.push_str(&row("$1", "@2", "l3", &format!("%{pane}"), "s", "0", "w"));
        }
        let (entries, truncated) = parse_navigation(&output).unwrap();
        assert_eq!(entries.len(), MAX_PANES);
        assert!(truncated);
    }
}
