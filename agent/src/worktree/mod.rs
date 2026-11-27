//! `masil-agent worktree`: git worktrees that masil makes and tracks (P5).
//! Jobs that change git run in a detached helper each, so they need no
//! server and survive the command that asked for them.

mod create;
pub(crate) mod git;
mod helper;
mod lease;
mod registry;
mod remove;
pub(crate) mod servers;
mod setup;

pub(crate) use lease::{Found, abandon, begin, detect, launched, record_session, start_dir};

use registry::{Job, Registry, now_ms};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const HELP: &str = "\
usage: masil-agent worktree create REPO BRANCH [--from REF] [--name NAME] [--setup] [--key KEY] [--no-wait]
       masil-agent worktree list [REPO] [--all]
       masil-agent worktree remove WORKTREE [--repo DIR] [--force] [--confirm TOKEN] [--delete-branch]
                                   [--key KEY] [--no-wait]
       masil-agent worktree forget PATH
       masil-agent worktree setup WORKTREE [--repo DIR] [--key KEY] [--no-wait]
       masil-agent worktree trust REPO [--confirm SHA256] | untrust REPO
       masil-agent worktree jobs [JOB]
       masil-agent worktree cancel JOB [--no-wait]
       masil-agent worktree conflicts [REPO] [--socket PATH] [--json]
       masil-agent worktree shadow-check WORKTREE_A WORKTREE_B --cmd CMD [--repo DIR]
       masil-agent worktree warn TARGET --about SIBLING [--socket PATH]";
/// Jobs `worktree jobs` shows.
const JOB_LIST: usize = 50;
/// Output lines a failed job's error shows.
const ERROR_LINES: usize = 5;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct NavigationWorktree {
    pub(crate) id: i64,
    pub(crate) repo_key: String,
    pub(crate) registry_id: String,
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) repo_root: PathBuf,
    pub(crate) branch: String,
    pub(crate) state: String,
}

/// Known active worktrees, newest first, for read-only native navigation.
/// This never creates or migrates the registry and never scans repositories.
pub(crate) fn navigation_catalog() -> Result<(Vec<NavigationWorktree>, bool), String> {
    map_catalog(Registry::navigation_worktrees()?)
}

/// Every retained worktree record for grouping durable references. Removed
/// and failed rows remain explicit and are never treated as active targets.
pub(crate) fn grouping_catalog() -> Result<(Vec<NavigationWorktree>, bool), String> {
    map_catalog(Registry::grouping_worktrees()?)
}

fn map_catalog(
    catalog: Option<registry::WorktreeCatalog>,
) -> Result<(Vec<NavigationWorktree>, bool), String> {
    let Some(catalog) = catalog else {
        return Ok((Vec::new(), false));
    };
    let registry_id = catalog.registry_id;
    Ok((
        catalog
            .rows
            .into_iter()
            .map(|row| NavigationWorktree {
                id: row.id,
                repo_key: row.repo_key,
                registry_id: registry_id.clone(),
                name: row.name,
                path: PathBuf::from(row.path),
                repo_root: PathBuf::from(row.repo_root),
                branch: row.branch,
                state: row.state,
            })
            .collect(),
        catalog.truncated,
    ))
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        None | Some("--help" | "help") => {
            println!("{HELP}");
            Ok(0)
        }
        Some("create") => create(&args[1..]),
        Some("list") => list(&args[1..]),
        Some("jobs") => jobs(&args[1..]),
        Some("cancel") => cancel(&args[1..]),
        Some("remove") => remove(&args[1..]),
        Some("forget") => forget(&args[1..]),
        Some("setup") => setup_command(&args[1..]),
        Some("trust") => trust(&args[1..]),
        Some("untrust") => untrust(&args[1..]),
        Some("conflicts") => conflicts(&args[1..]),
        Some("shadow-check") => shadow_check(&args[1..]),
        Some("warn") => warn_sibling(&args[1..]),
        Some("job-run") => match &args[1..] {
            [id] => helper::run(job_id(id)?),
            _ => Err(format!("usage: {HELP}")),
        },
        Some("job-notify") => match &args[1..] {
            [id] => helper::send_ended(job_id(id)?),
            _ => Err(format!("usage: {HELP}")),
        },
        Some(other) => Err(format!("usage: unknown worktree command {other}\n{HELP}")),
    }
}

fn print(value: &Value) -> Result<(), String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|error| error.to_string())?
    );
    Ok(())
}

fn job_id(text: &str) -> Result<i64, String> {
    text.parse::<i64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| format!("invalid_argument: {text} is not a job ID"))
}

/// Client keys follow the operation ID rule.
fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

/// Splits flags that take a value, bare flags and positional arguments.
struct Parsed {
    positional: Vec<String>,
    values: Vec<(String, String)>,
    flags: Vec<String>,
}

fn parse(args: &[String], with_value: &[&str], bare: &[&str]) -> Result<Parsed, String> {
    let mut parsed = Parsed {
        positional: Vec::new(),
        values: Vec::new(),
        flags: Vec::new(),
    };
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if with_value.contains(&argument.as_str()) {
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("usage: {argument} needs a value"))?;
            if parsed.values.iter().any(|(flag, _)| flag == argument) {
                return Err(format!("usage: {argument} given twice"));
            }
            parsed.values.push((argument.clone(), value.clone()));
            index += 2;
            continue;
        }
        if bare.contains(&argument.as_str()) {
            parsed.flags.push(argument.clone());
        } else if argument.starts_with('-') {
            return Err(format!("usage: unknown option {argument}\n{HELP}"));
        } else {
            parsed.positional.push(argument.clone());
        }
        index += 1;
    }
    Ok(parsed)
}

impl Parsed {
    fn value(&self, flag: &str) -> Option<String> {
        self.values
            .iter()
            .find(|(name, _)| name == flag)
            .map(|(_, value)| value.clone())
    }

    fn flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|name| name == flag)
    }
}

/// A repository as jobs name it: the main worktree, the common git
/// directory and the key derived from that directory.
pub(super) struct Repo {
    root: String,
    common_dir: String,
    key: String,
}

fn utf8(path: PathBuf, what: &str) -> Result<String, String> {
    path.into_os_string()
        .into_string()
        .map_err(|_| format!("invalid_argument: the {what} path is not UTF-8"))
}

fn repository(path: &str) -> Result<Repo, String> {
    let dir = Path::new(path)
        .canonicalize()
        .map_err(|error| format!("invalid_argument: {path}: {error}"))?;
    let invalid =
        |error: String| format!("repo_invalid: {path} is not in a git work tree: {error}");
    let output = git::query(
        &dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(invalid)?;
    let common = Path::new(output.trim())
        .canonicalize()
        .map_err(|error| invalid(error.to_string()))?;
    // The main worktree outlives every linked one, so jobs run git there.
    let list = git::query(&dir, &["worktree", "list", "--porcelain", "-z"]).map_err(invalid)?;
    let main = list
        .split('\0')
        .find_map(|field| field.strip_prefix("worktree "))
        .ok_or_else(|| invalid("git lists no worktree".into()))?;
    let bare = list.split('\0').any(|field| field == "bare");
    if bare {
        return Err(format!("repo_invalid: {path} is a bare repository"));
    }
    let root = Path::new(main)
        .canonicalize()
        .map_err(|error| invalid(error.to_string()))?;
    let common_dir = utf8(common, "git directory")?;
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(common_dir.as_bytes());
    Ok(Repo {
        root: utf8(root, "repository")?,
        key: digest[..8].iter().map(|b| format!("{b:02x}")).collect(),
        common_dir,
    })
}

/// `$XDG_DATA_HOME/masil/worktrees`, else `~/.local/share/masil/worktrees`,
/// private and canonical.
fn data_root() -> Result<String, String> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/share"))
        })
        .ok_or("no absolute XDG_DATA_HOME or HOME")?;
    utf8(
        crate::managed::private_directory(&base.join("masil/worktrees"))?,
        "worktree root",
    )
}

fn check_branch(repo: &Repo, branch: &str) -> Result<(), String> {
    let normalized = git::query(
        Path::new(&repo.root),
        &["check-ref-format", "--branch", branch],
    )
    .map_err(|error| format!("invalid_argument: {branch} is not a branch name: {error}"))?;
    if branch.starts_with('-') || normalized.trim() != branch {
        return Err(format!("invalid_argument: {branch} is not a branch name"));
    }
    Ok(())
}

fn create(args: &[String]) -> Result<i32, String> {
    let parsed = parse(
        args,
        &["--from", "--name", "--key"],
        &["--no-wait", "--setup"],
    )?;
    let [repo, branch] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let repo = repository(repo)?;
    check_branch(&repo, branch)?;
    let name = parsed.value("--name");
    if let Some(name) = &name
        && !create::valid_name(name)
    {
        return Err(format!(
            "invalid_argument: a worktree name is 1-64 of A-Z a-z 0-9 . _ - and does not start with . or -: {name}"
        ));
    }
    let key = parsed.value("--key");
    if let Some(key) = &key
        && !valid_key(key)
    {
        return Err(format!("invalid_argument: {key} is not a valid key"));
    }
    let from = parsed.value("--from");
    if let Some(from) = &from {
        let resolved = if from.starts_with('-') {
            None
        } else {
            git::probe(
                Path::new(&repo.root),
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{from}^{{commit}}"),
                ],
            )?
        };
        if resolved.is_none() {
            return Err(format!("invalid_argument: --from {from} is not a commit"));
        }
    }
    let with_setup = parsed.flag("--setup");
    let mut registry = Registry::open()?;
    if with_setup {
        // Refused here, before anything is made, if there is nothing to
        // run or it is not trusted.
        setup::plan(&registry, &repo.common_dir, Path::new(&repo.root))?;
    }
    let request = create::Request {
        repo_root: repo.root,
        common_dir: repo.common_dir,
        repo_key: repo.key.clone(),
        branch: branch.clone(),
        from,
        name,
        data_root: data_root()?,
        setup: with_setup,
    };
    let request = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    helper::sweep(&mut registry)?;
    registry.prune(now_ms())?;
    // Ended runs release their worktrees; a server that does not answer
    // only delays that.
    let _ = lease::prune(&mut registry, None);
    let (job, new) = registry.insert_job(
        "create",
        &format!("repo:{}", repo.key),
        key.as_deref(),
        &request,
        now_ms(),
    )?;
    // A retry with the same key waits for the job it made; it never starts
    // a second helper.
    let child = if new {
        match helper::spawn(&registry, job.id) {
            Ok(child) => Some(child),
            Err(error) => {
                registry.end_orphan(&job, "failed", &error, None, now_ms())?;
                return Err(format!("job_failed: {error} (worktree job {})", job.id));
            }
        }
    } else {
        None
    };
    if parsed.flag("--no-wait") {
        print(&job.to_json(false))?;
        return Ok(0);
    }
    let job = helper::wait(&mut registry, job.id, child)?;
    let made = matches!(job.state.as_str(), "succeeded" | "too_late");
    let queued = job.result.as_ref().map(|result| &result["setup_job"]);
    let Some(setup) = queued.and_then(Value::as_i64).filter(|_| made) else {
        if made && with_setup {
            let why = queued
                .and_then(|value| value["error"].as_str())
                .unwrap_or("the create job ended without starting it");
            print(&job.to_json(false))?;
            return Err(format!(
                "job_failed: setup did not start ({why}); the worktree itself is ready, run \
                 `worktree setup` to set it up"
            ));
        }
        return report(&job);
    };
    // The worktree is ready; its setup is a job of its own.
    let setup = helper::wait(&mut registry, setup, None)?;
    if setup.state != "succeeded" {
        return report(&setup).map_err(|error| {
            format!("{error}; the worktree itself is ready, run `worktree setup` to try again")
        });
    }
    let mut value = job.to_json(false);
    value["setup"] = setup.to_json(false);
    print(&value)?;
    Ok(0)
}

/// Prints a finished job; failures become the error of the command.
fn report(job: &Job) -> Result<i32, String> {
    let error = || {
        let mut text = job.error.clone().unwrap_or_default();
        if let Some(output) = &job.output_tail {
            let lines: Vec<&str> = output.lines().collect();
            let start = lines.len().saturating_sub(ERROR_LINES);
            for line in &lines[start..] {
                text.push_str("\n  ");
                text.push_str(line);
            }
        }
        text
    };
    match job.state.as_str() {
        "failed" => {
            let text = job.error.clone().unwrap_or_default();
            // A refusal names its reason; its result says what to decide.
            if crate::managed::failure::has_registered_code(&text) {
                if job.result.is_some() {
                    print(&job.to_json(false))?;
                }
                return Err(format!("{text} (worktree job {})", job.id));
            }
            Err(format!("job_failed: worktree job {}: {}", job.id, error()))
        }
        "cancelled" => Err(format!(
            "job_cancelled: worktree job {}: {}",
            job.id,
            error()
        )),
        "outcome_unknown" => Err(format!(
            "outcome_unknown: worktree job {}: {}",
            job.id,
            error()
        )),
        _ => {
            print(&job.to_json(false))?;
            Ok(0)
        }
    }
}

fn list(args: &[String]) -> Result<i32, String> {
    print(&listing(args)?)?;
    Ok(0)
}

/// `worktree list [REPO] [--all]` as a value; an endpoint's RPC reads it.
pub(crate) fn listing(args: &[String]) -> Result<Value, String> {
    let parsed = parse(args, &[], &["--all"])?;
    let key = match parsed.positional.as_slice() {
        [] => None,
        [repo] => Some(repository(repo)?.key),
        _ => return Err(format!("usage: {HELP}")),
    };
    let registry = Registry::open()?;
    let mut worktrees = Vec::new();
    for worktree in registry.worktrees(key.as_deref(), parsed.flag("--all"))? {
        let mut value = worktree.to_json();
        if let Some(job) = registry.last_job(worktree.id)? {
            value["last_job"] = json!({"id": job.id, "kind": job.kind, "state": job.state});
        }
        let runs: Vec<Value> = registry
            .leases(Some(worktree.id))?
            .iter()
            .map(|lease| {
                json!({"socket": lease.socket, "run": lease.run, "pane": lease.pane, "state": lease.state, "session": lease.session})
            })
            .collect();
        value["runs"] = json!(runs);
        worktrees.push(value);
    }
    Ok(json!({"worktrees": worktrees}))
}

fn jobs(args: &[String]) -> Result<i32, String> {
    print(&job_listing(args)?)?;
    Ok(0)
}

/// `worktree jobs [ID]` as a value.
pub(crate) fn job_listing(args: &[String]) -> Result<Value, String> {
    let registry = Registry::open()?;
    Ok(match args {
        [] => {
            let jobs: Vec<Value> = registry
                .jobs(JOB_LIST)?
                .iter()
                .map(|job| {
                    let mut value = job.to_json(false);
                    if job.open() {
                        value["owner_alive"] = json!(helper::alive(job));
                    }
                    value
                })
                .collect();
            json!({"jobs": jobs})
        }
        [id] => {
            let id = job_id(id)?;
            let job = registry.job(id)?.ok_or_else(|| {
                format!("target_absent: worktree job {id} is not in the registry")
            })?;
            let mut value = job.to_json(true);
            if job.open() {
                value["owner_alive"] = json!(helper::alive(&job));
            }
            value
        }
        _ => return Err(format!("usage: {HELP}")),
    })
}

fn cancel(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &[], &["--no-wait"])?;
    let [id] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let id = job_id(id)?;
    let mut registry = Registry::open()?;
    let _ = lease::prune(&mut registry, None);
    let mut job = helper::cancel(&mut registry, id)?;
    if job.open() && !parsed.flag("--no-wait") {
        job = helper::wait(&mut registry, id, None)?;
    }
    print(&job.to_json(false))?;
    Ok(0)
}

fn remove(args: &[String]) -> Result<i32, String> {
    let parsed = parse(
        args,
        &["--repo", "--confirm", "--key"],
        &["--force", "--delete-branch", "--no-wait"],
    )?;
    let [target] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let key = parsed.value("--key");
    if let Some(key) = &key
        && !valid_key(key)
    {
        return Err(format!("invalid_argument: {key} is not a valid key"));
    }
    let hint = match parsed.value("--repo") {
        Some(repo) => PathBuf::from(repo),
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let mut registry = Registry::open()?;
    let row = lease::resolve(&registry, target, &hint)?;
    let request = remove::Request {
        worktree: row.id,
        force: parsed.flag("--force"),
        confirm: parsed.value("--confirm"),
        delete_branch: parsed.flag("--delete-branch"),
        socket_dir: Some(
            servers::socket_dir()
                .and_then(|dir| dir.to_str().map(str::to_owned))
                .ok_or(
                    "server_unanswered: the default socket directory cannot be resolved, so its \
                     servers cannot be checked",
                )?,
        ),
    };
    let request = serde_json::to_value(&request).map_err(|error| error.to_string())?;
    helper::sweep(&mut registry)?;
    registry.prune(now_ms())?;
    let (job, new) = registry.insert_job(
        "remove",
        &format!("repo:{}", row.repo_key),
        key.as_deref(),
        &request,
        now_ms(),
    )?;
    let child = if new {
        registry.set_job_worktree(job.id, row.id)?;
        match helper::spawn(&registry, job.id) {
            Ok(child) => Some(child),
            Err(error) => {
                registry.end_orphan(&job, "failed", &error, None, now_ms())?;
                return Err(format!("job_failed: {error} (worktree job {})", job.id));
            }
        }
    } else {
        None
    };
    if parsed.flag("--no-wait") {
        print(&job.to_json(false))?;
        return Ok(0);
    }
    let job = helper::wait(&mut registry, job.id, child)?;
    report(&job)
}

/// Drops masil's marker and git lock from a worktree this registry does not
/// know (made with another state directory, or before it was lost). Files
/// stay.
fn forget(args: &[String]) -> Result<i32, String> {
    let [path] = args else {
        return Err(format!("usage: {HELP}"));
    };
    let path = Path::new(path)
        .canonicalize()
        .map_err(|error| format!("invalid_argument: {}: {error}", path))?;
    let found = lease::detect(&path)?.ok_or_else(|| {
        format!(
            "invalid_argument: {} is not in a worktree masil made",
            path.display()
        )
    })?;
    let registry = Registry::open()?;
    if registry.registry_id()? == found.registry
        && registry
            .worktree(found.worktree)?
            .is_some_and(|row| !matches!(row.state.as_str(), "removed" | "failed"))
    {
        return Err(
            "worktree_unavailable: masil still tracks this worktree; use `worktree remove`".into(),
        );
    }
    let root = found
        .root
        .to_str()
        .ok_or("invalid_argument: the worktree path is not UTF-8")?;
    let locked = create::entries(&found.root)?
        .into_iter()
        .find(|entry| entry.path == root)
        .and_then(|entry| entry.locked)
        .is_some_and(|reason| reason.starts_with("masil worktree "));
    if locked {
        git::query(&found.root, &["worktree", "unlock", "--", root])?;
    }
    // The marker goes last, so a failed unlock can be retried.
    std::fs::remove_file(&found.marker)
        .map_err(|error| format!("{}: {error}", found.marker.display()))?;
    print(&json!({"forgotten": root, "unlocked": locked}))?;
    Ok(0)
}

fn setup_command(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &["--repo", "--key"], &["--no-wait"])?;
    let [target] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let key = parsed.value("--key");
    if let Some(key) = &key
        && !valid_key(key)
    {
        return Err(format!("invalid_argument: {key} is not a valid key"));
    }
    let hint = match parsed.value("--repo") {
        Some(repo) => PathBuf::from(repo),
        None => std::env::current_dir().map_err(|error| error.to_string())?,
    };
    let mut registry = Registry::open()?;
    let row = lease::resolve(&registry, target, &hint)?;
    if row.state != "ready" {
        return Err(format!(
            "worktree_unavailable: worktree {} is {}",
            row.name, row.state
        ));
    }
    setup::plan(&registry, &row.repo_common_dir, Path::new(&row.repo_root))?;
    helper::sweep(&mut registry)?;
    let (id, child) = helper::queue_setup(&mut registry, row.id, key.as_deref())?;
    let job = registry
        .job(id)?
        .ok_or_else(|| format!("target_absent: worktree job {id} is not in the registry"))?;
    if parsed.flag("--no-wait") {
        print(&job.to_json(false))?;
        return Ok(0);
    }
    let job = helper::wait(&mut registry, id, child)?;
    report(&job)
}

/// Shows a repository's own setup and, given back the digest it showed,
/// trusts exactly those bytes. A file changed in between is refused.
fn trust(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &["--confirm"], &[])?;
    let [repo] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let repo = repository(repo)?;
    let (file, setup, digest) = setup::repo_setup(Path::new(&repo.root))?
        .ok_or_else(|| format!("setup_missing: {} has no {}", repo.root, setup::REPO_FILE))?;
    let mut shown = json!({
        "repo": repo.root,
        "file": file,
        "sha256": digest,
        "commands": setup.commands,
        "copy": setup.copy,
        "timeout_s": setup.timeout_s,
        "trusted": false,
    });
    match parsed.value("--confirm") {
        None => {
            shown["next"] = json!(format!(
                "after reading the commands, run `masil-agent worktree trust {} --confirm {digest}`",
                repo.root
            ));
        }
        Some(confirm) if confirm == digest => {
            let mut registry = Registry::open()?;
            registry.trust(
                &repo.common_dir,
                setup::identity(&repo.common_dir)?,
                &digest,
                now_ms(),
            )?;
            shown["trusted"] = json!(true);
        }
        Some(_) => {
            print(&shown)?;
            return Err(format!(
                "setup_untrusted: {} changed since its digest was shown; read it again",
                file.display()
            ));
        }
    }
    print(&shown)?;
    Ok(0)
}

fn untrust(args: &[String]) -> Result<i32, String> {
    let [repo] = args else {
        return Err(format!("usage: {HELP}"));
    };
    let repo = repository(repo)?;
    let mut registry = Registry::open()?;
    let removed = registry.untrust(&repo.common_dir)?;
    print(&json!({"untrusted": repo.root, "was_trusted": removed}))?;
    Ok(0)
}

fn default_socket_opt(explicit: Option<String>) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("TMUX")
                .ok()
                .and_then(|v| v.rsplitn(3, ',').last().map(PathBuf::from))
        })
        .or_else(|| std::env::var("MASIL_AGENT_SOCKET").ok().map(PathBuf::from))
        .or_else(|| crate::remote::discovery::default_masil_socket().ok())
}

fn conflicts(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &["--socket"], &["--json"])?;
    let repo_filter = match parsed.positional.as_slice() {
        [] => None,
        [repo] => crate::collision::resolve_repo_identity(Path::new(repo)).map(|(k, _)| k),
        _ => return Err(format!("usage: {HELP}")),
    };
    let socket = default_socket_opt(parsed.value("--socket"));
    let mut active = Vec::new();
    let sockets: Vec<String> = match &socket {
        Some(p) => vec![p.to_string_lossy().into_owned()],
        None => crate::remote::discovery::discover_masil_servers()
            .into_iter()
            .map(|s| s.socket)
            .collect(),
    };
    for sock in &sockets {
        let Ok(val) = crate::remote::discovery::run_self_agent_json(Some(sock), &["list".into()])
        else {
            continue;
        };
        let Some(rows) = val.get("agents").and_then(Value::as_array) else {
            continue;
        };
        for row in rows {
            let state = row["state"].as_str().unwrap_or("");
            let cwd = row["cwd"].as_str().unwrap_or("");
            if state == "exited" || cwd.is_empty() {
                continue;
            }
            let (repo_key, repo_root) = crate::collision::resolve_repo_identity(Path::new(cwd))
                .unwrap_or_else(|| (format!("dir:{cwd}"), cwd.to_owned()));
            let changed_files = if repo_key.starts_with("dir:") {
                Vec::new()
            } else {
                crate::collision::changed_files_in_worktree(Path::new(&repo_root))
            };
            active.push(crate::collision::ActiveWorktreeAgent {
                name: row["name"].as_str().unwrap_or("").to_owned(),
                pane_id: row["pane_id"]
                    .as_str()
                    .or_else(|| row["pane"].as_str())
                    .unwrap_or("")
                    .to_owned(),
                run_id: row["run"].as_str().unwrap_or("").to_owned(),
                state: state.to_owned(),
                cwd: cwd.to_owned(),
                repo_key,
                repo_root,
                changed_files,
            });
        }
    }
    let at_ms = now_ms();
    let pairs = crate::collision::compute_matrix(&active, repo_filter.as_deref(), at_ms);
    if let Some(sock) = &socket
        && let Ok(mut store) = crate::managed::Store::open(sock)
    {
        for p in &pairs {
            let _ = store.upsert_collision_snapshot(&p.to_record());
        }
    }
    print(&json!({
        "pairs": pairs,
        "computed_ms": at_ms,
        "agents_checked": active.len(),
    }))?;
    Ok(0)
}

fn shadow_check(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &["--cmd", "--repo"], &[])?;
    let [a, b] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let cmd = parsed
        .value("--cmd")
        .filter(|s| !s.trim().is_empty())
        .ok_or("usage: worktree shadow-check WORKTREE_A WORKTREE_B --cmd CMD")?;
    let repo_hint = parsed.value("--repo").map(PathBuf::from);
    let path_a = crate::collision::resolve_worktree_path(a, repo_hint.as_deref())?;
    let path_b = crate::collision::resolve_worktree_path(b, repo_hint.as_deref())?;
    let report = crate::collision::shadow::run_shadow_check(
        a,
        &path_a,
        b,
        &path_b,
        &cmd,
        std::time::Duration::from_secs(60),
    )?;
    print(&serde_json::to_value(&report).map_err(|e| e.to_string())?)?;
    Ok(0)
}

fn warn_sibling(args: &[String]) -> Result<i32, String> {
    let parsed = parse(args, &["--about", "--socket"], &[])?;
    let [target] = parsed.positional.as_slice() else {
        return Err(format!("usage: {HELP}"));
    };
    let sibling = parsed
        .value("--about")
        .filter(|s| !s.trim().is_empty())
        .ok_or("usage: worktree warn TARGET --about SIBLING [--socket PATH]")?;
    let socket = default_socket_opt(parsed.value("--socket"))
        .ok_or("usage: specify --socket PATH or run inside masil")?;
    let mut matched_pair: Option<crate::collision::CollisionPair> = None;
    if let Ok(store) = crate::managed::Store::open(&socket)
        && let Ok(rows) = store.list_collision_snapshots(None)
    {
        for rec in rows {
            let p = crate::collision::CollisionPair::from_record(rec);
            let same = (p.agent_a == *target && p.agent_b == sibling)
                || (p.agent_b == *target && p.agent_a == sibling)
                || (p.pane_a == *target && p.agent_b == sibling)
                || (p.pane_b == *target && p.agent_a == sibling);
            if same {
                matched_pair = Some(p);
                break;
            }
        }
    }
    let message = match &matched_pair {
        Some(pair) => crate::collision::format_sibling_warning(pair, target, &sibling),
        None => format!(
            "[masil Collision Radar] Heads up `{target}`: sibling agent `{sibling}` may be editing overlapping files in the same repository. Please check interfaces and coordinate before making overlapping changes."
        ),
    };
    let queued = crate::collision::warn_agent_via_queue(&socket, target, &message)?;
    if let Some(pair) = &matched_pair
        && let Ok(mut store) = crate::managed::Store::open(&socket)
    {
        let _ = store.mark_collision_warned(&pair.repo_key, &pair.agent_a, &pair.agent_b, now_ms());
    }
    print(&json!({
        "warned": target,
        "about": sibling,
        "message": message,
        "queue_result": queued,
    }))?;
    Ok(0)
}
