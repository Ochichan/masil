//! Pure, cell-aware display text for managed agent locations.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const FIELD_BYTES: usize = 4_096;
const FIELD_GRAPHEMES: usize = 512;
const SEPARATOR: &str = " · ";

/// The display-only pieces of one agent location.
///
/// Callers decide whether a host is local or remote and discover any project
/// or branch. This formatter neither interprets paths nor invents metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DisplayContext {
    pub agent: String,
    pub host: String,
    pub project: Option<String>,
    pub branch: Option<String>,
    pub cwd: String,
}

impl DisplayContext {
    pub(crate) fn render_host(&self, cells: usize) -> String {
        ellipsize_head(&required(&self.host, "local"), cells)
    }

    /// Render at most `cells` terminal display cells.
    ///
    /// Host and agent are always considered before optional project, branch
    /// and cwd metadata. Cwd truncation keeps its tail; the other values keep
    /// their beginning. Control characters become spaces.
    pub(crate) fn render(&self, cells: usize) -> String {
        if cells == 0 {
            return String::new();
        }

        let host = required(&self.host, "local");
        let agent = required(&self.agent, "agent");
        let mut output = mandatory(&host, &agent, cells);
        let mut used = width(&output);

        for (value, tail) in [
            (self.project.as_deref(), false),
            (self.branch.as_deref(), false),
            (Some(self.cwd.as_str()), true),
        ] {
            let Some(value) = value else { continue };
            let value = sanitize(value);
            if value.is_empty() || width(&value) == 0 {
                continue;
            }
            let remaining = cells.saturating_sub(used);
            let separator = width(SEPARATOR);
            if remaining <= separator {
                break;
            }
            output.push_str(SEPARATOR);
            let room = remaining - separator;
            let shown = if tail {
                ellipsize_tail(&value, room)
            } else {
                ellipsize_head(&value, room)
            };
            output.push_str(&shown);
            used += separator + width(&shown);
            if shown != value {
                break;
            }
        }

        debug_assert!(width(&output) <= cells);
        output
    }
}

fn mandatory(host: &str, agent: &str, cells: usize) -> String {
    let host_width = width(host);
    let agent_width = width(agent);
    if host_width + 1 + agent_width <= cells {
        return format!("{host}/{agent}");
    }
    if cells == 1 {
        return ellipsize_head(host, 1);
    }
    if cells == 2 {
        return format!("{}{}", ellipsize_head(host, 1), ellipsize_head(agent, 1));
    }

    let available = cells - 1;
    let mut host_room = available.div_ceil(2);
    let mut agent_room = available - host_room;
    if host_width < host_room {
        agent_room += host_room - host_width;
        host_room = host_width;
    }
    if agent_width < agent_room {
        host_room += agent_room - agent_width;
        agent_room = agent_width;
    }
    format!(
        "{}/{}",
        ellipsize_head(host, host_room),
        ellipsize_head(agent, agent_room)
    )
}

fn required(value: &str, fallback: &str) -> String {
    let value = sanitize(value);
    if value.is_empty() || width(&value) == 0 {
        fallback.to_owned()
    } else {
        value
    }
}

/// Bound work before rendering: an attacker-controlled display value cannot
/// force an allocation proportional to an arbitrary provider payload.
fn sanitize(value: &str) -> String {
    // Bound segmentation too: one adversarial grapheme can contain megabytes
    // of combining marks. Drop the final cluster when the byte prefix was cut.
    let mut end = value.len().min(FIELD_BYTES);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let cut = end < value.len();
    let value = &value[..end];
    let mut output = String::new();
    for (count, (at, grapheme)) in value.grapheme_indices(true).enumerate() {
        if count >= FIELD_GRAPHEMES || (cut && at + grapheme.len() == end) {
            break;
        }
        if grapheme.chars().any(char::is_control) {
            output.push(' ');
        } else {
            output.push_str(grapheme);
        }
    }
    output.trim().to_owned()
}

fn ellipsize_head(value: &str, cells: usize) -> String {
    ellipsize(value, cells, false)
}

fn ellipsize_tail(value: &str, cells: usize) -> String {
    ellipsize(value, cells, true)
}

fn ellipsize(value: &str, cells: usize, tail: bool) -> String {
    if cells == 0 {
        return String::new();
    }
    if width(value) <= cells {
        return value.to_owned();
    }

    let full = take(value, cells, tail);
    if full.is_empty() {
        return "…".to_owned();
    }
    let marked = take(value, cells - 1, tail);
    if marked.is_empty() {
        return full;
    }
    if tail {
        format!("…{marked}")
    } else {
        format!("{marked}…")
    }
}

fn take(value: &str, cells: usize, tail: bool) -> String {
    let mut graphemes = value.graphemes(true).collect::<Vec<_>>();
    if tail {
        graphemes.reverse();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for grapheme in graphemes {
        let next = width(grapheme);
        if used + next > cells {
            break;
        }
        kept.push(grapheme);
        used += next;
    }
    if tail {
        kept.reverse();
    }
    kept.concat()
}

fn width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> DisplayContext {
        DisplayContext {
            agent: "compiler".into(),
            host: "dev.example".into(),
            project: Some("masil".into()),
            branch: Some("feature/workspaces".into()),
            cwd: "/Users/dev/src/masil/agent".into(),
        }
    }

    #[test]
    fn an_oversized_single_grapheme_is_omitted_without_scanning_the_entire_payload() {
        let long_cluster = format!("a{}tail", "\u{301}".repeat(100_000));
        assert_eq!(sanitize(&long_cluster), "");
        assert_eq!(sanitize(&format!("safe/{long_cluster}")), "safe/");
    }

    #[test]
    fn budgets_keep_identity_before_optional_location() {
        let expected = [
            (8, "dev…/co…"),
            (14, "dev.ex…/compi…"),
            (34, "dev.example/compiler · masil · fe…"),
        ];
        for (cells, expected) in expected {
            assert_eq!(context().render(cells), expected);
        }
        for cells in [8, 14, 34, 80, 120] {
            let rendered = context().render(cells);
            assert!(width(&rendered) <= cells, "{cells}: {rendered:?}");
            assert!(rendered.contains('/') || cells < 3, "{rendered:?}");
        }
        assert_eq!(
            context().render(120),
            "dev.example/compiler · masil · feature/workspaces · /Users/dev/src/masil/agent"
        );
    }

    #[test]
    fn unicode_truncation_preserves_graphemes_and_cell_width() {
        let value = DisplayContext {
            host: "서울".into(),
            agent: "개발e\u{301}".into(),
            project: Some("프로젝트".into()),
            branch: Some("🧑🏽\u{200d}💻/修正".into()),
            cwd: "/개발/소스/🚀".into(),
        };
        assert_eq!(value.render(8), "서울/개…");
        for cells in [8, 14, 34, 80, 120] {
            let rendered = value.render(cells);
            assert!(width(&rendered) <= cells, "{cells}: {rendered:?}");
            assert!(!rendered.contains('\u{301}') || rendered.contains("e\u{301}"));
        }
        assert!(value.render(80).contains("e\u{301}"));
        assert!(value.render(80).contains("🧑🏽\u{200d}💻"));
    }

    #[test]
    fn cwd_truncation_keeps_the_useful_tail() {
        let value = DisplayContext {
            agent: "a".into(),
            host: "remote".into(),
            project: None,
            branch: None,
            cwd: "/one/two/three/four/five/main.rs".into(),
        };
        let rendered = value.render(34);
        assert_eq!(width(&rendered), 34);
        assert!(rendered.ends_with("main.rs"), "{rendered:?}");
        assert!(rendered.starts_with("remote/a · …"));
    }

    #[test]
    fn a_long_remote_host_still_leaves_the_agent_identifiable() {
        let value = DisplayContext {
            agent: "ship".into(),
            host: format!("remote-{}", "x".repeat(20_000)),
            project: Some("hidden".into()),
            branch: None,
            cwd: "/hidden".into(),
        };
        let rendered = value.render(14);
        assert_eq!(width(&rendered), 14);
        assert!(rendered.ends_with("/ship"), "{rendered:?}");
        assert!(!rendered.contains("hidden"));
    }

    #[test]
    fn empty_required_labels_fall_back_and_optional_empties_do_not() {
        let value = DisplayContext {
            agent: "\n\t".into(),
            host: "".into(),
            project: Some("\r".into()),
            branch: Some(String::new()),
            cwd: "\0".into(),
        };
        assert_eq!(value.render(80), "local/agent");

        let mut without_branch = context();
        without_branch.branch = None;
        assert!(!without_branch.render(120).contains("feature/workspaces"));
    }

    #[test]
    fn controls_are_sanitized_and_huge_values_are_bounded() {
        let value = DisplayContext {
            agent: format!("agent\n{}", "x".repeat(100_000)),
            host: "remote\thost".into(),
            project: Some("project\rname".into()),
            branch: None,
            cwd: "cwd\0leaf".into(),
        };
        let rendered = value.render(120);
        assert!(width(&rendered) <= 120);
        assert!(!rendered.chars().any(char::is_control));
        assert!(rendered.starts_with("remote host/agent "));
    }

    #[test]
    fn native_metacharacters_remain_plain_sanitized_text() {
        let plain = "#(cwd) #[fg=red] 100%, comma, 'quote', \"double\", {brace}";
        let value = DisplayContext {
            agent: "#[bold]".into(),
            host: "#(host)".into(),
            project: Some(plain.into()),
            branch: None,
            cwd: "'{cwd}'".into(),
        };
        let rendered = value.render(120);
        assert!(rendered.contains("#(host)/#[bold]"));
        assert!(rendered.contains(plain));
        assert!(rendered.ends_with("'{cwd}'"));
    }

    #[test]
    fn tiny_budgets_never_exceed_the_requested_cells() {
        let value = context();
        assert_eq!(value.render(0), "");
        for cells in 1..8 {
            assert!(width(&value.render(cells)) <= cells);
        }
        assert_eq!(value.render(1), "d");
        assert_eq!(value.render(2), "dc");
        assert!(value.render(3).contains('/'));
    }
}
