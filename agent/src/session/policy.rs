//! Pure parsing for the persisted workspace save and next-start restore policy.

// W02 and W03 consume this contract. W01 defines and tests it without
// activating automatic saving or restoration.
#![allow(dead_code)]

pub(crate) const RESTORE_KEY: &str = "@masil-session-restore";
pub(crate) const AUTOSAVE_KEY: &str = "@masil-session-autosave";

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
