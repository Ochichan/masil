use crate::managed::core_action::RECONNECT_VIEW_CHANGED;
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

const COMMAND_DEADLINE: Duration = Duration::from_secs(3);
/// A bound on any native command's output. The agent inventory grows with
/// the panes: up to 64 managed panes, each with its metadata, tracked state
/// and run evidence (hex-encoded JSON, about 2-4 KiB a pane).
const MAX_OUTPUT: usize = 256 * 1024;
/// Output a pane listing may print: 4096 panes of a full inventory row, with
/// room for the agents' registrations.
pub(crate) const MAX_LISTING_OUTPUT: usize = 4 * 1024 * 1024;
pub(crate) const MAX_SCRIPT: usize = 64 * 1024;
const MAX_COPY: usize = 64 * 1024;
const SIDEBAR_WIDTH: &str = "34";
const MIN_WINDOW_WIDTH: u32 = 100;
const REJECTED: &str = "masil-native-rejected";
const MARKED: &str = "masil-native-marked";
const COPIED: &str = "masil-native-copied";
const FOCUSED: &str = "masil-native-focused";
const FOCUSED_RESTORED: &str = "masil-native-focused-restored";
const OPT_OWNED: &str = "@masil-sidebar-owned";
const OPT_BOOT: &str = "@masil-sidebar-core-boot";
const OPT_MANAGER: &str = "@masil-sidebar-manager";
const OPT_GENERATION: &str = "@masil-sidebar-pty-generation";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) type GuardedGroup = (String, String, Vec<Vec<String>>, String);

/// Cancellation generation captured by one guarded focus operation.
#[derive(Clone, Debug)]
pub(crate) struct FocusGuard {
    shared: Arc<AtomicU64>,
    expected: u64,
}

impl FocusGuard {
    pub(crate) fn new(shared: Arc<AtomicU64>, expected: u64) -> Self {
        Self { shared, expected }
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if self.shared.load(Ordering::SeqCst) == self.expected {
            Ok(())
        } else {
            Err("navigation_cancelled".into())
        }
    }
}

fn check_focus_guard(guard: Option<&FocusGuard>) -> Result<(), String> {
    guard.map_or(Ok(()), FocusGuard::check)
}

const CLIENT_FORMAT: &str = "#{client_name}\t#{client_readonly}\t#{client_control_mode}\t#{pane_id}\t#{window_id}\t#{masil_client_id}\t#{masil_client_view_revision}";
const TARGET_FORMAT: &str = "#{masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_id}\t#{window_id}\t#{window_width}\t#{window_zoomed_flag}\t#{pane_zoomed_flag}\t#{window_modal_pane}\t#{window_active_clients}\t#{pane_dead}";
const EXACT_TARGET_FORMAT: &str = "#{masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_id}\t#{window_id}\t#{window_width}\t#{window_zoomed_flag}\t#{pane_zoomed_flag}\t#{window_modal_pane}\t#{window_active_clients}\t#{pane_dead}\t#{session_id}\t#{masil_workspace_link_id}";
const CURRENT_NAVIGATION_FORMAT: &str = "#{client_name}\t#{client_readonly}\t#{client_control_mode}\t#{masil_client_id}\t#{masil_client_view_revision}\t#{masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_id}\t#{session_id}\t#{window_id}\t#{masil_workspace_link_id}\t#{pane_dead}";
const WINDOW_MEMBERSHIP_FORMAT: &str =
    "#{session_id}\t#{window_id}\t#{masil_workspace_link_id}\t#{window_index}";
const OWNED_FORMAT: &str = "#{masil_core_boot_id}\t#{masil_pty_generation}\t#{pane_id}\t#{window_id}\t#{window_zoomed_flag}\t#{pane_zoomed_flag}\t#{window_modal_pane}\t#{window_active_clients}\t#{pane_dead}\t#{@masil-sidebar-owned}\t#{@masil-sidebar-core-boot}\t#{@masil-sidebar-manager}\t#{@masil-sidebar-pty-generation}";

#[derive(Clone, Debug)]
pub struct Context {
    pub socket: PathBuf,
    pub client: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SidebarOutcome {
    Created {
        pane_id: String,
        pty_generation: String,
    },
    Reused {
        pane_id: String,
        pty_generation: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ZoomOutcome {
    Expanded,
    Restored,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavigationOutcome {
    Focused,
    FocusedAfterRestoringSidebar,
}

/// A completed navigation. `output` is how far the requesting client's
/// terminal output got after the selection, as the core reports it; it is
/// `None` when the native guarded path made the selection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Navigation {
    pub outcome: NavigationOutcome,
    pub output: Option<String>,
}

/// Exact pane membership captured by a caller from one native inventory.
/// The window link survives renames and reindexing, unlike a display name or
/// window index; all six fields are revalidated before focus.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExactNavigationTarget {
    pub(crate) core_boot_id: String,
    pub(crate) pane_id: String,
    pub(crate) pty_generation: String,
    pub(crate) session_id: String,
    pub(crate) window_id: String,
    pub(crate) window_link_id: String,
}

#[derive(Debug)]
pub(crate) struct ProcessOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

#[derive(Debug)]
struct ClientInfo {
    name: String,
    pane_id: String,
    window_id: String,
    /// The bridge client id and view revision; empty without a core bridge.
    id: String,
    view_revision: String,
}

#[derive(Debug)]
struct TargetInfo {
    boot: String,
    generation: String,
    pane_id: String,
    window_id: String,
    width: u32,
    window_zoomed: bool,
    modal: bool,
    active_clients: u32,
    dead: bool,
}

#[derive(Debug)]
struct ExactTargetInfo {
    target: TargetInfo,
    session_id: String,
    window_link_id: String,
}

#[derive(Debug)]
struct OwnedInfo {
    window_id: String,
    generation: String,
    window_zoomed: bool,
    pane_zoomed: bool,
    modal: bool,
    active_clients: u32,
    dead: bool,
}

struct NativeLock {
    _file: File,
}

struct TempFile {
    path: PathBuf,
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

impl ExactNavigationTarget {
    fn validate(&self) -> Result<(), String> {
        require_boot(&self.core_boot_id)?;
        require_pane(&self.pane_id)?;
        require_generation(&self.pty_generation)?;
        if !valid_session_id(&self.session_id)
            || !valid_window_id(&self.window_id)
            || !valid_window_link_id(&self.window_link_id)
        {
            return Err("invalid exact native navigation membership".into());
        }
        Ok(())
    }
}

impl Context {
    /// Capture the requesting client's current pane in its exact linked-window
    /// membership. This is read-only and is suitable for a later guarded Back
    /// navigation; it never guesses a session from a pane id.
    pub(crate) async fn current_navigation_target(&self) -> Result<ExactNavigationTarget, String> {
        let client = self.resolve_client().await?;
        // list-clients binds each format to that client's current winlink.
        // display-message -c only selects a display client and may instead
        // use the helper's default session for pane/window formats.
        let output = self
            .tmux(
                [
                    OsString::from("list-clients"),
                    OsString::from("-F"),
                    OsString::from(CURRENT_NAVIGATION_FORMAT),
                ],
                None,
            )
            .await?;
        let text = utf8_stdout(&output)?;
        let mut rows = text
            .lines()
            .filter(|line| line.split('\t').next() == Some(client.name.as_str()));
        let row = rows
            .next()
            .ok_or("native client detached before navigation capture")?;
        if rows.next().is_some() {
            return Err("native client identity is ambiguous".into());
        }
        current_navigation_from_line(row, &client)
    }

    pub async fn sidebar(
        &self,
        manager_socket: &Path,
        executable: &Path,
        target: Option<&str>,
        language: Option<&str>,
        theme: Option<&str>,
    ) -> Result<SidebarOutcome, String> {
        let boot = manager_boot_id(executable, manager_socket).await?;
        self.sidebar_inner(
            manager_socket,
            executable,
            target,
            language,
            theme,
            (boot, false),
        )
        .await
    }

    pub async fn managed_sidebar(
        &self,
        executable: &Path,
        target: Option<&str>,
        language: Option<&str>,
        theme: Option<&str>,
    ) -> Result<SidebarOutcome, String> {
        let client = self.resolve_client().await?;
        let target = self.target_info(target.unwrap_or(&client.pane_id)).await?;
        self.sidebar_inner(
            &self.socket,
            executable,
            Some(&target.pane_id),
            language,
            theme,
            (target.boot, true),
        )
        .await
    }

    async fn sidebar_inner(
        &self,
        manager_socket: &Path,
        executable: &Path,
        target: Option<&str>,
        language: Option<&str>,
        theme: Option<&str>,
        identity: (String, bool),
    ) -> Result<SidebarOutcome, String> {
        validate_optional_label(language, "language")?;
        validate_optional_label(theme, "theme")?;
        let (expected_boot, managed) = identity;
        let client = self.resolve_client().await?;
        let requested = target.unwrap_or(&client.pane_id);
        let initial = self.target_info(requested).await?;
        require_matching_boot(&initial, &expected_boot)?;
        let _lock = self.native_lock(&initial.window_id)?;

        // Resolve again under the per-window lock so two helpers cannot both
        // decide that the window has no sidebar.
        let target = self.target_info(&initial.pane_id).await?;
        require_matching_boot(&target, &expected_boot)?;
        let manager_marker = marker_for_path(manager_socket);
        if let Some((pane_id, generation)) = self
            .find_reusable_sidebar(&target.window_id, &expected_boot, &manager_marker)
            .await?
        {
            return Ok(SidebarOutcome::Reused {
                pane_id,
                pty_generation: generation,
            });
        }
        if target.width < MIN_WINDOW_WIDTH {
            return Err(format!(
                "native sidebar needs a window at least {MIN_WINDOW_WIDTH} columns wide"
            ));
        }
        if target.window_zoomed {
            return Err("native sidebar is unavailable while the window is zoomed".into());
        }
        if target.modal {
            return Err("native sidebar is unavailable while the window has a modal pane".into());
        }
        if target.active_clients > 1 {
            return Err("native sidebar is unavailable in a shared active window".into());
        }
        if target.dead {
            return Err("native sidebar target pane is dead".into());
        }

        let guard = and(
            core_guard(&expected_boot, &target.generation),
            and(
                client_scope_guard(&client.name),
                and(
                    "#{==:0,#{window_zoomed_flag}}".into(),
                    and(
                        "#{==:0,#{pane_dead}}".into(),
                        format!("#{{e|>=:#{{window_width}},{MIN_WINDOW_WIDTH}}}"),
                    ),
                ),
            ),
        );
        let mut command = vec![
            "split-window".to_owned(),
            "-h".to_owned(),
            "-f".to_owned(),
            "-b".to_owned(),
            "-l".to_owned(),
            SIDEBAR_WIDTH.to_owned(),
            "-d".to_owned(),
            "-P".to_owned(),
            "-F".to_owned(),
            "#{pane_id}\t#{masil_pty_generation}".to_owned(),
            "-t".to_owned(),
            target.pane_id.clone(),
            "--".to_owned(),
            path_text(executable, "executable")?.to_owned(),
        ];
        if managed {
            command.push("agent".into());
        }
        command.extend([
            "--socket".to_owned(),
            path_text(manager_socket, "manager socket")?.to_owned(),
            "ui".to_owned(),
            "--compact".to_owned(),
            "--client".to_owned(),
            client.name.clone(),
        ]);
        if !managed {
            command.extend([
                "--core-native".into(),
                path_text(&self.socket, "native socket")?.into(),
            ]);
        }
        if let Some(language) = language {
            command.extend(["--lang".to_owned(), language.to_owned()]);
        }
        if let Some(theme) = theme {
            command.extend(["--theme".to_owned(), theme.to_owned()]);
        }
        let output = self
            .guarded_script(&target.pane_id, &guard, &[command], REJECTED)
            .await?;
        let line = output_line(&output)?;
        if line == REJECTED {
            return Err("native sidebar target changed before creation".into());
        }
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() != 2 || !valid_pane_id(fields[0]) || !valid_generation(fields[1]) {
            if fields.first().is_some_and(|pane| valid_pane_id(pane)) {
                return Err(format!(
                    "native sidebar {} was created but returned no safe PTY identity; it was not removed",
                    fields[0]
                ));
            }
            return Err("native sidebar returned an invalid pane identity".into());
        }
        let pane_id = fields[0].to_owned();
        let generation = fields[1].to_owned();

        let marker_guard = and(
            core_guard(&expected_boot, &generation),
            and(
                client_scope_guard(&client.name),
                format!("#{{==:{},#{{window_id}}}}", target.window_id),
            ),
        );
        let mut marker_commands = vec![
            vec![
                "set-option".into(),
                "-p".into(),
                "-t".into(),
                pane_id.clone(),
                "remain-on-exit".into(),
                "off".into(),
            ],
            set_marker(&pane_id, OPT_OWNED, "1"),
            set_marker(&pane_id, OPT_BOOT, &expected_boot),
            set_marker(&pane_id, OPT_MANAGER, &manager_marker),
            set_marker(&pane_id, OPT_GENERATION, &generation),
            vec!["display-message".into(), "-p".into(), MARKED.into()],
        ];
        if managed {
            marker_commands.insert(
                0,
                set_marker(&pane_id, "@masil-managed-sidebar", &manager_marker),
            );
        }
        let marked = self
            .guarded_script(&pane_id, &marker_guard, &marker_commands, REJECTED)
            .await
            .map_err(|error| {
                format!(
                    "native sidebar {pane_id} could not be marked ({error}); it was not removed"
                )
            })?;
        if output_line(&marked)? != MARKED {
            return Err(format!(
                "native sidebar {pane_id} changed before ownership markers were installed"
            ));
        }
        let owned = self
            .owned_info(&expected_boot, manager_socket, &pane_id)
            .await?;
        if owned.dead {
            self.cleanup_dead_sidebar(
                &expected_boot,
                &manager_marker,
                &pane_id,
                &generation,
                &target.window_id,
                &client.name,
            )
            .await?;
            return Err(format!(
                "native sidebar {pane_id} exited during creation and was removed"
            ));
        }
        Ok(SidebarOutcome::Created {
            pane_id,
            pty_generation: generation,
        })
    }

    pub async fn navigate(
        &self,
        expected_core_boot_id: &str,
        pane_id: &str,
        expected_pty_generation: &str,
        originating_owned_ui_pane: Option<&str>,
        manager_socket: &Path,
    ) -> Result<Navigation, String> {
        self.navigate_inner(
            expected_core_boot_id,
            pane_id,
            expected_pty_generation,
            None,
            originating_owned_ui_pane,
            manager_socket,
            None,
        )
        .await
    }

    pub(crate) async fn navigate_guarded(
        &self,
        expected_core_boot_id: &str,
        pane_id: &str,
        expected_pty_generation: &str,
        originating_owned_ui_pane: Option<&str>,
        manager_socket: &Path,
        guard: &FocusGuard,
    ) -> Result<Navigation, String> {
        self.navigate_inner(
            expected_core_boot_id,
            pane_id,
            expected_pty_generation,
            None,
            originating_owned_ui_pane,
            manager_socket,
            Some(guard),
        )
        .await
    }

    pub(crate) async fn navigate_exact(
        &self,
        target: &ExactNavigationTarget,
        originating_owned_ui_pane: Option<&str>,
        manager_socket: &Path,
    ) -> Result<Navigation, String> {
        target.validate()?;
        self.navigate_inner(
            &target.core_boot_id,
            &target.pane_id,
            &target.pty_generation,
            Some(target),
            originating_owned_ui_pane,
            manager_socket,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn navigate_inner(
        &self,
        expected_core_boot_id: &str,
        pane_id: &str,
        expected_pty_generation: &str,
        exact: Option<&ExactNavigationTarget>,
        originating_owned_ui_pane: Option<&str>,
        manager_socket: &Path,
        guard: Option<&FocusGuard>,
    ) -> Result<Navigation, String> {
        check_focus_guard(guard)?;
        require_boot(expected_core_boot_id)?;
        require_pane(pane_id)?;
        require_generation(expected_pty_generation)?;
        // On a core-path server the core judges other clients' views.
        let core =
            crate::managed::action_path_of(self).await? == crate::managed::ActionPath::CoreLedger;
        check_focus_guard(guard)?;
        if core {
            // View tracking only runs while a coordinator is connected, so the
            // coordinator must be up before the view revision is read. A
            // revision read before it starts could not detect a change made
            // during the start.
            let socket = self.socket.clone();
            check_focus_guard(guard)?;
            tokio::task::spawn_blocking(move || crate::coordinator::ensure(&socket))
                .await
                .map_err(|error| format!("coordinator_unavailable: {error}"))?
                .map_err(focus_error)?;
            check_focus_guard(guard)?;
        }
        let client = self.resolve_client().await?;
        check_focus_guard(guard)?;
        let (target_selector, target) = if let Some(exact) = exact {
            let selector = self.exact_selector(exact).await?;
            check_focus_guard(guard)?;
            let observed = self.exact_target_info(&selector).await?;
            check_focus_guard(guard)?;
            if observed.session_id != exact.session_id
                || observed.target.window_id != exact.window_id
                || observed.window_link_id != exact.window_link_id
                || observed.target.pane_id != exact.pane_id
            {
                return Err("native pane membership is stale".into());
            }
            (selector, observed.target)
        } else {
            let target = self.target_info(pane_id).await?;
            check_focus_guard(guard)?;
            (pane_id.to_owned(), target)
        };
        if target.boot != expected_core_boot_id || target.generation != expected_pty_generation {
            return Err("native pane identity is stale".into());
        }
        if target.dead || target.modal || (!core && target.active_clients > 1) {
            return Err("native pane cannot be focused in the current window state".into());
        }
        if core {
            return self
                .navigate_core(
                    &client,
                    (pane_id, expected_pty_generation),
                    originating_owned_ui_pane,
                    (expected_core_boot_id, manager_socket),
                    exact,
                    guard,
                )
                .await;
        }
        let identity_guard = exact.map_or_else(
            || core_guard(expected_core_boot_id, expected_pty_generation),
            exact_membership_guard,
        );
        let target_guard = and(
            identity_guard,
            and(
                client_scope_guard(&client.name),
                "#{==:0,#{pane_dead}}".into(),
            ),
        );
        let switch = vec![
            "switch-client".into(),
            "-E".into(),
            "-c".into(),
            client.name.clone(),
            "-t".into(),
            target_selector.clone(),
        ];

        let (commands, expected) = if let Some(origin) = originating_owned_ui_pane {
            require_pane(origin)?;
            if origin == pane_id {
                return Err("native sidebar cannot navigate to itself".into());
            }
            let owned = self
                .owned_info(expected_core_boot_id, manager_socket, origin)
                .await?;
            check_focus_guard(guard)?;
            if owned.window_zoomed && !owned.pane_zoomed {
                return Err("refusing to restore a zoom owned by another pane".into());
            }
            if owned.pane_zoomed && exact.is_some() {
                // Unzoom runs after-resize-pane hooks before the queued focus.
                // Only the core action can guard membership across that effect.
                return Err("exact navigation from a zoomed sidebar requires core focus".into());
            }
            if owned.pane_zoomed {
                let origin_guard = and(
                    owned_guard(
                        expected_core_boot_id,
                        &owned.generation,
                        &marker_for_path(manager_socket),
                    ),
                    and(
                        client_scope_guard(&client.name),
                        "#{==:1,#{pane_zoomed_flag}}".into(),
                    ),
                );
                let mut nested = String::new();
                write_if(
                    &mut nested,
                    origin,
                    &origin_guard,
                    &[
                        vec![
                            "resize-pane".into(),
                            "-Z".into(),
                            "-t".into(),
                            origin.into(),
                        ],
                        switch,
                        vec![
                            "display-message".into(),
                            "-p".into(),
                            FOCUSED_RESTORED.into(),
                        ],
                    ],
                    REJECTED,
                );
                (
                    vec![vec!["source-file".into(), "-".into(), nested]],
                    FOCUSED_RESTORED,
                )
            } else {
                (
                    vec![
                        switch,
                        vec!["display-message".into(), "-p".into(), FOCUSED.into()],
                    ],
                    FOCUSED,
                )
            }
        } else {
            (
                vec![
                    switch,
                    vec!["display-message".into(), "-p".into(), FOCUSED.into()],
                ],
                FOCUSED,
            )
        };

        let output = if commands.len() == 1
            && commands[0].first().map(String::as_str) == Some("source-file")
        {
            // The third element is a prebuilt nested command list. Insert it
            // directly so both unzoom and switch remain in the outer guard's
            // synchronous queue.
            let nested = &commands[0][2];
            let mut script = String::new();
            let mut branch = String::new();
            branch.push_str(nested);
            write!(
                script,
                "if-shell -F -t {} {} {{\n{}\n}} {{ display-message -p {}; }}\n",
                tmux_quote(&target_selector),
                tmux_quote(&target_guard),
                branch,
                tmux_quote(REJECTED)
            )
            .unwrap();
            check_focus_guard(guard)?;
            self.source_script(script).await?
        } else {
            check_focus_guard(guard)?;
            self.guarded_script(&target_selector, &target_guard, &commands, REJECTED)
                .await?
        };
        match output_line(&output)? {
            value if value == expected => Ok(Navigation {
                outcome: if value == FOCUSED_RESTORED {
                    NavigationOutcome::FocusedAfterRestoringSidebar
                } else {
                    NavigationOutcome::Focused
                },
                output: None,
            }),
            _ => Err("native focus guard rejected changed state".into()),
        }
    }

    /// Navigation on a core-path server: one coordinator `focus` action
    /// carries the zoom restore and the selection, and the core refuses it
    /// whole when another client's view would change.
    async fn navigate_core(
        &self,
        client: &ClientInfo,
        (pane_id, generation): (&str, &str),
        origin: Option<&str>,
        (expected_boot, manager_socket): (&str, &Path),
        exact: Option<&ExactNavigationTarget>,
        guard: Option<&FocusGuard>,
    ) -> Result<Navigation, String> {
        check_focus_guard(guard)?;
        let mut params = json!({
            "operation": "focus",
            "expected_core_boot_id": expected_boot,
            "client_id": client.id,
            "expected_view_revision": client.view_revision,
            "scope": "client",
            "pane_id": pane_id,
            "pty_generation": generation,
        });
        if let Some(exact) = exact {
            params["session_id"] = json!(&exact.session_id);
            params["window_id"] = json!(&exact.window_id);
            params["window_link_id"] = json!(&exact.window_link_id);
        }
        if client.id.is_empty() || client.view_revision.is_empty() {
            return Err("native client is detached, read-only, or ineligible".into());
        }
        let mut restored = false;
        if let Some(origin) = origin {
            require_pane(origin)?;
            if origin == pane_id {
                return Err("native sidebar cannot navigate to itself".into());
            }
            let owned = self
                .owned_info(expected_boot, manager_socket, origin)
                .await?;
            check_focus_guard(guard)?;
            if owned.window_zoomed && !owned.pane_zoomed {
                return Err("refusing to restore a zoom owned by another pane".into());
            }
            if owned.pane_zoomed {
                params["restore_zoom"] = json!({
                    "window_id": owned.window_id,
                    "pane_id": origin,
                    "pty_generation": owned.generation,
                });
                restored = true;
            }
        }
        let mut answer = self.core_focus_action(params.clone(), guard).await;
        if matches!(&answer, Err(error) if error.starts_with(RECONNECT_VIEW_CHANGED)) {
            check_focus_guard(guard)?;
            let fresh = self.resolve_client().await?;
            check_focus_guard(guard)?;
            if fresh.id.is_empty() || fresh.view_revision.is_empty() {
                return Err("native client is detached, read-only, or ineligible".into());
            }
            refresh_focus_client(&mut params, &fresh);
            answer = self.core_focus_action(params, guard).await;
        }
        let answer = answer.map_err(focus_error)?;
        Ok(Navigation {
            outcome: if restored {
                NavigationOutcome::FocusedAfterRestoringSidebar
            } else {
                NavigationOutcome::Focused
            },
            output: answer["phase"].as_str().map(str::to_owned),
        })
    }

    async fn core_focus_action(
        &self,
        params: Value,
        guard: Option<&FocusGuard>,
    ) -> Result<Value, String> {
        check_focus_guard(guard)?;
        let socket = self.socket.clone();
        let guard = guard.cloned();
        tokio::task::spawn_blocking(move || {
            crate::coordinator::action_after_ensure_checked(&socket, params, || {
                check_focus_guard(guard.as_ref())
            })
        })
        .await
        .map_err(|error| format!("coordinator_unavailable: {error}"))?
    }

    pub async fn toggle_zoom(
        &self,
        expected_core_boot_id: &str,
        owned_pane: &str,
        manager_socket: &Path,
    ) -> Result<ZoomOutcome, String> {
        require_boot(expected_core_boot_id)?;
        require_pane(owned_pane)?;
        let client = self.resolve_client().await?;
        let owned = self
            .owned_info(expected_core_boot_id, manager_socket, owned_pane)
            .await?;
        if owned.dead || owned.modal || owned.active_clients > 1 {
            return Err("native sidebar cannot change zoom in the current window state".into());
        }
        if owned.window_zoomed && !owned.pane_zoomed {
            return Err("refusing to restore a zoom owned by another pane".into());
        }
        let (state_guard, marker, outcome) = if owned.pane_zoomed {
            (
                and(
                    "#{==:1,#{window_zoomed_flag}}".into(),
                    "#{==:1,#{pane_zoomed_flag}}".into(),
                ),
                "masil-native-restored",
                ZoomOutcome::Restored,
            )
        } else {
            (
                and(
                    "#{==:0,#{window_zoomed_flag}}".into(),
                    "#{==:0,#{pane_zoomed_flag}}".into(),
                ),
                "masil-native-expanded",
                ZoomOutcome::Expanded,
            )
        };
        let guard = and(
            owned_guard(
                expected_core_boot_id,
                &owned.generation,
                &marker_for_path(manager_socket),
            ),
            and(client_scope_guard(&client.name), state_guard),
        );
        let commands = vec![
            vec![
                "resize-pane".into(),
                "-Z".into(),
                "-t".into(),
                owned_pane.into(),
            ],
            vec!["display-message".into(), "-p".into(), marker.into()],
        ];
        let output = self
            .guarded_script(owned_pane, &guard, &commands, REJECTED)
            .await?;
        if output_line(&output)? == marker {
            Ok(outcome)
        } else {
            Err("native zoom guard rejected changed state".into())
        }
    }

    pub async fn copy_to_buffer(
        &self,
        expected_core_boot_id: &str,
        value: &str,
    ) -> Result<(), String> {
        require_boot(expected_core_boot_id)?;
        if value.is_empty() || value.len() > MAX_COPY || value.contains('\0') {
            return Err("tmux buffer value must contain 1 to 65536 bytes".into());
        }
        let client = self.resolve_client().await?;
        let pane = self.target_info(&client.pane_id).await?;
        require_matching_boot(&pane, expected_core_boot_id)?;
        if pane.dead || pane.modal || pane.active_clients > 1 {
            return Err("tmux buffer is unavailable in the current window state".into());
        }
        let temporary = self.private_temp(value.as_bytes())?;
        let guard = and(
            core_guard(expected_core_boot_id, &pane.generation),
            and(
                client_scope_guard(&client.name),
                "#{==:0,#{pane_dead}}".into(),
            ),
        );
        let commands = vec![
            vec![
                "load-buffer".into(),
                "-b".into(),
                "masil-agent-id".into(),
                path_text(&temporary.path, "temporary buffer")?.into(),
            ],
            vec!["display-message".into(), "-p".into(), COPIED.into()],
        ];
        let output = self
            .guarded_script(&pane.pane_id, &guard, &commands, REJECTED)
            .await?;
        if output_line(&output)? == COPIED {
            Ok(())
        } else {
            Err("tmux buffer guard rejected changed state".into())
        }
    }

    async fn cleanup_dead_sidebar(
        &self,
        expected_boot: &str,
        manager_marker: &str,
        pane_id: &str,
        generation: &str,
        window_id: &str,
        client: &str,
    ) -> Result<(), String> {
        let guard = and(
            owned_guard(expected_boot, generation, manager_marker),
            and(
                client_scope_guard(client),
                and(
                    format!("#{{==:{window_id},#{{window_id}}}}"),
                    "#{==:1,#{pane_dead}}".into(),
                ),
            ),
        );
        let cleaned = "masil-native-dead-cleaned";
        let commands = vec![
            vec!["display-message".into(), "-p".into(), cleaned.into()],
            vec!["kill-pane".into(), "-t".into(), pane_id.into()],
        ];
        let output = self
            .guarded_script(pane_id, &guard, &commands, REJECTED)
            .await?;
        if output_line(&output)? == cleaned {
            Ok(())
        } else {
            Err(format!(
                "dead native sidebar {pane_id} changed before guarded cleanup"
            ))
        }
    }

    async fn resolve_client(&self) -> Result<ClientInfo, String> {
        // display-message -c selects the destination for a message, not the
        // format context when -p is used. list-clients evaluates each row in
        // that client's own context, including its view revision.
        let output = self
            .tmux(
                [
                    OsString::from("list-clients"),
                    OsString::from("-F"),
                    OsString::from(CLIENT_FORMAT),
                ],
                None,
            )
            .await?;
        client_from_listing(utf8_stdout(&output)?, self.client.as_deref())
    }

    /// The terminal profile (`masil_client_profile`) of the client a
    /// per-client agent view belongs to: the `--client` one, or else the one
    /// attached client that is neither read-only nor in control mode. Any
    /// other count of such clients is `client_ambiguous`.
    pub(crate) async fn client_profile(&self) -> Result<String, String> {
        const FORMAT: &str =
            "#{client_name}\t#{client_readonly}\t#{client_control_mode}\t#{masil_client_profile}";
        let fields = |line: &str| -> Result<[String; 4], String> {
            let fields: Vec<_> = line.split('\t').map(str::to_owned).collect();
            fields
                .try_into()
                .map_err(|_| "native client list contains an unsafe client name".to_owned())
        };
        if let Some(name) = self.client.as_deref() {
            require_client_name(name)?;
            let output = self
                .tmux(
                    [
                        OsString::from("display-message"),
                        OsString::from("-p"),
                        OsString::from("-c"),
                        OsString::from(name),
                        OsString::from("-F"),
                        OsString::from(FORMAT),
                    ],
                    None,
                )
                .await
                .map_err(|error| format!("invalid_target: client {name}: {error}"))?;
            let [found, readonly, control, profile] = fields(output_line(&output)?)?;
            if found != name {
                return Err(format!("invalid_target: no attached client {name}"));
            }
            if readonly != "0" || control != "0" {
                return Err(format!(
                    "invalid_target: client {name} is read-only or in control mode"
                ));
            }
            return Ok(profile);
        }
        let output = self
            .tmux(
                [
                    OsString::from("list-clients"),
                    OsString::from("-F"),
                    OsString::from(FORMAT),
                ],
                None,
            )
            .await?;
        let mut eligible = Vec::new();
        for line in utf8_stdout(&output)?.lines() {
            let [name, readonly, control, profile] = fields(line)?;
            if readonly == "0" && control == "0" {
                require_client_name(&name)?;
                eligible.push(profile);
            }
        }
        match eligible.len() {
            1 => Ok(eligible.pop().unwrap()),
            0 => Err("client_ambiguous: no attached client; pass --client NAME".into()),
            _ => Err("client_ambiguous: several clients are attached; pass --client NAME".into()),
        }
    }

    async fn target_info(&self, target: &str) -> Result<TargetInfo, String> {
        if target.is_empty() || target.contains(['\0', '\r', '\n']) {
            return Err("invalid native pane target".into());
        }
        let output = self
            .tmux(
                [
                    OsString::from("display-message"),
                    OsString::from("-p"),
                    OsString::from("-t"),
                    OsString::from(target),
                    OsString::from("-F"),
                    OsString::from(TARGET_FORMAT),
                ],
                None,
            )
            .await?;
        parse_target(output_line(&output)?)
    }

    async fn exact_selector(&self, target: &ExactNavigationTarget) -> Result<String, String> {
        let output = self
            .tmux(
                [
                    OsString::from("list-windows"),
                    OsString::from("-t"),
                    OsString::from(&target.session_id),
                    OsString::from("-F"),
                    OsString::from(WINDOW_MEMBERSHIP_FORMAT),
                ],
                None,
            )
            .await?;
        exact_selector_from_listing(target, utf8_stdout(&output)?)
    }

    async fn exact_target_info(&self, selector: &str) -> Result<ExactTargetInfo, String> {
        let output = self
            .tmux(
                [
                    OsString::from("display-message"),
                    OsString::from("-p"),
                    OsString::from("-t"),
                    OsString::from(selector),
                    OsString::from("-F"),
                    OsString::from(EXACT_TARGET_FORMAT),
                ],
                None,
            )
            .await?;
        parse_exact_target(output_line(&output)?)
    }

    async fn owned_info(
        &self,
        expected_boot: &str,
        manager_socket: &Path,
        pane_id: &str,
    ) -> Result<OwnedInfo, String> {
        require_boot(expected_boot)?;
        require_pane(pane_id)?;
        let output = self
            .tmux(
                [
                    OsString::from("display-message"),
                    OsString::from("-p"),
                    OsString::from("-t"),
                    OsString::from(pane_id),
                    OsString::from("-F"),
                    OsString::from(OWNED_FORMAT),
                ],
                None,
            )
            .await?;
        parse_owned(
            output_line(&output)?,
            expected_boot,
            &marker_for_path(manager_socket),
        )
    }

    async fn find_reusable_sidebar(
        &self,
        window_id: &str,
        expected_boot: &str,
        manager_marker: &str,
    ) -> Result<Option<(String, String)>, String> {
        require_window(window_id)?;
        let filter = and(
            format!("#{{==:1,#{{{OPT_OWNED}}}}}"),
            and(
                format!("#{{==:{expected_boot},#{{{OPT_BOOT}}}}}"),
                format!("#{{==:{manager_marker},#{{{OPT_MANAGER}}}}}"),
            ),
        );
        let format = format!(
            "#{{pane_id}}\t#{{masil_pty_generation}}\t#{{{OPT_GENERATION}}}\t#{{pane_dead}}"
        );
        let output = self
            .tmux(
                [
                    OsString::from("list-panes"),
                    OsString::from("-t"),
                    OsString::from(window_id),
                    OsString::from("-f"),
                    OsString::from(filter),
                    OsString::from("-F"),
                    OsString::from(format),
                ],
                None,
            )
            .await?;
        let text = utf8_stdout(&output)?;
        let mut matches = Vec::new();
        for line in text.lines() {
            let fields: Vec<_> = line.split('\t').collect();
            if fields.len() != 4
                || !valid_pane_id(fields[0])
                || !valid_generation(fields[1])
                || !valid_generation(fields[2])
                || !matches!(fields[3], "0" | "1")
            {
                return Err("native sidebar marker output is invalid".into());
            }
            if fields[1] == fields[2] && fields[3] == "0" {
                matches.push((fields[0].to_owned(), fields[1].to_owned()));
            }
        }
        match matches.len() {
            0 => Ok(None),
            1 => Ok(matches.pop()),
            _ => Err("multiple live native sidebars claim this manager".into()),
        }
    }

    pub(crate) async fn guarded_script(
        &self,
        target: &str,
        guard: &str,
        commands: &[Vec<String>],
        rejected: &str,
    ) -> Result<ProcessOutput, String> {
        let mut script = String::new();
        write_if(&mut script, target, guard, commands, rejected);
        self.source_script(script).await
    }

    /// One tmux command group: a failed command suppresses all later commands.
    pub(crate) async fn guarded_group(
        &self,
        target: &str,
        guard: &str,
        commands: &[Vec<String>],
        rejected: &str,
    ) -> Result<ProcessOutput, String> {
        let mut script = String::new();
        writeln!(
            script,
            "if-shell -F -t {} {} {{",
            tmux_quote(target),
            tmux_quote(guard)
        )
        .unwrap();
        for command in commands {
            write_command(&mut script, command);
            script.pop(); // All commands must share one source-file line/group.
            script.push_str("; ");
        }
        writeln!(
            script,
            "\n}} {{ display-message -p {}; }}",
            tmux_quote(rejected)
        )
        .unwrap();
        self.source_script(script).await
    }

    pub(crate) async fn guarded_groups(
        &self,
        groups: &[GuardedGroup],
    ) -> Result<ProcessOutput, String> {
        let mut script = String::new();
        for (target, guard, commands, rejected) in groups {
            write_group(&mut script, target, guard, commands, rejected);
        }
        self.source_script(script).await
    }

    async fn source_script(&self, script: String) -> Result<ProcessOutput, String> {
        if script.len() > MAX_SCRIPT {
            return Err("native tmux command exceeds script limit".into());
        }
        self.tmux(
            [OsString::from("source-file"), OsString::from("-")],
            Some(script.into_bytes()),
        )
        .await
    }

    pub(crate) async fn tmux<I>(
        &self,
        args: I,
        input: Option<Vec<u8>>,
    ) -> Result<ProcessOutput, String>
    where
        I: IntoIterator<Item = OsString>,
    {
        self.tmux_limited(args, input, MAX_OUTPUT).await
    }

    /// `tmux` reading at most `limit` bytes of standard output.
    pub(crate) async fn tmux_limited<I>(
        &self,
        args: I,
        input: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<ProcessOutput, String>
    where
        I: IntoIterator<Item = OsString>,
    {
        let executable = native_executable()?;
        // -u: without a UTF-8 locale the client would print tabs and other
        // control characters as '_', breaking tab-separated formats, and
        // replace non-ASCII text. Interactive attaches are not made here.
        let mut all = vec![
            OsString::from("-u"),
            OsString::from("-S"),
            self.socket.as_os_str().to_owned(),
        ];
        all.extend(args);
        run_process_limited(executable.as_os_str(), all, input, limit).await
    }

    /// Runs a native command like `tmux` does, and when it fails also returns
    /// what it printed on stdout. A command list can print a result and then
    /// fail in a later step, such as a user's hook after `split-window -P`.
    pub(crate) async fn tmux_keeping_stdout<I>(
        &self,
        args: I,
    ) -> Result<ProcessOutput, (String, Vec<u8>)>
    where
        I: IntoIterator<Item = OsString>,
    {
        let executable = native_executable().map_err(|error| (error, Vec::new()))?;
        let mut all = vec![
            OsString::from("-u"),
            OsString::from("-S"),
            self.socket.as_os_str().to_owned(),
        ];
        all.extend(args);
        let mut child = Command::new(executable.as_os_str())
            .args(all)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| (format!("starting native command: {error}"), Vec::new()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ("native command has no stdout".to_owned(), Vec::new()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ("native command has no stderr".to_owned(), Vec::new()))?;
        let joined = timeout(COMMAND_DEADLINE, async move {
            tokio::join!(
                read_limited(stdout, MAX_OUTPUT),
                read_limited(stderr, MAX_OUTPUT),
                child.wait()
            )
        })
        .await
        .map_err(|_| ("native command timed out".to_owned(), Vec::new()))?;
        let stdout = joined.0.map_err(|error| (error, Vec::new()))?;
        let stderr = joined.1.map_err(|error| (error, Vec::new()))?;
        let status = joined.2.map_err(|error| {
            (
                format!("waiting for native command: {error}"),
                stdout.clone(),
            )
        })?;
        if !status.success() || !stderr.is_empty() {
            let message = String::from_utf8_lossy(&stderr);
            let error = if message.trim().is_empty() {
                format!("native command exited with {status}")
            } else {
                format!("native command failed: {}", message.trim())
            };
            return Err((error, stdout));
        }
        Ok(ProcessOutput { stdout, stderr })
    }

    fn native_lock(&self, window_id: &str) -> Result<NativeLock, String> {
        require_window(window_id)?;
        let directory = private_parent(&self.socket)?;
        let path = directory.join(format!(
            ".masil-sidebar-{}.lock",
            window_id.trim_start_matches('@')
        ));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|error| format!("native sidebar lock: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("native sidebar lock: {error}"))?;
        if !metadata.file_type().is_file()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o077 != 0
        {
            return Err("native sidebar lock is not a private owner file".into());
        }
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("another native sidebar operation is in progress".into());
        }
        Ok(NativeLock { _file: file })
    }

    fn private_temp(&self, value: &[u8]) -> Result<TempFile, String> {
        let directory = private_parent(&self.socket)?;
        for _ in 0..32 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(".masil-buffer-{}-{sequence}", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
                .open(&path)
            {
                Ok(mut file) => {
                    file.write_all(value)
                        .and_then(|()| file.sync_all())
                        .map_err(|error| format!("temporary tmux buffer: {error}"))?;
                    return Ok(TempFile { path });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("temporary tmux buffer: {error}")),
            }
        }
        Err("could not allocate a private tmux buffer file".into())
    }
}

use std::os::fd::AsRawFd;

async fn manager_boot_id(executable: &Path, socket: &Path) -> Result<String, String> {
    let output = run_process(
        executable.as_os_str(),
        [
            OsString::from("--socket"),
            socket.as_os_str().to_owned(),
            OsString::from("status"),
        ],
        None,
    )
    .await?;
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "manager status is not valid JSON".to_string())?;
    if value.get("v").and_then(Value::as_u64) != Some(1)
        || value.get("kind").and_then(Value::as_str) != Some("status")
        || value.get("status").and_then(Value::as_str) != Some("running")
        || value.pointer("/core/freshness").and_then(Value::as_str) != Some("fresh")
    {
        return Err("manager does not have fresh native core identity".into());
    }
    let boot = value
        .pointer("/core/core_boot_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "manager status has no native core boot ID".to_string())?;
    require_boot(boot)?;
    Ok(boot.to_owned())
}

pub(crate) async fn run_process<I>(
    program: &OsStr,
    args: I,
    input: Option<Vec<u8>>,
) -> Result<ProcessOutput, String>
where
    I: IntoIterator<Item = OsString>,
{
    run_process_limited(program, args, input, MAX_OUTPUT).await
}

/// `run_process` reading at most `limit` bytes of standard output.
async fn run_process_limited<I>(
    program: &OsStr,
    args: I,
    input: Option<Vec<u8>>,
    limit: usize,
) -> Result<ProcessOutput, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("starting native command: {error}"))?;
    let stdout = child.stdout.take().ok_or("native command has no stdout")?;
    let stderr = child.stderr.take().ok_or("native command has no stderr")?;
    let mut stdin = child.stdin.take();
    let joined = timeout(COMMAND_DEADLINE, async move {
        tokio::join!(
            read_limited(stdout, limit),
            read_limited(stderr, MAX_OUTPUT),
            async move {
                if let Some(bytes) = input {
                    let pipe = stdin.as_mut().ok_or("native command has no stdin")?;
                    pipe.write_all(&bytes)
                        .await
                        .map_err(|error| format!("writing native command: {error}"))?;
                    pipe.shutdown()
                        .await
                        .map_err(|error| format!("closing native command input: {error}"))?;
                }
                Ok::<(), String>(())
            },
            child.wait()
        )
    })
    .await
    .map_err(|_| "native command timed out".to_string())?;
    let stdout = joined.0?;
    let stderr = joined.1?;
    joined.2?;
    let status = joined
        .3
        .map_err(|error| format!("waiting for native command: {error}"))?;
    if !status.success() || !stderr.is_empty() {
        let message = String::from_utf8_lossy(&stderr);
        return Err(if message.trim().is_empty() {
            format!("native command exited with {status}")
        } else {
            format!("native command failed: {}", message.trim())
        });
    }
    Ok(ProcessOutput { stdout, stderr })
}

async fn read_limited<R>(reader: R, limit: usize) -> Result<Vec<u8>, String>
where
    R: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    reader
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| format!("reading native command: {error}"))?;
    if bytes.len() > limit {
        return Err("native command output exceeds limit".into());
    }
    Ok(bytes)
}

pub(crate) fn native_executable() -> Result<PathBuf, String> {
    let current =
        std::env::current_exe().map_err(|error| format!("locating native executable: {error}"))?;
    let directory = current
        .parent()
        .ok_or_else(|| "current executable has no parent directory".to_string())?;
    Ok(directory.join("masil"))
}

fn private_parent(socket: &Path) -> Result<PathBuf, String> {
    let directory = socket
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| "native socket must have a private parent directory".to_string())?;
    let metadata =
        std::fs::metadata(directory).map_err(|error| format!("native socket parent: {error}"))?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("native socket parent must be a private owner directory".into());
    }
    Ok(directory.to_owned())
}

pub(crate) fn guarded_group_script_bytes(group: &GuardedGroup) -> usize {
    let mut script = String::new();
    write_group(&mut script, &group.0, &group.1, &group.2, &group.3);
    script.len()
}

fn write_if(
    script: &mut String,
    target: &str,
    guard: &str,
    commands: &[Vec<String>],
    rejected: &str,
) {
    writeln!(
        script,
        "if-shell -F -t {} {} {{",
        tmux_quote(target),
        tmux_quote(guard)
    )
    .unwrap();
    for command in commands {
        write_command(script, command);
    }
    writeln!(
        script,
        "}} {{ display-message -p {}; }}",
        tmux_quote(rejected)
    )
    .unwrap();
}

fn write_group(
    script: &mut String,
    target: &str,
    guard: &str,
    commands: &[Vec<String>],
    rejected: &str,
) {
    writeln!(
        script,
        "if-shell -F -t {} {} {{",
        tmux_quote(target),
        tmux_quote(guard)
    )
    .unwrap();
    for command in commands {
        write_command(script, command);
        script.pop();
        script.push_str("; ");
    }
    writeln!(
        script,
        "\n}} {{ display-message -p {}; }}",
        tmux_quote(rejected)
    )
    .unwrap();
}

fn write_command(script: &mut String, command: &[String]) {
    for (index, argument) in command.iter().enumerate() {
        if index != 0 {
            script.push(' ');
        }
        script.push_str(&tmux_quote(argument));
    }
    script.push('\n');
}

/// A reconnect invalidates only the core's client-view baseline. The pane's
/// boot identity remains the caller's original navigation target and is
/// deliberately left unchanged for the coordinator to recheck.
fn refresh_focus_client(params: &mut Value, client: &ClientInfo) {
    params["client_id"] = json!(client.id);
    params["expected_view_revision"] = json!(client.view_revision);
}

/// The native wording for a core focus rejection, so callers read the same
/// text on either path. Errors that are not core rejections pass through.
fn focus_error(error: String) -> String {
    let code = error
        .split_once(':')
        .map_or(error.as_str(), |(code, _)| code);
    match code {
        "shared_focus_conflict" => {
            "native pane cannot be focused in the current window state".into()
        }
        "identity_mismatch" => "native pane identity is stale".into(),
        "client_absent" | "client_readonly" => {
            "native client is detached, read-only, or ineligible".into()
        }
        "view_changed" | "zoom_changed" | "pane_dead" | "window_unlinked" | "unknown" => {
            "native focus guard rejected changed state".into()
        }
        _ => error,
    }
}

pub(crate) fn tmux_quote(value: &str) -> String {
    let mut quoted = String::from("'");
    for character in value.chars() {
        match character {
            '\'' => quoted.push_str("'\\''"),
            '\n' => quoted.push_str("'\\012'"),
            _ => quoted.push(character),
        }
    }
    quoted.push('\'');
    quoted
}

fn and(left: String, right: String) -> String {
    format!("#{{&&:{left},{right}}}")
}

fn exact_membership_guard(target: &ExactNavigationTarget) -> String {
    and(
        core_guard(&target.core_boot_id, &target.pty_generation),
        and(
            format!("#{{==:{},#{{pane_id}}}}", target.pane_id),
            and(
                format!("#{{==:{},#{{session_id}}}}", target.session_id),
                and(
                    format!("#{{==:{},#{{window_id}}}}", target.window_id),
                    format!(
                        "#{{==:{},#{{masil_workspace_link_id}}}}",
                        target.window_link_id
                    ),
                ),
            ),
        ),
    )
}

fn core_guard(boot: &str, generation: &str) -> String {
    and(
        format!("#{{==:{boot},#{{masil_core_boot_id}}}}"),
        and(
            format!("#{{==:{generation},#{{masil_pty_generation}}}}"),
            and(
                "#{<=:#{window_active_clients},1}".into(),
                "#{==:,#{window_modal_pane}}".into(),
            ),
        ),
    )
}

fn client_guard(client: &str) -> String {
    let eligible = and(
        format!("#{{==:{client},#{{client_name}}}}"),
        and(
            "#{==:0,#{client_readonly}}".into(),
            and(
                "#{==:0,#{client_control_mode}}".into(),
                "#{!=:,#{client_session}}".into(),
            ),
        ),
    );
    format!("#{{==:x,#{{L:#{{?{eligible},x,}}}}}}")
}

fn client_scope_guard(client: &str) -> String {
    and(
        client_guard(client),
        and(
            format!(
                "#{{||:#{{==:0,#{{window_active_clients}}}},#{{==:{client},#{{window_active_clients_list}}}}}}"
            ),
            // switch-client also changes the target session's current window.
            // A hidden target window can have zero viewers while the session
            // still has other clients that would be moved by that operation.
            format!(
                "#{{||:#{{==:0,#{{session_attached}}}},#{{==:{client},#{{session_attached_list}}}}}}"
            ),
        ),
    )
}

fn owned_guard(boot: &str, generation: &str, manager_marker: &str) -> String {
    and(
        core_guard(boot, generation),
        and(
            format!("#{{==:1,#{{{OPT_OWNED}}}}}"),
            and(
                format!("#{{==:{boot},#{{{OPT_BOOT}}}}}"),
                and(
                    format!("#{{==:{manager_marker},#{{{OPT_MANAGER}}}}}"),
                    format!("#{{==:{generation},#{{{OPT_GENERATION}}}}}"),
                ),
            ),
        ),
    )
}

fn set_marker(pane_id: &str, option: &str, value: &str) -> Vec<String> {
    vec![
        "set-option".into(),
        "-p".into(),
        "-t".into(),
        pane_id.into(),
        option.into(),
        value.into(),
    ]
}

fn parse_target(line: &str) -> Result<TargetInfo, String> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() != 10
        || !valid_boot_id(fields[0])
        || !valid_generation(fields[1])
        || !valid_pane_id(fields[2])
        || !valid_window_id(fields[3])
        || !matches!(fields[5], "0" | "1")
        || !matches!(fields[6], "0" | "1")
        || !(fields[7].is_empty() || valid_pane_id(fields[7]))
        || !matches!(fields[9], "0" | "1")
    {
        return Err("native target identity is invalid".into());
    }
    let width = fields[4]
        .parse::<u32>()
        .map_err(|_| "native target width is invalid")?;
    let active_clients = fields[8]
        .parse::<u32>()
        .map_err(|_| "native active client count is invalid")?;
    Ok(TargetInfo {
        boot: fields[0].into(),
        generation: fields[1].into(),
        pane_id: fields[2].into(),
        window_id: fields[3].into(),
        width,
        window_zoomed: fields[5] == "1",
        modal: !fields[7].is_empty(),
        active_clients,
        dead: fields[9] == "1",
    })
}

fn parse_exact_target(line: &str) -> Result<ExactTargetInfo, String> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() != 12 || !valid_session_id(fields[10]) || !valid_window_link_id(fields[11]) {
        return Err("native exact target identity is invalid".into());
    }
    let target = parse_target(&fields[..10].join("\t"))?;
    Ok(ExactTargetInfo {
        target,
        session_id: fields[10].into(),
        window_link_id: fields[11].into(),
    })
}

fn exact_selector_from_listing(
    target: &ExactNavigationTarget,
    listing: &str,
) -> Result<String, String> {
    let mut matched = None;
    for line in listing.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() != 4
            || !valid_session_id(fields[0])
            || !valid_window_id(fields[1])
            || !valid_window_link_id(fields[2])
            || !valid_window_index(fields[3])
        {
            return Err("native window membership listing is invalid".into());
        }
        if fields[0] == target.session_id
            && fields[1] == target.window_id
            && fields[2] == target.window_link_id
        {
            if matched.replace(fields[3]).is_some() {
                return Err("native window membership is ambiguous".into());
            }
        }
    }
    let index = matched.ok_or("native window membership is stale")?;
    Ok(format!("{}:{index}.{}", target.session_id, target.pane_id))
}

fn parse_owned(line: &str, boot: &str, manager_marker: &str) -> Result<OwnedInfo, String> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() != 13
        || fields[0] != boot
        || !valid_generation(fields[1])
        || !valid_pane_id(fields[2])
        || !valid_window_id(fields[3])
        || !matches!(fields[4], "0" | "1")
        || !matches!(fields[5], "0" | "1")
        || !(fields[6].is_empty() || valid_pane_id(fields[6]))
        || !matches!(fields[8], "0" | "1")
        || fields[9] != "1"
        || fields[10] != boot
        || fields[11] != manager_marker
        || fields[12] != fields[1]
    {
        return Err("pane is not the live sidebar owned by this manager".into());
    }
    let active_clients = fields[7]
        .parse::<u32>()
        .map_err(|_| "native active client count is invalid")?;
    Ok(OwnedInfo {
        window_id: fields[3].into(),
        generation: fields[1].into(),
        window_zoomed: fields[4] == "1",
        pane_zoomed: fields[5] == "1",
        modal: !fields[6].is_empty(),
        active_clients,
        dead: fields[8] == "1",
    })
}

fn client_from_listing(text: &str, requested: Option<&str>) -> Result<ClientInfo, String> {
    if let Some(name) = requested {
        require_client_name(name)?;
    }
    let mut eligible = Vec::new();
    for line in text.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() != 7 {
            return Err("native client list contains an unsafe client name".into());
        }
        if requested.is_some_and(|name| fields[0] != name) {
            continue;
        }
        if fields[1] == "0" && fields[2] == "0" {
            require_client_name(fields[0])?;
            eligible.push(fields);
        }
    }
    if eligible.len() != 1 {
        return Err(if requested.is_some() {
            "native client is detached, read-only, or ineligible"
        } else {
            "native action needs one explicit eligible client"
        }
        .into());
    }
    let fields = eligible.pop().unwrap();
    if !valid_pane_id(fields[3]) || !valid_window_id(fields[4]) {
        return Err("native client is detached, read-only, or ineligible".into());
    }
    Ok(ClientInfo {
        name: fields[0].to_owned(),
        pane_id: fields[3].to_owned(),
        window_id: fields[4].to_owned(),
        id: fields[5].to_owned(),
        view_revision: fields[6].to_owned(),
    })
}

fn current_navigation_from_line(
    line: &str,
    client: &ClientInfo,
) -> Result<ExactNavigationTarget, String> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() != 12 || fields[1] != "0" || fields[2] != "0" || fields[11] != "0" {
        return Err("native client current navigation identity is invalid".into());
    }
    if fields[0] != client.name
        || fields[3] != client.id
        || fields[4] != client.view_revision
        || fields[7] != client.pane_id
        || fields[9] != client.window_id
    {
        return Err("native client view changed before navigation capture".into());
    }
    let target = ExactNavigationTarget {
        core_boot_id: fields[5].into(),
        pty_generation: fields[6].into(),
        pane_id: fields[7].into(),
        session_id: fields[8].into(),
        window_id: fields[9].into(),
        window_link_id: fields[10].into(),
    };
    target.validate()?;
    Ok(target)
}

fn output_line(output: &ProcessOutput) -> Result<&str, String> {
    let text = utf8_stdout(output)?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    if line.is_empty() || line.contains(['\n', '\r', '\0']) {
        return Err("native command returned an invalid response".into());
    }
    Ok(line)
}

fn utf8_stdout(output: &ProcessOutput) -> Result<&str, String> {
    if !output.stderr.is_empty() {
        return Err("native command wrote unexpected stderr".into());
    }
    std::str::from_utf8(&output.stdout)
        .map_err(|_| "native command returned non-UTF-8 output".into())
}

fn require_matching_boot(target: &TargetInfo, expected: &str) -> Result<(), String> {
    require_boot(expected)?;
    if target.boot == expected {
        Ok(())
    } else {
        Err("manager and native core boot identities do not match".into())
    }
}

fn require_boot(value: &str) -> Result<(), String> {
    if valid_boot_id(value) {
        Ok(())
    } else {
        Err("invalid native core boot ID".into())
    }
}

fn require_generation(value: &str) -> Result<(), String> {
    if valid_generation(value) {
        Ok(())
    } else {
        Err("invalid PTY generation".into())
    }
}

fn require_pane(value: &str) -> Result<(), String> {
    if valid_pane_id(value) {
        Ok(())
    } else {
        Err("invalid pane ID".into())
    }
}

fn require_window(value: &str) -> Result<(), String> {
    if valid_window_id(value) {
        Ok(())
    } else {
        Err("invalid window ID".into())
    }
}

pub(crate) fn require_client_name(value: &str) -> Result<(), String> {
    if !value.is_empty()
        && value.len() <= 1024
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'/' | b':')
        })
    {
        Ok(())
    } else {
        Err("native client name contains unsupported characters".into())
    }
}

fn valid_boot_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

fn valid_generation(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 20
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
}

fn valid_pane_id(value: &str) -> bool {
    valid_prefixed_decimal(value, '%')
}

fn valid_window_id(value: &str) -> bool {
    valid_prefixed_decimal(value, '@')
}

fn valid_session_id(value: &str) -> bool {
    valid_prefixed_decimal(value, '$')
}

fn valid_window_link_id(value: &str) -> bool {
    value
        .strip_prefix('l')
        .filter(|number| {
            !number.is_empty()
                && number.len() <= 20
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|number| number.parse::<u64>().ok())
        .is_some_and(|number| number != 0)
}

fn valid_window_index(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 10
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u32>().is_ok()
}

fn valid_prefixed_decimal(value: &str, prefix: char) -> bool {
    let Some(number) = value.strip_prefix(prefix) else {
        return false;
    };
    !number.is_empty()
        && number.len() <= 10
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && number.parse::<u32>().is_ok()
}

fn validate_optional_label(value: Option<&str>, field: &str) -> Result<(), String> {
    if value.is_none_or(|value| {
        !value.is_empty()
            && value.len() <= 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }) {
        Ok(())
    } else {
        Err(format!("invalid {field}"))
    }
}

fn marker_for_path(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
    let mut marker = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(marker, "{byte:02x}").unwrap();
    }
    marker
}

fn path_text<'a>(path: &'a Path, field: &str) -> Result<&'a str, String> {
    path.to_str()
        .filter(|value| !value.contains('\0'))
        .ok_or_else(|| format!("{field} path is not valid UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_listing_reads_past_the_command_output_limit() {
        let output = vec![b'x'; MAX_OUTPUT + 1];
        let error = read_limited(&output[..], MAX_OUTPUT).await.unwrap_err();
        assert!(error.contains("exceeds limit"), "{error}");
        assert_eq!(
            read_limited(&output[..], MAX_LISTING_OUTPUT)
                .await
                .unwrap()
                .len(),
            MAX_OUTPUT + 1
        );
    }

    #[test]
    fn focus_guard_binds_one_atomic_generation() {
        let generation = Arc::new(AtomicU64::new(7));
        let guard = FocusGuard::new(generation.clone(), 7);
        assert!(guard.check().is_ok());
        generation.store(8, Ordering::Release);
        assert_eq!(guard.check().unwrap_err(), "navigation_cancelled");
        assert_eq!(guard.clone().check().unwrap_err(), "navigation_cancelled");
    }

    #[tokio::test]
    async fn stale_focus_guard_refuses_navigation_before_validation_or_io() {
        let generation = Arc::new(AtomicU64::new(2));
        let guard = FocusGuard::new(generation, 1);
        let context = Context {
            socket: PathBuf::from("/definitely/not/a/native/socket"),
            client: None,
        };
        let error = context
            .navigate_guarded(
                "invalid-boot",
                "not-a-pane",
                "bad",
                None,
                Path::new("/bad"),
                &guard,
            )
            .await
            .unwrap_err();
        assert_eq!(error, "navigation_cancelled");
    }

    #[tokio::test]
    async fn a_generation_change_during_preflight_prevents_the_dispatch_boundary() {
        let generation = Arc::new(AtomicU64::new(11));
        let guard = FocusGuard::new(generation.clone(), 11);
        let effects = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        guard.check().unwrap();
        tokio::task::yield_now().await;
        generation.store(12, Ordering::Release);
        if guard.check().is_ok() {
            effects.fetch_add(1, Ordering::Relaxed);
        }

        assert_eq!(effects.load(Ordering::Relaxed), 0);
        assert_eq!(guard.check().unwrap_err(), "navigation_cancelled");
    }

    #[test]
    fn named_client_uses_its_own_view_and_never_falls_back_to_another_client() {
        let rows = "/dev/ttys001\t0\t0\t%1\t@1\tclient-one\t7\n/dev/ttys002\t0\t0\t%2\t@2\tclient-two\t9\n";
        let first = client_from_listing(rows, Some("/dev/ttys001")).unwrap();
        assert_eq!(
            (
                first.pane_id.as_str(),
                first.id.as_str(),
                first.view_revision.as_str()
            ),
            ("%1", "client-one", "7")
        );
        let second = client_from_listing(rows, Some("/dev/ttys002")).unwrap();
        assert_eq!(
            (second.pane_id.as_str(), second.id.as_str()),
            ("%2", "client-two")
        );
        assert!(client_from_listing(rows, None).is_err());
        assert!(client_from_listing(rows, Some("/dev/ttys003")).is_err());
        let readonly = rows.replacen("\t0\t0", "\t1\t0", 1);
        assert!(client_from_listing(&readonly, Some("/dev/ttys001")).is_err());
        assert_eq!(
            client_from_listing(&readonly, None).unwrap().name,
            "/dev/ttys002"
        );
    }

    const BOOT: &str = "01234567-89ab-4def-8123-456789abcdef";

    #[test]
    fn focus_reconnect_refreshes_only_the_client_view_identity() {
        let mut params = json!({
            "expected_core_boot_id": BOOT,
            "client_id": "old:1",
            "expected_view_revision": "4",
            "session_id": "$2",
            "window_id": "@8",
            "window_link_id": "l13",
        });
        let fresh = ClientInfo {
            name: "/dev/ttys001".into(),
            pane_id: "%7".into(),
            window_id: "@8".into(),
            id: "new:1".into(),
            view_revision: "1".into(),
        };

        refresh_focus_client(&mut params, &fresh);

        assert_eq!(params["expected_core_boot_id"], BOOT);
        assert_eq!(params["client_id"], "new:1");
        assert_eq!(params["expected_view_revision"], "1");
        assert_eq!(params["session_id"], "$2");
        assert_eq!(params["window_id"], "@8");
        assert_eq!(params["window_link_id"], "l13");
    }

    #[test]
    fn core_focus_rejections_read_like_the_native_guard() {
        let conflict =
            "shared_focus_conflict: the selection would change 1 other client(s): boot:4";
        assert_eq!(
            focus_error(conflict.into()),
            "native pane cannot be focused in the current window state"
        );
        for rejected in [
            "view_changed: focus was rejected before any change",
            "zoom_changed: focus was rejected before any change",
            "pane_dead: focus was rejected before any change",
        ] {
            assert_eq!(
                focus_error(rejected.into()),
                "native focus guard rejected changed state"
            );
        }
        assert_eq!(
            focus_error("identity_mismatch: focus target changed before delivery".into()),
            "native pane identity is stale"
        );
        assert_eq!(
            focus_error("client_readonly: focus was rejected before any change".into()),
            "native client is detached, read-only, or ineligible"
        );
        // Not a core rejection: the caller sees the coordinator's own text.
        let unavailable = "bridge_unavailable: coordinator action request was not sent";
        assert_eq!(focus_error(unavailable.into()), unavailable);
    }

    #[test]
    fn tmux_quoting_preserves_parser_boundaries() {
        assert_eq!(tmux_quote(""), "''");
        assert_eq!(tmux_quote("a b;#{x}$HOME"), "'a b;#{x}$HOME'");
        assert_eq!(tmux_quote("a'b"), "'a'\\''b'");
        assert_eq!(tmux_quote("a\nb"), "'a'\\012'b'");
    }

    #[test]
    fn core_guard_is_nested_and_checks_all_boundary_evidence() {
        let guard = core_guard(BOOT, "42");
        assert_eq!(guard.matches("#{&&:").count(), 3);
        assert!(guard.contains("#{==:01234567-89ab-4def-8123-456789abcdef,#{masil_core_boot_id}}"));
        assert!(guard.contains("#{==:42,#{masil_pty_generation}}"));
        assert!(guard.contains("#{<=:#{window_active_clients},1}"));
        assert!(guard.contains("#{==:,#{window_modal_pane}}"));
    }

    fn exact_target() -> ExactNavigationTarget {
        ExactNavigationTarget {
            core_boot_id: BOOT.into(),
            pane_id: "%7".into(),
            pty_generation: "42".into(),
            session_id: "$3".into(),
            window_id: "@8".into(),
            window_link_id: "l13".into(),
        }
    }

    #[test]
    fn exact_selector_uses_current_index_and_rejects_relinked_membership() {
        let target = exact_target();
        let listing = "$3\t@2\tl9\t1\n$3\t@8\tl13\t27\n";
        assert_eq!(
            exact_selector_from_listing(&target, listing).unwrap(),
            "$3:27.%7"
        );
        let moved = "$3\t@8\tl13\t4\n";
        assert_eq!(
            exact_selector_from_listing(&target, moved).unwrap(),
            "$3:4.%7"
        );
        assert!(exact_selector_from_listing(&target, "$3\t@8\tl14\t27\n").is_err());
    }

    #[test]
    fn exact_target_and_native_guard_bind_every_membership_id() {
        let target = exact_target();
        target.validate().unwrap();
        let parsed =
            parse_exact_target(&format!("{BOOT}\t42\t%7\t@8\t120\t0\t0\t\t1\t0\t$3\tl13")).unwrap();
        assert_eq!(parsed.target.pane_id, "%7");
        assert_eq!(parsed.target.window_id, "@8");
        assert_eq!(parsed.session_id, "$3");
        assert_eq!(parsed.window_link_id, "l13");

        let guard = exact_membership_guard(&target);
        for field in [BOOT, "42", "%7", "$3", "@8", "l13"] {
            assert!(guard.contains(field), "{field}");
        }
        assert!(guard.contains("#{masil_workspace_link_id}"));
        // Pane-only navigation retains the original native guard exactly.
        assert_eq!(
            core_guard(BOOT, "42"),
            and(
                format!("#{{==:{BOOT},#{{masil_core_boot_id}}}}"),
                and(
                    "#{==:42,#{masil_pty_generation}}".into(),
                    and(
                        "#{<=:#{window_active_clients},1}".into(),
                        "#{==:,#{window_modal_pane}}".into(),
                    ),
                ),
            )
        );
    }

    #[test]
    fn exact_target_rejects_membership_overflow_and_zero_link() {
        for (field, value) in [
            ("session", "$4294967296"),
            ("window", "@4294967296"),
            ("link", "l0"),
            ("link", "l18446744073709551616"),
        ] {
            let mut target = exact_target();
            match field {
                "session" => target.session_id = value.into(),
                "window" => target.window_id = value.into(),
                "link" => target.window_link_id = value.into(),
                _ => unreachable!(),
            }
            assert!(target.validate().is_err(), "{field}: {value}");
        }
    }

    #[test]
    fn current_navigation_capture_preserves_the_clients_exact_membership() {
        let client = client_from_listing(
            "/dev/ttys001\t0\t0\t%7\t@8\tclient-one\t12\n",
            Some("/dev/ttys001"),
        )
        .unwrap();
        let line = format!("/dev/ttys001\t0\t0\tclient-one\t12\t{BOOT}\t42\t%7\t$3\t@8\tl13\t0");

        assert_eq!(
            current_navigation_from_line(&line, &client).unwrap(),
            exact_target()
        );
    }

    #[test]
    fn current_navigation_capture_rejects_a_changed_client_view() {
        let client = client_from_listing(
            "/dev/ttys001\t0\t0\t%7\t@8\tclient-one\t12\n",
            Some("/dev/ttys001"),
        )
        .unwrap();
        let valid = format!("/dev/ttys001\t0\t0\tclient-one\t12\t{BOOT}\t42\t%7\t$3\t@8\tl13\t0");
        for (from, to) in [
            ("/dev/ttys001", "/dev/ttys002"),
            ("client-one", "client-two"),
            ("\t12\t", "\t13\t"),
            ("\t%7\t", "\t%9\t"),
            ("\t@8\t", "\t@9\t"),
        ] {
            let changed = valid.replacen(from, to, 1);
            assert_eq!(
                current_navigation_from_line(&changed, &client).unwrap_err(),
                "native client view changed before navigation capture"
            );
        }
    }

    #[test]
    fn current_navigation_capture_validates_boot_link_and_client_eligibility() {
        let client = client_from_listing(
            "/dev/ttys001\t0\t0\t%7\t@8\tclient-one\t12\n",
            Some("/dev/ttys001"),
        )
        .unwrap();
        let valid = format!("/dev/ttys001\t0\t0\tclient-one\t12\t{BOOT}\t42\t%7\t$3\t@8\tl13\t0");
        for invalid in [
            valid.replace(BOOT, "missing-boot"),
            valid.replace("\tl13\t", "\tl0\t"),
            valid.replacen("\t0\t0\t", "\t1\t0\t", 1),
            valid.strip_suffix('0').unwrap().to_owned() + "1",
        ] {
            assert!(current_navigation_from_line(&invalid, &client).is_err());
        }
    }

    #[test]
    fn client_guard_rechecks_readonly_state_in_the_command_queue() {
        let guard = client_scope_guard("/dev/ttys001");
        assert!(guard.contains("#{L:"));
        assert!(guard.contains("#{==:/dev/ttys001,#{client_name}}"));
        assert!(guard.contains("#{==:0,#{client_readonly}}"));
        assert!(guard.contains("#{==:0,#{client_control_mode}}"));
        assert!(guard.contains("#{!=:,#{client_session}}"));
        assert!(guard.contains("#{==:/dev/ttys001,#{window_active_clients_list}}"));
    }

    #[test]
    fn owned_guard_binds_manager_and_captured_generation() {
        let guard = owned_guard(BOOT, "7", "2f746d702f6d616e61676572");
        assert!(guard.contains("#{==:1,#{@masil-sidebar-owned}}"));
        assert!(guard.contains(&format!("#{{==:{BOOT},#{{@masil-sidebar-core-boot}}}}")));
        assert!(guard.contains("#{==:2f746d702f6d616e61676572,#{@masil-sidebar-manager}}"));
        assert!(guard.contains("#{==:7,#{@masil-sidebar-pty-generation}}"));
    }

    #[test]
    fn target_parser_rejects_empty_bridge_identity_and_bad_counts() {
        assert!(parse_target("\t1\t%1\t@1\t120\t0\t0\t\t1\t0").is_err());
        assert!(parse_target(&format!("{BOOT}\t1\t%1\t@1\t120\t0\t0\t\tmany\t0")).is_err());
        let target = parse_target(&format!("{BOOT}\t1\t%1\t@1\t120\t0\t0\t\t1\t0")).unwrap();
        assert_eq!(target.pane_id, "%1");
        assert_eq!(target.active_clients, 1);
    }

    #[test]
    fn owned_parser_rejects_respawned_or_other_manager_panes() {
        let manager = marker_for_path(Path::new("/tmp/private/manager.sock"));
        let valid = format!("{BOOT}\t9\t%3\t@2\t0\t0\t\t1\t0\t1\t{BOOT}\t{manager}\t9");
        assert!(parse_owned(&valid, BOOT, &manager).is_ok());
        let respawned = format!("{BOOT}\t10\t%3\t@2\t0\t0\t\t1\t0\t1\t{BOOT}\t{manager}\t9");
        assert!(parse_owned(&respawned, BOOT, &manager).is_err());
        assert!(parse_owned(&valid, BOOT, "00").is_err());
    }

    #[test]
    fn generated_guarded_script_quotes_every_argument() {
        let mut script = String::new();
        write_if(
            &mut script,
            "%1",
            &core_guard(BOOT, "2"),
            &[vec![
                "split-window".into(),
                "--".into(),
                "/tmp/a b/masil-agent".into(),
                "label'; display-message hacked".into(),
            ]],
            REJECTED,
        );
        assert!(script.contains("'/tmp/a b/masil-agent'"));
        assert!(script.contains("'label'\\''; display-message hacked'"));
        assert_eq!(script.matches("display-message").count(), 2);
    }

    #[test]
    fn guarded_group_size_uses_encoded_bytes_at_script_boundary() {
        let group = (
            "%1".into(),
            core_guard(BOOT, "2"),
            vec![vec![
                "set-option".into(),
                "-p".into(),
                "-t".into(),
                "%1".into(),
                "@test".into(),
                "x".repeat(MAX_SCRIPT / 2),
            ]],
            REJECTED.into(),
        );
        let single = guarded_group_script_bytes(&group);
        let mut encoded = String::new();
        write_group(&mut encoded, &group.0, &group.1, &group.2, &group.3);
        write_group(&mut encoded, &group.0, &group.1, &group.2, &group.3);

        assert_eq!(single * 2, encoded.len());
        assert!(single <= MAX_SCRIPT);
        assert!(encoded.len() > MAX_SCRIPT);
    }

    #[test]
    fn manager_marker_uses_path_bytes_without_raw_separators() {
        assert_eq!(
            marker_for_path(Path::new("/tmp/m.sock")),
            "2f746d702f6d2e736f636b"
        );
    }
}
