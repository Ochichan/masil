//! Pure parsing for the persisted workspace save and next-start restore policy.

use std::path::{Component, Path, PathBuf};

pub(crate) const RESTORE_KEY: &str = "@masil-session-restore";
pub(crate) const AUTOSAVE_KEY: &str = "@masil-session-autosave";
pub(crate) const EXCLUDE_PROJECTS_KEY: &str = "@masil-restore-exclude-projects";
pub(crate) const EXCLUDE_AGENTS_KEY: &str = "@masil-restore-exclude-agents";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExclusionKind {
    Projects,
    Agents,
}

/// JSON keeps paths containing spaces, quotes and commas unambiguous in both
/// the settings file and CLI. Explicit malformed values fail closed.
pub(crate) fn exclusion_list(
    value: Option<&str>,
    kind: ExclusionKind,
) -> Result<Vec<String>, String> {
    let key = match kind {
        ExclusionKind::Projects => EXCLUDE_PROJECTS_KEY,
        ExclusionKind::Agents => EXCLUDE_AGENTS_KEY,
    };
    let value = value.unwrap_or("[]");
    if value.len() > 32768 {
        return Err(format!("{key}: JSON must be at most 32768 bytes"));
    }
    let entries: Vec<String> = serde_json::from_str(value)
        .map_err(|_| format!("{key}: expected a JSON array of strings"))?;
    if entries.len() > 64 {
        return Err(format!("{key}: at most 64 entries are supported"));
    }
    for entry in &entries {
        if entry.is_empty() || entry.len() > 4096 || entry.chars().any(char::is_control) {
            return Err(format!(
                "{key}: entries must be nonempty, at most 4096 bytes and contain no control characters"
            ));
        }
        if kind == ExclusionKind::Projects && !Path::new(entry).is_absolute() {
            return Err(format!(
                "{key}: project paths must be absolute; ~ is not expanded"
            ));
        }
    }
    Ok(entries)
}

#[derive(Debug)]
pub(super) struct Exclusions {
    pub projects: Vec<String>,
    pub agents: Vec<String>,
}

impl Exclusions {
    pub fn read(server: &super::Server) -> Result<Self, String> {
        Ok(Self {
            projects: exclusion_list(
                super::policy_value(server, EXCLUDE_PROJECTS_KEY)?.as_deref(),
                ExclusionKind::Projects,
            )?,
            agents: exclusion_list(
                super::policy_value(server, EXCLUDE_AGENTS_KEY)?.as_deref(),
                ExclusionKind::Agents,
            )?,
        })
    }

    pub fn reason(&self, cwd: &str, name: &str) -> Option<&'static str> {
        if self.agents.iter().any(|entry| entry == name) {
            return Some("agent_excluded");
        }
        let cwd = Path::new(cwd);
        let lexical = normalized(cwd);
        let canonical = canonical_existing_prefix(cwd);
        self.projects
            .iter()
            .any(|entry| {
                let project = Path::new(entry);
                lexical.starts_with(normalized(project))
                    || canonical.starts_with(canonical_existing_prefix(project))
            })
            .then_some("project_excluded")
    }
}

fn normalized(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            other => result.push(other.as_os_str()),
        }
    }
    result
}

/// Resolve existing symlink ancestors even when the saved directory has been
/// removed. Lexical matching above also keeps a temporarily missing project
/// excluded. Resolve before removing `..`, which can follow a symlink.
fn canonical_existing_prefix(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut prefix = path;
    while let Some(parent) = prefix.parent() {
        if let Some(component) = prefix.components().next_back() {
            suffix.push(component.as_os_str());
        }
        prefix = parent;
        if let Ok(mut canonical) = prefix.canonicalize() {
            for component in suffix.iter().rev() {
                canonical.push(component);
            }
            return normalized(&canonical);
        }
    }
    normalized(path)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum RestoreMode {
    Off,
    Layout,
    #[default]
    Agents,
}

/// Parses the persisted next-start restore choice. An absent setting uses the
/// product default; an explicit unknown value is an error and never enables
/// restoration implicitly.
pub(crate) fn restore_mode(value: Option<&str>) -> Result<RestoreMode, String> {
    match value {
        None | Some("agents") => Ok(RestoreMode::Agents),
        Some("layout") => Ok(RestoreMode::Layout),
        Some("off") => Ok(RestoreMode::Off),
        Some(value) => Err(format!("unsupported {RESTORE_KEY} value {value}")),
    }
}

/// Parses the independent automatic-save choice. An absent setting defaults
/// on; explicit `off` remains off, and an unknown value is an error.
pub(crate) fn autosave_enabled(value: Option<&str>) -> Result<bool, String> {
    match value {
        None | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(value) => Err(format!("unsupported {AUTOSAVE_KEY} value {value}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusion_lists_are_literal_bounded_and_fail_closed() {
        assert!(
            exclusion_list(None, ExclusionKind::Projects)
                .unwrap()
                .is_empty()
        );
        assert!(
            exclusion_list(Some("[]"), ExclusionKind::Agents)
                .unwrap()
                .is_empty()
        );
        let entries = vec!["/project with spaces/한글", "/quote\"and'comma,path"];
        let json = serde_json::to_string(&entries).unwrap();
        assert_eq!(
            exclusion_list(Some(&json), ExclusionKind::Projects).unwrap(),
            entries
        );
        for invalid in [
            "",
            "null",
            "{}",
            "[1]",
            "[\"\"]",
            "[\"a\\nb\"]",
            "[\"a\\u0000b\"]",
        ] {
            assert!(
                exclusion_list(Some(invalid), ExclusionKind::Agents).is_err(),
                "{invalid}"
            );
        }
        for relative in ["project", "~/project", "../project"] {
            let json = serde_json::to_string(&vec![relative]).unwrap();
            assert!(exclusion_list(Some(&json), ExclusionKind::Projects).is_err());
        }
        for entries in [
            vec!["name".to_owned(); 65],
            vec!["x".repeat(4097)],
            vec!["x".repeat(4096); 9],
        ] {
            let json = serde_json::to_string(&entries).unwrap();
            assert!(exclusion_list(Some(&json), ExclusionKind::Agents).is_err());
        }
    }

    #[test]
    fn exclusions_match_components_and_exact_names_not_globs() {
        let exclusions = Exclusions {
            projects: vec!["/work/project/./sub/..".into()],
            agents: vec!["builder".into(), "literal*".into()],
        };
        assert_eq!(
            exclusions.reason("/work/project", "other"),
            Some("project_excluded")
        );
        assert_eq!(
            exclusions.reason("/work/project/src", "other"),
            Some("project_excluded")
        );
        assert_eq!(exclusions.reason("/work/project-old", "other"), None);
        assert_eq!(exclusions.reason("/work/project/../other", "other"), None);
        assert_eq!(
            exclusions.reason("/elsewhere", "builder"),
            Some("agent_excluded")
        );
        assert_eq!(exclusions.reason("/elsewhere", "Builder"), None);
        assert_eq!(exclusions.reason("/elsewhere", "literal-other"), None);
    }

    #[test]
    fn exclusions_resolve_symlink_ancestors_of_missing_directories() {
        let dir = std::env::temp_dir().join(format!(
            "masil-exclusions-{}-{}",
            std::process::id(),
            super::super::now_ms()
        ));
        std::fs::create_dir(&dir).unwrap();
        let project = dir.join("project");
        std::fs::create_dir(&project).unwrap();
        let alias = dir.join("alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        let exclusions = Exclusions {
            projects: vec![project.to_str().unwrap().into()],
            agents: vec![],
        };
        assert_eq!(
            exclusions.reason(alias.join("missing/child").to_str().unwrap(), "worker"),
            Some("project_excluded")
        );
        assert_eq!(
            exclusions.reason(alias.join("../sibling").to_str().unwrap(), "worker"),
            None
        );
        let exclusions = Exclusions {
            projects: vec![alias.to_str().unwrap().into()],
            agents: vec![],
        };
        assert_eq!(
            exclusions.reason(project.join("missing").to_str().unwrap(), "worker"),
            Some("project_excluded")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn absent_values_use_product_defaults() {
        assert_eq!(restore_mode(None), Ok(RestoreMode::Agents));
        assert_eq!(RestoreMode::default(), RestoreMode::Agents);
        assert_eq!(autosave_enabled(None), Ok(true));
    }

    #[test]
    fn every_restore_choice_is_parsed() {
        assert_eq!(restore_mode(Some("off")), Ok(RestoreMode::Off));
        assert_eq!(restore_mode(Some("layout")), Ok(RestoreMode::Layout));
        assert_eq!(restore_mode(Some("agents")), Ok(RestoreMode::Agents));
    }

    #[test]
    fn every_autosave_choice_is_parsed_and_explicit_off_stays_off() {
        assert_eq!(autosave_enabled(Some("on")), Ok(true));
        assert_eq!(autosave_enabled(Some("off")), Ok(false));
    }

    #[test]
    fn explicit_unknown_values_are_errors() {
        assert!(restore_mode(Some("yes")).is_err());
        assert!(restore_mode(Some("")).is_err());
        assert!(autosave_enabled(Some("yes")).is_err());
        assert!(autosave_enabled(Some("")).is_err());
    }
}
