//! `masil-agent session`: snapshots of the server's sessions, windows and pane
//! layouts, and their restore. A restored pane starts a shell in its saved
//! directory; allowed programs run again and coding agents with a native
//! session resume it.

use crate::managed::Manager;
use crate::native_ui::tmux_quote;
use crate::ui::settings::catalog::Scope;
use crate::ui::settings::server::Server;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use unicode_width::UnicodeWidthStr;

mod conversation_menu;
pub(crate) mod conversations;
mod history;
mod history_menu;
mod layout_resume;
mod lifecycle;
mod native;
pub(crate) mod policy;
mod provider_history;
mod recovery;
mod report;
mod report_menu;
mod retention;
mod source;
mod startup;
use native::NativeResume;
use source::Source;

const VERSION: u32 = 2;
/// Snapshots listed in the restore menu.
const MENU_ITEMS: usize = 12;
const MENU_BORDER_ROWS: usize = 2;
const MENU_BASE_ROWS: usize = 4; // Save, recovery report, conversation history, separator.
const MENU_PAGING_ROWS: usize = 3; // Separator plus newer and older links.
const MENU_BORDER_COLUMNS: usize = 4;
const MENU_HOTKEY_COLUMNS: usize = 4; // Space plus "(1)".
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SESSIONS: usize = 256;
const MAX_PANES: usize = 4096;
const MAX_TEXT: usize = 4096;
const MAX_LAYOUT: usize = 512 * 1024;
const MAX_ARGS: usize = 256;
const AUTOSAVE_CHECK: Duration = Duration::from_secs(5);
/// Save refusals that are a policy, not a failure.
const RESTORE_PREPARING: &str = "workspace restore is still preparing its layout";
const AUTOSAVE_DISABLED: &str = "automatic session saving is disabled";
/// Captures that lost a race with a change on the server; the saver tries
/// again at its next check.
const CHANGED: &str = "workspace changed during capture";
const RESTARTED_CAPTURE: &str = "server restarted during workspace capture";
const RESTARTED_COMMIT: &str = "server restarted before workspace commit";
/// Lost races in a row before the saver reports them.
const SAVE_RACES_SHOWN: u32 = 3;
/// The saver's last failure, for the restore menu and `session policy`.
const SAVE_ERROR_KEY: &str = "@masil-workspace-save-error";
const SAVE_ERROR_CHARS: usize = 240;
/// Programs a restore starts again when no @masil-restore-commands is set.
const DEFAULT_COMMANDS: &[&str] = &[
    "vi", "vim", "nvim", "view", "emacs", "nano", "micro", "hx", "helix", "less", "more", "man",
    "tail", "top", "htop", "btop",
];
const SEP: char = '\u{1f}';

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot: Option<String>,
    #[serde(default, skip_serializing_if = "zero_sequence")]
    close_sequence: u64,
    /// Legacy snapshots remain available for explicit manual restore only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
    created_at_ms: u64,
    kind: String,
    sessions: Vec<SavedSession>,
}

fn zero_sequence(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedSession {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    origin: String,
    name: String,
    last_attached: u64,
    active_window: i64,
    windows: Vec<SavedWindow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedWindow {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    link: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    origin: String,
    index: i64,
    name: String,
    zoomed: bool,
    layout: String,
    /// The window was in column mode (`@masil-columns`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    columns: bool,
    panes: Vec<SavedPane>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SavedPane {
    index: i64,
    active: bool,
    cwd: String,
    title: String,
    /// The command a restore runs in the pane's shell, if any.
    #[serde(default)]
    command: Option<Vec<String>>,
    /// A native coding-agent session resume command. Unlike ordinary pane
    /// commands, this does not depend on the restore command allow-list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resume: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<NativeResume>,
    /// The saved pane's ID; a pane listed under several sessions runs its
    /// command once.
    #[serde(default)]
    origin: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Manual,
    Auto,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

struct Options {
    socket: String,
    client: Option<String>,
    auto: bool,
    boot: bool,
    words: Vec<String>,
}

fn usage() -> String {
    "usage: masil-agent session [--socket MASIL_SOCKET] [--client CLIENT] \
     save [--auto]|list|policy|startup|slots NAME|resume-slot NAME INDEX PANE GENERATION|\
     history|conversations [QUERY]|conversation SNAPSHOT DIGEST INDEX|resume-conversation SNAPSHOT DIGEST INDEX BOOT OPERATION|\
     provider-conversations PROVIDER [QUERY]|\
     preview [NAME]|restore [NAME]|restore-reviewed NAME DIGEST|menu [PAGE]|report|report-menu [PAGE]|\
     retry-recovery DIGEST INDEX BOOT|autosave [--boot]"
        .into()
}

pub(crate) fn run(args: &[String]) -> Result<i32, String> {
    let options = parse(args)?;
    if options.words == ["autosave"] {
        return autosave(&options.socket, options.boot);
    }
    if options.boot {
        return Err(usage());
    }
    if let [command, boot, pairs @ ..] = options.words.as_slice()
        && command == "record-close"
    {
        lifecycle::record(&options.socket, boot, pairs)?;
        println!("{{\"stage\":\"recorded\"}}");
        return Ok(0);
    }
    let server = Server::locate(Some(&options.socket))?;
    // From a key or menu, results go to the client's status line; run-shell
    // would show any output in the pane.
    match (execute(&server, &options), options.client.as_deref()) {
        (Ok((code, report)), None) => {
            if let Some(report) = report {
                println!("{report}");
            }
            Ok(code)
        }
        (Ok(_), Some(_)) => Ok(0),
        (Err(error), Some(client)) => {
            // run-shell would print a failed exit into the pane.
            tell(&server, Some(client), &error);
            Ok(0)
        }
        (Err(error), None) => Err(error),
    }
}

/// Runs a command; returns the exit code and a report for standard output.
fn execute(server: &Server, options: &Options) -> Result<(i32, Option<String>), String> {
    let korean = server.global("@masil-lang", Scope::Session).as_deref() == Some("ko");
    let text = |en: &str, ko: &str| {
        if korean { ko.to_owned() } else { en.to_owned() }
    };
    let words: Vec<&str> = options.words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["provider-conversations", provider] | ["provider-conversations", provider, _] => Ok((
            0,
            Some(
                serde_json::to_string(&conversations::list_provider(
                    provider,
                    words.get(2).copied().unwrap_or(""),
                )?)
                .map_err(|error| error.to_string())?,
            ),
        )),
        ["conversation-providers"] => {
            let client = options
                .client
                .as_deref()
                .ok_or("conversation-providers requires --client")?;
            conversation_menu::providers(server, &options.socket, client, korean)?;
            Ok((0, None))
        }
        ["provider-conversations-menu", provider, query, page] => {
            let client = options
                .client
                .as_deref()
                .ok_or("provider-conversations-menu requires --client")?;
            let page = page
                .parse::<usize>()
                .ok()
                .and_then(|p| p.checked_sub(1))
                .ok_or("invalid history page")?;
            conversation_menu::provider_menu(
                server,
                &options.socket,
                client,
                korean,
                provider,
                query,
                page,
            )?;
            Ok((0, None))
        }
        ["conversation", name, digest, index] => Ok((
            0,
            Some(
                conversations::detail(
                    server,
                    &options.socket,
                    name,
                    digest,
                    index.parse().map_err(|_| "invalid conversation index")?,
                )?
                .to_string(),
            ),
        )),
        ["conversations-menu", query, page] => {
            let client = options
                .client
                .as_deref()
                .ok_or("conversations-menu requires --client")?;
            let page = page
                .parse::<usize>()
                .ok()
                .and_then(|p| p.checked_sub(1))
                .ok_or("invalid history page")?;
            conversation_menu::menu(server, &options.socket, client, korean, query, page)?;
            Ok((0, None))
        }
        ["conversation-item", name, digest, index] => {
            let client = options
                .client
                .as_deref()
                .ok_or("conversation-item requires --client")?;
            conversation_menu::item(
                server,
                &options.socket,
                client,
                korean,
                name,
                digest,
                index.parse().map_err(|_| "invalid conversation index")?,
            )?;
            Ok((0, None))
        }
        ["copy-conversation", name, digest, index] => Ok((
            0,
            Some(
                conversations::copy(
                    server,
                    &options.socket,
                    options.client.as_deref(),
                    name,
                    digest,
                    index.parse().map_err(|_| "invalid conversation index")?,
                )?
                .to_string(),
            ),
        )),
        ["resume-conversation", name, digest, index, boot, operation] => {
            let outcome = conversations::resume(
                &options.socket,
                options.client.as_deref(),
                name,
                digest,
                index.parse().map_err(|_| "invalid conversation index")?,
                boot,
                operation,
            )?;
            if let Some(client) = options.client.as_deref() {
                tell(
                    server,
                    Some(client),
                    outcome["focus_error"].as_str().unwrap_or_else(|| {
                        outcome["stage"]
                            .as_str()
                            .unwrap_or("Resume outcome available")
                    }),
                );
            }
            Ok((0, Some(outcome.to_string())))
        }
        ["conversations"] | ["conversations", _] => Ok((
            0,
            Some(
                serde_json::to_string(&conversations::list(
                    &options.socket,
                    words.get(1).copied().unwrap_or(""),
                )?)
                .map_err(|error| error.to_string())?,
            ),
        )),
        ["history"] => {
            let entries = history::list(&options.socket)?;
            let usage = history::usage(&entries);
            Ok((
                0,
                Some(serde_json::json!({"snapshots":entries,"storage":usage}).to_string()),
            ))
        }
        ["preview-menu", name, digest] | ["preview-menu", name, digest, _] => {
            let client = options
                .client
                .as_deref()
                .ok_or("preview-menu requires --client")?;
            let page = match words.get(3) {
                None => 0,
                Some(value) => value
                    .parse::<usize>()
                    .ok()
                    .and_then(|v| v.checked_sub(1))
                    .ok_or("invalid preview page")?,
            };
            history_menu::menu(server, &options.socket, client, korean, name, digest, page)?;
            Ok((0, None))
        }
        ["report"] => Ok((0, Some(report::read(server, &options.socket)?.to_string()))),
        ["report-menu"] | ["report-menu", _] => {
            let client = options
                .client
                .as_deref()
                .ok_or("report-menu requires --client")?;
            let page = match words.get(1) {
                None => 0,
                Some(value) => value
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .ok_or("invalid report page")?,
            };
            report_menu::menu(server, &options.socket, client, korean, page)?;
            Ok((0, None))
        }
        ["report-item", digest, index, boot] => {
            let client = options
                .client
                .as_deref()
                .ok_or("report-item requires --client")?;
            let index = index
                .parse::<usize>()
                .map_err(|_| "invalid restore index")?;
            report_menu::item(server, &options.socket, client, korean, digest, index, boot)?;
            Ok((0, None))
        }
        ["retry-recovery", digest, index, boot] => {
            let index = index
                .parse::<usize>()
                .map_err(|_| "invalid restore index")?;
            let outcome = report::retry(server, &options.socket, digest, index, boot)?;
            if let Some(client) = options.client.as_deref() {
                report_menu::item(server, &options.socket, client, korean, digest, index, boot)?;
            }
            Ok((0, Some(outcome.to_string())))
        }
        ["visit-recovery", digest, index, boot] => {
            let client = options
                .client
                .as_deref()
                .ok_or("visit-recovery requires --client")?;
            let index = index
                .parse::<usize>()
                .map_err(|_| "invalid restore index")?;
            report::visit(server, &options.socket, client, digest, index, boot)?;
            Ok((0, None))
        }
        ["startup"] => Ok((0, Some(startup::run(server, &options.socket)?.to_string()))),
        ["resume-layout", digest, boot] => {
            let outcome = layout_resume::run(server, &options.socket, digest, boot)?;
            if let Some(client) = options.client.as_deref() {
                report_menu::menu(server, &options.socket, client, korean, 0)?;
            }
            Ok((0, Some(outcome.to_string())))
        }
        ["slots", name] => Ok((0, Some(recovery::slots(name, &options.socket)?.to_string()))),
        ["resume-slot", name, index, pane, generation] => {
            let index = index
                .parse::<usize>()
                .map_err(|_| "invalid restore slot index")?;
            Ok((
                0,
                Some(
                    recovery::resume_slot(server, &options.socket, name, index, pane, generation)?
                        .to_string(),
                ),
            ))
        }
        ["policy"] => {
            let exclusions = policy::Exclusions::read(server)?;
            let restore = policy_value(server, policy::RESTORE_KEY)?;
            let autosave = policy_value(server, policy::AUTOSAVE_KEY)?;
            let mode = match policy::restore_mode(restore.as_deref())? {
                policy::RestoreMode::Off => "off",
                policy::RestoreMode::Layout => "layout",
                policy::RestoreMode::Agents => "agents",
            };
            Ok((
                0,
                Some(
                    serde_json::json!({
                        "restore": mode,
                        "autosave": policy::autosave_enabled(autosave.as_deref())?,
                        "exclude_projects": exclusions.projects,
                        "exclude_agents": exclusions.agents,
                        "source": Source::current(&options.socket)?,
                        "save_error": policy_value(server, SAVE_ERROR_KEY)?,
                    })
                    .to_string(),
                ),
            ))
        }
        ["save"] => {
            // --auto saves as an automatic snapshot, only if something changed.
            let kind = if options.auto {
                Kind::Auto
            } else {
                Kind::Manual
            };
            let result = save(server, &options.socket, kind);
            if kind == Kind::Manual && matches!(&result, Ok((Some(_), _))) {
                after_manual_save(server, &options.socket);
            }
            let skipped = match &result {
                Ok((_, skipped)) => *skipped,
                Err(_) => 0,
            };
            let mut message = match &result {
                Ok((Some((_, snapshot)), _)) => {
                    let (sessions, panes) = counts(snapshot);
                    text(
                        &format!(
                            "Saved {}, {}",
                            plural(sessions, "session"),
                            plural(panes, "pane")
                        ),
                        &format!("세션 {sessions}개, pane {panes}개를 저장했습니다"),
                    )
                }
                Ok((None, _)) if options.auto => text(
                    "Sessions unchanged since the last snapshot",
                    "마지막 저장 뒤 바뀐 세션이 없습니다",
                ),
                Ok((None, _)) => text("Nothing to save", "저장할 세션이 없습니다"),
                Err(error) => text(
                    &format!("Could not save sessions: {error}"),
                    &format!("세션을 저장하지 못했습니다: {error}"),
                ),
            };
            if skipped > 0 {
                message.push_str(&text(
                    &format!("; skipped {skipped} whose name contains ':' or starts with '$'"),
                    &format!(
                        "; 이름에 ':'가 있거나 '$'로 시작하는 세션 {skipped}개는 건너뛰었습니다"
                    ),
                ));
            }
            tell(server, options.client.as_deref(), &message);
            let name = result
                .as_ref()
                .ok()
                .and_then(|(saved, _)| saved.as_ref())
                .map(|(name, _)| name.clone());
            let stage = match &result {
                Ok((Some(_), _)) => "saved",
                Ok((None, _)) => "unchanged",
                Err(_) => "failed",
            };
            Ok((
                i32::from(result.is_err()),
                Some(
                    serde_json::json!({"stage": stage, "snapshot": name, "message": message,
                        "skipped": skipped})
                    .to_string(),
                ),
            ))
        }
        ["list"] => {
            let dir = snapshot_dir()?;
            let list = list_snapshots(&dir)?
                .into_iter()
                .filter_map(|name| {
                    let snapshot = load(&dir.join(format!("{name}.json"))).ok()?;
                    let (sessions, panes) = counts(&snapshot);
                    Some(serde_json::json!({"name": name, "kind": snapshot.kind,
                        "created_at_ms": snapshot.created_at_ms, "sessions": sessions, "panes": panes,
                        "source": snapshot.source, "version": snapshot.version}))
                })
                .collect::<Vec<_>>();
            Ok((0, Some(serde_json::Value::Array(list).to_string())))
        }
        ["preview"] | ["preview", _] => {
            let name = match words.get(1) {
                Some(name) => valid_name(name)?.to_owned(),
                None => history::list(&options.socket)?
                    .into_iter()
                    .find(|entry| entry.digest.is_some())
                    .map(|entry| entry.name)
                    .ok_or_else(|| {
                        text(
                            "No readable saved sessions",
                            "읽을 수 있는 저장본이 없습니다",
                        )
                    })?,
            };
            let output = history::preview(server, &options.socket, &name, None)?;
            Ok((0, Some(output.to_string())))
        }
        ["restore"] | ["restore", _] | ["restore-reviewed", _, _] => {
            let (name, snapshot) = if let ["restore-reviewed", name, digest] = words.as_slice() {
                history::load_checked(name, digest)?
            } else {
                selected_snapshot(&words, "restore", &text)?
            };
            let plan = plan_restore(server, &snapshot)?;
            let report = execute_restore(
                server,
                Path::new(&options.socket),
                &plan,
                options.client.as_deref(),
                &text(
                    "Restoring: waiting for shells to be ready…",
                    "불러오는 중: shell이 준비되기를 기다립니다…",
                ),
            )?;
            let message = if report.restored.is_empty()
                && report.skipped.is_empty()
                && report.errors.is_empty()
            {
                text("Nothing to restore", "불러올 세션이 없습니다")
            } else {
                let mut message = text(
                    &format!(
                        "Restored {}, {}, {}",
                        plural(report.restored.len(), "session"),
                        plural(report.panes, "pane"),
                        plural(report.commands, "command")
                    ),
                    &format!(
                        "세션 {}개, pane {}개, 명령 {}개를 불러왔습니다",
                        report.restored.len(),
                        report.panes,
                        report.commands
                    ),
                );
                if !report.skipped.is_empty() {
                    message.push_str(&text(
                        &format!("; already open: {}", report.skipped.join(", ")),
                        &format!(". 이미 열린 세션: {}", report.skipped.join(", ")),
                    ));
                }
                if !report.errors.is_empty() {
                    message.push_str(&text(
                        &format!("; failed: {}", report.errors.join("; ")),
                        &format!(". 실패: {}", report.errors.join("; ")),
                    ));
                }
                if !report.shell_unconfirmed.is_empty() {
                    message.push_str(&text(
                        &format!(
                            "; shell not ready, nothing typed: {}",
                            report.shell_unconfirmed.join(", ")
                        ),
                        &format!(
                            ". shell이 준비되지 않아 명령을 치지 않음: {}",
                            report.shell_unconfirmed.join(", ")
                        ),
                    ));
                }
                if !report.columns_skipped.is_empty() {
                    message.push_str(&text(
                        &format!(
                            "; column mode not restored: {}",
                            report.columns_skipped.join("; ")
                        ),
                        &format!(
                            ". 열 모드를 되돌리지 못함: {}",
                            report.columns_skipped.join("; ")
                        ),
                    ));
                }
                message
            };
            tell(server, options.client.as_deref(), &message);
            Ok((
                0,
                Some(restore_output(&name, &report, &message).to_string()),
            ))
        }
        ["menu"] | ["menu", _] => {
            let client = options.client.as_deref().ok_or("menu requires --client")?;
            let page = match words.get(1) {
                None => 0,
                Some(value) => value
                    .parse::<usize>()
                    .ok()
                    .and_then(|page| page.checked_sub(1))
                    .ok_or_else(|| {
                        text(
                            "Invalid restore menu page",
                            "잘못된 불러오기 메뉴 페이지입니다",
                        )
                    })?,
            };
            menu(server, &options.socket, client, korean, page)?;
            Ok((0, None))
        }
        _ => Err(usage()),
    }
}

/// The JSON a restore prints. `columns_skipped` is present only when a column
/// window came back as an ordinary one, so other output stays as it was.
fn restore_output(name: &str, report: &Report, message: &str) -> serde_json::Value {
    let mut output = serde_json::json!({"stage": "restored", "snapshot": name,
        "restored": report.restored, "skipped": report.skipped,
        "errors": report.errors,
        "shell_unconfirmed": report.shell_unconfirmed,
        "panes": report.panes, "commands": report.commands,
        "layout_fallbacks": report.layout_fallbacks, "message": message});
    if !report.columns_skipped.is_empty() {
        output["columns_skipped"] = serde_json::json!(report.columns_skipped);
    }
    output
}

fn selected_snapshot<F>(
    words: &[&str],
    command: &str,
    text: &F,
) -> Result<(String, Snapshot), String>
where
    F: Fn(&str, &str) -> String,
{
    debug_assert_eq!(words.first().copied(), Some(command));
    let dir = snapshot_dir()?;
    let name = match words.get(1) {
        Some(name) => valid_name(name)?.to_owned(),
        None => list_snapshots(&dir)?
            .into_iter()
            .next()
            .ok_or_else(|| text("No saved sessions", "저장된 세션이 없습니다"))?,
    };
    let snapshot = load(&dir.join(format!("{name}.json")))?;
    Ok((name, snapshot))
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut socket = None;
    let mut client = None;
    let mut auto = false;
    let mut boot = false;
    let mut words = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                words.extend(args.cloned());
                break;
            }
            "--socket" => socket = Some(args.next().ok_or_else(usage)?.clone()),
            "--client" => client = Some(args.next().ok_or_else(usage)?.clone()),
            "--auto" => auto = true,
            "--boot" => boot = true,
            _ => words.push(arg.clone()),
        }
    }
    let socket = match socket {
        Some(socket) => socket,
        None => std::env::var("TMUX")
            .ok()
            .and_then(|value| socket_from_tmux_env(&value))
            .ok_or("run this inside masil or pass --socket PATH")?,
    };
    if let Some(client) = &client
        && (client.is_empty() || client.len() > MAX_TEXT || client.chars().any(char::is_control))
    {
        return Err("invalid client name".into());
    }
    Ok(Options {
        socket,
        client,
        auto,
        boot,
        words,
    })
}

/// The socket path in `$TMUX`, which is `path,pid,session`. The path may
/// itself contain commas, so the last two fields are cut off from the right.
fn socket_from_tmux_env(value: &str) -> Option<String> {
    value
        .rsplitn(3, ',')
        .last()
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

/// Makes one argument safe to pass as a tmux command word. tmux ends a
/// command at any argument that ends in ';' and turns a final "\;" into a
/// literal ';', so a trailing ';' is escaped. A separator that should end a
/// command must not go through this function.
pub(crate) fn command_word(arg: &str) -> std::borrow::Cow<'_, str> {
    match arg.strip_suffix(';') {
        Some(rest) => std::borrow::Cow::Owned(format!("{rest}\\;")),
        None => std::borrow::Cow::Borrowed(arg),
    }
}

/// Runs a masil command. Every argument goes through `command_word`.
fn masil(server: &Server, args: &[&str]) -> Result<String, String> {
    let args: Vec<String> = args
        .iter()
        .map(|arg| command_word(arg).into_owned())
        .collect();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    server.run(&refs)
}

/// Quiet show-options prints nothing for an absent option, but a newline for
/// an explicitly empty one. Policy reads must preserve that distinction and
/// propagate read failures rather than interpreting them as product defaults.
fn policy_value(server: &Server, key: &str) -> Result<Option<String>, String> {
    let value = masil(server, &["show-options", "-gqv", key])?;
    Ok((!value.is_empty()).then(|| value.strip_suffix('\n').unwrap_or(&value).to_owned()))
}

/// Shows a message on the client that asked, or prints it.
fn tell(server: &Server, client: Option<&str>, message: &str) {
    match client {
        Some(client) => {
            let _ = masil(server, &["display-message", "-c", client, "-l", message]);
        }
        None => eprintln!("{message}"),
    }
}

/// "1 pane" or "2 panes".
fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

fn counts(snapshot: &Snapshot) -> (usize, usize) {
    let panes = snapshot
        .sessions
        .iter()
        .flat_map(|session| &session.windows)
        .map(|window| window.panes.len())
        .sum();
    (snapshot.sessions.len(), panes)
}

// ---------------------------------------------------------------- capture

fn fields(line: &str, count: usize) -> Option<Vec<&str>> {
    let fields: Vec<&str> = line.split(SEP).collect();
    (fields.len() == count).then_some(fields)
}

/// The sessions, windows and panes of the server, with the commands a restore
/// would run again.
///
/// A session whose name contains ':' or starts with '$' is left out and
/// counted. A `=NAME:` target cannot name the first unambiguously, and
/// `=$3:` resolves by session id, not by name.
fn capture(server: &Server, socket: &str) -> Result<(Vec<SavedSession>, usize), String> {
    let format = |parts: &[&str]| parts.join(&SEP.to_string());
    let before = structure(server)?;
    let sessions = masil(
        server,
        &[
            "list-sessions",
            "-F",
            &format(&[
                "#{session_name}",
                "#{session_last_attached}",
                "#{window_index}",
                "#{session_id}",
            ]),
        ],
    )?;
    let windows = masil(
        server,
        &[
            "list-windows",
            "-a",
            "-F",
            &format(&[
                "#{session_name}",
                "#{window_index}",
                "#{window_name}",
                "#{window_zoomed_flag}",
                "#{window_layout}",
                "#{@masil-columns}",
                "#{window_id}",
                "#{masil_workspace_link_id}",
            ]),
        ],
    )?;
    let panes = masil(
        server,
        &[
            "list-panes",
            "-a",
            "-F",
            &format(&[
                "#{session_name}",
                "#{window_index}",
                "#{pane_index}",
                "#{pane_id}",
                "#{pane_active}",
                "#{pane_current_path}",
                "#{pane_pid}",
                "#{masil_foreground_pgid}",
                "#{pane_title}",
                "#{host}",
                "#{masil_core_boot_id}",
                "#{masil_pty_generation}",
            ]),
        ],
    )?;

    let allowed = allowed_commands(server);
    let agents = resumable_agents(socket)?;
    // The listings and the native pass are separate commands. A window moved
    // or a pane respawned between them would pair a layout with the wrong
    // panes or a pane with another run's conversation.
    if structure(server)? != before {
        return Err(CHANGED.into());
    }
    let mut saved = Vec::new();
    let mut skipped = 0;
    for line in sessions.lines() {
        let Some(f) = fields(line, 4) else { continue };
        if f[0].is_empty() || plain(f[0]).is_none() {
            continue;
        }
        if f[0].contains(':') || f[0].starts_with('$') {
            skipped += 1;
            continue;
        }
        saved.push(SavedSession {
            origin: f[3].to_owned(),
            name: f[0].to_owned(),
            last_attached: f[1].parse().unwrap_or(0),
            active_window: f[2].parse().unwrap_or(0),
            windows: Vec::new(),
        });
    }
    for line in windows.lines() {
        let Some(f) = fields(line, 8) else { continue };
        let Some(session) = saved.iter_mut().find(|s| s.name == f[0]) else {
            continue;
        };
        session.windows.push(SavedWindow {
            link: f[7].to_owned(),
            origin: f[6].to_owned(),
            index: f[1].parse().map_err(|_| "invalid window index")?,
            name: clean(f[2]),
            zoomed: f[3] == "1",
            layout: if f[4].len() <= MAX_LAYOUT && !f[4].chars().any(char::is_control) {
                f[4].to_owned()
            } else {
                String::new()
            },
            columns: f[5] == "1",
            panes: Vec::new(),
        });
    }
    for line in panes.lines() {
        let Some(f) = fields(line, 12) else { continue };
        let Some(window) = saved
            .iter_mut()
            .find(|s| s.name == f[0])
            .and_then(|s| s.windows.iter_mut().find(|w| w.index.to_string() == f[1]))
        else {
            continue;
        };
        let pid: i32 = f[6].parse().unwrap_or(0);
        let group: i32 = f[7].parse().unwrap_or(0);
        // A command whose arguments hold control characters is never typed
        // back: they would edit the shell's line.
        // As before the split, an argv with control characters is dropped
        // here rather than failing the whole snapshot at validation.
        let captured = agents.get(f[3]);
        if let Some(Resumable {
            native,
            live_group: Some(live_group),
            ..
        }) = captured
            && (native.boot != f[10] || native.generation != f[11] || *live_group != group)
        {
            // The listing and the native pass saw different runs of this pane.
            return Err(CHANGED.into());
        }
        let native = captured.map(|captured| captured.native.clone());
        let resume = native.as_ref().and_then(|saved| saved.resume_argv().ok());
        let command = if resume.is_none() {
            (group > 0 && group != pid)
                .then(|| crate::process::argv(group))
                .flatten()
                .filter(|argv| is_allowed(argv, &allowed))
                .filter(|argv| safe_argv(argv))
        } else {
            None
        };
        window.panes.push(SavedPane {
            index: f[2].parse().map_err(|_| "invalid pane index")?,
            active: f[4] == "1",
            cwd: captured
                .and_then(|captured| captured.cwd.clone())
                .unwrap_or_else(|| plain(f[5]).unwrap_or_default()),
            title: if f[8] == f[9] {
                String::new()
            } else {
                plain(f[8]).unwrap_or_default()
            },
            command,
            resume,
            native,
            origin: f[3].to_owned(),
        });
    }
    for session in &mut saved {
        session.windows.retain(|window| !window.panes.is_empty());
        for window in &mut session.windows {
            window.panes.sort_by_key(|pane| pane.index);
        }
        session.windows.sort_by_key(|window| window.index);
    }
    saved.retain(|session| !session.windows.is_empty());
    Ok((saved, skipped))
}

/// What a capture places panes by, read before and after it: session names,
/// window links and pane runs. Titles, paths and layouts are left out because
/// they change while agents work.
fn structure(server: &Server) -> Result<String, String> {
    masil(
        server,
        &[
            "list-panes",
            "-a",
            "-F",
            "#{session_id} #{session_name} #{window_id} #{window_index} #{masil_workspace_link_id} #{pane_id} #{pane_index} #{masil_pty_generation}",
        ],
    )
}

/// Text without control characters and within the size limit.
fn plain(text: &str) -> Option<String> {
    (text.len() <= MAX_TEXT && !text.chars().any(char::is_control)).then(|| text.to_owned())
}

/// Text with control characters replaced, cut to the size limit.
fn clean(text: &str) -> String {
    let mut output = String::new();
    for character in text.chars() {
        if output.len() + character.len_utf8() > MAX_TEXT {
            break;
        }
        output.push(if character.is_control() {
            '_'
        } else {
            character
        });
    }
    output
}

fn safe_argv(argv: &[String]) -> bool {
    !argv.is_empty() && argv.len() <= MAX_ARGS && argv.iter().all(|arg| plain(arg).is_some())
}

fn allowed_commands(server: &Server) -> HashSet<String> {
    match server.global("@masil-restore-commands", Scope::Session) {
        Some(value) => value.split_whitespace().map(str::to_owned).collect(),
        None => DEFAULT_COMMANDS.iter().map(|s| (*s).to_owned()).collect(),
    }
}

fn program(argv: &[String]) -> &str {
    let first = argv.first().map(String::as_str).unwrap_or_default();
    first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_start_matches('-')
}

fn is_allowed(argv: &[String], allowed: &HashSet<String>) -> bool {
    !argv.is_empty() && allowed.contains(program(argv))
}

/// A native conversation to save with a pane.
struct Resumable {
    native: NativeResume,
    /// The directory a held reference resumes in; a live agent's is its pane's.
    cwd: Option<String>,
    /// A live agent's foreground process group; None for a held reference,
    /// which belongs to an earlier run by design.
    live_group: Option<i32>,
}

/// Coding agents that report a native session, indexed by current pane ID.
/// The read is not bound by agent management's pane limit and writes nothing.
fn resumable_agents(socket: &str) -> Result<HashMap<String, Resumable>, String> {
    let mut map = HashMap::new();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let manager = Manager::new(PathBuf::from(socket), None)?;
    let agents = runtime.block_on(manager.native_identities())?;
    for agent in agents {
        if let Some(native) = NativeResume::capture(&agent) {
            map.insert(
                agent.pane_id.clone(),
                Resumable {
                    native,
                    cwd: None,
                    live_group: Some(agent.foreground_group),
                },
            );
        }
    }
    for (pane, (native, cwd)) in recovery::held_native(socket)? {
        map.entry(pane).or_insert(Resumable {
            native,
            cwd: Some(cwd),
            live_group: None,
        });
    }
    Ok(map)
}

// ---------------------------------------------------------------- storage

fn snapshot_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join(".local/share"))
        })
        .ok_or("no home directory")?;
    let dir = base.join("masil/sessions");
    fs::create_dir_all(&dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    let metadata = fs::symlink_metadata(&dir).map_err(|error| error.to_string())?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid {
        return Err(format!("{} is not a directory you own", dir.display()));
    }
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|error| error.to_string())?;
    }
    Ok(dir)
}

fn valid_name(name: &str) -> Result<&str, String> {
    let ok = name.len() <= 64
        && name.ends_with("-manual") | name.ends_with("-auto")
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'-');
    if ok {
        Ok(name)
    } else {
        Err("invalid snapshot name".into())
    }
}

/// Snapshot names, newest first.
fn list_snapshots(dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let file = entry.file_name();
        let Some(file) = file.to_str() else { continue };
        let Some(name) = file.strip_suffix(".json") else {
            continue;
        };
        if valid_name(name).is_ok() {
            names.push(name.to_owned());
        }
    }
    names.sort_by(|a, b| order(a).cmp(&order(b)));
    names.reverse();
    Ok(names)
}

/// Sort key for YYYYMMDD-HHMMSS[-N]-KIND, so -10- follows -9- and a plain
/// name comes before its -2- sibling.
fn order(name: &str) -> (&str, u32, &str) {
    let stamp = name.get(..15).unwrap_or(name);
    let rest = name.get(16..).unwrap_or("");
    match rest.split_once('-') {
        Some((n, kind)) if n.bytes().all(|b| b.is_ascii_digit()) => {
            (stamp, n.parse().unwrap_or(u32::MAX), kind)
        }
        _ => (stamp, 1, rest),
    }
}

fn load(path: &Path) -> Result<Snapshot, String> {
    decode_snapshot(&read_snapshot(path)?)
}

fn load_reviewed(path: &Path) -> Result<(Snapshot, String), String> {
    use sha2::{Digest, Sha256};
    let text = read_snapshot(path)?;
    let snapshot = decode_snapshot(&text)?;
    Ok((snapshot, format!("{:x}", Sha256::digest(text.as_bytes()))))
}

fn read_snapshot(path: &Path) -> Result<String, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() || metadata.len() > MAX_BYTES {
        return Err(format!("{} is not a snapshot", path.display()));
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| error.to_string())?;
    if text.len() as u64 > MAX_BYTES {
        return Err("snapshot exceeds the file size limit".into());
    }
    Ok(text)
}

fn decode_snapshot(text: &str) -> Result<Snapshot, String> {
    let snapshot: Snapshot = serde_json::from_str(text).map_err(|error| error.to_string())?;
    validate(&snapshot)?;
    Ok(snapshot)
}

fn validate(snapshot: &Snapshot) -> Result<(), String> {
    let bad_text = |text: &str| text.len() > MAX_TEXT || text.chars().any(char::is_control);
    if snapshot.version != 1 && snapshot.version != VERSION {
        return Err(format!("unsupported snapshot version {}", snapshot.version));
    }
    if snapshot.version == VERSION && !snapshot.source.as_ref().is_some_and(Source::valid) {
        return Err("snapshot is missing a valid server source".into());
    }
    if snapshot.version == 1 && snapshot.source.is_some() {
        return Err("legacy snapshot cannot declare a server source".into());
    }
    if let Some(boot) = &snapshot.boot {
        crate::managed::valid_boot(boot)?;
    }
    if snapshot.close_sequence > i64::MAX as u64 {
        return Err("invalid snapshot close sequence".into());
    }
    if snapshot.sessions.len() > MAX_SESSIONS {
        return Err("too many sessions".into());
    }
    let mut panes = 0;
    for session in &snapshot.sessions {
        if !session.origin.is_empty() {
            crate::managed::Store::workspace_object("session", &session.origin)?;
        }
        if session.name.is_empty() || bad_text(&session.name) || session.name.contains(':') {
            return Err("invalid session name".into());
        }
        for window in &session.windows {
            if !window.link.is_empty() {
                crate::managed::Store::workspace_object(
                    "linkpane",
                    &format!("{}:%0", window.link),
                )?;
            }
            if !window.origin.is_empty() {
                crate::managed::Store::workspace_object("window", &window.origin)?;
            }
            if window.index < 0
                || bad_text(&window.name)
                || window.layout.len() > MAX_LAYOUT
                || window.layout.chars().any(char::is_control)
                || window.panes.is_empty()
            {
                return Err(format!("invalid window in session {}", session.name));
            }
            for pane in &window.panes {
                panes += 1;
                if bad_text(&pane.cwd) || bad_text(&pane.title) {
                    return Err(format!("invalid pane in session {}", session.name));
                }
                if let Some(argv) = &pane.command
                    && !safe_argv(argv)
                {
                    return Err(format!("invalid command in session {}", session.name));
                }
                if let Some(argv) = &pane.resume
                    && !safe_argv(argv)
                {
                    return Err(format!("invalid resume in session {}", session.name));
                }
                if let Some(native) = &pane.native {
                    native.validate()?;
                    if pane.command.is_some()
                        || pane.resume.as_ref() != Some(&native.resume_argv()?)
                    {
                        return Err("saved native identity and resume command disagree".into());
                    }
                }
                if pane.command.is_some() && pane.resume.is_some() {
                    return Err(format!(
                        "pane has both command and resume in session {}",
                        session.name
                    ));
                }
            }
        }
    }
    if panes > MAX_PANES {
        return Err("too many panes".into());
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// UTC time as YYYYMMDD-HHMMSS.
fn stamp(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, day) = (seconds / 86400, seconds % 86400);
    let (year, month, date) = civil(days as i64);
    format!(
        "{year:04}{month:02}{date:02}-{:02}{:02}{:02}",
        day / 3600,
        day % 3600 / 60,
        day % 60
    )
}

/// Days since 1970-01-01 as a proleptic Gregorian date.
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let date = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, date)
}

/// Local time for menus, as MM-DD HH:MM:SS.
fn local_time(ms: u64) -> String {
    let seconds = (ms / 1000) as libc::time_t;
    // SAFETY: tm is plain data and localtime_r writes it fully on success.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    if unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() {
        return stamp(ms);
    }
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or("snapshot path has no directory")?;
    // The time and a counter keep a name from a crashed run, or from a reused
    // process id, from colliding with this one.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temporary = dir.join(format!(
        ".snapshot.{}.{nanos}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        file.write_all(bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        // A link fails instead of replacing a snapshot saved at the same time.
        fs::hard_link(&temporary, path).map_err(|error| match error.kind() {
            ErrorKind::AlreadyExists => EXISTS.to_owned(),
            _ => error.to_string(),
        })
    })();
    let _ = fs::remove_file(&temporary);
    result
}

const EXISTS: &str = "snapshot exists";

/// The snapshot name and content, or None if nothing was saved, and how many
/// sessions were left out because their names cannot be restored.
type Saved = (Option<(String, Snapshot)>, usize);

/// Saves a snapshot. An automatic save is skipped when nothing changed since
/// the latest snapshot.
fn save(server: &Server, socket: &str, kind: Kind) -> Result<Saved, String> {
    if kind == Kind::Auto && policy_value(server, startup::RESTORING)?.as_deref() == Some("on") {
        return Err(RESTORE_PREPARING.into());
    }
    // The periodic saver and explicit --auto share this gate. Keep the saver
    // alive for coordinator duties and for a later opt-in, but never write
    // automatically after an explicit opt-out (or an invalid/read-failed policy).
    if kind == Kind::Auto
        && !policy::autosave_enabled(policy_value(server, policy::AUTOSAVE_KEY)?.as_deref())?
    {
        return Err(AUTOSAVE_DISABLED.into());
    }
    let boot = lifecycle::capture_fence(server)?;
    let source = Source::current(socket)?;
    let (sessions, skipped) = capture(server, socket)?;
    if sessions.is_empty() {
        return Ok((None, skipped));
    }
    if lifecycle::capture_fence(server)? != boot {
        return Err(RESTARTED_CAPTURE.into());
    }
    let dir = snapshot_dir()?;
    let names = list_snapshots(&dir)?;
    if kind == Kind::Auto
        && let Some(previous) = names.iter().find_map(|name| {
            let previous = load(&dir.join(format!("{name}.json"))).ok()?;
            (previous.source.as_ref() == Some(&source)).then_some(previous)
        })
        && previous.boot.as_deref() == Some(&boot.0)
        && previous.close_sequence == boot.1
        && previous.sessions == sessions
    {
        return Ok((None, skipped));
    }
    let created_at_ms = now_ms();
    let snapshot = Snapshot {
        version: VERSION,
        source: Some(source.clone()),
        boot: Some(boot.0.clone()),
        close_sequence: boot.1,
        created_at_ms,
        kind: kind.as_str().into(),
        sessions,
    };
    validate(&snapshot)?;
    let base = stamp(created_at_ms);
    let bytes = serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?;
    let mut name = format!("{base}-{}", kind.as_str());
    let mut n = 2;
    loop {
        if lifecycle::capture_fence(server)? != boot {
            return Err(RESTARTED_COMMIT.into());
        }
        match write_private(&dir.join(format!("{name}.json")), &bytes) {
            Err(error) if error == EXISTS && n < 100 => {
                name = format!("{base}-{n}-{}", kind.as_str());
                n += 1;
            }
            result => break result?,
        }
    }
    if kind == Kind::Auto
        && let Some(_storage_guard) = recovery::storage_lock(socket)?
    {
        // A failed recovery remains retryable even after enough later saves
        // would otherwise age its source snapshot out of the normal ring.
        let mut protected = recovery::protected_snapshots(socket)?;
        let committed = dir.join(format!("{name}.json"));
        protected.insert(committed.canonicalize().unwrap_or(committed));
        let decision = prune(&dir, kind, &source, &protected)?;
        let warning = if decision.over_budget {
            format!(
                "Automatic snapshots exceed their limit or could not be pruned ({} bytes). Recovery snapshots are retained.",
                decision.retained_bytes
            )
        } else {
            String::new()
        };
        // The durable write already succeeded; an unavailable status channel
        // must not turn it into a reported save failure during shutdown.
        let _ = masil(
            server,
            &[
                "set-option",
                "-gq",
                "@masil-workspace-storage-warning",
                &warning,
            ],
        );
    }
    Ok((Some((name, snapshot)), skipped))
}

/// Removes temporary snapshot files that a crashed save left behind.
fn remove_stale_temporaries(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !(name.starts_with(".snapshot.") && name.ends_with(".tmp")) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= Duration::from_secs(60));
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn prune(
    dir: &Path,
    kind: Kind,
    source: &Source,
    protected: &HashSet<PathBuf>,
) -> Result<retention::Decision, String> {
    remove_stale_temporaries(dir);
    if kind == Kind::Manual {
        return Ok(retention::decide(&[]));
    }
    let suffix = format!("-{}", kind.as_str());
    let candidates: Vec<_> = list_snapshots(dir)?
        .into_iter()
        .filter(|name| name.ends_with(&suffix))
        .filter_map(|name| {
            let path = dir.join(format!("{name}.json"));
            let snapshot = load(&path).ok()?;
            if snapshot.source.as_ref() != Some(source) || snapshot.kind != "auto" {
                return None;
            }
            let metadata = fs::symlink_metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            Some(retention::Candidate {
                name,
                created_at_ms: snapshot.created_at_ms,
                bytes: metadata.len(),
                protected: protected.contains(&path.canonicalize().unwrap_or(path)),
            })
        })
        .collect();
    let mut decision = retention::decide(&candidates);
    for name in &decision.remove {
        let path = dir.join(format!("{name}.json"));
        if fs::remove_file(path).is_err() {
            decision.over_budget = true;
            decision.retained_bytes = decision.retained_bytes.saturating_add(
                candidates
                    .iter()
                    .find(|entry| entry.name == *name)
                    .map_or(0, |entry| entry.bytes),
            );
        }
    }
    Ok(decision)
}

// ---------------------------------------------------------------- restore

#[derive(Clone, Debug, Serialize)]
struct RestoreCounts {
    sessions: usize,
    panes: usize,
    commands: usize,
}

#[derive(Clone, Debug, Serialize)]
struct RestorePlan {
    sessions: Vec<RestoreSessionPlan>,
    counts: RestoreCounts,
}

#[derive(Clone, Debug, Serialize)]
struct RestoreSessionPlan {
    name: String,
    action: String,
    windows: Vec<RestoreWindowPlan>,
    #[serde(skip)]
    target_name: String,
    #[serde(skip)]
    active_window: i64,
    #[serde(skip)]
    last_attached: u64,
}

#[derive(Clone, Debug, Serialize)]
struct RestoreWindowPlan {
    index: i64,
    name: String,
    layout_fallback: bool,
    /// The window was in column mode when saved.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    columns: bool,
    panes: Vec<RestorePanePlan>,
    #[serde(skip)]
    layout: String,
    #[serde(skip)]
    zoomed: bool,
    #[serde(skip)]
    width: u64,
    #[serde(skip)]
    height: u64,
}

#[derive(Clone, Debug, Serialize)]
struct RestorePanePlan {
    cwd: String,
    cwd_exists: bool,
    command: Option<Vec<String>>,
    command_allowed: bool,
    will_run: bool,
    resume: Option<Vec<String>>,
    #[serde(skip)]
    effective_cwd: String,
    #[serde(skip)]
    title: String,
    #[serde(skip)]
    active: bool,
    #[serde(skip)]
    origin: String,
    #[serde(skip)]
    reservation: Option<(usize, String)>,
}

#[derive(Default)]
struct Report {
    restored: Vec<String>,
    skipped: Vec<String>,
    errors: Vec<String>,
    panes: usize,
    commands: usize,
    layout_fallbacks: usize,
    /// Commands to type once each pane's shell is ready: pane ID and line.
    typing: Vec<(String, String)>,
    /// Panes whose shell was not ready in time (`session:window.pane`);
    /// nothing was typed there.
    shell_unconfirmed: Vec<String>,
    /// Column windows restored as ordinary windows (`session:window`, then
    /// `: error` when column mode failed rather than the layout falling back).
    columns_skipped: Vec<String>,
    reservations: Vec<(usize, String, String)>,
    workspace: Option<lifecycle::BindingWriter>,
}

/// One wait for every restored shell to be ready to read a command.
const SHELL_WAIT: Duration = Duration::from_secs(10);

/// Seconds a session may have existed and still count as just started.
const FRESH_SECONDS: u64 = 600;

/// Programs that count as an idle shell besides the default-shell.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "tcsh", "csh", "nu", "elvish", "xonsh",
    "pwsh", "ash", "yash",
];

/// A session that looks just started: one window and one pane with the
/// default shell at its prompt, no scrollback, the cursor near the top and
/// created in the last few minutes. Only such a session is replaced.
fn pristine(server: &Server, name: &str) -> bool {
    let Ok(output) = masil(
        server,
        &[
            "list-panes",
            "-s",
            "-t",
            &format!("={name}:"),
            "-F",
            "#{pane_pid} #{masil_foreground_pgid} #{session_windows} #{history_size} \
             #{cursor_y} #{session_created} #{pane_current_command} #{b:default-shell} \
             #{pane_start_command}",
        ],
    ) else {
        return false;
    };
    let lines: Vec<_> = output.lines().collect();
    let [line] = lines.as_slice() else {
        return false;
    };
    let parts: Vec<_> = line.split(' ').collect();
    let created = parts.get(5).and_then(|value| value.parse::<u64>().ok());
    let now = now_ms() / 1000;
    parts.len() == 9
        && parts[0] == parts[1]
        && parts[2] == "1"
        && parts[3] == "0"
        && parts[4].parse::<u32>().is_ok_and(|y| y <= 3)
        && created.is_some_and(|created| now.saturating_sub(created) <= FRESH_SECONDS)
        && (parts[6] == parts[7] || SHELLS.contains(&parts[6]))
        && parts[8].is_empty()
        // A stopped editor or a background job is a child of the shell.
        && parts[0].parse().is_ok_and(|pid| !has_children(pid))
}

/// Whether a process has children; true when that cannot be told.
#[cfg(target_os = "macos")]
fn has_children(pid: i32) -> bool {
    let mut pids = [0 as libc::pid_t; 16];
    let size = std::mem::size_of_val(&pids) as libc::c_int;
    // SAFETY: the buffer is valid for size bytes.
    let count = unsafe { libc::proc_listchildpids(pid, pids.as_mut_ptr().cast(), size) };
    count != 0
}

#[cfg(not(target_os = "macos"))]
fn has_children(pid: i32) -> bool {
    let Ok(entries) = fs::read_dir("/proc") else {
        return true;
    };
    let pid = pid.to_string();
    entries.flatten().any(|entry| {
        fs::read_to_string(entry.path().join("stat"))
            .ok()
            .and_then(|stat| {
                // pid (comm) state ppid ...
                let (_, rest) = stat.rsplit_once(')')?;
                Some(rest.split_whitespace().nth(1)? == pid)
            })
            .unwrap_or(false)
    })
}

fn session_in_use(server: &Server, name: &str) -> bool {
    masil(
        server,
        &[
            "display-message",
            "-p",
            "-t",
            &format!("={name}:"),
            "#{session_attached}",
        ],
    )
    .is_ok_and(|value| value.trim().parse::<u64>().is_ok_and(|count| count > 0))
}

fn plan_restore(server: &Server, snapshot: &Snapshot) -> Result<RestorePlan, String> {
    let existing: HashSet<String> = masil(server, &["list-sessions", "-F", "#{session_name}"])
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let mut started = HashSet::new();
    let mut sessions = Vec::with_capacity(snapshot.sessions.len());
    let mut counts = RestoreCounts {
        sessions: 0,
        panes: 0,
        commands: 0,
    };
    for session in &snapshot.sessions {
        let mut target_name = session.name.clone();
        let action = if existing.contains(&target_name) {
            if !pristine(server, &target_name) {
                started.extend(
                    session
                        .windows
                        .iter()
                        .flat_map(|window| &window.panes)
                        .filter(|pane| !pane.origin.is_empty())
                        .map(|pane| pane.origin.clone()),
                );
                if session_in_use(server, &target_name) {
                    "skip_in_use"
                } else {
                    "skip_open"
                }
            } else {
                target_name = format!("{target_name}-restored");
                let mut n = 2;
                while existing.contains(&target_name) {
                    target_name = format!("{}-restored{n}", session.name);
                    n += 1;
                }
                "create"
            }
        } else {
            "create"
        };
        let creating = action == "create";
        let mut windows = Vec::with_capacity(session.windows.len());
        for window in &session.windows {
            let (width, height) = layout_size(&window.layout).unwrap_or((80, 24));
            let layout_fallback = layout_size(&window.layout).is_none();
            let mut panes = Vec::with_capacity(window.panes.len());
            for pane in &window.panes {
                let cwd_exists = Path::new(&pane.cwd).is_dir();
                // Snapshots contain only commands accepted by the allow-list
                // when they were captured. Preserve that restore decision.
                let command_allowed = pane.command.is_some();
                let has_program = pane.resume.is_some() || command_allowed;
                let unique_origin = !creating
                    || !has_program
                    || pane.origin.is_empty()
                    || started.insert(pane.origin.clone());
                let will_run = creating && has_program && unique_origin;
                if creating {
                    counts.panes += 1;
                    counts.commands += usize::from(will_run);
                }
                panes.push(RestorePanePlan {
                    cwd: pane.cwd.clone(),
                    cwd_exists,
                    command: pane.command.clone(),
                    command_allowed,
                    will_run,
                    resume: pane.resume.clone(),
                    effective_cwd: directory(&pane.cwd),
                    title: pane.title.clone(),
                    active: pane.active,
                    origin: pane.origin.clone(),
                    reservation: None,
                });
            }
            windows.push(RestoreWindowPlan {
                index: window.index,
                name: window.name.clone(),
                layout_fallback,
                columns: window.columns,
                panes,
                layout: window.layout.clone(),
                zoomed: window.zoomed,
                width,
                height,
            });
        }
        if creating {
            counts.sessions += 1;
        }
        sessions.push(RestoreSessionPlan {
            name: session.name.clone(),
            action: action.into(),
            windows,
            target_name,
            active_window: session.active_window,
            last_attached: session.last_attached,
        });
    }
    Ok(RestorePlan { sessions, counts })
}

fn execute_restore(
    server: &Server,
    socket: &Path,
    plan: &RestorePlan,
    client: Option<&str>,
    waiting: &str,
) -> Result<Report, String> {
    let mut report = Report::default();
    let mut started = HashSet::new();
    let preferred = plan
        .sessions
        .iter()
        .max_by_key(|session| session.last_attached)
        .map(|session| session.name.clone());
    for session in &plan.sessions {
        if session.action != "create" {
            started.extend(
                session
                    .windows
                    .iter()
                    .flat_map(|window| &window.panes)
                    .filter(|pane| !pane.origin.is_empty())
                    .map(|pane| pane.origin.clone()),
            );
            report.skipped.push(session.name.clone());
            continue;
        }
        if let Err(error) = restore_session(server, socket, session, &mut started, &mut report) {
            report.errors.push(format!("{}: {error}", session.name));
            continue;
        }
        report.restored.push(session.name.clone());
    }
    // Typed before any client is moved to a restored session, so nothing
    // a person types there runs together with a restored command.
    if !report.typing.is_empty() && client.is_some() {
        tell(server, client, waiting);
    }
    let unready = type_when_ready(server, &mut report);
    for session in &plan.sessions {
        if session.action != "create" || !report.restored.contains(&session.name) {
            continue;
        }
        if let Some(client) = client
            && preferred.as_deref() == Some(session.name.as_str())
        {
            let _ = masil(
                server,
                &[
                    "switch-client",
                    "-c",
                    client,
                    "-t",
                    &format!("={}:", session.target_name),
                ],
            );
        }
        if session.target_name != session.name {
            // Replace the just-started session if it is still untouched and
            // no client uses it; otherwise both stay.
            let old = format!("={}:", session.name);
            let attached = masil(
                server,
                &["display-message", "-p", "-t", &old, "#{session_attached}"],
            )
            .unwrap_or_default();
            if attached.trim() == "0" && pristine(server, &session.name) {
                let _ = masil(server, &["kill-session", "-t", &old]);
                let renamed = masil(
                    server,
                    &[
                        "rename-session",
                        "-t",
                        &format!("={}:", session.target_name),
                        "--",
                        &literal(&session.name),
                    ],
                )
                .is_ok();
                if renamed {
                    // Named as the person now sees the session.
                    let old = format!("{}:", session.target_name);
                    for skipped in &mut report.columns_skipped {
                        if let Some(rest) = skipped.strip_prefix(&old) {
                            *skipped = format!("{}:{rest}", session.name);
                        }
                    }
                }
            }
        }
    }
    // Named after any rename above.
    report.shell_unconfirmed = unready
        .iter()
        .map(|id| {
            masil(
                server,
                &[
                    "display-message",
                    "-p",
                    "-t",
                    id,
                    "#{session_name}:#{window_index}.#{pane_index}",
                ],
            )
            .map(|label| label.trim().to_owned())
            .unwrap_or_else(|_| id.clone())
        })
        .collect();
    Ok(report)
}

/// Types each restored pane's command once its shell is ready to read it:
/// the shell leads the pane's foreground and its screen was the same at two
/// checks in a row (a prompt drawn, startup output done). One deadline for
/// all panes; a pane not ready by then gets nothing typed, since a command
/// typed into a starting shell or another program can be lost or misread.
/// Returns the panes nothing was typed into because their shell was not
/// ready in time.
fn type_when_ready(server: &Server, report: &mut Report) -> Vec<String> {
    let deadline = std::time::Instant::now() + SHELL_WAIT;
    let mut pending = std::mem::take(&mut report.typing);
    let mut screens: HashMap<String, String> = HashMap::new();
    while !pending.is_empty() {
        let status = masil(
            server,
            &[
                "list-panes",
                "-a",
                "-F",
                "#{pane_id}\t#{pane_pid}\t#{masil_foreground_pgid}\t#{pane_current_command}\t#{b:default-shell}",
            ],
        )
        .ok();
        let listed: Option<HashSet<&str>> = status.as_deref().map(|status| {
            status
                .lines()
                .filter_map(|line| line.split('\t').next())
                .collect()
        });
        let shells: HashSet<&str> = status
            .as_deref()
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let fields: Vec<_> = line.split('\t').collect();
                let [id, pid, group, command, shell] = fields.as_slice() else {
                    return None;
                };
                (pid == group && (command == shell || SHELLS.contains(command))).then_some(*id)
            })
            .collect();
        pending.retain(|(id, line)| {
            // Closed meanwhile: nothing to wait for.
            if listed
                .as_ref()
                .is_some_and(|listed| !listed.contains(id.as_str()))
            {
                return false;
            }
            if !shells.contains(id.as_str()) {
                screens.remove(id);
                return true;
            }
            let Ok(screen) = masil(server, &["capture-pane", "-p", "-t", id]) else {
                return true;
            };
            // A blank screen is a shell still starting, not a prompt.
            if screen.trim().is_empty()
                || screens.insert(id.clone(), screen.clone()).as_deref() != Some(screen.as_str())
            {
                return true;
            }
            if masil(server, &["send-keys", "-t", id, "-l", "--", line]).is_ok()
                && masil(server, &["send-keys", "-t", id, "Enter"]).is_ok()
            {
                report.commands += 1;
            }
            false
        });
        if pending.is_empty() || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    pending.into_iter().map(|(id, _)| id).collect()
}

/// Text for an argument the core expands as a format (-s, -n, -c, -T and
/// rename-session), so a saved '#' stays a '#'.
fn literal(text: &str) -> String {
    text.replace('#', "##")
}

fn directory(cwd: &str) -> String {
    if Path::new(cwd).is_dir() {
        cwd.to_owned()
    } else {
        std::env::var("HOME").unwrap_or_else(|_| "/".into())
    }
}

fn layout_size(layout: &str) -> Option<(u64, u64)> {
    let value: serde_json::Value = serde_json::from_str(layout).ok()?;
    let root = value.get("L")?;
    Some((root.get("w")?.as_u64()?, root.get("h")?.as_u64()?))
}

fn restore_session(
    server: &Server,
    socket: &Path,
    session: &RestoreSessionPlan,
    started: &mut HashSet<String>,
    report: &mut Report,
) -> Result<(), String> {
    let name = &session.target_name;
    let target = |window: &RestoreWindowPlan| format!("={name}:{}", window.index);
    for (number, window) in session.windows.iter().enumerate() {
        let cwd = &window.panes[0].effective_cwd;
        if number == 0 {
            create_restore_pane(
                server,
                &[
                    "new-session",
                    "-d",
                    "-s",
                    &literal(name),
                    "-n",
                    &literal(&window.name),
                    "-c",
                    &literal(cwd),
                    "-x",
                    &window.width.max(10).to_string(),
                    "-y",
                    &window.height.max(5).to_string(),
                ],
                window.panes[0].reservation.is_some(),
                (session, window, &window.panes[0]),
                report,
            )?;
            let first = masil(
                server,
                &[
                    "display-message",
                    "-p",
                    "-t",
                    &format!("={name}:"),
                    "#{window_index}",
                ],
            )?;
            if first.trim() != window.index.to_string() {
                masil(
                    server,
                    &[
                        "move-window",
                        "-s",
                        &format!("={name}:{}", first.trim()),
                        "-t",
                        &target(window),
                    ],
                )?;
            }
        } else {
            create_window(server, &target(window), session, window, report)?;
        }
        add_window_panes(server, &target(window), session, window, 1, report)?;
        let column_window = arrange_window(
            server,
            socket,
            &target(window),
            &format!("{name}:{}", window.index),
            window,
            report,
        );
        let ids: Vec<String> = masil(
            server,
            &["list-panes", "-t", &target(window), "-F", "#{pane_id}"],
        )?
        .lines()
        .map(str::to_owned)
        .collect();
        let mut active = None;
        for (pane, id) in window.panes.iter().zip(&ids) {
            report.panes += 1;
            if let Some((index, slot)) = &pane.reservation {
                masil(
                    server,
                    &["set-option", "-p", "-t", id, "@masil-restore-slot", slot],
                )?;
                let generation = masil(
                    server,
                    &["display-message", "-p", "-t", id, "#{masil_pty_generation}"],
                )?;
                report
                    .reservations
                    .push((*index, id.clone(), generation.trim().to_owned()));
            }
            if !pane.title.is_empty() {
                let _ = masil(
                    server,
                    &["select-pane", "-t", id, "-T", &literal(&pane.title)],
                );
            }
            if let Some(argv) = pane
                .resume
                .as_ref()
                .or_else(|| {
                    pane.command_allowed
                        .then_some(pane.command.as_ref())
                        .flatten()
                })
                .filter(|_| pane.origin.is_empty() || started.insert(pane.origin.clone()))
            {
                report.typing.push((id.clone(), shell_line(argv)));
            }
            if pane.active {
                active = Some(id.clone());
            }
        }
        if let Some(id) = active {
            let _ = masil(server, &["select-pane", "-t", &id]);
            // The zoom hook would turn a column window's zoom into `fit`.
            if window.zoomed && !column_window {
                let _ = masil(server, &["resize-pane", "-Z", "-t", &id]);
            }
        }
    }
    let _ = masil(
        server,
        &[
            "select-window",
            "-t",
            &format!("={name}:{}", session.active_window),
        ],
    );
    Ok(())
}

fn create_window(
    server: &Server,
    target: &str,
    session: &RestoreSessionPlan,
    window: &RestoreWindowPlan,
    report: &mut Report,
) -> Result<String, String> {
    create_restore_pane(
        server,
        &[
            "new-window",
            "-d",
            "-t",
            target,
            "-n",
            &literal(&window.name),
            "-c",
            &literal(&window.panes[0].effective_cwd),
        ],
        window.panes[0].reservation.is_some(),
        (session, window, &window.panes[0]),
        report,
    )
}

/// Creates the window's panes from `from` on and returns their IDs. Extra
/// panes start floating; the saved layout places every pane.
fn add_window_panes(
    server: &Server,
    target: &str,
    session: &RestoreSessionPlan,
    window: &RestoreWindowPlan,
    from: usize,
    report: &mut Report,
) -> Result<Vec<String>, String> {
    let mut created = Vec::new();
    for pane in &window.panes[from..] {
        let output = create_restore_pane(
            server,
            &[
                "new-pane",
                "-d",
                "-t",
                target,
                "-x",
                "8",
                "-y",
                "4",
                "-c",
                &literal(&pane.effective_cwd),
            ],
            pane.reservation.is_some(),
            (session, window, pane),
            report,
        )?;
        created.push(output.split(SEP).next().unwrap_or_default().to_owned());
    }
    Ok(created)
}

/// Applies the saved layout, or tiles the panes when it cannot be applied,
/// and turns column mode back on. Returns whether the window is a column
/// window. `label` names the window in the report.
fn arrange_window(
    server: &Server,
    socket: &Path,
    target: &str,
    label: &str,
    window: &RestoreWindowPlan,
    report: &mut Report,
) -> bool {
    // A column layout is wider than the screen. select-layout resizes the
    // window to it, and without a manual size the server shrinks the
    // window back to the client, losing the columns off screen.
    // A layout without a readable size gives no width to keep.
    let mut columns_error = None;
    if window.columns {
        if window.layout_fallback {
            columns_error = Some("the saved layout has no readable size".to_owned());
        } else if let Err(error) = masil(
            server,
            &[
                "resize-window",
                "-t",
                target,
                "-x",
                &window.width.max(10).to_string(),
                "-y",
                &window.height.max(5).to_string(),
            ],
        ) {
            columns_error = Some(error);
        }
    }
    let layout_applied = !window.layout.is_empty()
        && masil(server, &["select-layout", "-t", target, &window.layout]).is_ok();
    if !layout_applied {
        // Without the saved layout the extra panes are tiled.
        report.layout_fallbacks += 1;
        let floating = masil(
            server,
            &[
                "list-panes",
                "-t",
                target,
                "-F",
                "#{pane_id} #{pane_floating_flag}",
            ],
        )
        .unwrap_or_default();
        for line in floating.lines() {
            if let Some(id) = line.strip_suffix(" 1") {
                let _ = masil(server, &["join-pane", "-d", "-s", id, "-t", id]);
            }
        }
        let _ = masil(server, &["select-layout", "-t", target, "tiled"]);
    }
    let mut column_window = false;
    if window.columns {
        let result = match columns_error {
            Some(error) => Err(Some(error)),
            None if !layout_applied => Err(None),
            None => crate::columns::restored_blocking(socket, target).map_err(Some),
        };
        match result {
            Ok(()) => column_window = true,
            Err(error) => {
                // Not half on: no mark, and a window that follows the
                // client again instead of the manual size set above.
                let _ = crate::columns::abandon_blocking(socket, target);
                report.columns_skipped.push(match error {
                    Some(error) => format!("{label}: {error}"),
                    None => label.to_owned(),
                });
            }
        }
    }
    // A pass that resumes an interrupted layout arranges a whole window
    // again when this mark is missing.
    if report.workspace.is_some() {
        let _ = masil(
            server,
            &[
                "set-option",
                "-wq",
                "-t",
                target,
                "@masil-restore-arranged",
                "1",
            ],
        );
    }
    column_window
}

fn create_restore_pane(
    server: &Server,
    args: &[&str],
    reserved: bool,
    binding: (&RestoreSessionPlan, &RestoreWindowPlan, &RestorePanePlan),
    report: &mut Report,
) -> Result<String, String> {
    let mut command = args.to_vec();
    if reserved {
        command.insert(1, if args[0] == "new-session" { "-R" } else { "-E" });
    }
    // The core sets the tag as it creates the pane, so a pass that resumes
    // an interrupted layout finds every pane this one made.
    let tag = report
        .workspace
        .as_ref()
        .and_then(|writer| writer.tag(&binding.0.name, binding.1.index, &binding.2.origin));
    if let Some(tag) = &tag {
        command.extend(["-U", tag.as_str()]);
    }
    command.extend([
        "-P",
        "-F",
        "#{pane_id}\u{1f}#{session_id}\u{1f}#{window_id}\u{1f}#{masil_workspace_link_id}",
    ]);
    let output = masil(server, &command)?;
    let values = fields(output.trim_end_matches('\n'), 4).ok_or("invalid created pane identity")?;
    if let Some(writer) = &mut report.workspace {
        writer.record((
            binding.0.name.clone(),
            binding.1.index,
            binding.2.origin.clone(),
            values[0].to_owned(),
            values[1].to_owned(),
            values[2].to_owned(),
            values[3].to_owned(),
        ))?;
    }
    Ok(output)
}

fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./:@%+,-".contains(&b));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn shell_line(argv: &[String]) -> String {
    argv.iter()
        .map(|word| shell_word(word))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- menu

/// A tmux command that runs this program with arguments, for a menu item.
fn run_self(socket: &str, client: &str, args: &[&str]) -> Result<String, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let program = program.to_str().ok_or("program path is not UTF-8")?;
    let mut words = vec![shell_word(program), "session".into()];
    for arg in ["--socket", socket, "--client", client]
        .iter()
        .chain(args.iter())
    {
        words.push(shell_word(arg));
    }
    // The menu and then run-shell expand formats, so a literal # is
    // doubled twice.
    Ok(format!(
        "run-shell -b {}",
        tmux_quote(&words.join(" ").replace('#', "####"))
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MenuGeometry {
    width: usize,
    height: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MenuPage {
    start: usize,
    end: usize,
    newer: bool,
    older: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MenuPageError {
    TooShort,
    OutOfRange,
}

/// Reads both sides of the actual drawing area. A shared window can be larger
/// than one client, while a status column can make its window smaller.
fn parse_menu_geometry(value: &str) -> Option<MenuGeometry> {
    let fields = fields(value.trim_end_matches('\n'), 4)?;
    let dimensions = fields
        .iter()
        .map(|field| field.parse::<usize>().ok().filter(|value| *value > 0))
        .collect::<Option<Vec<_>>>()?;
    Some(MenuGeometry {
        width: dimensions[0].min(dimensions[2]),
        height: dimensions[1].min(dimensions[3]),
    })
}

fn parse_client_target(listing: &str, client: &str) -> Option<String> {
    listing.lines().find_map(|line| {
        let fields = fields(line, 3)?;
        let session = fields[1].strip_prefix('$')?;
        let pane = fields[2].strip_prefix('%')?;
        (fields[0] == client
            && !session.is_empty()
            && session.bytes().all(|byte| byte.is_ascii_digit())
            && !pane.is_empty()
            && pane.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| format!("{}:.{}", fields[1], fields[2]))
    })
}

/// Resolves the pane from the requested client itself. The agent may have
/// inherited TMUX_PANE from another session, so command target defaults are
/// not reliable here.
fn client_target(server: &Server, client: &str) -> Result<String, String> {
    // The session qualifier also disambiguates windows linked to other sessions.
    let format = ["#{client_name}", "#{session_id}", "#{pane_id}"].join(&SEP.to_string());
    let listing = masil(server, &["list-clients", "-F", &format])?;
    parse_client_target(&listing, client).ok_or_else(|| "client target unavailable".into())
}

fn menu_geometry(server: &Server, client: &str, target: &str) -> Result<MenuGeometry, String> {
    let separator = SEP.to_string();
    let format = [
        "#{masil_viewport_width}",
        "#{masil_viewport_height}",
        "#{window_width}",
        "#{window_height}",
    ]
    .join(&separator);
    let value = masil(
        server,
        &["display-message", "-c", client, "-t", target, "-p", &format],
    )?;
    parse_menu_geometry(&value).ok_or_else(|| "invalid client geometry".into())
}

/// Chooses a stable page size. Middle pages reserve both navigation rows, so
/// moving through the list never creates a menu taller than the window.
fn menu_page(total: usize, height: usize, page: usize) -> Result<MenuPage, MenuPageError> {
    let no_page_rows = height.saturating_sub(MENU_BORDER_ROWS + MENU_BASE_ROWS);
    if total <= no_page_rows.min(MENU_ITEMS) {
        if page != 0 {
            return Err(MenuPageError::OutOfRange);
        }
        return Ok(MenuPage {
            start: 0,
            end: total,
            newer: false,
            older: false,
        });
    }
    let page_size = height
        .saturating_sub(MENU_BORDER_ROWS + MENU_BASE_ROWS + MENU_PAGING_ROWS)
        .min(MENU_ITEMS);
    if page_size == 0 {
        return Err(MenuPageError::TooShort);
    }
    let pages = total.div_ceil(page_size);
    if page >= pages {
        return Err(MenuPageError::OutOfRange);
    }
    let start = page * page_size;
    let end = (start + page_size).min(total);
    Ok(MenuPage {
        start,
        end,
        newer: page > 0,
        older: end < total,
    })
}

fn fits(text: &str, width: usize) -> bool {
    // menu_add_item currently compares UTF-8 bytes before trimming by cells.
    // Satisfy both measures so Korean labels are not unexpectedly cut.
    text.len() <= width && UnicodeWidthStr::width(text) <= width
}

/// Keeps the detailed wording on ordinary terminals and falls back through
/// compact, still human-readable labels without exposing the storage name.
fn snapshot_menu_label(
    time: &str,
    kind: &str,
    sessions: usize,
    panes: usize,
    korean: bool,
    width: usize,
) -> Option<String> {
    let localized_kind = if kind == "auto" {
        if korean { "자동" } else { "auto" }
    } else if korean {
        "수동"
    } else {
        "saved"
    };
    let full = if korean {
        format!("{time}  {localized_kind}  세션 {sessions} · pane {panes}")
    } else {
        format!(
            "{time}  {localized_kind}  {}, {}",
            plural(sessions, "session"),
            plural(panes, "pane")
        )
    };
    let medium = if korean {
        format!("{time}  {localized_kind}  세션 {sessions} · {panes}p")
    } else {
        format!("{time}  {localized_kind}  {sessions}s · {panes}p")
    };
    let compact = format!("{time} · {sessions}/{panes}");
    [full, medium, compact, time.to_owned()]
        .into_iter()
        .find(|label| fits(label, width))
}

fn nav_label<'a>(wide: &'a str, compact: &'a str, width: usize) -> &'a str {
    if fits(wide, width) { wide } else { compact }
}

fn menu(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    requested_page: usize,
) -> Result<(), String> {
    let text = |en: &'static str, ko: &'static str| if korean { ko } else { en };
    let target = client_target(server, client).map_err(|_| {
        text(
            "Could not find the requesting terminal",
            "요청한 터미널을 찾지 못했습니다",
        )
        .to_owned()
    })?;
    let geometry = menu_geometry(server, client, &target).map_err(|_| {
        text(
            "Could not read the terminal size",
            "터미널 크기를 확인하지 못했습니다",
        )
        .to_owned()
    })?;
    let title = text("Restore sessions", "세션 불러오기");
    let minimum_width = UnicodeWidthStr::width(title) + MENU_BORDER_COLUMNS;
    if geometry.width < minimum_width || geometry.height < MENU_BORDER_ROWS + MENU_BASE_ROWS + 1 {
        return Err(text(
            "Terminal is too small for the restore menu",
            "세션 불러오기 메뉴를 열기에는 터미널이 너무 작습니다",
        )
        .into());
    }
    let snapshots = history::list(socket)?;
    let storage_warning = history::usage(&snapshots)["warning"] == true;
    // Any client can set the option, so its text is made literal below.
    let save_error = policy_value(server, SAVE_ERROR_KEY).unwrap_or(None);
    let page = menu_page(
        snapshots.len(),
        geometry
            .height
            .saturating_sub(usize::from(storage_warning) + usize::from(save_error.is_some())),
        requested_page,
    )
    .map_err(|error| {
        match error {
            MenuPageError::TooShort => text(
                "Terminal is too short for the restore menu",
                "세션 불러오기 메뉴를 열기에는 터미널 높이가 부족합니다",
            ),
            MenuPageError::OutOfRange => text(
                "Restore menu page is no longer available",
                "불러오기 메뉴 페이지가 더 이상 없습니다",
            ),
        }
        .to_owned()
    })?;
    let mut args: Vec<String> = [
        "display-menu",
        "-M",
        "-c",
        client,
        "-t",
        &target,
        "-x",
        "#{e|+:#{window_offset_x},#{e|/:#{e|-:#{masil_viewport_width},#{popup_width}},2}}",
        "-y",
        "#{e|+:#{window_offset_y},#{e|/:#{e|+:#{masil_viewport_height},#{popup_height}},2}}",
        "-T",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    args.push(format!("#[align=centre]{title}"));
    args.push(text("Save now", "지금 저장").into());
    args.push("C-s".into());
    args.push(run_self(socket, client, &["save"])?);
    args.push(text("Restore report", "복원 결과").into());
    args.push("r".into());
    args.push(run_self(socket, client, &["report-menu"])?);
    args.push(text("Conversation history", "대화 이력").into());
    args.push("h".into());
    args.push(run_self(socket, client, &["conversations-menu", "", "1"])?);
    if storage_warning {
        let label = nav_label(
            text(
                "Saved files exceed 50 MiB; manual/recovery files are kept",
                "저장본 50 MiB 초과 · 수동/복구 저장본 보존",
            ),
            text("Storage exceeds 50 MiB", "저장본 50 MiB 초과"),
            geometry.width.saturating_sub(MENU_BORDER_COLUMNS + 1),
        );
        args.extend([format!("-{label}"), String::new(), String::new()]);
    }
    if let Some(error) = &save_error {
        let message = format!(
            "{}: {error}",
            text("Automatic save failed", "자동 저장 실패")
        );
        if let Some(label) = report_menu::literal_label(
            &message,
            geometry.width.saturating_sub(MENU_BORDER_COLUMNS + 1),
        ) {
            args.extend([format!("-{label}"), String::new(), String::new()]);
        }
    }
    args.push(String::new());
    let label_width = geometry
        .width
        .saturating_sub(MENU_BORDER_COLUMNS + MENU_HOTKEY_COLUMNS);
    for (shown, snapshot) in snapshots[page.start..page.end].iter().enumerate() {
        if snapshot.error.is_some() {
            let label = report_menu::literal_label(
                &format!("{} · {}", text("Unreadable", "읽을 수 없음"), snapshot.name),
                label_width,
            )
            .ok_or_else(|| "restore menu is too narrow".to_owned())?;
            args.extend([format!("-{label}"), String::new(), String::new()]);
            continue;
        }
        let mut label = snapshot_menu_label(
            &local_time(snapshot.created_at_ms.unwrap_or_default()),
            &snapshot.kind,
            snapshot.sessions,
            snapshot.panes,
            korean,
            label_width,
        )
        .ok_or_else(|| {
            text(
                "Terminal is too narrow for the restore menu",
                "세션 불러오기 메뉴를 열기에는 터미널 너비가 부족합니다",
            )
            .to_owned()
        })?;
        if snapshot.source != "current" {
            label = format!(
                "{} · {label}",
                if snapshot.source == "legacy" {
                    text("Legacy", "이전 형식")
                } else {
                    text("Other server", "다른 서버")
                }
            );
        }
        args.push(
            report_menu::literal_label(&label, label_width).ok_or("restore menu is too narrow")?,
        );
        args.push(if shown < 9 {
            (shown + 1).to_string()
        } else {
            String::new()
        });
        args.push(run_self(
            socket,
            client,
            &[
                "preview-menu",
                &snapshot.name,
                snapshot
                    .digest
                    .as_deref()
                    .ok_or("snapshot digest unavailable")?,
            ],
        )?);
    }
    if snapshots.is_empty() {
        let empty = nav_label(
            text("No saved sessions", "저장된 세션이 없습니다"),
            text("None saved", "저장 없음"),
            geometry.width.saturating_sub(MENU_BORDER_COLUMNS + 1),
        );
        args.push(format!("-{empty}"));
        args.push(String::new());
        args.push(String::new());
    }
    if page.newer || page.older {
        args.push(String::new());
        let nav_width = geometry.width.saturating_sub(MENU_BORDER_COLUMNS);
        if page.newer {
            let page_number = requested_page.to_string();
            args.push(
                nav_label(
                    text("‹ Newer snapshots", "‹ 최신 저장본"),
                    text("‹ Newer", "‹ 최신"),
                    nav_width,
                )
                .into(),
            );
            args.push(String::new());
            args.push(run_self(socket, client, &["menu", &page_number])?);
        }
        if page.older {
            let page_number = (requested_page + 2).to_string();
            args.push(
                nav_label(
                    text("Older snapshots ›", "이전 저장본 ›"),
                    text("Older ›", "이전 ›"),
                    nav_width,
                )
                .into(),
            );
            args.push(String::new());
            args.push(run_self(socket, client, &["menu", &page_number])?);
        }
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    masil(server, &refs).map(|_| ())
}

// ---------------------------------------------------------------- autosave

/// Continues in a detached child with no terminal and closed standard
/// streams. Returns false in the parent.
fn detach() -> Result<bool, String> {
    // SAFETY: no other threads are running; the child only continues the
    // single-threaded saver. A --boot check joins its command-reader threads
    // before reaching this fork.
    match unsafe { libc::fork() } {
        -1 => return Err(std::io::Error::last_os_error().to_string()),
        0 => {}
        _ => return Ok(false),
    }
    // SAFETY: setsid, open and dup2 have no preconditions beyond valid
    // arguments.
    unsafe {
        libc::setsid();
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                libc::dup2(null, fd);
            }
            if null > 2 {
                libc::close(null);
            }
        }
    }
    Ok(true)
}

fn autosave_lock(dir: &Path, socket: &str) -> Result<Option<File>, String> {
    // FNV-1a keeps the lock name short and free of path characters.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in socket.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    }
    let path = dir.join(format!(".autosave-{hash:016x}.lock"));
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|error| error.to_string())?;
    // SAFETY: the descriptor is valid while file lives.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == ErrorKind::WouldBlock {
            return Ok(None);
        }
        return Err(error.to_string());
    }
    Ok(Some(file))
}

fn autosave_process(argv: &[String], socket: &Path) -> bool {
    let candidate = match argv {
        [_, session, autosave, socket_flag, candidate]
            if session == "session" && autosave == "autosave" && socket_flag == "--socket" =>
        {
            candidate
        }
        [_, session, autosave, boot, socket_flag, candidate]
            if session == "session"
                && autosave == "autosave"
                && boot == "--boot"
                && socket_flag == "--socket" =>
        {
            candidate
        }
        _ => return false,
    };
    same_path(Path::new(candidate), socket)
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Whether this socket has an autosave process, without touching its lock.
pub(crate) fn autosave_running(socket: &Path) -> bool {
    let Ok(executable) = std::env::current_exe() else {
        return false;
    };
    crate::process::all().into_iter().any(|pid| {
        pid != std::process::id() as i32
            && crate::process::argv(pid).is_some_and(|argv| {
                argv.first()
                    .is_some_and(|path| same_path(Path::new(path), &executable))
                    && autosave_process(&argv, socket)
            })
    })
}

/// Publishes the saver's last failure, or clears it after a save, only when
/// it changes: each option write redraws attached clients.
fn show_save_error(server: &Server, shown: &mut Option<String>, error: Option<String>) {
    let error = error.map(|error| {
        clean(&error)
            .chars()
            .take(SAVE_ERROR_CHARS)
            .collect::<String>()
    });
    if *shown == error {
        return;
    }
    let result = match &error {
        Some(message) => masil(server, &["set-option", "-gq", SAVE_ERROR_KEY, message]),
        None => masil(server, &["set-option", "-gqu", SAVE_ERROR_KEY]),
    };
    if result.is_ok() {
        *shown = error;
    }
}

fn after_manual_save(server: &Server, socket: &str) {
    match crate::ui::settings::store::settings_path() {
        Some(path) => {
            if let Err(error) =
                crate::ui::settings::store::update_marker(&path, "@masil-autosave-used", true)
            {
                eprintln!("masil-agent: could not remember autosave use: {error}");
            }
        }
        None => {
            eprintln!("masil-agent: could not remember autosave use: no configuration directory")
        }
    }
    if let Err(error) = masil(server, &["set-option", "-gq", "@masil-autosave-used", "on"]) {
        eprintln!("masil-agent: could not set @masil-autosave-used: {error}");
    }
    if autosave_running(Path::new(socket)) {
        return;
    }
    if let Err(error) = start_autosave(socket) {
        eprintln!("masil-agent: could not start session autosave: {error}");
    }
}

pub(crate) fn start_autosave(socket: &str) -> Result<(), String> {
    let socket = Path::new(socket)
        .canonicalize()
        .map_err(|error| format!("resolving server socket: {error}"))?;
    let socket = socket.to_str().ok_or("server socket path is not UTF-8")?;
    let mut command = Command::new(std::env::current_exe().map_err(|error| error.to_string())?);
    command
        .args(["session", "autosave", "--socket", socket])
        // Started from a save or a feature change, not with the server: the
        // caller already started what it needs, and an immediate restart
        // check would undo a coordinator stop that follows at once.
        .env(SPAWNED_BY_AGENT, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    spawn_reaped(&mut command)
}

fn spawn_reaped(command: &mut Command) -> Result<(), String> {
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    std::thread::Builder::new()
        .name("masil-autosave-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
        .map(drop)
        .map_err(|error| error.to_string())
}

fn boot_autosave_needed(used: Option<&str>, marker: Option<&str>, socket: &Path) -> bool {
    used == Some("on")
        || marker.is_some_and(|value| {
            socket.to_str().is_some_and(|socket| {
                crate::ui::settings::store::socket_marker_contains(value, socket)
            })
        })
}

fn boot_autosave_enabled(server: &Server, socket: &Path) -> bool {
    if policy_value(server, policy::AUTOSAVE_KEY)
        .ok()
        .and_then(|v| policy::autosave_enabled(v.as_deref()).ok())
        == Some(true)
    {
        return true;
    }
    let live_used = server.global("@masil-autosave-used", Scope::Session);
    let live_marker = server.global("@masil-coordinator-boot", Scope::Session);
    if boot_autosave_needed(live_used.as_deref(), live_marker.as_deref(), socket) {
        return true;
    }
    let Some(path) = crate::ui::settings::store::settings_path() else {
        return false;
    };
    let Ok(saved) = crate::ui::settings::store::load(&path) else {
        return false;
    };
    let saved_used = saved.get_value("@masil-autosave-used");
    let saved_marker = saved.get_value("@masil-coordinator-boot");
    boot_autosave_needed(
        live_used.as_deref().or(saved_used.as_deref()),
        live_marker.as_deref().or(saved_marker.as_deref()),
        socket,
    )
}

/// Marks a saver that masil-agent started after a save or a feature change.
const SPAWNED_BY_AGENT: &str = "MASIL_AUTOSAVE_SPAWNED";

/// Saves changed workspaces every five seconds by default. An explicit legacy
/// @masil-autosave value overrides the interval in minutes.
/// One saver runs per socket; it stops when no server answers there or the
/// masil UI layer is turned off, and waits while @masil-autosave is off or 0.
fn autosave(raw_socket: &str, boot: bool) -> Result<i32, String> {
    // The canonical path names this server for the lock, the boot marker and
    // the coordinator; connecting keeps the path the server was given, which
    // can be shorter than its canonical form (sun_path is small).
    let socket = Path::new(raw_socket)
        .canonicalize()
        .map_err(|error| format!("resolving server socket: {error}"))?;
    let socket_text = socket.to_str().ok_or("server socket path is not UTF-8")?;
    let server = Server::locate(Some(raw_socket))?;
    if boot {
        loop {
            if policy_value(&server, "@masil-workspace-config-ready")?.as_deref() == Some("on") {
                break;
            }
            if UnixStream::connect(raw_socket).is_err() {
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if boot && !boot_autosave_enabled(&server, &socket) {
        return Ok(0);
    }
    // The saver leaves the tmux job at once: a server waits for its jobs
    // before it exits.
    if !detach()? {
        return Ok(0);
    }
    // Before the saver lock: when the server restarts on this socket within
    // one check, the earlier saver keeps the lock and this one exits. Only a
    // saver started with the server needs it.
    if std::env::var_os(SPAWNED_BY_AGENT).is_none() {
        crate::coordinator::restart_if_enabled(&socket);
    }
    let dir = snapshot_dir()?;
    let Some(_lock) = autosave_lock(&dir, socket_text)? else {
        return Ok(0);
    };
    let mut last = std::time::Instant::now();
    let mut boot = None;
    let mut races = 0;
    let mut shown = policy_value(&server, SAVE_ERROR_KEY).unwrap_or(None);
    loop {
        std::thread::sleep(AUTOSAVE_CHECK);
        // A server restarted on the same socket is saved by this saver; its
        // own saver found the lock taken.
        let Ok(state) = masil(
            &server,
            &[
                "display-message",
                "-p",
                "#{@masil-agent}\u{1f}#{@masil-ui}\u{1f}#{@masil-autosave}\u{1f}#{masil_core_boot_id}\u{1f}#{@masil-inbox}\u{1f}#{@masil-answers}\u{1f}#{@masil-coordinator-wanted}\u{1f}#{@masil-workspace-config-ready}",
            ],
        ) else {
            // A slow reply is no reason to stop; a socket nobody listens on is.
            if UnixStream::connect(raw_socket).is_err() {
                return Ok(0);
            }
            continue;
        };
        let fields: Vec<_> = state.trim_end_matches('\n').split('\u{1f}').collect();
        let [
            agent,
            ui,
            value,
            current,
            inbox,
            answers,
            wanted,
            config_ready,
        ] = fields.as_slice()
        else {
            continue;
        };
        if *config_ready != "on" {
            if agent.is_empty() {
                return Ok(0);
            }
            continue;
        }
        // A server restarted on this socket: start its coordinator if a
        // feature needs one.
        if boot.as_deref().is_some_and(|boot| boot != *current) {
            // A new server starts without the error option.
            shown = policy_value(&server, SAVE_ERROR_KEY).unwrap_or(None);
            crate::coordinator::restart_if_enabled(&socket);
        } else if *inbox == "on" || *answers == "on" || !wanted.is_empty() {
            // The inbox, `--answers` runs, notifications and schedules need
            // a coordinator: bring back one that ended or runs a replaced
            // executable. A current one answers at once; with none of them
            // left on, nothing starts.
            crate::coordinator::revive(&socket);
        }
        boot = Some((*current).to_owned());
        // The core sets @masil-agent only when it loads the layer.
        if agent.is_empty() || *ui == "off" {
            return Ok(0);
        }
        // Off waits here, so turning it on again needs no new saver.
        let interval = match *value {
            "" => Some(AUTOSAVE_CHECK),
            value => value
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .map(|n| Duration::from_secs(n.saturating_mul(60))),
        };
        if interval.is_some_and(|interval| last.elapsed() >= interval) {
            let report = match save(&server, socket_text, Kind::Auto) {
                Ok(_) => {
                    races = 0;
                    last = std::time::Instant::now();
                    Some(None)
                }
                Err(error) if error == RESTORE_PREPARING || error == AUTOSAVE_DISABLED => {
                    last = std::time::Instant::now();
                    None
                }
                // `last` stays, so the next check tries again rather than a
                // whole interval later.
                Err(error)
                    if [CHANGED, RESTARTED_CAPTURE, RESTARTED_COMMIT].contains(&error.as_str()) =>
                {
                    races += 1;
                    (races >= SAVE_RACES_SHOWN).then_some(Some(error))
                }
                Err(error) => {
                    races = 0;
                    last = std::time::Instant::now();
                    Some(Some(error))
                }
            };
            if let Some(error) = report {
                show_save_error(&server, &mut shown, error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autosave_process_matches_only_the_requested_socket() {
        let argv = vec![
            "/opt/masil-agent".into(),
            "session".into(),
            "autosave".into(),
            "--socket".into(),
            "/tmp/masil socket".into(),
        ];
        assert!(autosave_process(&argv, Path::new("/tmp/masil socket")));
        assert!(!autosave_process(&argv, Path::new("/tmp/other")));
        let mut extra = argv;
        extra.push("ignored".into());
        assert!(!autosave_process(&extra, Path::new("/tmp/masil socket")));

        let boot = vec![
            "/opt/masil-agent".into(),
            "session".into(),
            "autosave".into(),
            "--boot".into(),
            "--socket".into(),
            "/tmp/masil socket".into(),
        ];
        assert!(autosave_process(&boot, Path::new("/tmp/masil socket")));
    }

    #[test]
    fn boot_autosave_decision_is_pure() {
        let socket = Path::new("/tmp/masil socket");
        assert!(boot_autosave_needed(Some("on"), None, socket));
        assert!(boot_autosave_needed(
            Some("off"),
            Some("|/tmp/masil socket|"),
            socket
        ));
        assert!(!boot_autosave_needed(
            Some("off"),
            Some("|/tmp/other|"),
            socket
        ));
        assert!(!boot_autosave_needed(None, None, socket));
    }

    #[test]
    fn positional_separator_keeps_search_queries_out_of_option_parsing() {
        for query in ["--boot", "--socket", "--client", "--auto", "--"] {
            let args = [
                "--socket",
                "/tmp/test.sock",
                "--",
                "conversations-menu",
                query,
                "1",
            ]
            .map(str::to_owned);
            let options = parse(&args).unwrap();
            assert_eq!(options.socket, "/tmp/test.sock");
            assert!(!options.boot && !options.auto);
            assert_eq!(options.words, ["conversations-menu", query, "1"]);
        }
    }

    #[test]
    fn boot_flag_is_parsed_for_autosave() {
        let options = parse(&[
            "autosave".into(),
            "--boot".into(),
            "--socket".into(),
            "/tmp/socket".into(),
        ])
        .unwrap();
        assert!(options.boot);
        assert_eq!(options.words, ["autosave"]);
    }

    #[test]
    fn stamps_are_utc_and_sortable() {
        assert_eq!(stamp(0), "19700101-000000");
        assert_eq!(stamp(1_790_683_743_000), "20260929-120903");
        assert!(stamp(1_000_000) < stamp(2_000_000));
    }

    #[test]
    fn names_and_words_are_checked() {
        assert!(valid_name("20260929-120903-manual").is_ok());
        assert!(valid_name("20260929-120903-2-auto").is_ok());
        assert!(valid_name("../x-manual").is_err());
        assert!(valid_name("20260929-120903").is_err());
        assert_eq!(shell_word("vim"), "vim");
        assert_eq!(shell_word("my file"), "'my file'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word("=notes"), "'=notes'");
        assert_eq!(literal("a#{b}"), "a##{b}");
        let mut names = vec![
            "20260929-120903-10-auto",
            "20260929-120903-auto",
            "20260929-120903-2-auto",
            "20260929-120904-manual",
            "20260929-120903-9-auto",
        ];
        names.sort_by(|a, b| order(a).cmp(&order(b)));
        assert_eq!(
            names,
            [
                "20260929-120903-auto",
                "20260929-120903-2-auto",
                "20260929-120903-9-auto",
                "20260929-120903-10-auto",
                "20260929-120904-manual",
            ]
        );
        assert_eq!(
            shell_line(&["vim".into(), "a b.txt".into()]),
            "vim 'a b.txt'"
        );
    }

    #[test]
    fn restore_menu_geometry_uses_the_smaller_drawing_area() {
        assert_eq!(
            parse_menu_geometry("48\u{1f}12\u{1f}44\u{1f}11\n"),
            Some(MenuGeometry {
                width: 44,
                height: 11,
            })
        );
        assert_eq!(parse_menu_geometry("48\u{1f}x\u{1f}44\u{1f}11\n"), None);
        assert_eq!(parse_menu_geometry("48\u{1f}12\u{1f}0\u{1f}11\n"), None);
    }

    #[test]
    fn restore_menu_target_comes_from_the_named_client() {
        let listing = "/dev/ttys001\u{1f}$0\u{1f}%9\n/dev/ttys002\u{1f}$1\u{1f}%9\n";
        assert_eq!(
            parse_client_target(listing, "/dev/ttys002").as_deref(),
            Some("$1:.%9")
        );
        assert_eq!(parse_client_target(listing, "/dev/ttys003"), None);
        assert_eq!(
            parse_client_target("/dev/ttys002\u{1f}$1\u{1f}$9\n", "/dev/ttys002"),
            None
        );
    }

    #[test]
    fn restore_menu_pages_fit_and_keep_every_snapshot_reachable() {
        assert_eq!(
            menu_page(8, 14, 0),
            Ok(MenuPage {
                start: 0,
                end: 8,
                newer: false,
                older: false,
            })
        );
        assert_eq!(
            menu_page(13, 14, 0),
            Ok(MenuPage {
                start: 0,
                end: 5,
                newer: false,
                older: true,
            })
        );
        assert_eq!(
            menu_page(13, 14, 1),
            Ok(MenuPage {
                start: 5,
                end: 10,
                newer: true,
                older: true,
            })
        );
        assert_eq!(
            menu_page(13, 14, 2),
            Ok(MenuPage {
                start: 10,
                end: 13,
                newer: true,
                older: false,
            })
        );
        assert_eq!(menu_page(13, 14, 3), Err(MenuPageError::OutOfRange));
        assert_eq!(menu_page(4, 8, 0), Err(MenuPageError::TooShort));
    }

    #[test]
    fn restore_menu_labels_preserve_detail_then_compact_by_real_width() {
        let wide = snapshot_menu_label("09-30 12:34", "manual", 1, 1, false, 80).unwrap();
        assert_eq!(wide, "09-30 12:34  saved  1 session, 1 pane");
        let narrow = snapshot_menu_label("09-30 12:34", "manual", 12, 34, false, 11).unwrap();
        assert_eq!(narrow, "09-30 12:34");
        assert!(snapshot_menu_label("09-30 12:34", "manual", 1, 1, false, 10).is_none());

        let korean = snapshot_menu_label("09-30 12:34", "manual", 1, 1, true, 40).unwrap();
        assert!(fits(&korean, 40));
        assert!(korean.contains("수동"));
        assert!(korean.len() <= 40);
    }

    #[test]
    fn commands_match_by_program_name() {
        let allowed: HashSet<String> = DEFAULT_COMMANDS.iter().map(|s| s.to_string()).collect();
        assert!(is_allowed(&["/usr/bin/vim".into(), "x".into()], &allowed));
        assert!(!is_allowed(&["rm".into(), "-rf".into()], &allowed));
        assert!(!is_allowed(&[], &allowed));
        assert_eq!(program(&["-zsh".into()]), "zsh");
    }

    #[test]
    fn snapshots_reject_bad_names_and_commands() {
        let pane = SavedPane {
            index: 0,
            active: true,
            cwd: "/tmp".into(),
            title: String::new(),
            command: Some(vec!["vim".into()]),
            resume: None,
            native: None,
            origin: "%0".into(),
        };
        let mut snapshot = Snapshot {
            version: VERSION,
            boot: None,
            close_sequence: 0,
            source: Some(Source {
                server_key: "a".repeat(64),
            }),
            created_at_ms: 0,
            kind: "manual".into(),
            sessions: vec![SavedSession {
                origin: String::new(),
                name: "work".into(),
                last_attached: 0,
                active_window: 0,
                windows: vec![SavedWindow {
                    link: String::new(),
                    origin: String::new(),
                    index: 0,
                    name: "w".into(),
                    zoomed: false,
                    layout: "{}".into(),
                    columns: false,
                    panes: vec![pane],
                }],
            }],
        };
        assert!(validate(&snapshot).is_ok());
        snapshot.sessions[0].name = "a:b".into();
        assert!(validate(&snapshot).is_err());
        for name in ["my.app", "v1.2", ".hidden"] {
            snapshot.sessions[0].name = name.into();
            assert!(validate(&snapshot).is_ok(), "{name}");
        }
        snapshot.sessions[0].name = "work".into();
        snapshot.sessions[0].windows[0].panes[0].command = Some(Vec::new());
        assert!(validate(&snapshot).is_err());
        // A control character would edit the shell's line when typed back.
        snapshot.sessions[0].windows[0].panes[0].command =
            Some(vec!["tail".into(), "log\u{15}touch x\r".into()]);
        assert!(validate(&snapshot).is_err());
        assert!(!safe_argv(&["tail".into(), "a\u{3}".into()]));
        assert_eq!(clean("a\tb"), "a_b");
    }

    pub(super) fn saved_window(columns: bool) -> SavedWindow {
        SavedWindow {
            link: String::new(),
            origin: String::new(),
            index: 1,
            name: "w".into(),
            zoomed: false,
            layout: r#"{"L":{"w":200,"h":24}}"#.into(),
            columns,
            panes: vec![SavedPane {
                index: 0,
                active: true,
                cwd: "/tmp".into(),
                title: String::new(),
                command: None,
                resume: None,
                native: None,
                origin: "%0".into(),
            }],
        }
    }

    #[test]
    fn a_column_window_round_trips_in_a_snapshot() {
        let window = saved_window(true);
        let text = serde_json::to_string(&window).unwrap();
        assert!(text.contains(r#""columns":true"#), "{text}");
        let back: SavedWindow = serde_json::from_str(&text).unwrap();
        assert_eq!(back, window);
        assert!(back.columns);
    }

    #[test]
    fn a_window_without_columns_serializes_without_the_key() {
        let text = serde_json::to_string(&saved_window(false)).unwrap();
        assert!(!text.contains("columns"), "{text}");
    }

    #[test]
    fn an_old_snapshot_window_loads_as_not_columns() {
        let old = r#"{"index":0,"name":"w","zoomed":false,"layout":"x","panes":[]}"#;
        let window: SavedWindow = serde_json::from_str(old).unwrap();
        assert!(!window.columns);
        let explicit =
            r#"{"index":0,"name":"w","zoomed":false,"layout":"x","columns":true,"panes":[]}"#;
        assert!(
            serde_json::from_str::<SavedWindow>(explicit)
                .unwrap()
                .columns
        );
    }

    fn window_plan(columns: bool) -> RestoreWindowPlan {
        RestoreWindowPlan {
            index: 1,
            name: "w".into(),
            layout_fallback: false,
            columns,
            panes: Vec::new(),
            layout: String::new(),
            zoomed: false,
            width: 200,
            height: 24,
        }
    }

    #[test]
    fn the_restore_plan_shows_columns_only_when_set() {
        let on = serde_json::to_value(window_plan(true)).unwrap();
        assert_eq!(on["columns"], serde_json::json!(true));
        let off = serde_json::to_value(window_plan(false)).unwrap();
        assert!(off.get("columns").is_none(), "{off}");
    }

    #[test]
    fn the_restore_output_lists_skipped_columns_only_when_there_are_some() {
        let mut report = Report::default();
        let plain = restore_output("snap", &report, "done");
        assert!(plain.get("columns_skipped").is_none(), "{plain}");
        assert_eq!(plain["stage"], "restored");
        assert_eq!(plain["snapshot"], "snap");
        assert_eq!(plain["message"], "done");

        report.columns_skipped = vec!["work:1".into(), "work:2: boom".into()];
        let listed = restore_output("snap", &report, "done");
        assert_eq!(
            listed["columns_skipped"],
            serde_json::json!(["work:1", "work:2: boom"])
        );
        // Everything else is the same as without it.
        let mut without = listed.clone();
        without.as_object_mut().unwrap().remove("columns_skipped");
        assert_eq!(without, plain);
    }

    #[test]
    fn command_word_escapes_only_a_trailing_semicolon() {
        assert_eq!(command_word("make;"), "make\\;");
        assert_eq!(command_word(";"), "\\;");
        assert_eq!(command_word("a;b"), "a;b");
        assert_eq!(command_word("plain"), "plain");
    }

    #[test]
    fn tmux_env_keeps_commas_in_the_socket_path() {
        assert_eq!(
            socket_from_tmux_env("/tmp/a,b/sock,123,0").as_deref(),
            Some("/tmp/a,b/sock")
        );
        assert_eq!(
            socket_from_tmux_env("/tmp/sock,1,0").as_deref(),
            Some("/tmp/sock")
        );
        assert_eq!(socket_from_tmux_env(",1,0"), None);
    }

    #[test]
    fn autosave_interval_does_not_overflow() {
        assert_eq!(
            Duration::from_secs(u64::MAX.saturating_mul(60)),
            Duration::from_secs(u64::MAX)
        );
    }

    #[test]
    fn temporary_snapshot_files_do_not_collide_and_stale_ones_are_pruned() {
        let dir = std::env::temp_dir().join(format!(
            "masil-session-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        // A leftover with this process id must not block a save.
        let stale = dir.join(format!(".snapshot.{}.tmp", std::process::id()));
        fs::write(&stale, b"old").unwrap();
        write_private(&dir.join("a.json"), b"{}").unwrap();
        write_private(&dir.join("b.json"), b"{}").unwrap();
        assert!(stale.exists());
        // A fresh temporary file stays; one older than a minute goes.
        let file = File::options().write(true).open(&stale).unwrap();
        file.set_modified(SystemTime::now() - Duration::from_secs(120))
            .unwrap();
        let fresh = dir.join(".snapshot.fresh.tmp");
        fs::write(&fresh, b"new").unwrap();
        remove_stale_temporaries(&dir);
        assert!(!stale.exists());
        assert!(fresh.exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
