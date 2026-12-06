//! Bounded, versioned presentation state for one terminal's agent desk.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

const VERSION: u32 = 1;
const MAX_UI_BYTES: usize = super::operations::VIEW_UI_MAX;
const MAX_TEXT_BYTES: usize = 256;
const MAX_SCROLL: usize = 100_000;
const NAMESPACE: &str = "desk_state";

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Density {
    #[default]
    Auto,
    Dense,
    Comfortable,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeskFilter {
    #[default]
    All,
    Attention,
    Working,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeskState {
    pub version: u32,
    pub revision: u64,
    pub filter: DeskFilter,
    pub selected: Option<String>,
    pub scroll: usize,
    pub scroll_anchor: Option<String>,
    pub density: Density,
}

impl Default for DeskState {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            filter: DeskFilter::default(),
            selected: None,
            scroll: 0,
            scroll_anchor: None,
            density: Density::default(),
        }
    }
}

impl DeskState {
    /// Parses a complete UI object. The versioned namespace wins over any
    /// legacy flat keys, even when the namespace is malformed.
    pub(crate) fn from_ui(ui: &Map<String, Value>) -> Result<Self, String> {
        let encoded = serde_json::to_vec(ui)
            .map_err(|error| corrupt(&format!("invalid client UI state: {error}")))?;
        if encoded.len() > MAX_UI_BYTES {
            return Err(corrupt(&format!(
                "agent UI state exceeds {MAX_UI_BYTES} bytes"
            )));
        }

        if let Some(value) = ui.get(NAMESPACE) {
            let object = value
                .as_object()
                .ok_or_else(|| corrupt("namespace must be an object"))?;
            for field in ["selected", "scroll_anchor"] {
                if !object.contains_key(field) {
                    return Err(corrupt(&format!(
                        "namespace is missing required field `{field}`"
                    )));
                }
            }
            let state: Self = serde_json::from_value(value.clone())
                .map_err(|error| corrupt(&error.to_string()))?;
            state.validate()?;
            return Ok(state);
        }

        let mut state = Self::default();
        if let Some(value) = ui.get("filter") {
            state.filter = serde_json::from_value(value.clone())
                .map_err(|error| corrupt(&format!("legacy filter: {error}")))?;
        }
        if let Some(value) = ui.get("selected") {
            state.selected = serde_json::from_value(value.clone())
                .map_err(|error| corrupt(&format!("legacy selected: {error}")))?;
        }
        if let Some(value) = ui.get("scroll") {
            state.scroll = serde_json::from_value(value.clone())
                .map_err(|error| corrupt(&format!("legacy scroll: {error}")))?;
        }
        state.validate()?;
        Ok(state)
    }

    pub(crate) fn parse_ui(encoded: &str) -> Result<Self, String> {
        if encoded.len() > MAX_UI_BYTES {
            return Err(corrupt(&format!(
                "agent UI state exceeds {MAX_UI_BYTES} bytes"
            )));
        }
        let ui = serde_json::from_str::<Value>(encoded)
            .map_err(|error| corrupt(&format!("invalid client UI state: {error}")))?
            .as_object()
            .cloned()
            .ok_or_else(|| corrupt("invalid client UI state: expected an object"))?;
        Self::from_ui(&ui)
    }

    pub(crate) fn encode(&self) -> Value {
        serde_json::to_value(self).expect("desk state serialization is infallible")
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(corrupt(&format!(
                "version {} is not supported",
                self.version
            )));
        }
        if let Some(selected) = &self.selected {
            bounded_text(selected, "selected agent")?;
        }
        if self.scroll > MAX_SCROLL {
            return Err(corrupt(&format!("scroll exceeds {MAX_SCROLL}")));
        }
        if let Some(anchor) = &self.scroll_anchor {
            validate_anchor(anchor)?;
        }
        Ok(())
    }
}

fn bounded_text(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_TEXT_BYTES || value.chars().any(char::is_control) {
        return Err(corrupt(&format!(
            "{label} must contain 1–{MAX_TEXT_BYTES} UTF-8 bytes without control characters"
        )));
    }
    Ok(())
}

fn validate_anchor(anchor: &str) -> Result<(), String> {
    let (kind, payload) = anchor
        .split_once(':')
        .ok_or_else(|| corrupt("scroll anchor must start with agent: or group:"))?;
    bounded_text(payload, "scroll anchor payload")?;
    match kind {
        "agent" => Ok(()),
        "group"
            if payload.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
            }) =>
        {
            Ok(())
        }
        "group" => Err(corrupt(
            "group scroll anchor contains unsupported characters",
        )),
        _ => Err(corrupt("scroll anchor must start with agent: or group:")),
    }
}

fn corrupt(message: &str) -> String {
    format!("desk_state_corrupt: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absent_namespace_reads_complete_or_partial_legacy_state() {
        assert_eq!(DeskState::parse_ui("{}").unwrap(), DeskState::default());
        assert_eq!(
            DeskState::parse_ui(r#"{"future":true}"#).unwrap(),
            DeskState::default()
        );
        let parsed =
            DeskState::parse_ui(r#"{"filter":"working","selected":null,"scroll":7,"future":true}"#)
                .unwrap();
        assert_eq!(parsed.filter, DeskFilter::Working);
        assert_eq!(parsed.selected, None);
        assert_eq!(parsed.scroll, 7);
        assert_eq!(parsed.density, Density::Auto);
        assert_eq!(parsed.revision, 0);
    }

    #[test]
    fn authoritative_namespace_is_strict_and_never_falls_back() {
        for encoded in [
            r#"{"desk_state":null,"filter":"all"}"#,
            r#"{"desk_state":[],"filter":"all"}"#,
            r#"{"desk_state":{"version":2,"revision":0,"filter":"all","selected":null,"scroll":0,"scroll_anchor":null,"density":"auto"},"filter":"working"}"#,
            r#"{"desk_state":{"version":1,"revision":0,"filter":"all","selected":null,"scroll":0,"scroll_anchor":null,"density":"auto","future":true}}"#,
        ] {
            assert!(
                DeskState::parse_ui(encoded)
                    .unwrap_err()
                    .starts_with("desk_state_corrupt:"),
                "{encoded}"
            );
        }
    }

    #[test]
    fn authoritative_nullable_fields_must_each_be_present() {
        for (field, encoded) in [
            (
                "selected",
                r#"{"desk_state":{"version":1,"revision":0,"filter":"all","scroll":0,"scroll_anchor":null,"density":"auto"}}"#,
            ),
            (
                "scroll_anchor",
                r#"{"desk_state":{"version":1,"revision":0,"filter":"all","selected":null,"scroll":0,"density":"auto"}}"#,
            ),
        ] {
            let error = DeskState::parse_ui(encoded).unwrap_err();
            assert!(error.starts_with("desk_state_corrupt:"), "{error}");
            assert!(error.contains(field), "{error}");
        }
    }

    #[test]
    fn parse_ui_shape_size_and_syntax_errors_are_corruption() {
        for encoded in ["null", "[]", "not-json"] {
            assert!(
                DeskState::parse_ui(encoded)
                    .unwrap_err()
                    .starts_with("desk_state_corrupt:"),
                "{encoded}"
            );
        }
    }

    #[test]
    fn malformed_present_legacy_fields_are_corrupt() {
        for encoded in [
            r#"{"filter":null}"#,
            r#"{"filter":"later"}"#,
            r#"{"selected":7}"#,
            r#"{"selected":""}"#,
            r#"{"scroll":-1}"#,
            r#"{"scroll":100001}"#,
        ] {
            assert!(
                DeskState::parse_ui(encoded)
                    .unwrap_err()
                    .starts_with("desk_state_corrupt:"),
                "{encoded}"
            );
        }
    }

    #[test]
    fn density_and_anchor_round_trip() {
        for (density, anchor) in [
            (Density::Auto, None),
            (Density::Dense, Some("agent:remote::run")),
            (Density::Comfortable, Some("group:repo/path:worktree-1")),
        ] {
            let state = DeskState {
                revision: 9,
                density,
                scroll_anchor: anchor.map(str::to_owned),
                ..DeskState::default()
            };
            let mut ui = Map::new();
            ui.insert(NAMESPACE.into(), state.encode());
            assert_eq!(DeskState::from_ui(&ui).unwrap(), state);
        }
    }

    #[test]
    fn bounds_and_anchor_alphabet_are_enforced() {
        let invalid = [
            DeskState {
                selected: Some(String::new()),
                ..DeskState::default()
            },
            DeskState {
                selected: Some("x".repeat(MAX_TEXT_BYTES + 1)),
                ..DeskState::default()
            },
            DeskState {
                selected: Some("bad\nagent".into()),
                ..DeskState::default()
            },
            DeskState {
                scroll: MAX_SCROLL + 1,
                ..DeskState::default()
            },
            DeskState {
                scroll_anchor: Some("group:bad key".into()),
                ..DeskState::default()
            },
            DeskState {
                scroll_anchor: Some("agent:".into()),
                ..DeskState::default()
            },
        ];
        for state in invalid {
            assert!(
                state
                    .validate()
                    .unwrap_err()
                    .starts_with("desk_state_corrupt:")
            );
        }
        assert!(
            DeskState {
                selected: Some("é".repeat(MAX_TEXT_BYTES / 2)),
                ..DeskState::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn complete_ui_budget_is_enforced() {
        let overhead = serde_json::to_vec(&json!({"future": ""})).unwrap().len();
        let encoded = serde_json::to_string(&json!({
            "future": "x".repeat(MAX_UI_BYTES - overhead + 1)
        }))
        .unwrap();
        assert!(encoded.len() > MAX_UI_BYTES);
        assert_eq!(
            DeskState::parse_ui(&encoded).unwrap_err(),
            format!("desk_state_corrupt: agent UI state exceeds {MAX_UI_BYTES} bytes")
        );
    }
}
