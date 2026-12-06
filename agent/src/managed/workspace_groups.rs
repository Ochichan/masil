//! Pure presentation metadata for workspace grouping.
//!
//! Callers derive stable keys and own persistence. This module performs no
//! discovery, navigation, registry access, or other I/O.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

const VERSION: u32 = 1;
const MAX_ITEMS: usize = 32;
const MAX_KEY_BYTES: usize = 256;
const MAX_LABEL_BYTES: usize = 128;
const MAX_SERIALIZED_BYTES: usize = 8_192;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GroupMode {
    Off,
    Project,
    Worktree,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preference {
    pub(crate) key: String,
    pub(crate) label: Option<String>,
    pub(crate) collapsed: bool,
}

impl Preference {
    fn validate(&self) -> Result<(), String> {
        validate_key(&self.key)?;
        if let Some(label) = &self.label {
            validate_label(label)?;
        }
        Ok(())
    }

    fn empty(&self) -> bool {
        self.label.is_none() && !self.collapsed
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct State {
    pub(crate) version: u32,
    pub(crate) revision: u64,
    pub(crate) mode: GroupMode,
    pub(crate) preferences: Vec<Preference>,
    pub(crate) pinned: Vec<String>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            mode: GroupMode::Project,
            preferences: Vec::new(),
            pinned: Vec::new(),
        }
    }
}

impl State {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let state: Self = serde_json::from_value(value)
            .map_err(|error| format!("workspace_groups_corrupt: {error}"))?;
        state.validate()?;
        Ok(state)
    }

    pub(crate) fn encode(&self) -> Value {
        serde_json::to_value(self).expect("workspace group serialization is infallible")
    }

    pub(crate) fn set_mode(
        &mut self,
        expected_revision: u64,
        mode: GroupMode,
    ) -> Result<(), String> {
        self.mutate(expected_revision, move |next| {
            next.mode = mode;
            Ok(())
        })
    }

    pub(crate) fn set_collapsed(
        &mut self,
        expected_revision: u64,
        key: &str,
        collapsed: bool,
    ) -> Result<(), String> {
        validate_key(key)?;
        self.mutate(expected_revision, |next| {
            let preference = next.preference_mut_or_insert(key);
            preference.collapsed = collapsed;
            next.remove_empty_preference(key);
            Ok(())
        })
    }

    pub(crate) fn rename(
        &mut self,
        expected_revision: u64,
        key: &str,
        label: Option<String>,
    ) -> Result<(), String> {
        validate_key(key)?;
        if let Some(label) = &label {
            validate_label(label)?;
        }
        self.mutate(expected_revision, move |next| {
            let preference = next.preference_mut_or_insert(key);
            preference.label = label;
            next.remove_empty_preference(key);
            Ok(())
        })
    }

    pub(crate) fn pin(
        &mut self,
        expected_revision: u64,
        key: &str,
        pinned: bool,
    ) -> Result<(), String> {
        validate_key(key)?;
        self.mutate(expected_revision, |next| {
            if pinned {
                if !next.pinned.iter().any(|candidate| candidate == key) {
                    next.pinned.push(key.to_owned());
                }
            } else {
                next.pinned.retain(|candidate| candidate != key);
            }
            Ok(())
        })
    }

    pub(crate) fn move_pin(
        &mut self,
        expected_revision: u64,
        key: &str,
        index: usize,
    ) -> Result<(), String> {
        validate_key(key)?;
        self.mutate(expected_revision, |next| {
            if index >= next.pinned.len() {
                return Err("workspace_groups_invalid: pin index is out of range".into());
            }
            let current = next
                .pinned
                .iter()
                .position(|candidate| candidate == key)
                .ok_or("workspace_groups_invalid: key is not pinned")?;
            let key = next.pinned.remove(current);
            next.pinned.insert(index, key);
            Ok(())
        })
    }

    pub(crate) fn forget(&mut self, expected_revision: u64, key: &str) -> Result<(), String> {
        validate_key(key)?;
        self.mutate(expected_revision, |next| {
            next.preferences.retain(|preference| preference.key != key);
            next.pinned.retain(|candidate| candidate != key);
            Ok(())
        })
    }

    pub(crate) fn preference(&self, key: &str) -> Option<&Preference> {
        self.preferences
            .iter()
            .find(|preference| preference.key == key)
    }

    pub(crate) fn pinned_rank(&self, key: &str) -> Option<usize> {
        self.pinned.iter().position(|candidate| candidate == key)
    }

    /// Stable keys that still carry presentation metadata, in deterministic
    /// preference order followed by pin-only keys.
    pub(crate) fn keys(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.preferences
            .iter()
            .map(|preference| preference.key.clone())
            .chain(self.pinned.iter().cloned())
            .filter(|key| seen.insert(key.clone()))
            .collect()
    }

    fn mutate<F>(&mut self, expected_revision: u64, change: F) -> Result<(), String>
    where
        F: FnOnce(&mut Self) -> Result<(), String>,
    {
        self.validate()?;
        if self.revision != expected_revision {
            return Err("revision_mismatch: workspace groups changed".into());
        }
        let mut next = self.clone();
        change(&mut next)?;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or("workspace_groups_corrupt: revision overflow")?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn preference_mut_or_insert(&mut self, key: &str) -> &mut Preference {
        if let Some(index) = self
            .preferences
            .iter()
            .position(|preference| preference.key == key)
        {
            return &mut self.preferences[index];
        }
        let index = self.preferences.len();
        self.preferences.push(Preference {
            key: key.to_owned(),
            label: None,
            collapsed: false,
        });
        &mut self.preferences[index]
    }

    fn remove_empty_preference(&mut self, key: &str) {
        self.preferences
            .retain(|preference| preference.key != key || !preference.empty());
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!(
                "workspace_groups_unsupported: version {} is not supported",
                self.version
            ));
        }
        if self.preferences.len() > MAX_ITEMS {
            return Err(format!(
                "workspace_groups_corrupt: more than {MAX_ITEMS} preferences"
            ));
        }
        if self.pinned.len() > MAX_ITEMS {
            return Err(format!(
                "workspace_groups_corrupt: more than {MAX_ITEMS} pins"
            ));
        }
        let mut preference_keys = HashSet::new();
        for preference in &self.preferences {
            preference.validate()?;
            if !preference_keys.insert(&preference.key) {
                return Err("workspace_groups_corrupt: duplicate preference key".into());
            }
        }
        let mut pins = HashSet::new();
        for key in &self.pinned {
            validate_key(key)?;
            if !pins.insert(key) {
                return Err("workspace_groups_corrupt: duplicate pin key".into());
            }
        }
        let encoded = serde_json::to_vec(self)
            .map_err(|error| format!("workspace_groups_corrupt: encoding state: {error}"))?;
        if encoded.len() > MAX_SERIALIZED_BYTES {
            return Err(format!(
                "workspace_groups_corrupt: state exceeds {MAX_SERIALIZED_BYTES} bytes"
            ));
        }
        Ok(())
    }
}

fn validate_key(key: &str) -> Result<(), String> {
    if key.is_empty()
        || key.len() > MAX_KEY_BYTES
        || !key.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'/' | b'-')
        })
    {
        Err(format!(
            "workspace_groups_invalid: key must be 1-{MAX_KEY_BYTES} safe ASCII bytes"
        ))
    } else {
        Ok(())
    }
}

fn validate_label(label: &str) -> Result<(), String> {
    if label.is_empty() || label.len() > MAX_LABEL_BYTES || label.chars().any(char::is_control) {
        Err(format!(
            "workspace_groups_invalid: label must be 1-{MAX_LABEL_BYTES} UTF-8 bytes without controls"
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PROJECT: &str = "local/project/0123456789abcdef";
    const WORKTREE: &str = "local/worktree/42";
    const ENDPOINT: &str = "endpoint/abcdef0123456789";

    #[test]
    fn mode_collapse_and_rename_are_independent() {
        let mut state = State::default();
        assert_eq!(state.mode, GroupMode::Project);
        state.set_mode(0, GroupMode::Worktree).unwrap();
        state.set_collapsed(1, PROJECT, true).unwrap();
        state.rename(2, PROJECT, Some("My Project".into())).unwrap();
        let preference = state.preference(PROJECT).unwrap();
        assert!(preference.collapsed);
        assert_eq!(preference.label.as_deref(), Some("My Project"));

        state.set_collapsed(3, PROJECT, false).unwrap();
        assert_eq!(
            state.preference(PROJECT).unwrap().label.as_deref(),
            Some("My Project")
        );
        state.rename(4, PROJECT, None).unwrap();
        assert!(state.preference(PROJECT).is_none());
        assert_eq!(state.mode, GroupMode::Worktree);
        assert_eq!(state.revision, 5);
    }

    #[test]
    fn pin_order_unpin_and_forget_preserve_explicit_order() {
        let mut state = State::default();
        state.pin(0, PROJECT, true).unwrap();
        state.pin(1, WORKTREE, true).unwrap();
        state.pin(2, ENDPOINT, true).unwrap();
        assert_eq!(state.pinned, [PROJECT, WORKTREE, ENDPOINT]);
        state.move_pin(3, ENDPOINT, 0).unwrap();
        assert_eq!(state.pinned, [ENDPOINT, PROJECT, WORKTREE]);
        assert_eq!(state.pinned_rank(PROJECT), Some(1));

        state.pin(4, PROJECT, false).unwrap();
        assert_eq!(state.pinned, [ENDPOINT, WORKTREE]);
        state.rename(5, WORKTREE, Some("Feature".into())).unwrap();
        state.set_collapsed(6, WORKTREE, true).unwrap();
        assert_eq!(state.keys(), [WORKTREE, ENDPOINT]);
        state.forget(7, WORKTREE).unwrap();
        assert!(state.preference(WORKTREE).is_none());
        assert_eq!(state.pinned, [ENDPOINT]);
        assert_eq!(state.keys(), [ENDPOINT]);
    }

    #[test]
    fn stale_revision_and_invalid_changes_are_atomic() {
        let mut state = State::default();
        state.pin(0, PROJECT, true).unwrap();
        let before = state.clone();
        assert!(
            state
                .set_mode(0, GroupMode::Off)
                .unwrap_err()
                .starts_with("revision_mismatch:")
        );
        assert_eq!(state, before);
        assert!(state.rename(1, PROJECT, Some("".into())).is_err());
        assert_eq!(state, before);
        assert!(state.rename(1, PROJECT, Some("x\n".into())).is_err());
        assert_eq!(state, before);
        assert!(state.pin(1, "unsafe key", true).is_err());
        assert_eq!(state, before);
        assert!(state.move_pin(1, PROJECT, 2).is_err());
        assert_eq!(state, before);
    }

    #[test]
    fn strict_schema_keys_labels_and_bounds_refuse_corrupt_state() {
        assert_eq!(State::parse(Value::Null).unwrap(), State::default());
        assert!(
            State::parse(json!({
                "version":2,"revision":0,"mode":"project","preferences":[],"pinned":[]
            }))
            .unwrap_err()
            .starts_with("workspace_groups_unsupported:")
        );
        assert!(
            State::parse(json!({
                "version":1,"revision":0,"mode":"project","preferences":[],"pinned":[],"x":1
            }))
            .is_err()
        );
        assert!(
            State::parse(json!({
                "version":1,"revision":0,"mode":"project",
                "preferences":[{"key":"bad key","label":null,"collapsed":false}],"pinned":[]
            }))
            .is_err()
        );

        let preferences = (0..=MAX_ITEMS)
            .map(|index| Preference {
                key: format!("local/project/{index}"),
                label: None,
                collapsed: true,
            })
            .collect();
        let too_many = State {
            version: VERSION,
            revision: 0,
            mode: GroupMode::Project,
            preferences,
            pinned: Vec::new(),
        };
        assert!(too_many.validate().unwrap_err().contains("32 preferences"));

        let huge = State {
            version: VERSION,
            revision: 0,
            mode: GroupMode::Project,
            preferences: (0..MAX_ITEMS)
                .map(|index| Preference {
                    key: format!("local/project/{index}/{}", "k".repeat(220)),
                    label: Some("l".repeat(MAX_LABEL_BYTES)),
                    collapsed: true,
                })
                .collect(),
            pinned: Vec::new(),
        };
        assert!(huge.validate().unwrap_err().contains("8192 bytes"));
    }

    #[test]
    fn pin_limit_fails_without_evicting_or_reordering() {
        let mut state = State::default();
        for index in 0..MAX_ITEMS {
            state
                .pin(state.revision, &format!("local/worktree/{index}"), true)
                .unwrap();
        }
        let before = state.clone();
        assert!(
            state
                .pin(state.revision, "local/worktree/overflow", true)
                .is_err()
        );
        assert_eq!(state, before);
    }

    #[test]
    fn serialized_state_roundtrips() {
        let mut state = State::default();
        state.set_mode(0, GroupMode::Off).unwrap();
        state.pin(1, PROJECT, true).unwrap();
        state
            .rename(2, PROJECT, Some("Pinned Project".into()))
            .unwrap();
        state.set_collapsed(3, PROJECT, true).unwrap();
        let encoded = state.encode();
        assert_eq!(State::parse(encoded).unwrap(), state);
    }
}
