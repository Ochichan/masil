//! Bounded, opt-in discovery of native Claude and Codex conversation metadata.
//!
//! Callers supply the home directory explicitly. This module never searches
//! for a home directory or writes provider state. It confines paths to fixed
//! provider roots and rejects symlinks observed during traversal and again
//! immediately before each bounded file open.

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Take};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const MAX_DIRECTORY_ENTRIES: usize = 4_096;
const MAX_FILES: usize = 128;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_TOTAL_HEADER_BYTES: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = 200;
const MAX_RELATIVE_SOURCE_BYTES: usize = 4_095;
const MAX_TITLE_BYTES: usize = 256;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Entry {
    pub provider: String,
    pub session_ref: String,
    pub cwd: String,
    pub title: Option<String>,
    pub relative_source: String,
    pub digest: String,
    pub saved_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(super) struct Listing {
    pub entries: Vec<Entry>,
    pub truncated: bool,
    pub unreadable: usize,
    pub scanned_files: usize,
}

#[derive(Clone, Copy)]
struct ProviderSpec {
    provider: &'static str,
    root: &'static [&'static str],
    max_depth: usize,
}

const CLAUDE: ProviderSpec = ProviderSpec {
    provider: "claude",
    root: &[".claude", "projects"],
    max_depth: 2,
};

const CODEX: ProviderSpec = ProviderSpec {
    provider: "codex",
    root: &[".codex", "sessions"],
    max_depth: 4,
};

#[derive(Debug)]
struct Candidate {
    path: PathBuf,
    relative_source: String,
    saved_at_ms: u64,
}

pub(super) fn scan(home: &Path, provider: &str) -> Result<Listing, String> {
    let spec = provider_spec(provider)?;
    if !home.is_absolute() {
        return Err("invalid_argument: provider history home must be absolute".into());
    }
    let mut listing = Listing {
        entries: Vec::new(),
        truncated: false,
        unreadable: 0,
        scanned_files: 0,
    };
    let root = match checked_provider_root(home, spec) {
        Ok(Some(root)) => root,
        Ok(None) => return Ok(listing),
        Err(_) => {
            listing.unreadable = 1;
            return Ok(listing);
        }
    };

    let mut candidates = collect_candidates(&root, spec.max_depth, &mut listing);
    candidates.sort_by(|left, right| {
        right
            .saved_at_ms
            .cmp(&left.saved_at_ms)
            .then_with(|| left.relative_source.cmp(&right.relative_source))
    });
    if candidates.len() > MAX_FILES {
        candidates.truncate(MAX_FILES);
        listing.truncated = true;
    }

    let mut total_header_bytes = 0usize;
    for candidate in candidates {
        let remaining = MAX_TOTAL_HEADER_BYTES.saturating_sub(total_header_bytes);
        if remaining == 0 {
            listing.truncated = true;
            break;
        }
        if reject_symlink_components(&root, Path::new(&candidate.relative_source)).is_err() {
            listing.unreadable += 1;
            continue;
        }
        let limit = remaining.min(MAX_HEADER_BYTES);
        listing.scanned_files += 1;
        let header = match read_header(&candidate.path, limit) {
            Ok(header) => header,
            Err(_) => {
                listing.unreadable += 1;
                continue;
            }
        };
        total_header_bytes += header.len();
        let entry = match parse_entry(spec, &candidate, &header) {
            Ok(entry) => entry,
            Err(_) => {
                listing.unreadable += 1;
                continue;
            }
        };
        listing.entries.push(entry);
    }

    listing.entries.sort_by(|left, right| {
        right
            .saved_at_ms
            .cmp(&left.saved_at_ms)
            .then_with(|| left.relative_source.cmp(&right.relative_source))
    });
    let mut sessions = HashSet::new();
    listing
        .entries
        .retain(|entry| sessions.insert(entry.session_ref.clone()));
    if listing.entries.len() > MAX_OUTPUT {
        listing.entries.truncate(MAX_OUTPUT);
        listing.truncated = true;
    }
    Ok(listing)
}

pub(super) fn resolve(
    home: &Path,
    provider: &str,
    relative_source: &str,
    expected_digest: &str,
) -> Result<Entry, String> {
    let spec = provider_spec(provider)?;
    if !home.is_absolute() {
        return Err("invalid_argument: provider history home must be absolute".into());
    }
    if expected_digest.len() != 64 || !expected_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("invalid_argument: provider history digest is invalid".into());
    }
    let relative = validate_relative_source(relative_source, spec.max_depth)?;
    let root = checked_provider_root(home, spec)?
        .ok_or("target_absent: provider history root does not exist")?;
    reject_symlink_components(&root, &relative)?;
    let path = root.join(&relative);
    let metadata = fs::symlink_metadata(&path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => {
            "target_absent: provider history source no longer exists".to_owned()
        }
        _ => format!("provider_history_unreadable: provider history source: {error}"),
    })?;
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err("invalid_argument: provider history source is not a regular file".into());
    }
    let header = read_header(&path, MAX_HEADER_BYTES).map_err(|error| {
        format!("provider_history_unreadable: provider history source: {error}")
    })?;
    let actual_digest = header_digest(spec.provider, relative_source, &header);
    if actual_digest != expected_digest {
        return Err(
            "identity_mismatch: provider history source changed since it was listed".into(),
        );
    }
    let candidate = Candidate {
        path,
        relative_source: relative_source.to_owned(),
        saved_at_ms: modified_ms(&metadata),
    };
    parse_entry(spec, &candidate, &header)
        .map_err(|error| format!("identity_mismatch: provider history identity changed: {error}"))
}

fn provider_spec(provider: &str) -> Result<ProviderSpec, String> {
    match provider {
        "claude" => Ok(CLAUDE),
        "codex" => Ok(CODEX),
        _ => Err(format!(
            "unsupported_provider: saved conversation history is available only for claude and codex, not {provider}"
        )),
    }
}

fn checked_provider_root(home: &Path, spec: ProviderSpec) -> Result<Option<PathBuf>, String> {
    let home_metadata = match fs::symlink_metadata(home) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("provider history home: {error}")),
    };
    if !home_metadata.file_type().is_dir() || home_metadata.file_type().is_symlink() {
        return Err("provider history home is unsafe".into());
    }
    let mut root = home.to_path_buf();
    for component in spec.root {
        root.push(component);
        let metadata = match fs::symlink_metadata(&root) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("provider history root: {error}")),
        };
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
            return Err("provider history root is unsafe".into());
        }
    }
    Ok(Some(root))
}

fn collect_candidates(root: &Path, max_depth: usize, listing: &mut Listing) -> Vec<Candidate> {
    let mut candidates = Vec::new();
    let mut directories = VecDeque::from([(root.to_path_buf(), 0usize)]);
    let mut visited_entries = 0usize;
    while let Some((directory, depth)) = directories.pop_front() {
        let read = match fs::read_dir(&directory) {
            Ok(read) => read,
            Err(_) => {
                listing.unreadable += 1;
                continue;
            }
        };
        let mut entries = Vec::new();
        for result in read {
            if visited_entries == MAX_DIRECTORY_ENTRIES {
                listing.truncated = true;
                break;
            }
            visited_entries += 1;
            match result {
                Ok(entry) => entries.push(entry),
                Err(_) => listing.unreadable += 1,
            }
        }
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    listing.unreadable += 1;
                    continue;
                }
            };
            if file_type.is_symlink() {
                if is_jsonl(&path) {
                    listing.unreadable += 1;
                }
                continue;
            }
            if file_type.is_dir() {
                if depth < max_depth {
                    directories.push_back((path, depth + 1));
                } else {
                    listing.truncated = true;
                }
                continue;
            }
            if !file_type.is_file() {
                if is_jsonl(&path) {
                    listing.unreadable += 1;
                }
                continue;
            }
            if !is_jsonl(&path) {
                continue;
            }
            let relative_source = match source_relative(root, &path, max_depth) {
                Ok(relative) => relative,
                Err(_) => {
                    listing.unreadable += 1;
                    continue;
                }
            };
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_file() => metadata,
                _ => {
                    listing.unreadable += 1;
                    continue;
                }
            };
            candidates.push(Candidate {
                path,
                relative_source,
                saved_at_ms: modified_ms(&metadata),
            });
        }
        if visited_entries == MAX_DIRECTORY_ENTRIES {
            listing.truncated = true;
            break;
        }
    }
    candidates
}

fn source_relative(root: &Path, path: &Path, max_depth: usize) -> Result<String, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "provider history source escaped its root")?;
    validate_relative_path(relative, max_depth)?;
    let text = relative
        .to_str()
        .ok_or("provider history source is not UTF-8")?;
    if text.len() > MAX_RELATIVE_SOURCE_BYTES || text.chars().any(char::is_control) {
        return Err("provider history source name is invalid".into());
    }
    Ok(relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(component) => component.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/"))
}

fn validate_relative_source(source: &str, max_depth: usize) -> Result<PathBuf, String> {
    if source.is_empty()
        || source.len() > MAX_RELATIVE_SOURCE_BYTES
        || source.chars().any(char::is_control)
    {
        return Err("invalid_argument: provider history source is invalid".into());
    }
    let path = PathBuf::from(source);
    validate_relative_path(&path, max_depth)
        .map_err(|_| "invalid_argument: provider history source must be a normal relative path")?;
    let normalized = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(component) => component.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    if normalized != source {
        return Err(
            "invalid_argument: provider history source must use exact normal components".into(),
        );
    }
    if !is_jsonl(&path) {
        return Err("invalid_argument: provider history source must be a JSONL file".into());
    }
    Ok(path)
}

fn validate_relative_path(path: &Path, max_depth: usize) -> Result<(), String> {
    if path.is_absolute() {
        return Err("absolute path".into());
    }
    let components = path.components().collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
        || components.len().saturating_sub(1) > max_depth
    {
        return Err("unsafe relative path".into());
    }
    Ok(())
}

fn reject_symlink_components(root: &Path, relative: &Path) -> Result<(), String> {
    let root_metadata = fs::symlink_metadata(root)
        .map_err(|_| "target_absent: provider history root does not exist".to_owned())?;
    if !root_metadata.file_type().is_dir() || root_metadata.file_type().is_symlink() {
        return Err("invalid_argument: provider history root is unsafe".into());
    }
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err("invalid_argument: provider history source is unsafe".into());
        };
        current.push(component);
        let metadata = fs::symlink_metadata(&current).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                "target_absent: provider history source no longer exists".to_owned()
            }
            _ => format!("provider_history_unreadable: provider history source: {error}"),
        })?;
        if metadata.file_type().is_symlink() {
            return Err(
                "invalid_argument: provider history source may not contain symlinks".into(),
            );
        }
    }
    Ok(())
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().and_then(|extension| extension.to_str()) == Some("jsonl")
}

fn read_header(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.file_type().is_file() {
        return Err("provider history source is not a regular file".into());
    }
    let mut bytes = Vec::with_capacity(limit.min(8 * 1024));
    let mut bounded: Take<File> = file.take(limit as u64);
    bounded
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

fn parse_entry(spec: ProviderSpec, candidate: &Candidate, header: &[u8]) -> Result<Entry, String> {
    let (session_ref, cwd, title) = match spec.provider {
        "claude" => parse_claude(header, &candidate.path)?,
        "codex" => parse_codex(header)?,
        _ => return Err("unsupported provider".into()),
    };
    if !Path::new(&cwd).is_absolute() || cwd.len() > 4096 || cwd.chars().any(char::is_control) {
        return Err(
            "provider history cwd must be an absolute path without controls, at most 4096 bytes"
                .into(),
        );
    }
    crate::providers::resume(spec.provider, &session_ref)
        .map_err(|error| format!("invalid provider session reference: {error}"))?;
    Ok(Entry {
        provider: spec.provider.into(),
        session_ref,
        cwd,
        title,
        relative_source: candidate.relative_source.clone(),
        digest: header_digest(spec.provider, &candidate.relative_source, header),
        saved_at_ms: candidate.saved_at_ms,
    })
}

fn parse_claude(header: &[u8], path: &Path) -> Result<(String, String, Option<String>), String> {
    let mut session = None;
    let mut cwd = None;
    let mut title = None;
    for value in header_values(header) {
        set_consistent(&mut session, value.get("sessionId").and_then(Value::as_str))?;
        set_consistent(&mut cwd, value.get("cwd").and_then(Value::as_str))?;
        if title.is_none() {
            title = metadata_title(&value).or_else(|| claude_user_title(&value));
        }
    }
    let session = session.ok_or("Claude header has no sessionId")?;
    let cwd = cwd.ok_or("Claude header has no cwd")?;
    if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str())
        && !stem.is_empty()
        && stem != session
    {
        return Err("Claude sessionId does not match its file name".into());
    }
    Ok((session, cwd, title))
}

fn parse_codex(header: &[u8]) -> Result<(String, String, Option<String>), String> {
    let mut session = None;
    let mut cwd = None;
    let mut title = None;
    for value in header_values(header) {
        match value.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                let payload = value
                    .get("payload")
                    .and_then(Value::as_object)
                    .ok_or("Codex session_meta has no payload")?;
                set_consistent(&mut session, payload.get("id").and_then(Value::as_str))?;
                set_consistent(&mut cwd, payload.get("cwd").and_then(Value::as_str))?;
                if title.is_none() {
                    title = ["title", "summary"]
                        .into_iter()
                        .find_map(|field| payload.get(field).and_then(Value::as_str))
                        .and_then(bounded_title);
                }
            }
            Some("response_item") if title.is_none() => {
                title = codex_user_title(&value);
            }
            _ => {}
        }
    }
    Ok((
        session.ok_or("Codex header has no session_meta.payload.id")?,
        cwd.ok_or("Codex header has no session_meta.payload.cwd")?,
        title,
    ))
}

fn header_values(header: &[u8]) -> impl Iterator<Item = Value> + '_ {
    let complete = match header.iter().rposition(|byte| *byte == b'\n') {
        Some(last) => &header[..=last],
        None => header,
    };
    complete
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
}

fn set_consistent(slot: &mut Option<String>, value: Option<&str>) -> Result<(), String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if slot.as_deref().is_some_and(|current| current != value) {
        return Err("provider history header identity is inconsistent".into());
    }
    if slot.is_none() {
        *slot = Some(value.to_owned());
    }
    Ok(())
}

fn metadata_title(value: &Value) -> Option<String> {
    ["customTitle", "title", "summary"]
        .into_iter()
        .find_map(|field| value.get(field).and_then(Value::as_str))
        .and_then(bounded_title)
}

fn claude_user_title(value: &Value) -> Option<String> {
    if value.get("type").and_then(Value::as_str) == Some("last-prompt") {
        return value
            .get("lastPrompt")
            .and_then(Value::as_str)
            .and_then(bounded_title);
    }
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = value.get("message")?.get("content")?;
    match content {
        Value::String(text) => bounded_title(text),
        Value::Array(items) => bounded_title(
            &items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        _ => None,
    }
}

fn codex_user_title(value: &Value) -> Option<String> {
    let payload = value.get("payload")?;
    if payload.get("type").and_then(Value::as_str) != Some("message")
        || payload.get("role").and_then(Value::as_str) != Some("user")
    {
        return None;
    }
    let text = payload
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|item| item.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    bounded_title(&text)
}

fn bounded_title(text: &str) -> Option<String> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let end = normalized
        .char_indices()
        .map(|(index, character)| index + character.len_utf8())
        .take_while(|end| *end <= MAX_TITLE_BYTES)
        .last()
        .unwrap_or(0);
    (end > 0).then(|| normalized[..end].to_owned())
}

fn header_digest(provider: &str, relative_source: &str, header: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"masil-provider-history-v1\0");
    digest.update((provider.len() as u64).to_be_bytes());
    digest.update(provider.as_bytes());
    digest.update((relative_source.len() as u64).to_be_bytes());
    digest.update(relative_source.as_bytes());
    digest.update((header.len() as u64).to_be_bytes());
    digest.update(header);
    format!("{:x}", digest.finalize())
}

fn modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::io::Write;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "masil-provider-history-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, text: &str, modified_ms: u64) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = File::create(path).unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(modified_ms))
            .unwrap();
    }

    fn claude(session: &str, cwd: &str, title: &str) -> String {
        format!(
            "{{\"type\":\"user\",\"sessionId\":{session:?},\"cwd\":{cwd:?},\"message\":{{\"content\":{title:?}}}}}\n"
        )
    }

    fn codex(session: &str, cwd: &str, title: &str) -> String {
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":{session:?},\"cwd\":{cwd:?}}}}}\n{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":{title:?}}}]}}}}\n"
        )
    }

    #[test]
    fn reads_verified_formats_deduplicates_and_orders_newest_first() {
        let home = TempHome::new();
        let claude_root = home.path().join(".claude/projects/project");
        write(
            &claude_root.join("session-a.jsonl"),
            &claude("session-a", "/work/a", "first question"),
            100,
        );
        write(
            &home
                .path()
                .join(".claude/projects/duplicate/session-a.jsonl"),
            &claude("session-a", "/work/a", "newer copy"),
            300,
        );
        write(
            &claude_root.join("session-b.jsonl"),
            &claude("session-b", "/work/b", "second question"),
            200,
        );
        let listing = scan(home.path(), "claude").unwrap();
        assert!(!listing.truncated);
        assert_eq!(listing.unreadable, 0);
        assert_eq!(listing.entries.len(), 2);
        assert_eq!(listing.entries[0].session_ref, "session-a");
        assert_eq!(listing.entries[0].title.as_deref(), Some("newer copy"));
        assert_eq!(listing.entries[1].session_ref, "session-b");

        let codex_path = home.path().join(".codex/sessions/2026/11/rollout.jsonl");
        write(
            &codex_path,
            &codex("codex-session", "/work/c", "codex question"),
            400,
        );
        let codex_listing = scan(home.path(), "codex").unwrap();
        assert_eq!(codex_listing.entries[0].session_ref, "codex-session");
        assert_eq!(codex_listing.entries[0].cwd, "/work/c");
        assert_eq!(
            codex_listing.entries[0].title.as_deref(),
            Some("codex question")
        );
    }

    #[test]
    fn malformed_conflicting_and_overlong_headers_are_not_listed() {
        let home = TempHome::new();
        let root = home.path().join(".claude/projects/project");
        write(&root.join("bad.jsonl"), "not-json\n", 1);
        write(
            &root.join("filename.jsonl"),
            &claude("different", "/work", "mismatch"),
            2,
        );
        let padding = "x".repeat(MAX_HEADER_BYTES);
        write(
            &root.join("late.jsonl"),
            &format!("{padding}\n{}", claude("late", "/work", "late")),
            3,
        );
        write(
            &root.join("control.jsonl"),
            &claude("control", "/work\nother", "bad cwd"),
            4,
        );
        write(
            &root.join("long.jsonl"),
            &claude("long", &format!("/{}", "x".repeat(4096)), "long cwd"),
            5,
        );
        let listing = scan(home.path(), "claude").unwrap();
        assert!(listing.entries.is_empty());
        assert_eq!(listing.unreadable, 5);
    }

    #[test]
    fn file_bound_sets_truncated_and_keeps_output_bounded() {
        let home = TempHome::new();
        let root = home.path().join(".codex/sessions/2026/11/27");
        for index in 0..=MAX_FILES {
            let session = format!("session-{index:03}");
            write(
                &root.join(format!("{session}.jsonl")),
                &codex(&session, "/work", "title"),
                index as u64,
            );
        }
        let listing = scan(home.path(), "codex").unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.entries.len(), MAX_FILES);
        assert_eq!(listing.entries[0].session_ref, "session-128");
    }

    #[test]
    fn fifo_with_jsonl_name_is_rejected_without_blocking() {
        let home = TempHome::new();
        let fifo = home.path().join(".codex/sessions/fifo.jsonl");
        fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        let fifo_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_path` is a live, NUL-terminated path and the mode is
        // a valid permission mask. The temporary directory owns the result.
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);

        let started = Instant::now();
        assert!(read_header(&fifo, MAX_HEADER_BYTES).is_err());
        assert!(started.elapsed() < Duration::from_secs(2));

        let listing = scan(home.path(), "codex").unwrap();
        assert!(listing.entries.is_empty());
        assert_eq!(listing.unreadable, 1);
    }

    #[test]
    fn resolve_rechecks_digest_and_rejects_symlinks_and_unsafe_paths() {
        let home = TempHome::new();
        let source = home.path().join(".codex/sessions/2026/11/session.jsonl");
        write(&source, &codex("session-1", "/work", "question"), 10);
        let listed = scan(home.path(), "codex").unwrap().entries.remove(0);
        let resolved = resolve(
            home.path(),
            "codex",
            &listed.relative_source,
            &listed.digest,
        )
        .unwrap();
        assert_eq!(resolved.session_ref, "session-1");

        write(&source, &codex("session-2", "/work", "changed"), 20);
        assert!(
            resolve(
                home.path(),
                "codex",
                &listed.relative_source,
                &listed.digest,
            )
            .unwrap_err()
            .starts_with("identity_mismatch:")
        );
        assert!(
            resolve(home.path(), "codex", "../outside.jsonl", &listed.digest)
                .unwrap_err()
                .starts_with("invalid_argument:")
        );

        let outside = home.path().join("outside.jsonl");
        write(&outside, &codex("outside", "/work", "outside"), 30);
        let link = home.path().join(".codex/sessions/link.jsonl");
        symlink(&outside, &link).unwrap();
        assert!(
            resolve(home.path(), "codex", "link.jsonl", &listed.digest)
                .unwrap_err()
                .contains("symlink")
        );
        let rescanned = scan(home.path(), "codex").unwrap();
        assert!(
            rescanned
                .entries
                .iter()
                .all(|entry| entry.session_ref != "outside")
        );
        assert!(rescanned.unreadable >= 1);
    }

    #[test]
    fn rejects_unsupported_providers_without_touching_other_roots() {
        let home = TempHome::new();
        let error = scan(home.path(), "opencode").unwrap_err();
        assert!(error.starts_with("unsupported_provider:"));
        let error = resolve(home.path(), "opencode", "x.jsonl", &"0".repeat(64)).unwrap_err();
        assert!(error.starts_with("unsupported_provider:"));
    }
}
