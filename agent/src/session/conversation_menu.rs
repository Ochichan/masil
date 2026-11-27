//! Native tmux search and detail menus for saved conversation references.

use super::conversations::{self, Conversation, Listing};
use super::report_menu::{action, base_args, disabled, display, literal_label, separator};
use super::{Server, client_target, local_time, menu_geometry, run_self, shell_word, tmux_quote};
use serde::Deserialize;
use std::path::Path;

const MIN_WIDTH: usize = 40;
const BORDER_ROWS: usize = 2;
const SEPARATOR_ROWS: usize = 2;
const ACTION_ROWS: usize = 3;
const PAGING_ROWS: usize = 3;
const MAX_PAGE_ITEMS: usize = 9;
const BORDER_COLUMNS: usize = 4;
const HOTKEY_COLUMNS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Page {
    start: usize,
    end: usize,
    previous: bool,
    next: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PageError {
    TooShort,
    OutOfRange,
}

#[derive(Clone, Debug, Deserialize)]
struct Detail {
    entry: Conversation,
    boot: String,
    operation_id: String,
    command: String,
    available: bool,
    reason: String,
}

fn text(korean: bool, en: &'static str, ko: &'static str) -> &'static str {
    if korean { ko } else { en }
}

fn page_for(
    total: usize,
    height: usize,
    page: usize,
    scope_rows: usize,
) -> Result<Page, PageError> {
    let fixed = scope_rows + SEPARATOR_ROWS + ACTION_ROWS;
    let displayed = total.max(1);
    let without_paging = height.saturating_sub(BORDER_ROWS + fixed);
    if displayed <= without_paging.min(MAX_PAGE_ITEMS) {
        if page != 0 {
            return Err(PageError::OutOfRange);
        }
        return Ok(Page {
            start: 0,
            end: total,
            previous: false,
            next: false,
        });
    }
    let page_size = height
        .saturating_sub(BORDER_ROWS + fixed + PAGING_ROWS)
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
        previous: page > 0,
        next: end < total,
    })
}

fn project(cwd: &str) -> &str {
    Path::new(cwd)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(cwd)
}

fn conversation_label(entry: &Conversation, korean: bool, width: usize) -> Option<String> {
    let name = if entry.name.is_empty() {
        text(korean, "unnamed", "이름 없음")
    } else {
        &entry.name
    };
    literal_label(
        &format!("{name} · {} · {}", entry.provider, project(&entry.cwd)),
        width,
    )
}

fn scope_rows(listing: &Listing, korean: bool) -> Vec<String> {
    let mut rows = vec![if korean {
        format!(
            "저장본 {}개 · 대화 {}개",
            listing.scanned_snapshots,
            listing.conversations.len()
        )
    } else {
        format!(
            "Snapshots {} · conversations {}",
            listing.scanned_snapshots,
            listing.conversations.len()
        )
    }];
    if listing.other_sources > 0 {
        rows.push(if korean {
            format!("다른 서버 저장본 {}개 제외", listing.other_sources)
        } else {
            format!(
                "Ignored {} snapshots from other servers",
                listing.other_sources
            )
        });
    }
    if listing.unreadable_snapshots > 0 {
        rows.push(if korean {
            format!(
                "읽을 수 없는 저장본 {}개 건너뜀",
                listing.unreadable_snapshots
            )
        } else {
            format!(
                "Skipped {} unreadable snapshots",
                listing.unreadable_snapshots
            )
        });
    }
    if listing.truncated {
        rows.push(text(korean, "Results are limited", "검색 결과가 제한되었습니다").to_owned());
    }
    rows
}

fn safe_label(value: &str, width: usize) -> Result<String, String> {
    literal_label(value, width).ok_or_else(|| "conversation menu is too narrow".to_owned())
}

/// The initial value crosses two format expansions: display-menu and then
/// prompt_create. Four hashes survive those passes as one literal hash.
fn prompt_initial(query: &str) -> String {
    // Only prompt creation applies strftime; its percent pass needs one
    // escaping level in addition to the two ordinary format passes.
    query.replace('#', "####").replace('%', "%%")
}

/// Build a prompt callback without inserting prompt text into a shell string.
/// command-prompt copies `%1` as a distinct run-shell argument; run-shell then
/// expands `#{qs:1}`, which single-quotes that argument for sh, including an
/// empty value. `##` survives the
/// display-menu format pass as the one `#` run-shell must see.
fn search_prompt(socket: &str, client: &str, query: &str, korean: bool) -> Result<String, String> {
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let executable = executable.to_str().ok_or("program path is not UTF-8")?;
    let shell = [
        "exec".to_owned(),
        shell_word(executable),
        "session".to_owned(),
        "--socket".to_owned(),
        shell_word(socket),
        "--client".to_owned(),
        shell_word(client),
        "--".to_owned(),
        "conversations-menu".to_owned(),
        "#{qs:1}".to_owned(),
        "1".to_owned(),
    ]
    .join(" ")
    .replace('#', "##");
    let prompt = text(korean, "Search conversations:", "대화 검색:");
    let initial = prompt_initial(query);
    Ok(format!(
        "command-prompt -l -p {} -I {} {{ run-shell -b {} %1 }}",
        tmux_quote(prompt),
        tmux_quote(&initial),
        tmux_quote(&shell)
    ))
}

pub(super) fn menu(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    query: &str,
    requested_page: usize,
) -> Result<(), String> {
    let listing = conversations::list(socket, query)?;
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
    if geometry.width < MIN_WIDTH {
        return Err(text(
            korean,
            "Terminal must be at least 40 columns for conversation search",
            "대화 검색을 열려면 터미널 너비가 40열 이상이어야 합니다",
        )
        .to_owned());
    }
    let scope = scope_rows(&listing, korean);
    let page = page_for(
        listing.conversations.len(),
        geometry.height,
        requested_page,
        scope.len(),
    )
    .map_err(|error| {
        match error {
            PageError::TooShort => text(
                korean,
                "Terminal is too short for conversation search",
                "대화 검색을 열기에는 터미널 높이가 부족합니다",
            ),
            PageError::OutOfRange => text(
                korean,
                "Conversation search page is no longer available",
                "대화 검색 페이지가 더 이상 없습니다",
            ),
        }
        .to_owned()
    })?;
    let title_text = if query.is_empty() {
        text(korean, "Conversation search", "대화 검색").to_owned()
    } else if korean {
        format!("대화 검색 · {query}")
    } else {
        format!("Conversation search · {query}")
    };
    let title = safe_label(&title_text, geometry.width.saturating_sub(BORDER_COLUMNS))?;
    let mut args = base_args(client, &target, title);
    let detail_width = geometry.width.saturating_sub(BORDER_COLUMNS + 1);
    for row in scope {
        disabled(&mut args, safe_label(&row, detail_width)?);
    }
    separator(&mut args);

    let item_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
    for (shown, entry) in listing.conversations[page.start..page.end]
        .iter()
        .enumerate()
    {
        let label = conversation_label(entry, korean, item_width)
            .ok_or_else(|| "conversation menu is too narrow".to_owned())?;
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
                &["conversation-item", &entry.snapshot, &entry.digest, &index],
            )?,
        );
    }
    if listing.conversations.is_empty() {
        let empty = if query.is_empty() {
            text(korean, "No saved conversations", "저장된 대화가 없습니다").to_owned()
        } else if korean {
            format!("검색 결과 없음: {query}")
        } else {
            format!("No matches: {query}")
        };
        disabled(&mut args, safe_label(&empty, detail_width)?);
    }
    if page.previous || page.next {
        separator(&mut args);
        if page.previous {
            let page_number = requested_page.to_string();
            action(
                &mut args,
                safe_label(text(korean, "‹ Previous", "‹ 이전"), item_width)?,
                "",
                run_self(
                    socket,
                    client,
                    &["--", "conversations-menu", query, &page_number],
                )?,
            );
        }
        if page.next {
            let page_number = (requested_page + 2).to_string();
            action(
                &mut args,
                safe_label(text(korean, "Next ›", "다음 ›"), item_width)?,
                "",
                run_self(
                    socket,
                    client,
                    &["--", "conversations-menu", query, &page_number],
                )?,
            );
        }
    }
    separator(&mut args);
    action(
        &mut args,
        safe_label(text(korean, "Search", "검색"), item_width)?,
        "/",
        search_prompt(socket, client, query, korean)?,
    );
    action(
        &mut args,
        safe_label(
            text(korean, "Back to snapshots", "저장본으로 돌아가기"),
            item_width,
        )?,
        "b",
        run_self(socket, client, &["menu"])?,
    );
    action(
        &mut args,
        safe_label(text(korean, "Cancel", "취소"), item_width)?,
        "q",
        String::new(),
    );
    display(server, &args)
}

fn reason_label(reason: &str, korean: bool) -> String {
    let known = match reason {
        "missing_working_directory" => Some(("Directory missing", "경로 없음")),
        "native_history_unverified" => Some(("History: unverified", "이력: 미확인")),
        "provider_unsupported" => Some(("Native resume unsupported", "네이티브 재개 미지원")),
        "conversation_missing" => Some(("Conversation reference missing", "대화 참조 없음")),
        _ => None,
    };
    known
        .map(|(en, ko)| text(korean, en, ko).to_owned())
        .unwrap_or_else(|| reason.replace(['\n', '\r', '\t'], " "))
}

fn detail_rows(detail: &Detail, korean: bool) -> Vec<String> {
    let entry = &detail.entry;
    let mut rows = if korean {
        vec![
            format!("이름: {} · 제공자: {}", entry.name, entry.provider),
            format!("프로젝트: {} · 경로: {}", project(&entry.cwd), entry.cwd),
            format!("제목: {}", entry.title),
            format!("저장 시각: {}", local_time(entry.saved_at_ms)),
            format!("대화 참조: {}", entry.session_ref),
        ]
    } else {
        vec![
            format!("Name: {} · Provider: {}", entry.name, entry.provider),
            format!(
                "Project: {} · Directory: {}",
                project(&entry.cwd),
                entry.cwd
            ),
            format!("Title: {}", entry.title),
            format!("Saved: {}", local_time(entry.saved_at_ms)),
            format!("Conversation reference: {}", entry.session_ref),
        ]
    };
    rows.push(reason_label(&detail.reason, korean));
    rows.push(format!(
        "{}: {}",
        text(korean, "Resume command", "재개 명령"),
        detail.command
    ));
    rows
}

pub(super) fn item(
    server: &Server,
    socket: &str,
    client: &str,
    korean: bool,
    name: &str,
    digest: &str,
    index: usize,
) -> Result<(), String> {
    let detail: Detail =
        serde_json::from_value(conversations::detail(server, socket, name, digest, index)?)
            .map_err(|error| format!("invalid conversation detail: {error}"))?;
    if detail.entry.snapshot != name || detail.entry.digest != digest || detail.entry.index != index
    {
        return Err("conversation detail identity changed".into());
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
    if geometry.width < MIN_WIDTH {
        return Err(text(
            korean,
            "Terminal must be at least 40 columns for conversation details",
            "대화 세부 정보를 열려면 터미널 너비가 40열 이상이어야 합니다",
        )
        .to_owned());
    }
    let rows = detail_rows(&detail, korean);
    let action_rows = 3 + usize::from(detail.available);
    let required_height = BORDER_ROWS + rows.len() + 1 + action_rows;
    if geometry.height < required_height {
        return Err(text(
            korean,
            "Terminal is too short for conversation details",
            "대화 세부 정보를 열기에는 터미널 높이가 부족합니다",
        )
        .to_owned());
    }
    let title = safe_label(
        text(korean, "Conversation details", "대화 세부 정보"),
        geometry.width.saturating_sub(BORDER_COLUMNS),
    )?;
    let mut args = base_args(client, &target, title);
    let detail_width = geometry.width.saturating_sub(BORDER_COLUMNS + 1);
    for row in rows {
        disabled(&mut args, safe_label(&row, detail_width)?);
    }
    separator(&mut args);
    let action_width = geometry
        .width
        .saturating_sub(BORDER_COLUMNS + HOTKEY_COLUMNS);
    let index_text = index.to_string();
    if detail.available {
        action(
            &mut args,
            safe_label(text(korean, "Resume / Open", "재개 / 열기"), action_width)?,
            "r",
            run_self(
                socket,
                client,
                &[
                    "resume-conversation",
                    name,
                    digest,
                    &index_text,
                    &detail.boot,
                    &detail.operation_id,
                ],
            )?,
        );
    }
    action(
        &mut args,
        safe_label(
            text(korean, "Copy resume command", "재개 명령 복사"),
            action_width,
        )?,
        "c",
        run_self(
            socket,
            client,
            &["copy-conversation", name, digest, &index_text],
        )?,
    );
    action(
        &mut args,
        safe_label(
            text(korean, "Back to conversations", "대화 목록으로 돌아가기"),
            action_width,
        )?,
        "b",
        run_self(socket, client, &["conversations-menu", "", "1"])?,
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

    fn entry() -> Conversation {
        Conversation {
            snapshot: "20261127-auto".into(),
            digest: "a".repeat(64),
            index: 2,
            name: "작성 #도우미".into(),
            provider: "codex".into(),
            session_ref: "session-1".into(),
            cwd: "/projects/한글".into(),
            title: "review\nnotes".into(),
            saved_at_ms: 0,
        }
    }

    fn listing() -> Listing {
        Listing {
            conversations: vec![entry()],
            truncated: true,
            unreadable_snapshots: 2,
            other_sources: 3,
            scanned_snapshots: 4,
        }
    }

    #[test]
    fn pages_account_for_scope_rows_and_stay_bounded() {
        assert_eq!(
            page_for(2, 14, 0, 1),
            Ok(Page {
                start: 0,
                end: 2,
                previous: false,
                next: false,
            })
        );
        assert_eq!(
            page_for(7, 14, 0, 1),
            Ok(Page {
                start: 0,
                end: 3,
                previous: false,
                next: true,
            })
        );
        assert_eq!(
            page_for(7, 14, 2, 1),
            Ok(Page {
                start: 6,
                end: 7,
                previous: true,
                next: false,
            })
        );
        assert_eq!(page_for(7, 14, 3, 1), Err(PageError::OutOfRange));
        assert_eq!(page_for(4, 10, 0, 2), Err(PageError::TooShort));
    }

    #[test]
    fn listing_labels_and_scope_are_safe_and_meaningful() {
        let label = conversation_label(&entry(), false, 80).unwrap();
        assert!(label.contains("작성 ##도우미"));
        assert!(label.contains("codex"));
        assert!(label.contains("한글"));
        let rows = scope_rows(&listing(), false);
        assert!(rows.iter().any(|row| row.contains("other servers")));
        assert!(rows.iter().any(|row| row.contains("unreadable")));
        assert!(rows.iter().any(|row| row.contains("limited")));
    }

    #[test]
    fn prompt_uses_a_positional_argument_and_shell_quote_format() {
        let query =
            "a,b '; display-message hacked #(touch /tmp/pwned) ## #{pane_title} %1 %Y %% \"";
        let command = search_prompt("/tmp/socket", "/dev/tty", query, false).unwrap();
        assert!(command.starts_with("command-prompt -l "));
        assert!(command.contains("%1"));
        assert!(command.contains("##{qs:1}"));
        assert!(command.contains(&tmux_quote(&prompt_initial(query))));
        let after_menu = prompt_initial(query).replace("##", "#");
        let after_prompt = after_menu.replace("%%", "%").replace("##", "#");
        assert_eq!(after_prompt, query);
    }

    #[test]
    fn detail_never_calls_availability_verified() {
        let detail = Detail {
            entry: entry(),
            boot: "boot".into(),
            operation_id: "operation".into(),
            command: "codex resume session-1".into(),
            available: true,
            reason: "native_history_unverified".into(),
        };
        let rows = detail_rows(&detail, false);
        assert!(rows.iter().any(|row| row == "History: unverified"));
        assert_eq!(
            literal_label("History: unverified", 35).as_deref(),
            Some("History: unverified")
        );
        let korean = detail_rows(&detail, true);
        assert!(korean.iter().any(|row| row == "이력: 미확인"));
        assert_eq!(
            literal_label("이력: 미확인", 35).as_deref(),
            Some("이력: 미확인")
        );
        assert!(rows.iter().all(|row| !row.contains("success")));
        assert!(rows.iter().all(|row| !row.contains("private prompt")));
    }
}
