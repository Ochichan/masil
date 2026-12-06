//! Run tokens (RM-05, docs/agent-integration.md): each launch gets a random
//! token in a private file, and the pane's environment names the file, never
//! the token. A provider hook shows it; the pane's run evidence keeps only
//! its SHA-256. This is in addition to the process-tree check and prevents
//! accidents only: any process of the same user can read the file.

use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The variable a launched pane carries.
pub(crate) const VARIABLE: &str = "MASIL_AGENT_TOKEN_FILE";
/// A run not listed yet may be starting: its token stays this long.
const STARTING: Duration = Duration::from_secs(120);

/// One directory per server: the state directory is the user's.
fn directory(socket: &Path) -> Result<PathBuf, String> {
    let digest = hex(&Sha256::digest(socket.as_os_str().as_encoded_bytes())[..8]);
    super::private_directory(&super::state_base()?.join("masil/tokens").join(digest))
}

fn valid(run: &str) -> bool {
    !run.is_empty()
        && run.len() <= 128
        && run
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A new token for `run`: the file it is in and its SHA-256. Nothing is
/// removed here by age: a run that lives for months keeps reporting with
/// its token, and what this module knows cannot tell it from an ended one.
/// The tokens of ended runs go with `remove` and `prune_ended`.
pub(crate) fn create(socket: &Path, run: &str) -> Result<(PathBuf, String), String> {
    if !valid(run) {
        return Err("invalid run for a token".into());
    }
    create_in(&directory(socket)?, run)
}

/// The only token-file environment path admitted for this socket/run.
pub(super) fn expected_path(socket: &Path, run: &str) -> Result<PathBuf, String> {
    if !valid(run) {
        return Err("invalid run for a token".into());
    }
    Ok(directory(socket)?.join(run))
}

fn create_in(directory: &Path, run: &str) -> Result<(PathBuf, String), String> {
    let mut token = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut token))
        .map_err(|error| format!("run token: {error}"))?;
    let token = hex(&token);
    let path = directory.join(run);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
        .map_err(|error| format!("run token: {error}"))?;
    file.write_all(token.as_bytes())
        .map_err(|error| format!("run token: {error}"))?;
    Ok((path, hex(&Sha256::digest(token.as_bytes()))))
}

/// The run ended: its token goes.
pub(crate) fn remove(socket: &Path, run: &str) {
    if valid(run)
        && let Ok(directory) = directory(socket)
    {
        let _ = std::fs::remove_file(directory.join(run));
    }
}

/// Removes the tokens of runs that no longer run on this server.
pub(crate) fn prune_ended(socket: &Path, live: &std::collections::HashSet<String>) {
    if let Ok(directory) = directory(socket) {
        prune(&directory, |run| !live.contains(run), STARTING);
    }
}

fn prune(directory: &Path, ended: impl Fn(&str) -> bool, older: Duration) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let old = entry
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > older);
        if old && name.to_str().is_some_and(&ended) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The token this process's environment names, checked against the hash
/// the run recorded.
pub(crate) fn check(socket: &Path, expected: &str) -> Result<(), String> {
    let refused = |why: &str| Err(format!("identity_mismatch: run token {why}"));
    let Some(path) = std::env::var_os(VARIABLE).map(PathBuf::from) else {
        return refused("missing from the hook's environment");
    };
    // The file the launch named; the hook's own state directory may differ
    // from the launcher's, so only the file is checked.
    let _ = socket;
    let Ok(mut file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(&path)
    else {
        return refused("file is gone");
    };
    let owner = file.metadata().is_ok_and(|metadata| {
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o077 == 0
    });
    if !owner {
        return refused("file is not private");
    }
    let mut token = Vec::new();
    if (&mut file).take(128).read_to_end(&mut token).is_err() {
        return refused("file cannot be read");
    }
    if hex(&Sha256::digest(&token)) != expected {
        return refused("does not match this run");
    }
    // In use: `prune_ended` counts its age from now.
    let now = std::time::SystemTime::now();
    let _ = file.set_times(
        std::fs::FileTimes::new()
            .set_modified(now)
            .set_accessed(now),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aged(path: &Path, age: Duration) {
        let then = std::time::SystemTime::now() - age;
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(then))
            .unwrap();
    }

    #[test]
    fn a_launch_leaves_the_tokens_of_other_runs_and_the_sweep_removes_ended_ones() {
        let directory =
            std::env::temp_dir().join(format!("masil-run-tokens-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).unwrap();
        // A run that has lived for two months without a hook report, and one
        // that ended an hour ago.
        let (live, _) = create_in(&directory, "live").unwrap();
        let (ended, _) = create_in(&directory, "ended").unwrap();
        aged(&live, Duration::from_secs(60 * 24 * 60 * 60));
        aged(&ended, Duration::from_secs(60 * 60));
        let (fresh, hash) = create_in(&directory, "fresh").unwrap();
        assert_eq!(hash.len(), 64);
        assert!(live.exists() && ended.exists() && fresh.exists());
        // What the resident sweep does with the runs it lists.
        let listed = std::collections::HashSet::from(["live".to_owned()]);
        prune(&directory, |run| !listed.contains(run), STARTING);
        assert!(live.exists());
        assert!(!ended.exists());
        // Not listed yet, but still starting.
        assert!(fresh.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
