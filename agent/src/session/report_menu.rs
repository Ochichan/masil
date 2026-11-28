//! Native tmux menus for the agent restore report.

use super::{Server, client_target, masil, menu_geometry, report, run_self};
use serde::Deserialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const BORDER_ROWS: usize = 2;
const LIST_BASE_ROWS: usize = 3; // Back, refresh and a separator.
const PAGING_ROWS: usize = 3; // A separator and both directions.
const MAX_PAGE_ITEMS: usize = 9;
const BORDER_COLUMNS: usize = 4;
const HOTKEY_COLUMNS: usize = 4;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct RestoreReport {
    boot: String,
    targets: Vec<RestoreTarget>,
    layout_pending: bool,
    #[serde(default)]
    layout: Option<LayoutState>,
}

/// This boot's unfinished layout restore.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct LayoutState {
    stage: String,
    digest: String,
    boot: String,
    can_resume: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct RestoreTarget {
    digest: String,
    index: usize,
    boot: String,
    name: String,
    provider: String,
    cwd: String,
    status: String,
    reason: String,
    #[serde(default)]
    message: Option<String>,
    can_retry: bool,
    can_open: bool,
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

fn read_report(server: &Server, socket: &str) -> Result<RestoreReport, String> {
    serde_json::from_value(report::read(server, socket)?)
        .map_err(|error| format!("invalid agent restore report: {error}"))
}

fn page_for(
    total: usize,
    height: usize,
    page: usize,
    extra_rows: usize,
) -> Result<Page, PageError> {
    let base = LIST_BASE_ROWS + extra_rows;
    let displayed = total.max(1); // The empty-state label also needs a row.
    let without_paging = height.saturating_sub(BORDER_ROWS + base);
    if displayed <= without_paging.min(MAX_PAGE_ITEMS) {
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
        .saturating_sub(BORDER_ROWS + base + PAGING_ROWS)
        .min(MAX_PAGE_ITEMS);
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

fn text(korean: bool, en: &'static str, ko: &'static str) -> &'static str {
    if korean { ko } else { en }
}

fn status_label(status: &str, korean: bool) -> &'static str {
    match (status, korean) {
        ("ready", false) => "conversation found",
        ("ready", true) => "대화 확인",
        ("unconfirmed", false) => "not confirmed",
        ("unconfirmed", true) => "확인되지 않음",
        ("failed", false) => "not started",
        ("failed", true) => "실행되지 않음",
        ("held", false) => "held by settings",
        ("held", true) => "설정으로 보류",
        ("stale", false) => "stale",
        ("stale", true) => "오래된 항목",
        ("missing", false) => "snapshot unavailable",
        ("missing", true) => "저장본 없음",
        (_, false) => "unknown",
        (_, true) => "알 수 없음",
    }
}

/// Makes user/report text literal in a tmux format and bounds both the byte
/// count checked by menu parsing and the displayed cell width.
pub(super) fn literal_label(value: &str, width: usize) -> Option<String> {
    if width == 0 {
        return None;
    }
    let cleaned = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    let encode = |character: char| {
        if character == '#' {
            "##".to_owned()
        } else {
            character.to_string()
        }
    };
    let encoded = cleaned.chars().map(encode).collect::<String>();
    if encoded.len() <= width && UnicodeWidthStr::width(cleaned.as_str()) <= width {
        return Some(encoded);
    }

    let suffix = "…";
    if suffix.len() > width || UnicodeWidthStr::width(suffix) > width {
        return None;
    }
    let mut output = String::new();
    let mut cells = 0;
    for character in cleaned.chars() {
        let encoded = encode(character);
        let next_bytes = output.len() + encoded.len() + suffix.len();
        let next_cells = cells + UnicodeWidthChar::width(character).unwrap_or(0) + 1;
        if next_bytes > width || next_cells > width {
            break;
        }
        output.push_str(&encoded);
        cells = next_cells - 1;
    }
    output.push_str(suffix);
    Some(output)
}

fn target_label(target: &RestoreTarget, korean: bool, width: usize) -> Option<String> {
    let name = if target.name.is_empty() {
        if korean { "이름 없음" } else { "unnamed" }
    } else {
        &target.name
    };
    let full = format!(
        "{} · {} · {}",
        status_label(&target.status, korean),
        name,
        target.provider
    );
    literal_label(&full, width)
}

fn detail_label(target: &RestoreTarget, field: &str, korean: bool, width: usize) -> Option<String> {
    let (en, ko, value) = match field {
        "name" => ("Agent", "에이전트", target.name.clone()),
        "status" => (
            "Status",
            "상태",
            status_label(&target.status, korean).to_owned(),
        ),
        "provider" => ("Provider", "제공자", target.provider.clone()),
        "cwd" => ("Directory", "경로", target.cwd.clone()),
        "reason" => ("Reason", "이유", reason_label(&target.reason, korean)),
        "message" => (
            "Last error",
            "마지막 오류",
            target.message.clone().unwrap_or_default(),
        ),
        _ => return None,
    };
    literal_label(&format!("{}: {}", text(korean, en, ko), value), width)
}

fn reason_label(reason: &str, korean: bool) -> String {
    let known = match reason {
        "native_conversation_observed" => {
            Some(("native conversation observed", "네이티브 대화 확인"))
        }
        "native_conversation_unconfirmed" => Some((
            "native conversation not confirmed",
            "네이티브 대화 확인 안 됨",
        )),
        "provider_not_running" => Some(("provider is not running", "제공자가 실행 중이 아님")),
        "restore_policy_disabled" => Some((
            "agent restore is disabled in Workspace settings",
            "작업 공간 설정에서 에이전트 복원이 꺼짐",
        )),
        "agent_excluded" => Some((
            "agent name is excluded in Workspace settings",
            "작업 공간 설정에서 에이전트 이름을 제외함",
        )),
        "project_excluded" => Some((
            "project is excluded in Workspace settings",
            "작업 공간 설정에서 프로젝트를 제외함",
        )),
        "missing_working_directory" => Some(("working directory is missing", "작업 경로가 없음")),
        "restore_target_changed" => Some(("restore target changed", "복원 대상이 변경됨")),
        "launch_outcome_unknown" => Some(("launch outcome is unknown", "실행 결과를 알 수 없음")),
        "not_started" => Some(("agent was not started", "에이전트가 시작되지 않음")),
        "launched_run_not_observed" => Some((
            "launched run was not observed",
            "시작한 실행을 확인하지 못함",
        )),
        "previous_server_boot" => Some((
            "entry belongs to a previous server start",
            "이전 서버 시작의 항목임",
        )),
        "snapshot_changed" => Some(("saved snapshot changed", "저장본이 변경됨")),
        "snapshot_unavailable" => {
            Some(("saved snapshot is unavailable", "저장본을 사용할 수 없음"))
        }
        "invalid_recovery_identity" => Some((
            "recovery identity is invalid",
            "복원 식별 정보가 올바르지 않음",
        )),
        "layout_window_changed" => Some((
            "its window changed before the layout was finished",
            "레이아웃을 마치기 전에 창이 바뀜",
        )),
        "layout_session_changed" => Some((
            "its session changed before the layout was finished",
            "레이아웃을 마치기 전에 세션이 바뀜",
        )),
        "layout_window_index_in_use" => Some((
            "another window took its window number",
            "다른 창이 창 번호를 차지함",
        )),
        _ => None,
    };
    known
        .map(|(en, ko)| text(korean, en, ko).to_owned())
        .unwrap_or_else(|| reason.replace(['\n', '\r', '\t'], " "))
}

fn find_target<'a>(
    report: &'a RestoreReport,
    digest: &str,
    index: usize,
    boot: &str,
) -> Option<&'a RestoreTarget> {
    (report.boot == boot).then_some(())?;
    report
        .targets
        .iter()
        .find(|target| target.digest == digest && target.index == index && target.boot == boot)
}

fn can_retry(target: &RestoreTarget) -> bool {
    target.can_retry && target.status != "unknown"
}

pub(super) fn base_args(client: &str, target: &str, title: String) -> Vec<String> {
    [
        "display-menu",
        "-M",
        "-c",
        client,
        "-t",
        target,
        "-x",
        "#{e|+:#{window_offset_x},#{e|/:#{e|-:#{masil_viewport_width},#{popup_width}},2}}",
        "-y",
        "#{e|+:#{window_offset_y},#{e|/:#{e|+:#{masil_viewport_height},#{popup_height}},2}}",
        "-T",
    ]
    .into_iter()
    .map(str::to_owned)
    // Detail menus begin with a disabled label (`-Agent: ...`). Stop option
    // parsing explicitly so that label cannot become a display-menu flag.
    .chain([format!("#[align=centre]{title}"), "--".to_owned()])
    .collect()
}

pub(super) fn action(args: &mut Vec<String>, label: String, key: &str, command: String) {
    args.extend([label, key.to_owned(), command]);
}

pub(super) fn disabled(args: &mut Vec<String>, label: String) {
    args.extend([format!("-{label}"), String::new(), String::new()]);
}

pub(super) fn separator(args: &mut Vec<String>) {
    args.push(String::new());
}

pub(super) fn display(server: &Server, args: &[String]) -> Result<(), String> {
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    masil(server, &refs).map(|_| ())
}

pub(super) fn menu(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    requested_page: usize,
) -> Result<(), String> {
    let report = read_report(server, socket)?;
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
    let title = text(korean, "Agent restore report", "에이전트 복원 보고서");
    let minimum_width = title.len().max(UnicodeWidthStr::width(title)) + BORDER_COLUMNS;
    if geometry.width < minimum_width || geometry.height < 6 {
        return Err(text(
            korean,
            "Terminal is too small for the agent restore report",
            "에이전트 복원 보고서를 열기에는 터미널이 너무 작습니다",
        )
        .to_owned());
    }

    let layout_row = report.layout_pending || report.layout.is_some();
    let extra_rows = usize::from(layout_row);
    let page = page_for(
        report.targets.len(),
        geometry.height,
        requested_page,
        extra_rows,
    )
    .map_err(|error| {
        match error {
            PageError::TooShort => text(
                korean,
                "Terminal is too short for the agent restore report",
                "에이전트 복원 보고서를 열기에는 터미널 높이가 부족합니다",
            ),
            PageError::OutOfRange => text(
                korean,
                "Agent restore report page is no longer available",
                "에이전트 복원 보고서 페이지가 더 이상 없습니다",
            ),
        }
        .to_owned()
    })?;
    let title = literal_label(title, geometry.width.saturating_sub(BORDER_COLUMNS))
        .ok_or_else(|| "report menu title does not fit".to_owned())?;
    let mut args = base_args(client, &target, title);
    let action_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);

    action(
        &mut args,
        literal_label(
            text(korean, "Back to snapshots", "저장본으로 돌아가기"),
            action_width,
        )
        .ok_or_else(|| "report menu is too narrow".to_owned())?,
        "b",
        run_self(socket, client, &["menu"])?,
    );
    let page_number = (requested_page + 1).to_string();
    action(
        &mut args,
        literal_label(text(korean, "Refresh", "새로 고침"), action_width)
            .ok_or_else(|| "report menu is too narrow".to_owned())?,
        "r",
        run_self(socket, client, &["report-menu", &page_number])?,
    );
    separator(&mut args);
    match &report.layout {
        Some(layout) if layout.can_resume => action(
            &mut args,
            literal_label(
                text(korean, "Finish layout restore", "레이아웃 복원 마저 하기"),
                action_width,
            )
            .ok_or_else(|| "report menu is too narrow".to_owned())?,
            "l",
            run_self(
                socket,
                client,
                &["resume-layout", &layout.digest, &layout.boot],
            )?,
        ),
        _ if layout_row => {
            let partial = report
                .layout
                .as_ref()
                .is_some_and(|layout| layout.stage == "layout_partial");
            disabled(
                &mut args,
                literal_label(
                    if partial {
                        text(
                            korean,
                            "Layout restored in part; changed windows were left as they are",
                            "레이아웃을 일부만 복원했습니다. 바뀐 창은 그대로 두었습니다",
                        )
                    } else {
                        text(
                            korean,
                            "Layout restore is still pending",
                            "레이아웃 복원이 아직 진행 중입니다",
                        )
                    },
                    geometry.width.saturating_sub(BORDER_COLUMNS + 1),
                )
                .ok_or_else(|| "report menu is too narrow".to_owned())?,
            );
        }
        _ => {}
    }

    let label_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
    for (shown, entry) in report.targets[page.start..page.end].iter().enumerate() {
        let label = target_label(entry, korean, label_width)
            .ok_or_else(|| "report menu is too narrow".to_owned())?;
        let key = if shown < 9 {
            (shown + 1).to_string()
        } else {
            String::new()
        };
        let index = entry.index.to_string();
        action(
            &mut args,
            label,
            &key,
            run_self(
                socket,
                client,
                &["report-item", &entry.digest, &index, &entry.boot],
            )?,
        );
    }
    if report.targets.is_empty() {
        disabled(
            &mut args,
            literal_label(
                text(
                    korean,
                    "No agent restore entries",
                    "에이전트 복원 항목이 없습니다",
                ),
                geometry.width.saturating_sub(BORDER_COLUMNS + 1),
            )
            .ok_or_else(|| "report menu is too narrow".to_owned())?,
        );
    }
    if page.newer || page.older {
        separator(&mut args);
        if page.newer {
            let page_number = requested_page.to_string();
            action(
                &mut args,
                literal_label(text(korean, "‹ Newer", "‹ 최신"), action_width)
                    .ok_or_else(|| "report menu is too narrow".to_owned())?,
                "",
                run_self(socket, client, &["report-menu", &page_number])?,
            );
        }
        if page.older {
            let page_number = (requested_page + 2).to_string();
            action(
                &mut args,
                literal_label(text(korean, "Older ›", "이전 ›"), action_width)
                    .ok_or_else(|| "report menu is too narrow".to_owned())?,
                "",
                run_self(socket, client, &["report-menu", &page_number])?,
            );
        }
    }
    display(server, &args)
}

pub(super) fn item(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    digest: &str,
    index: usize,
    expected_boot: &str,
) -> Result<(), String> {
    let report = read_report(server, socket)?;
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
    if geometry.width < 24 {
        return Err(text(
            korean,
            "Terminal is too small for restore details",
            "복원 세부 정보를 열기에는 터미널이 너무 작습니다",
        )
        .to_owned());
    }

    let entry = find_target(&report, digest, index, expected_boot).ok_or_else(|| {
        text(
            korean,
            "Restore report item is no longer available; refresh the report",
            "복원 보고서 항목이 더 이상 없습니다. 보고서를 새로 고치세요",
        )
        .to_owned()
    })?;
    let message_rows = usize::from(
        entry
            .message
            .as_ref()
            .is_some_and(|value| !value.is_empty()),
    );
    let hint_rows = usize::from(matches!(entry.status.as_str(), "ready" | "held"));
    let action_rows = usize::from(can_retry(entry)) + usize::from(entry.can_open) + 2;
    let required_height = BORDER_ROWS + 5 + message_rows + hint_rows + 1 + action_rows;
    if geometry.height < required_height {
        return Err(text(
            korean,
            "Terminal is too short for restore details",
            "복원 세부 정보를 열기에는 터미널 높이가 부족합니다",
        )
        .to_owned());
    }
    let title = literal_label(
        text(korean, "Agent restore details", "에이전트 복원 세부 정보"),
        geometry.width.saturating_sub(BORDER_COLUMNS),
    )
    .ok_or_else(|| "restore details title does not fit".to_owned())?;
    let mut args = base_args(client, &target, title);
    let label_width = geometry.width.saturating_sub(BORDER_COLUMNS + 1);
    for field in ["name", "status", "provider", "cwd", "reason"] {
        disabled(
            &mut args,
            detail_label(entry, field, korean, label_width)
                .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        );
    }
    if entry
        .message
        .as_ref()
        .is_some_and(|value| !value.is_empty())
    {
        disabled(
            &mut args,
            detail_label(entry, "message", korean, label_width)
                .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        );
    }
    if entry.status == "ready" {
        disabled(
            &mut args,
            literal_label(
                text(
                    korean,
                    "Conversation observed; this does not mean the task finished",
                    "대화를 확인했지만 작업 완료를 뜻하지는 않습니다",
                ),
                label_width,
            )
            .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        );
    } else if entry.status == "held" {
        disabled(
            &mut args,
            literal_label(
                text(
                    korean,
                    "Workspace restore settings are holding this agent",
                    "작업 공간 복원 설정이 이 에이전트를 보류하고 있습니다",
                ),
                label_width,
            )
            .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        );
    }
    separator(&mut args);

    let action_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
    let index_text = index.to_string();
    if can_retry(entry) {
        action(
            &mut args,
            literal_label(text(korean, "Retry restore", "복원 재시도"), action_width)
                .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
            "t",
            run_self(
                socket,
                client,
                &["retry-recovery", digest, &index_text, expected_boot],
            )?,
        );
    }
    if entry.can_open {
        action(
            &mut args,
            literal_label(text(korean, "Open agent", "에이전트 열기"), action_width)
                .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
            "o",
            run_self(
                socket,
                client,
                &["visit-recovery", digest, &index_text, expected_boot],
            )?,
        );
    }
    action(
        &mut args,
        literal_label(text(korean, "Refresh", "새로 고침"), action_width)
            .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        "r",
        run_self(
            socket,
            client,
            &["report-item", digest, &index_text, expected_boot],
        )?,
    );
    action(
        &mut args,
        literal_label(
            text(korean, "Back to report", "보고서로 돌아가기"),
            action_width,
        )
        .ok_or_else(|| "restore details menu is too narrow".to_owned())?,
        "b",
        run_self(socket, client, &["report-menu"])?,
    );
    display(server, &args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(status: &str) -> RestoreTarget {
        RestoreTarget {
            digest: "digest-a".into(),
            index: 3,
            boot: "boot-a".into(),
            name: "작성 도우미".into(),
            provider: "codex".into(),
            cwd: "/tmp/a project".into(),
            status: status.into(),
            reason: "waiting #1\nnext".into(),
            message: None,
            can_retry: true,
            can_open: false,
        }
    }

    #[test]
    fn report_shape_and_exact_item_selection() {
        let value = json!({
            "boot": "boot-a",
            "layout_pending": false,
            "targets": [{
                "snapshot": "snapshot-a", "digest": "digest-a", "index": 3,
                "boot": "boot-a", "name": "writer", "provider": "codex",
                "cwd": "/tmp/project", "status": "failed", "reason": "timeout",
                "can_retry": true, "can_open": false, "pane_id": null,
                "generation": "7"
            }]
        });
        let report: RestoreReport = serde_json::from_value(value).unwrap();
        assert!(find_target(&report, "digest-a", 3, "boot-a").is_some());
        assert!(find_target(&report, "digest-b", 3, "boot-a").is_none());
        assert!(find_target(&report, "digest-a", 4, "boot-a").is_none());
        assert!(find_target(&report, "digest-a", 3, "boot-b").is_none());
    }

    #[test]
    fn pages_stay_bounded_and_every_entry_is_reachable() {
        assert_eq!(
            page_for(4, 10, 0, 0),
            Ok(Page {
                start: 0,
                end: 4,
                newer: false,
                older: false,
            })
        );
        assert_eq!(
            page_for(13, 10, 0, 0),
            Ok(Page {
                start: 0,
                end: 2,
                newer: false,
                older: true,
            })
        );
        assert_eq!(
            page_for(13, 10, 6, 0),
            Ok(Page {
                start: 12,
                end: 13,
                newer: true,
                older: false,
            })
        );
        assert_eq!(page_for(13, 10, 7, 0), Err(PageError::OutOfRange));
        assert_eq!(page_for(2, 6, 0, 1), Err(PageError::TooShort));
        assert_eq!(page_for(0, 6, 0, 0).unwrap().end, 0);
    }

    #[test]
    fn labels_are_literal_localized_and_bounded() {
        let entry = target("ready");
        let english = target_label(&entry, false, 80).unwrap();
        assert!(english.contains("conversation found"));
        assert!(!english.contains("finished"));
        let korean = target_label(&entry, true, 80).unwrap();
        assert!(korean.contains("대화 확인"));

        let reason = detail_label(&entry, "reason", false, 80).unwrap();
        assert!(reason.contains("##1 next"));
        assert!(!reason.contains('\n'));
        let narrow = target_label(&entry, false, 18).unwrap();
        assert!(narrow.len() <= 18);
        assert!(UnicodeWidthStr::width(narrow.replace("##", "#").as_str()) <= 18);
    }

    #[test]
    fn unknown_never_enables_retry() {
        let unknown = target("unknown");
        assert!(unknown.can_retry);
        assert!(!can_retry(&unknown));
        assert_eq!(status_label("unexpected", false), "unknown");
        assert_eq!(status_label("unexpected", true), "알 수 없음");
        assert!(can_retry(&target("failed")));
    }
}
