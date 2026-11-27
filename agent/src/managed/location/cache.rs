//! Bounded, asynchronous local Git location discovery.

use crate::worktree::git;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const ENTRY_LIMIT: usize = 128;
const PENDING_LIMIT: usize = 4;
const TTL: Duration = Duration::from_secs(30);
const DISCOVERY_TIME: Duration = Duration::from_millis(500);
const OUTPUT_LIMIT: usize = 16 * 1024;
const CWD_LIMIT: usize = 4 * 1024;
const TIMEOUT: &str = "location lookup timed out";

/// Git metadata used to derive a local project label.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GitLocation {
    pub(crate) root: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) detached: bool,
}

/// A process-local cache. Clones share entries, jobs, deadlines and wake state.
#[derive(Clone)]
pub(crate) struct Cache {
    inner: Arc<Inner>,
}

struct Inner {
    state: Mutex<State>,
    wake: Mutex<Option<Arc<Notify>>>,
    dirty: AtomicBool,
    clock: Arc<dyn Clock>,
    runner: Arc<Runner>,
    ttl: Duration,
    entry_limit: usize,
    pending_limit: usize,
}

type Runner = dyn Fn(&Path) -> JobResult + Send + Sync;

#[derive(Default)]
struct State {
    entries: HashMap<CacheKey, Entry>,
    current: HashMap<String, CacheKey>,
    pending: HashMap<String, u64>,
    generations: HashMap<String, u64>,
    use_counter: u64,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    cwd: String,
    identity: Option<DirectoryIdentity>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct DirectoryIdentity {
    canonical: PathBuf,
    device: u64,
    inode: u64,
}

struct Entry {
    value: Option<GitLocation>,
    expires_at: Instant,
    last_used: u64,
}

enum JobResult {
    Complete {
        identity: Option<DirectoryIdentity>,
        value: Option<GitLocation>,
    },
    /// The directory changed while Git was running. Do not cache either view.
    Changed,
}

trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

impl Cache {
    pub(crate) fn new() -> Self {
        Self::configured(
            Arc::new(SystemClock),
            Arc::new(discover),
            TTL,
            ENTRY_LIMIT,
            PENDING_LIMIT,
        )
    }

    /// Return a fresh cached value and admit a refresh when one is missing.
    ///
    /// This method performs no filesystem or Git work on the caller's thread.
    /// A fresh negative cache entry and a cache miss both return `None`.
    pub(crate) fn lookup(&self, cwd: &str) -> Option<GitLocation> {
        let cwd = valid_cwd(cwd)?;
        let now = self.inner.clock.now();
        let (value, job) = {
            let mut state = lock(&self.inner.state);
            if let Some(value) = fresh(&mut state, cwd, now) {
                return value;
            }
            let job = admit(&mut state, cwd, self.inner.pending_limit);
            (None, job)
        };
        if let Some(generation) = job {
            self.spawn(cwd.to_owned(), generation);
        }
        value
    }

    /// Return a fresh cached value without admitting background work.
    pub(crate) fn peek(&self, cwd: &str) -> Option<GitLocation> {
        let cwd = valid_cwd(cwd)?;
        let now = self.inner.clock.now();
        fresh(&mut lock(&self.inner.state), cwd, now).flatten()
    }

    /// Whether any unrefreshed entry has reached its TTL.
    pub(crate) fn refresh_due(&self) -> bool {
        let now = self.inner.clock.now();
        let state = lock(&self.inner.state);
        state.pending.is_empty() && state.entries.values().any(|entry| entry.expires_at <= now)
    }

    /// The next TTL deadline, unless completion will wake the resident first.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let state = lock(&self.inner.state);
        if state.pending.is_empty() {
            state.entries.values().map(|entry| entry.expires_at).min()
        } else {
            None
        }
    }

    pub(crate) fn take_dirty(&self) -> bool {
        self.inner.dirty.swap(false, Ordering::AcqRel)
    }

    pub(crate) fn set_wake(&self, wake: Arc<Notify>) {
        *lock(&self.inner.wake) = Some(Arc::clone(&wake));
        if self.inner.dirty.load(Ordering::Acquire) {
            wake.notify_one();
        }
    }

    /// Forget cache state outside a fresh local-cwd inventory.
    ///
    /// Running jobs retain their slots until they finish, but removing their
    /// generation prevents an obsolete completion from publishing a value.
    pub(crate) fn retain_cwds(&self, cwds: &[String]) {
        let retained = cwds
            .iter()
            .filter_map(|cwd| valid_cwd(cwd))
            .collect::<HashSet<_>>();
        let mut state = lock(&self.inner.state);
        state
            .entries
            .retain(|key, _| retained.contains(key.cwd.as_str()));
        state
            .current
            .retain(|cwd, _| retained.contains(cwd.as_str()));
        state
            .generations
            .retain(|cwd, _| retained.contains(cwd.as_str()));
    }

    fn configured(
        clock: Arc<dyn Clock>,
        runner: Arc<Runner>,
        ttl: Duration,
        entry_limit: usize,
        pending_limit: usize,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State::default()),
                wake: Mutex::new(None),
                dirty: AtomicBool::new(false),
                clock,
                runner,
                ttl,
                entry_limit,
                pending_limit,
            }),
        }
    }

    fn spawn(&self, cwd: String, generation: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.refuse_admission(&cwd, generation);
            return;
        };
        let worker = self.clone();
        drop(runtime.spawn_blocking(move || {
            let result = (worker.inner.runner)(Path::new(&cwd));
            worker.complete(cwd, generation, result);
        }));
    }

    fn refuse_admission(&self, cwd: &str, generation: u64) {
        let mut state = lock(&self.inner.state);
        if state.pending.get(cwd) == Some(&generation) {
            state.pending.remove(cwd);
            clean_generation(&mut state, cwd);
        }
    }

    fn complete(&self, cwd: String, generation: u64, result: JobResult) {
        {
            let mut state = lock(&self.inner.state);
            if state.pending.get(&cwd) == Some(&generation) {
                state.pending.remove(&cwd);
                if state.generations.get(&cwd) == Some(&generation) {
                    if let JobResult::Complete { identity, value } = result {
                        if let Some(previous) = state.current.remove(&cwd) {
                            state.entries.remove(&previous);
                        }
                        state.use_counter = state.use_counter.wrapping_add(1);
                        let key = CacheKey {
                            cwd: cwd.clone(),
                            identity,
                        };
                        let entry = Entry {
                            value,
                            expires_at: self.inner.clock.now() + self.inner.ttl,
                            last_used: state.use_counter,
                        };
                        state.entries.insert(key.clone(), entry);
                        state.current.insert(cwd.clone(), key);
                        evict(&mut state, self.inner.entry_limit);
                    }
                }
                clean_generation(&mut state, &cwd);
            }
        }
        self.inner.dirty.store(true, Ordering::Release);
        if let Some(wake) = lock(&self.inner.wake).clone() {
            wake.notify_one();
        }
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

/// `Some(None)` means a fresh negative entry. `None` means missing or stale.
fn fresh(state: &mut State, cwd: &str, now: Instant) -> Option<Option<GitLocation>> {
    let key = state.current.get(cwd)?.clone();
    let fresh = state.entries.get(&key)?.expires_at > now;
    if !fresh {
        return None;
    }
    state.use_counter = state.use_counter.wrapping_add(1);
    let use_counter = state.use_counter;
    let entry = state.entries.get_mut(&key)?;
    entry.last_used = use_counter;
    Some(entry.value.clone())
}

fn admit(state: &mut State, cwd: &str, pending_limit: usize) -> Option<u64> {
    if pending_limit == 0 || state.pending.len() >= pending_limit || state.pending.contains_key(cwd)
    {
        return None;
    }
    let generation = state
        .generations
        .get(cwd)
        .copied()
        .unwrap_or_default()
        .wrapping_add(1);
    state.generations.insert(cwd.to_owned(), generation);
    state.pending.insert(cwd.to_owned(), generation);
    Some(generation)
}

fn evict(state: &mut State, limit: usize) {
    while state.entries.len() > limit {
        let Some(key) = state
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        state.entries.remove(&key);
        if state.current.get(&key.cwd) == Some(&key) {
            state.current.remove(&key.cwd);
        }
        clean_generation(state, &key.cwd);
    }
}

fn clean_generation(state: &mut State, cwd: &str) {
    if !state.current.contains_key(cwd) && !state.pending.contains_key(cwd) {
        state.generations.remove(cwd);
    }
}

fn valid_cwd(cwd: &str) -> Option<&str> {
    if cwd.is_empty()
        || cwd.len() > CWD_LIMIT
        || cwd.chars().any(char::is_control)
        || !Path::new(cwd).is_absolute()
    {
        return None;
    }
    Some(cwd)
}

fn discover(cwd: &Path) -> JobResult {
    discover_with(cwd, |dir, args, ok, deadline, limit| {
        git::output_within(dir, args, ok, deadline, limit, TIMEOUT)
    })
}

fn discover_with<F>(cwd: &Path, mut run: F) -> JobResult
where
    F: FnMut(&Path, &[&str], &[i32], Instant, usize) -> Result<git::Output, String>,
{
    let before = directory_identity(cwd);
    let Some(identity) = before.as_ref() else {
        return JobResult::Complete {
            identity: None,
            value: None,
        };
    };

    let deadline = Instant::now() + DISCOVERY_TIME;
    let root = run(
        &identity.canonical,
        &["rev-parse", "--show-toplevel"],
        &[0],
        deadline,
        OUTPUT_LIMIT,
    )
    .ok()
    .filter(|output| !output.truncated)
    .and_then(|output| {
        let used = output.stdout.len();
        parse_root(output.stdout).map(|root| (root, used))
    });

    let value = root.map(|(root, used)| {
        let branch = if Instant::now() < deadline {
            run(
                &identity.canonical,
                &["symbolic-ref", "--quiet", "--short", "HEAD"],
                &[0, 1],
                deadline,
                OUTPUT_LIMIT.saturating_sub(used),
            )
            .ok()
            .filter(|output| !output.truncated)
        } else {
            None
        };
        let detached = branch.as_ref().is_some_and(|output| output.code == Some(1));
        let branch = branch
            .filter(|output| output.code == Some(0))
            .and_then(|output| parse_branch(&output.stdout));
        GitLocation {
            root,
            branch,
            detached,
        }
    });

    if directory_identity(cwd).as_ref() != before.as_ref() {
        JobResult::Changed
    } else {
        JobResult::Complete {
            identity: before,
            value,
        }
    }
}

fn directory_identity(cwd: &Path) -> Option<DirectoryIdentity> {
    let canonical = cwd.canonicalize().ok()?;
    let metadata = canonical.metadata().ok()?;
    if !metadata.is_dir() {
        return None;
    }
    Some(DirectoryIdentity {
        canonical,
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn parse_root(mut bytes: Vec<u8>) -> Option<PathBuf> {
    while bytes
        .last()
        .is_some_and(|byte| matches!(byte, b'\n' | b'\r'))
    {
        bytes.pop();
    }
    if bytes.is_empty()
        || bytes
            .iter()
            .any(|byte| *byte == 0 || *byte < b' ' || *byte == 0x7f)
    {
        return None;
    }
    let root = PathBuf::from(OsString::from_vec(bytes));
    root.is_absolute().then_some(root)
}

fn parse_branch(bytes: &[u8]) -> Option<String> {
    let branch = std::str::from_utf8(bytes)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    if branch.is_empty() || branch.chars().any(char::is_control) {
        None
    } else {
        Some(branch.to_owned())
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc;

    struct TestClock {
        base: Instant,
        elapsed_ms: AtomicU64,
    }

    impl TestClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed_ms: AtomicU64::new(0),
            }
        }

        fn advance(&self, duration: Duration) {
            self.elapsed_ms.fetch_add(
                u64::try_from(duration.as_millis()).unwrap(),
                Ordering::SeqCst,
            );
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "masil-location-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn location(root: &str, branch: &str) -> GitLocation {
        GitLocation {
            root: PathBuf::from(root),
            branch: Some(branch.to_owned()),
            detached: false,
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    fn test_cache(clock: Arc<TestClock>, runner: Arc<Runner>) -> Cache {
        Cache::configured(clock, runner, TTL, ENTRY_LIMIT, PENDING_LIMIT)
    }

    fn wait_dirty(cache: &Cache) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cache.take_dirty() {
            assert!(Instant::now() < deadline, "background location job stalled");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn positive_and_negative_entries_observe_the_same_ttl() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let clock = Arc::new(TestClock::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let runner: Arc<Runner> = {
            let runs = Arc::clone(&runs);
            Arc::new(move |cwd| {
                runs.fetch_add(1, Ordering::SeqCst);
                JobResult::Complete {
                    identity: None,
                    value: cwd.ends_with("repo").then(|| location("/repo", "main")),
                }
            })
        };
        let cache = test_cache(Arc::clone(&clock), runner);

        assert_eq!(cache.lookup("/repo"), None);
        wait_dirty(&cache);
        assert_eq!(cache.lookup("/repo"), Some(location("/repo", "main")));
        assert_eq!(cache.lookup("/plain"), None);
        wait_dirty(&cache);
        assert_eq!(cache.lookup("/plain"), None);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(cache.next_deadline(), Some(clock.now() + TTL));

        clock.advance(TTL);
        assert!(cache.refresh_due());
        assert_eq!(cache.peek("/repo"), None);
        assert_eq!(cache.lookup("/repo"), None);
        wait_dirty(&cache);
        assert_eq!(cache.lookup("/repo"), Some(location("/repo", "main")));
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn capacity_and_pending_jobs_stay_bounded() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let clock = Arc::new(TestClock::new());
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let started = Arc::new(AtomicUsize::new(0));
        let runner: Arc<Runner> = {
            let release_rx = Arc::clone(&release_rx);
            let started = Arc::clone(&started);
            Arc::new(move |cwd| {
                started.fetch_add(1, Ordering::SeqCst);
                lock(&release_rx).recv().unwrap();
                JobResult::Complete {
                    identity: None,
                    value: Some(location(cwd.to_str().unwrap(), "main")),
                }
            })
        };
        let cache = Cache::configured(clock, runner, TTL, 2, 4);
        for cwd in ["/a", "/b", "/c", "/d", "/e"] {
            assert_eq!(cache.lookup(cwd), None);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while started.load(Ordering::SeqCst) != 4 {
            assert!(Instant::now() < deadline, "jobs did not start");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&cache.inner.state).pending.len(), 4);
        assert!(!cache.refresh_due());
        assert_eq!(cache.next_deadline(), None);

        for _ in 0..4 {
            release_tx.send(()).unwrap();
        }
        while lock(&cache.inner.state).pending.len() != 0 {
            assert!(Instant::now() < deadline, "jobs did not finish");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(lock(&cache.inner.state).entries.len(), 2);
        cache.take_dirty();

        assert_eq!(cache.lookup("/e"), None);
        release_tx.send(()).unwrap();
        wait_dirty(&cache);
        assert_eq!(cache.lookup("/e"), Some(location("/e", "main")));
        assert_eq!(lock(&cache.inner.state).entries.len(), 2);
    }

    #[test]
    fn an_old_generation_cannot_publish_over_a_new_job() {
        let clock = Arc::new(TestClock::new());
        let cache = test_cache(Arc::clone(&clock), Arc::new(|_| JobResult::Changed));
        {
            let mut state = lock(&cache.inner.state);
            state.pending.insert("/repo".to_owned(), 2);
            state.generations.insert("/repo".to_owned(), 2);
        }
        cache.complete(
            "/repo".to_owned(),
            1,
            JobResult::Complete {
                identity: None,
                value: Some(location("/old", "old")),
            },
        );
        assert_eq!(cache.peek("/repo"), None);
        assert_eq!(lock(&cache.inner.state).pending.get("/repo"), Some(&2));

        cache.complete(
            "/repo".to_owned(),
            2,
            JobResult::Complete {
                identity: None,
                value: Some(location("/new", "new")),
            },
        );
        assert_eq!(cache.peek("/repo"), Some(location("/new", "new")));
    }

    #[test]
    fn retired_expired_entries_leave_no_deadline() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let clock = Arc::new(TestClock::new());
        let cache = test_cache(
            Arc::clone(&clock),
            Arc::new(|_| JobResult::Complete {
                identity: None,
                value: Some(location("/gone", "main")),
            }),
        );
        assert_eq!(cache.lookup("/gone"), None);
        wait_dirty(&cache);
        assert_eq!(cache.lookup("/gone"), Some(location("/gone", "main")));
        clock.advance(TTL);
        assert!(cache.refresh_due());

        cache.retain_cwds(&[]);
        assert_eq!(cache.peek("/gone"), None);
        assert!(!cache.refresh_due());
        assert_eq!(cache.next_deadline(), None);
    }

    #[test]
    fn retiring_a_pending_cwd_keeps_its_slot_and_discards_its_completion() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let started = Arc::new(AtomicUsize::new(0));
        let runner: Arc<Runner> = {
            let release_rx = Arc::clone(&release_rx);
            let started = Arc::clone(&started);
            Arc::new(move |cwd| {
                started.fetch_add(1, Ordering::SeqCst);
                lock(&release_rx).recv().unwrap();
                JobResult::Complete {
                    identity: None,
                    value: Some(location(cwd.to_str().unwrap(), "main")),
                }
            })
        };
        let cache = Cache::configured(Arc::new(TestClock::new()), runner, TTL, ENTRY_LIMIT, 1);
        assert_eq!(cache.lookup("/gone"), None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while started.load(Ordering::SeqCst) != 1 {
            assert!(Instant::now() < deadline, "job did not start");
            std::thread::sleep(Duration::from_millis(2));
        }

        cache.retain_cwds(&[]);
        assert_eq!(lock(&cache.inner.state).pending.len(), 1);
        assert_eq!(cache.lookup("/replacement"), None);
        assert_eq!(started.load(Ordering::SeqCst), 1);

        release_tx.send(()).unwrap();
        wait_dirty(&cache);
        assert!(lock(&cache.inner.state).pending.is_empty());
        assert_eq!(cache.peek("/gone"), None);

        assert_eq!(cache.lookup("/replacement"), None);
        while started.load(Ordering::SeqCst) != 2 {
            assert!(Instant::now() < deadline, "replacement job did not start");
            std::thread::sleep(Duration::from_millis(2));
        }
        release_tx.send(()).unwrap();
        wait_dirty(&cache);
        assert_eq!(
            cache.lookup("/replacement"),
            Some(location("/replacement", "main"))
        );
    }

    #[test]
    fn invalid_cwds_do_not_start_work() {
        let runs = Arc::new(AtomicUsize::new(0));
        let runner: Arc<Runner> = {
            let runs = Arc::clone(&runs);
            Arc::new(move |_| {
                runs.fetch_add(1, Ordering::SeqCst);
                JobResult::Changed
            })
        };
        let cache = test_cache(Arc::new(TestClock::new()), runner);
        for cwd in ["relative", "/bad\npath", ""] {
            assert_eq!(cache.lookup(cwd), None);
        }
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        assert!(lock(&cache.inner.state).pending.is_empty());
    }

    #[test]
    fn a_valid_lookup_without_a_runtime_refuses_admission() {
        let runs = Arc::new(AtomicUsize::new(0));
        let runner: Arc<Runner> = {
            let runs = Arc::clone(&runs);
            Arc::new(move |_| {
                runs.fetch_add(1, Ordering::SeqCst);
                JobResult::Changed
            })
        };
        let cache = test_cache(Arc::new(TestClock::new()), runner);

        assert_eq!(cache.lookup("/repo"), None);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let state = lock(&cache.inner.state);
        assert!(state.pending.is_empty());
        assert!(state.generations.is_empty());
        assert!(!cache.inner.dirty.load(Ordering::Acquire));
    }

    #[test]
    fn real_git_discovery_handles_unborn_and_detached_heads_without_writes() {
        let repo = TempDir::new("git");
        assert!(
            Command::new("git")
                .args(["init", "-b", "main"])
                .arg(&repo.0)
                .status()
                .unwrap()
                .success()
        );
        let unborn = match discover(&repo.0) {
            JobResult::Complete {
                value: Some(value), ..
            } => value,
            _ => panic!("repository was not discovered"),
        };
        assert_eq!(unborn.root, repo.0.canonicalize().unwrap());
        assert_eq!(unborn.branch.as_deref(), Some("main"));
        assert!(!unborn.detached);
        assert!(!repo.0.join(".git/index").exists());
        assert!(!repo.0.join(".git/index.lock").exists());

        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo.0)
                .args([
                    "-c",
                    "user.name=Masil Test",
                    "-c",
                    "user.email=masil@example.invalid",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&repo.0)
                .args(["checkout", "--detach"])
                .status()
                .unwrap()
                .success()
        );
        let detached = match discover(&repo.0) {
            JobResult::Complete {
                value: Some(value), ..
            } => value,
            _ => panic!("detached repository was not discovered"),
        };
        assert_eq!(detached.branch, None);
        assert!(detached.detached);
        assert!(!repo.0.join(".git/index.lock").exists());
    }

    #[test]
    fn expired_symlink_cwd_is_rediscovered_under_its_new_identity() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let first = TempDir::new("identity-first");
        let second = TempDir::new("identity-second");
        let links = TempDir::new("identity-link");
        for repo in [&first.0, &second.0] {
            assert!(
                Command::new("git")
                    .args(["init", "-b", "main"])
                    .arg(repo)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let cwd = links.0.join("cwd");
        symlink(&first.0, &cwd).unwrap();
        let cwd_text = cwd.to_str().unwrap();
        let clock = Arc::new(TestClock::new());
        let cache = test_cache(Arc::clone(&clock), Arc::new(discover));

        assert_eq!(cache.lookup(cwd_text), None);
        wait_dirty(&cache);
        assert_eq!(
            cache.lookup(cwd_text).unwrap().root,
            first.0.canonicalize().unwrap()
        );

        fs::remove_file(&cwd).unwrap();
        symlink(&second.0, &cwd).unwrap();
        clock.advance(TTL);
        assert_eq!(cache.lookup(cwd_text), None);
        wait_dirty(&cache);
        assert_eq!(
            cache.lookup(cwd_text).unwrap().root,
            second.0.canonicalize().unwrap()
        );
        let state = lock(&cache.inner.state);
        let key = state.current.get(cwd_text).unwrap();
        assert_eq!(
            key.identity.as_ref().unwrap().canonical,
            second.0.canonicalize().unwrap()
        );
    }

    #[test]
    fn non_repository_and_missing_git_are_negative_without_global_env_changes() {
        let plain = TempDir::new("plain");
        assert!(matches!(
            discover(&plain.0),
            JobResult::Complete { value: None, .. }
        ));
        assert!(matches!(
            discover_with(&plain.0, |_, _, _, _, _| Err("git: not found".to_owned())),
            JobResult::Complete {
                identity: Some(_),
                value: None
            }
        ));
    }

    #[test]
    fn wake_and_dirty_survive_completion_before_wake_registration() {
        let runtime = runtime();
        let _entered = runtime.enter();
        let cache = test_cache(
            Arc::new(TestClock::new()),
            Arc::new(|_| JobResult::Complete {
                identity: None,
                value: None,
            }),
        );
        assert_eq!(cache.lookup("/plain"), None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cache.inner.dirty.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "job did not complete");
            std::thread::sleep(Duration::from_millis(2));
        }
        let wake = Arc::new(Notify::new());
        cache.set_wake(Arc::clone(&wake));
        assert!(cache.take_dirty());
        assert!(!cache.take_dirty());
    }
}
