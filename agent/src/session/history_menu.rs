//! Read-only native tmux preview for one saved workspace snapshot.

use super::report_menu::{action, base_args, disabled, display, literal_label, separator};
use super::{Server, client_target, history, local_time, menu_geometry, plural, run_self};
use serde::Deserialize;

const BORDER_ROWS: usize = 2;
const SUMMARY_ROWS: usize = 3;
const SEPARATOR_ROWS: usize = 2;
const ACTION_ROWS: usize = 3;
const PAGING_ROWS: usize = 3;
const MAX_PAGE_ROWS: usize = 12;
const BORDER_COLUMNS: usize = 4;
const HOTKEY_COLUMNS: usize = 4;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Preview {
    snapshot: String,
    digest: String,
    source: String,
    created_at_ms: u64,
    kind: String,
    counts: Counts,
    native_resumes: usize,
    ordinary_commands: usize,
    sessions: Vec<Session>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Counts {
    sessions: usize,
    panes: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Session {
    name: String,
    action: String,
    windows: Vec<Window>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Window {
    index: i64,
    name: String,
    panes: Vec<Pane>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct Pane {
    cwd: String,
    cwd_exists: bool,
    command_allowed: bool,
    #[serde(default)]
    will_run: bool,
    command: Option<Vec<String>>,
    resume: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Page {
    start: usize,
    end: usize,
    newer: bool,
    older: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PageError {
    TooShort,
    OutOfRange,
}

fn text(korean: bool, en: &'static str, ko: &'static str) -> &'static str {
    if korean { ko } else { en }
}

fn read_preview(
    server: &Server,
    socket: &str,
    name: &str,
    digest: &str,
) -> Result<Preview, String> {
    serde_json::from_value(history::preview(server, socket, name, Some(digest))?)
        .map_err(|error| format!("invalid snapshot preview: {error}"))
}

fn page_for(total: usize, height: usize, page: usize) -> Result<Page, PageError> {
    let compact = height < 14;
    let fixed = SUMMARY_ROWS + if compact { 0 } else { SEPARATOR_ROWS } + ACTION_ROWS;
    let displayed = total.max(1);
    let without_paging = height.saturating_sub(BORDER_ROWS + fixed);
    if displayed <= without_paging.min(MAX_PAGE_ROWS) {
        if page != 0 {
            return Err(PageError::OutOfRange);
        }
        return Ok(Page {
            start: 0,
            end: total,
            newer: false,
            older: false,
        });
    }
    let page_size = height
        .saturating_sub(BORDER_ROWS + fixed + if compact { 2 } else { PAGING_ROWS })
        .min(MAX_PAGE_ROWS);
    if page_size == 0 {
        return Err(PageError::TooShort);
    }
    let pages = total.div_ceil(page_size);
    if page >= pages {
        return Err(PageError::OutOfRange);
    }
    let start = page * page_size;
    let end = (start + page_size).min(total);
    Ok(Page {
        start,
        end,
        newer: page > 0,
        older: end < total,
    })
}

fn source_label(source: &str, korean: bool) -> &'static str {
    match (source, korean) {
        ("current", false) => "this server",
        ("current", true) => "현재 서버",
        ("foreign", false) => "another server",
        ("foreign", true) => "다른 서버",
        ("legacy", false) => "legacy (unknown)",
        ("legacy", true) => "미확인/이전 형식",
        (_, false) => "unknown source",
        (_, true) => "출처 알 수 없음",
    }
}

fn kind_label(kind: &str, korean: bool) -> &'static str {
    match (kind, korean) {
        ("auto", false) => "automatic",
        ("auto", true) => "자동",
        ("manual", false) => "manual",
        ("manual", true) => "수동",
        (_, false) => "saved",
        (_, true) => "저장됨",
    }
}

fn summary_rows(preview: &Preview, korean: bool) -> [String; SUMMARY_ROWS] {
    if korean {
        [
            format!("출처: {}", source_label(&preview.source, true)),
            format!(
                "세션 {} · pane {}",
                preview.counts.sessions, preview.counts.panes
            ),
            format!(
                "일반 {} · 재개 {}",
                preview.ordinary_commands, preview.native_resumes
            ),
        ]
    } else {
        [
            format!("Source: {}", source_label(&preview.source, false)),
            format!(
                "{} · {}",
                plural(preview.counts.sessions, "session"),
                plural(preview.counts.panes, "pane")
            ),
            format!(
                "Commands {} / resumes {}",
                preview.ordinary_commands, preview.native_resumes
            ),
        ]
    }
}

fn session_action(action: &str, korean: bool) -> &'static str {
    match (action, korean) {
        ("create", false) => "will create",
        ("create", true) => "새로 만듦",
        ("skip_open", false) => "already open; skip",
        ("skip_open", true) => "이미 열림; 건너뜀",
        ("skip_in_use", false) => "open and attached; skip",
        ("skip_in_use", true) => "열려 있고 사용 중; 건너뜀",
        (_, false) => "unknown action",
        (_, true) => "작업 알 수 없음",
    }
}

fn program(argv: &Option<Vec<String>>) -> &str {
    argv.as_ref()
        .and_then(|arguments| arguments.first())
        .map(String::as_str)
        .unwrap_or("")
}

fn pane_plan(pane: &Pane, session_action: &str, korean: bool) -> String {
    let behavior = if matches!(session_action, "skip_open" | "skip_in_use") {
        text(
            korean,
            "not restored because the session is open",
            "세션이 열려 있어 복원하지 않음",
        )
        .to_owned()
    } else if session_action != "create" {
        text(
            korean,
            "restore action is unknown",
            "복원 작업을 알 수 없음",
        )
        .to_owned()
    } else if (pane.resume.is_some() || pane.command.is_some()) && !pane.will_run {
        text(
            korean,
            "program already planned in another pane; skip",
            "다른 pane에서 이미 실행 예정; 건너뜀",
        )
        .to_owned()
    } else if pane.resume.is_some() {
        let program = program(&pane.resume);
        if korean {
            format!("네이티브 재개 예정: {program}")
        } else {
            format!("native resume planned: {program}")
        }
    } else if pane.command.is_some() && pane.command_allowed {
        let program = program(&pane.command);
        if korean {
            format!("일반 명령 예정: {program}")
        } else {
            format!("ordinary command planned: {program}")
        }
    } else if pane.command.is_some() {
        text(korean, "command not allowed", "허용되지 않은 명령").to_owned()
    } else {
        text(korean, "shell only", "셸만 복원").to_owned()
    };
    let directory = if pane.cwd_exists {
        pane.cwd.clone()
    } else if korean {
        format!("원래 경로 없음: {} · 대체 경로 사용", pane.cwd)
    } else {
        format!("original directory missing: {} · uses fallback", pane.cwd)
    };
    format!("    {behavior} · {directory}")
}

fn plan_rows(preview: &Preview, korean: bool) -> Vec<String> {
    let mut rows = Vec::new();
    for session in &preview.sessions {
        rows.push(if korean {
            format!(
                "세션 {} · {}",
                session.name,
                session_action(&session.action, true)
            )
        } else {
            format!(
                "Session {} · {}",
                session.name,
                session_action(&session.action, false)
            )
        });
        for window in &session.windows {
            rows.push(if korean {
                format!("  창 {}: {}", window.index, window.name)
            } else {
                format!("  Window {}: {}", window.index, window.name)
            });
            rows.extend(
                window
                    .panes
                    .iter()
                    .map(|pane| pane_plan(pane, &session.action, korean)),
            );
        }
    }
    rows
}

fn safe_label(value: &str, width: usize) -> Result<String, String> {
    literal_label(value, width).ok_or_else(|| "snapshot preview menu is too narrow".to_owned())
}

pub(super) fn menu(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    name: &str,
    digest: &str,
    requested_page: usize,
) -> Result<(), String> {
    // Re-read with the selected digest on every page. A replacement snapshot
    // is an error, never an implicit selection of the new file.
    let preview = read_preview(server, socket, name, digest)?;
    if preview.snapshot != name || preview.digest != digest {
        return Err("snapshot preview identity changed".into());
    }
    let target = client_target(server, client).map_err(|_| {
        text(
            korean,
            "Could not find the requesting terminal",
            "요청한 터미널을 찾지 못했습니다",
        )
        .to_owned()
    })?;
    let geometry = menu_geometry(server, client, &target).map_err(|_| {
        text(
            korean,
            "Could not read the terminal size",
            "터미널 크기를 확인하지 못했습니다",
        )
        .to_owned()
    })?;
    let title_text = format!(
        "{} · {} {}",
        text(korean, "Preview", "미리보기"),
        local_time(preview.created_at_ms),
        kind_label(&preview.kind, korean)
    );
    // These minimum dimensions keep every provenance/count field visible;
    // only the per-pane details paginate or truncate.
    if geometry.width < 40 || geometry.height < 11 {
        return Err(text(
            korean,
            "Preview needs at least 40 columns and 11 rows",
            "미리보기에는 최소 40열과 11행이 필요합니다",
        )
        .to_owned());
    }
    let compact = geometry.height < 14;

    let rows = plan_rows(&preview, korean);
    let page = page_for(rows.len(), geometry.height, requested_page).map_err(|error| {
        match error {
            PageError::TooShort => text(
                korean,
                "Terminal is too short for the restore preview",
                "복원 미리보기를 열기에는 터미널 높이가 부족합니다",
            ),
            PageError::OutOfRange => text(
                korean,
                "Restore preview page is no longer available",
                "복원 미리보기 페이지가 더 이상 없습니다",
            ),
        }
        .to_owned()
    })?;
    let title = safe_label(&title_text, geometry.width.saturating_sub(BORDER_COLUMNS))?;
    let mut args = base_args(client, &target, title);
    let detail_width = geometry.width.saturating_sub(BORDER_COLUMNS + 1);
    for row in summary_rows(&preview, korean) {
        disabled(&mut args, safe_label(&row, detail_width)?);
    }
    if !compact {
        separator(&mut args);
    }
    for row in &rows[page.start..page.end] {
        disabled(&mut args, safe_label(row, detail_width)?);
    }
    if rows.is_empty() {
        disabled(
            &mut args,
            safe_label(
                text(korean, "Nothing is planned", "복원할 항목이 없습니다"),
                detail_width,
            )?,
        );
    }
    if page.newer || page.older {
        if !compact {
            separator(&mut args);
        }
        let action_width = geometry
            .width
            .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
        if page.newer {
            let page_number = requested_page.to_string();
            action(
                &mut args,
                safe_label(text(korean, "‹ Previous", "‹ 이전"), action_width)?,
                "",
                run_self(
                    socket,
                    client,
                    &["preview-menu", name, digest, &page_number],
                )?,
            );
        }
        if page.older {
            let page_number = (requested_page + 2).to_string();
            action(
                &mut args,
                safe_label(text(korean, "Next ›", "다음 ›"), action_width)?,
                "",
                run_self(
                    socket,
                    client,
                    &["preview-menu", name, digest, &page_number],
                )?,
            );
        }
    }
    if !compact {
        separator(&mut args);
    }
    let action_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
    action(
        &mut args,
        safe_label(
            text(korean, "Restore this snapshot", "이 저장본 복원"),
            action_width,
        )?,
        "r",
        run_self(socket, client, &["restore-reviewed", name, digest])?,
    );
    action(
        &mut args,
        safe_label(
            text(korean, "Back to snapshots", "저장본으로 돌아가기"),
            action_width,
        )?,
        "b",
        run_self(socket, client, &["menu"])?,
    );
    action(
        &mut args,
        safe_label(text(korean, "Cancel", "취소"), action_width)?,
        "q",
        String::new(),
    );
    display(server, &args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    fn preview(source: &str) -> Preview {
        Preview {
            snapshot: "20261127-manual".into(),
            digest: "a".repeat(64),
            source: source.into(),
            created_at_ms: 0,
            kind: "manual".into(),
            counts: Counts {
                sessions: 1,
                panes: 2,
            },
            native_resumes: 1,
            ordinary_commands: 1,
            sessions: vec![Session {
                name: "work #1".into(),
                action: "create".into(),
                windows: vec![Window {
                    index: 2,
                    name: "editor".into(),
                    panes: vec![
                        Pane {
                            cwd: "/missing/project".into(),
                            cwd_exists: false,
                            command_allowed: false,
                            will_run: true,
                            command: None,
                            resume: Some(vec!["codex".into(), "resume".into(), "secret".into()]),
                        },
                        Pane {
                            cwd: "/tmp/project".into(),
                            cwd_exists: true,
                            command_allowed: true,
                            will_run: true,
                            command: Some(vec!["nvim".into(), "private.txt".into()]),
                            resume: None,
                        },
                    ],
                }],
            }],
        }
    }

    #[test]
    fn pages_are_bounded_and_cover_every_row() {
        assert_eq!(
            page_for(3, 14, 0),
            Ok(Page {
                start: 0,
                end: 3,
                newer: false,
                older: false,
            })
        );
        assert_eq!(
            page_for(9, 14, 0),
            Ok(Page {
                start: 0,
                end: 1,
                newer: false,
                older: true,
            })
        );
        assert_eq!(
            page_for(9, 14, 8),
            Ok(Page {
                start: 8,
                end: 9,
                newer: true,
                older: false,
            })
        );
        assert_eq!(page_for(9, 14, 9), Err(PageError::OutOfRange));
        assert_eq!(page_for(4, 13, 0).unwrap().end, 4);
        assert_eq!(page_for(9, 8, 0), Err(PageError::TooShort));
        for index in 0..9 {
            let page = page_for(9, 11, index).unwrap();
            assert_eq!((page.start, page.end), (index, index + 1));
        }
    }

    #[test]
    fn provenance_and_counts_are_explicit_in_both_languages() {
        let foreign = summary_rows(&preview("foreign"), false);
        assert!(foreign[0].contains("another server"));
        assert!(foreign[2].contains("Commands 1"));
        assert!(foreign[2].contains("resumes 1"));
        let legacy = summary_rows(&preview("legacy"), true);
        assert!(legacy[0].contains("미확인/이전 형식"));
        assert!(legacy[2].contains("일반 1"));
        assert!(legacy[2].contains("재개 1"));
        for source in ["current", "foreign", "legacy"] {
            let mut largest = preview(source);
            largest.counts.sessions = 256;
            largest.counts.panes = 4096;
            largest.ordinary_commands = 4096;
            largest.native_resumes = 4096;
            for korean in [false, true] {
                let rows = summary_rows(&largest, korean);
                for row in &rows {
                    assert!(
                        row.len() <= 35 && UnicodeWidthStr::width(row.as_str()) <= 35,
                        "{row}"
                    );
                    assert_eq!(literal_label(row, 35).as_deref(), Some(row.as_str()));
                }
                assert_eq!(rows[2].matches("4096").count(), 2);
            }
        }
    }

    #[test]
    fn planned_rows_show_fallback_and_only_program_names() {
        let rows = plan_rows(&preview("current"), false);
        assert!(rows[0].contains("Session work #1 · will create"));
        assert!(rows[1].contains("Window 2: editor"));
        assert!(rows[2].contains("native resume planned: codex"));
        assert!(rows[2].contains("original directory missing"));
        assert!(!rows[2].contains("secret"));
        assert!(rows[3].contains("ordinary command planned: nvim"));
        assert!(!rows[3].contains("private.txt"));
        let safe = literal_label(&rows[0], 80).unwrap();
        assert!(safe.contains("##1"));
        assert_eq!(literal_label("line\n#2", 20).as_deref(), Some("line ##2"));
    }

    #[test]
    fn open_sessions_do_not_claim_their_panes_will_run() {
        let mut data = preview("current");
        data.sessions[0].action = "skip_in_use".into();
        let rows = plan_rows(&data, true);
        assert!(rows[0].contains("사용 중; 건너뜀"));
        assert!(rows[2].contains("복원하지 않음"));
        assert!(!rows[2].contains("재개 예정"));
    }

    #[test]
    fn disabled_summary_follows_the_option_terminator_and_cancel_has_no_command() {
        let mut args = base_args("/dev/tty", "$1:.%2", "Preview".into());
        disabled(&mut args, "Summary".into());
        action(&mut args, "Cancel".into(), "q", String::new());
        let terminator = args.iter().position(|value| value == "--").unwrap();
        let summary = args.iter().position(|value| value == "-Summary").unwrap();
        assert!(terminator < summary);
        assert_eq!(&args[args.len() - 3..], ["Cancel", "q", ""]);
    }
}
