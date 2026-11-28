//! Saved-reference search and explicit provider-history lookup. The default
//! workspace search reads only Masil snapshots, without another persistent store.

use super::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_FILES: usize = 128;
const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RESULTS: usize = 2048;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Conversation {
    pub snapshot: String,
    pub digest: String,
    pub index: usize,
    pub name: String,
    pub provider: String,
    pub session_ref: String,
    pub cwd: String,
    pub title: String,
    pub saved_at_ms: u64,
}

#[derive(Serialize)]
pub(crate) struct Listing {
    pub source: String,
    pub conversations: Vec<Conversation>,
    pub truncated: bool,
    pub unreadable_snapshots: usize,
    pub other_sources: usize,
    pub scanned_snapshots: usize,
}

fn entries(name: &str, digest: &str, snapshot: &Snapshot) -> Vec<Conversation> {
    snapshot
        .sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes)
        .enumerate()
        .filter_map(|(index, pane)| {
            let native = pane.native.as_ref()?;
            Some(Conversation {
                snapshot: name.into(),
                digest: digest.into(),
                index,
                name: native.name.clone(),
                provider: native.provider.clone(),
                session_ref: native.session_ref.clone(),
                cwd: pane.cwd.clone(),
                title: pane.title.clone(),
                saved_at_ms: snapshot.created_at_ms,
            })
        })
        .collect()
}

pub(crate) fn list(socket: &str, query: &str) -> Result<Listing, String> {
    validate_query(query)?;
    let dir = snapshot_dir()?;
    let source = Source::current(socket)?;
    let mut result = Listing {
        source: "workspace".into(),
        conversations: Vec::new(),
        truncated: false,
        unreadable_snapshots: 0,
        other_sources: 0,
        scanned_snapshots: 0,
    };
    list_saved(&dir, &source, &mut result)?;
    rank(&mut result, query);
    Ok(result)
}

fn validate_query(query: &str) -> Result<(), String> {
    if query.len() > 4096 || query.chars().any(char::is_control) {
        return Err(
            "conversation search must be at most 4096 bytes without control characters".into(),
        );
    }
    Ok(())
}

fn list_saved(dir: &Path, source: &Source, result: &mut Listing) -> Result<(), String> {
    let mut names = Vec::new();
    for (index, entry) in fs::read_dir(dir)
        .map_err(|e| format!("reading session history: {e}"))?
        .enumerate()
    {
        if index == MAX_DIRECTORY_ENTRIES {
            result.truncated = true;
            break;
        }
        let entry = entry.map_err(|e| format!("reading session history entry: {e}"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str().and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if valid_name(name).is_ok() {
            names.push(name.to_owned());
        }
    }
    names.sort_by(|a, b| order(b).cmp(&order(a)));
    if names.len() > MAX_FILES {
        result.truncated = true;
        names.truncate(MAX_FILES);
    }
    let mut bytes = 0u64;
    for name in names {
        let path = dir.join(format!("{name}.json"));
        let size = fs::symlink_metadata(&path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        let Some(size) = size.filter(|size| *size <= MAX_BYTES) else {
            result.unreadable_snapshots += 1;
            continue;
        };
        if bytes.saturating_add(size) > MAX_SCAN_BYTES {
            result.truncated = true;
            break;
        }
        result.scanned_snapshots += 1;
        let text = match read_snapshot(&path) {
            Ok(text) => text,
            Err(_) => {
                result.unreadable_snapshots += 1;
                continue;
            }
        };
        // A file can grow after stat. Bound the actual parsed input as well.
        bytes = bytes.saturating_add(text.len() as u64);
        if bytes > MAX_SCAN_BYTES {
            result.truncated = true;
            break;
        }
        match decode_snapshot(&text) {
            Ok(snapshot) if snapshot.source.as_ref() == Some(source) => {
                let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
                result
                    .conversations
                    .extend(entries(&name, &digest, &snapshot));
            }
            Ok(_) => result.other_sources += 1,
            Err(_) => result.unreadable_snapshots += 1,
        }
    }
    Ok(())
}

fn provider_home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| "provider history requires an absolute HOME directory".into())
}

pub(super) fn provider_source(token: &str) -> Option<&str> {
    let (provider, _) = token.strip_prefix("provider.")?.split_once('.')?;
    matches!(provider, "claude" | "codex").then_some(provider)
}

fn provider_entry(entry: provider_history::Entry) -> Conversation {
    let encoded = entry
        .relative_source
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let identity = format!("{:x}", Sha256::digest(entry.session_ref.as_bytes()));
    Conversation {
        snapshot: format!("provider.{}.{encoded}", entry.provider),
        digest: entry.digest,
        index: 0,
        name: format!("{}-{}", entry.provider, &identity[..12]),
        provider: entry.provider,
        session_ref: entry.session_ref,
        cwd: entry.cwd,
        title: entry.title.unwrap_or_default(),
        saved_at_ms: entry.saved_at_ms,
    }
}

pub(super) fn list_provider(provider: &str, query: &str) -> Result<Listing, String> {
    validate_query(query)?;
    let scanned = provider_history::scan(&provider_home()?, provider)?;
    let mut listing = Listing {
        source: provider.into(),
        conversations: scanned.entries.into_iter().map(provider_entry).collect(),
        truncated: scanned.truncated,
        unreadable_snapshots: scanned.unreadable,
        other_sources: 0,
        scanned_snapshots: scanned.scanned_files,
    };
    rank(&mut listing, query);
    Ok(listing)
}

fn provider_path(token: &str) -> Result<(&str, String), String> {
    let provider = provider_source(token)
        .ok_or("unsupported_provider: provider history supports claude and codex")?;
    let encoded = token
        .strip_prefix("provider.")
        .and_then(|s| s.split_once('.'))
        .unwrap()
        .1;
    if encoded.is_empty() || encoded.len() > 8190 || !encoded.len().is_multiple_of(2) {
        return Err("invalid_argument: invalid provider history selection".into());
    }
    let bytes = encoded
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
        })
        .collect::<Option<Vec<_>>>()
        .ok_or("invalid_argument: invalid provider history selection")?;
    let path = String::from_utf8(bytes)
        .map_err(|_| "invalid_argument: provider history selection is not UTF-8")?;
    Ok((provider, path))
}

fn rank(result: &mut Listing, query: &str) {
    result.conversations.sort_by(|a, b| {
        b.saved_at_ms
            .cmp(&a.saved_at_ms)
            .then_with(|| order(&b.snapshot).cmp(&order(&a.snapshot)))
            .then_with(|| a.index.cmp(&b.index))
    });
    let mut seen = HashSet::new();
    result
        .conversations
        .retain(|entry| seen.insert((entry.provider.clone(), entry.session_ref.clone())));
    let mut ranked = result
        .conversations
        .drain(..)
        .filter_map(|entry| {
            crate::finder::score(
                query,
                &[
                    &entry.name,
                    &entry.cwd,
                    &entry.provider,
                    &entry.title,
                    &entry.session_ref,
                ],
            )
            .map(|score| (score, entry))
        })
        .collect::<Vec<_>>();
    // Stable sort keeps newest first when relevance is equal.
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    if ranked.len() > MAX_RESULTS {
        result.truncated = true;
        ranked.truncate(MAX_RESULTS);
    }
    result.conversations = ranked.into_iter().map(|(_, entry)| entry).collect();
}

/// Resolve an exact selection again before copy or resume. A deleted or changed
/// snapshot cannot silently resolve to the next search result.
pub(crate) fn resolve(
    socket: &str,
    name: &str,
    digest: &str,
    index: usize,
) -> Result<Conversation, String> {
    if name.starts_with("provider.") {
        if index != 0 {
            return Err("invalid_argument: invalid provider history index".into());
        }
        let (provider, source) = provider_path(name)?;
        return provider_history::resolve(&provider_home()?, provider, &source, digest)
            .map(provider_entry);
    }
    let (_, snapshot) = history::load_checked(name, digest)?;
    if snapshot.source.as_ref() != Some(&Source::current(socket)?) {
        return Err("conversation_source_changed: this history belongs to another server".into());
    }
    entries(name, digest, &snapshot)
        .into_iter()
        .find(|entry| entry.index == index)
        .ok_or_else(|| "conversation_missing: the selected native reference is unavailable".into())
}

fn resume_command(entry: &Conversation) -> Result<String, String> {
    let argv = crate::providers::resume(&entry.provider, &entry.session_ref)?;
    Ok(format!(
        "cd {} && {}",
        shell_word(&entry.cwd),
        shell_line(&argv)
    ))
}

pub(super) fn detail(
    server: &Server,
    socket: &str,
    name: &str,
    digest: &str,
    index: usize,
) -> Result<Value, String> {
    let entry = resolve(socket, name, digest, index)?;
    let boot = masil(server, &["display-message", "-p", "#{masil_core_boot_id}"])?;
    let boot = boot.trim();
    let command = resume_command(&entry)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let token = format!("{boot}:{digest}:{index}:{}:{stamp}", std::process::id());
    let operation_id = format!("history.{:x}", Sha256::digest(token.as_bytes()));
    // Native provider history has not been scanned. Never claim this saved
    // reference still exists, or that a requested conversation is verified.
    let reason = if !Path::new(&entry.cwd).is_dir() {
        "missing_working_directory"
    } else if provider_source(name).is_some() {
        "provider_history_found"
    } else {
        "native_history_unverified"
    };
    Ok(
        json!({"entry":entry,"boot":boot,"operation_id":&operation_id[..63],
        "command":command,"available":true,"reason":reason}),
    )
}

pub(super) fn copy(
    server: &Server,
    socket: &str,
    client: Option<&str>,
    name: &str,
    digest: &str,
    index: usize,
) -> Result<Value, String> {
    let entry = resolve(socket, name, digest, index)?;
    let command = resume_command(&entry)?;
    masil(
        server,
        &["set-buffer", "-b", "masil-resume", "--", &command],
    )?;
    let korean = server.global("@masil-lang", Scope::Session).as_deref() == Some("ko");
    tell(
        server,
        client,
        if korean {
            "재개 명령을 masil-resume 버퍼에 복사했습니다"
        } else {
            "Resume command copied to the masil-resume buffer"
        },
    );
    Ok(json!({"stage":"copied","buffer":"masil-resume","command":command}))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn resume(
    socket: &str,
    client: Option<&str>,
    name: &str,
    digest: &str,
    index: usize,
    boot: &str,
    operation: &str,
) -> Result<Value, String> {
    let entry = resolve(socket, name, digest, index)?;
    let manager = Manager::new(PathBuf::from(socket), client.map(str::to_owned))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let mut receipt = manager
            .resume_saved_conversation(
                &entry.name,
                &entry.provider,
                Path::new(&entry.cwd),
                &entry.session_ref,
                boot,
                operation,
            )
            .await?;
        if client.is_some()
            && let (Some(pane), Some(run)) = (receipt["pane_id"].as_str(), receipt["run"].as_str())
        {
            let navigation = async {
                let agent = manager.get(pane).await?;
                if agent.boot != boot || agent.run != run || agent.provider != entry.provider {
                    return Err(
                        "identity_mismatch: resumed conversation changed before navigation".into(),
                    );
                }
                manager.focus(&agent).await.map(drop)
            }
            .await;
            // A focus failure cannot turn a committed launch into a fresh
            // attempt. Preserve its receipt for both UI and CLI callers.
            match navigation {
                Ok(()) => receipt["focused"] = json!(true),
                Err(error) => receipt["focus_error"] = json!(error),
            }
        }
        Ok(receipt)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, provider: &str, reference: &str, time: u64) -> Conversation {
        Conversation {
            snapshot: "20261127-120000-auto".into(),
            digest: "a".repeat(64),
            index: 0,
            name: name.into(),
            provider: provider.into(),
            session_ref: reference.into(),
            cwd: "/projects/한글".into(),
            title: "review".into(),
            saved_at_ms: time,
        }
    }

    #[test]
    fn provider_selection_round_trips_literal_paths_and_rejects_malformed_tokens() {
        let source = "2026/한글 'quotes'/rollout.jsonl";
        let entry = provider_entry(provider_history::Entry {
            provider: "codex".into(),
            session_ref: "session-1".into(),
            cwd: "/project".into(),
            title: None,
            relative_source: source.into(),
            digest: "a".repeat(64),
            saved_at_ms: 1,
        });
        assert_eq!(
            provider_path(&entry.snapshot).unwrap(),
            ("codex", source.to_owned())
        );
        assert!(entry.name.len() <= 32);
        for token in [
            "provider.codex.",
            "provider.codex.1",
            "provider.codex.zz",
            "provider.unknown.00",
        ] {
            assert!(provider_path(token).is_err());
        }
        assert!(provider_source("20261127-120000-auto").is_none());
    }

    #[test]
    fn newest_reference_wins_and_providers_remain_distinct() {
        let mut list = Listing {
            source: "workspace".into(),
            conversations: vec![
                entry("old", "codex", "one", 1),
                entry("renamed", "codex", "one", 2),
                entry("other", "claude", "one", 1),
            ],
            truncated: false,
            unreadable_snapshots: 0,
            other_sources: 0,
            scanned_snapshots: 3,
        };
        rank(&mut list, "");
        assert_eq!(list.conversations.len(), 2);
        assert_eq!(list.conversations[0].name, "renamed");
        assert_eq!(list.conversations[1].provider, "claude");
        rank(&mut list, "ㅎㄱ codex");
        assert_eq!(list.conversations.len(), 1);
        assert_eq!(list.conversations[0].name, "renamed");
    }
}
