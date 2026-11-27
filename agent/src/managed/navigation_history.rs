//! Pure, bounded Back/Forward and recent-navigation state.
//!
//! Persistence and focus are owned by callers. This module only validates and
//! transforms one versioned JSON value.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;

const VERSION: u32 = 1;
const MAX_ENTRIES: usize = 32;
const MAX_SERIALIZED_BYTES: usize = 3_072;
const MAX_LABEL_BYTES: usize = 128;
const MAX_ENDPOINT_BYTES: usize = 256;
const MAX_RUN_BYTES: usize = 128;

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Locator {
    Native {
        boot: String,
        session_id: String,
        window_id: String,
        window_link_id: String,
        pane_id: String,
        generation: String,
    },
    Agent {
        endpoint_key: String,
        boot: String,
        pane_id: String,
        generation: String,
        run: String,
    },
}

impl Locator {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Native {
                boot,
                session_id,
                window_id,
                window_link_id,
                pane_id,
                generation,
            } => {
                valid_boot(boot)?;
                valid_prefixed_u32(session_id, '$', "session ID")?;
                valid_prefixed_u32(window_id, '@', "window ID")?;
                valid_link(window_link_id)?;
                valid_prefixed_u32(pane_id, '%', "pane ID")?;
                valid_generation(generation)?;
            }
            Self::Agent {
                endpoint_key,
                boot,
                pane_id,
                generation,
                run,
            } => {
                bounded_text(endpoint_key, MAX_ENDPOINT_BYTES, "endpoint key")?;
                valid_boot(boot)?;
                valid_prefixed_u32(pane_id, '%', "pane ID")?;
                valid_generation(generation)?;
                bounded_text(run, MAX_RUN_BYTES, "run")?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Visit {
    pub(crate) label: String,
    pub(crate) locator: Locator,
}

impl Visit {
    fn validate(&self) -> Result<(), String> {
        bounded_text(&self.label, MAX_LABEL_BYTES, "label")?;
        self.locator.validate()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct History {
    pub(crate) version: u32,
    pub(crate) revision: u64,
    pub(crate) entries: Vec<Visit>,
    pub(crate) cursor: Option<usize>,
    /// Timeline indices in most-recently-used order.
    pub(crate) recent_order: Vec<usize>,
}

impl Default for History {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            entries: Vec::new(),
            cursor: None,
            recent_order: Vec::new(),
        }
    }
}

impl History {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let history: Self = serde_json::from_value(value)
            .map_err(|error| format!("navigation_history_corrupt: {error}"))?;
        history.validate()?;
        Ok(history)
    }

    pub(crate) fn encode(&self) -> Value {
        serde_json::to_value(self).expect("navigation history serialization is infallible")
    }

    /// Record a successful navigation. `from` seeds the actual initial view
    /// only when the timeline is empty.
    pub(crate) fn append(&mut self, from: Option<Visit>, target: Visit) -> Result<(), String> {
        if let Some(from) = &from {
            from.validate()?;
        }
        target.validate()?;
        self.validate()?;

        let mut next = self.clone();
        if next.entries.is_empty() {
            if let Some(from) = from {
                next.entries.push(from);
                next.cursor = Some(0);
                next.recent_order.push(0);
            }
        }

        match next.cursor {
            Some(cursor) if next.entries[cursor].locator == target.locator => {
                next.entries[cursor] = target;
                next.promote(cursor);
            }
            Some(cursor) => {
                next.entries.truncate(cursor + 1);
                next.recent_order.retain(|index| *index <= cursor);
                next.entries.push(target);
                let index = next.entries.len() - 1;
                next.cursor = Some(index);
                next.promote(index);
            }
            None => {
                next.entries.push(target);
                let index = next.entries.len() - 1;
                next.cursor = Some(index);
                next.promote(index);
            }
        }
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or("navigation_history_corrupt: revision overflow")?;
        next.enforce_retention()?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Move the cursor after a successful focus of one previously returned
    /// candidate. The revision and locator are the caller's CAS evidence.
    pub(crate) fn traverse(
        &mut self,
        expected_revision: u64,
        index: usize,
        expected_locator: &Locator,
    ) -> Result<(), String> {
        expected_locator.validate()?;
        self.validate()?;
        if self.revision != expected_revision {
            return Err("revision_mismatch: navigation history changed".into());
        }
        let visit = self
            .entries
            .get(index)
            .ok_or("identity_mismatch: navigation history candidate no longer exists")?;
        if &visit.locator != expected_locator {
            return Err("identity_mismatch: navigation history candidate changed".into());
        }

        let mut next = self.clone();
        next.cursor = Some(index);
        next.promote(index);
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or("navigation_history_corrupt: revision overflow")?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Candidates nearest the cursor first. Callers may skip stale locators
    /// after resolving them against a fresh inventory.
    pub(crate) fn candidates(&self, backward: bool) -> Vec<(usize, Visit)> {
        let Some(cursor) = self.cursor.filter(|cursor| *cursor < self.entries.len()) else {
            return Vec::new();
        };
        if backward {
            (0..cursor)
                .rev()
                .filter_map(|index| self.entries.get(index).cloned().map(|visit| (index, visit)))
                .collect()
        } else {
            (cursor.saturating_add(1)..self.entries.len())
                .filter_map(|index| self.entries.get(index).cloned().map(|visit| (index, visit)))
                .collect()
        }
    }

    /// Newest visits first, with repeated locators represented by their most
    /// recent label. The timeline itself is never reordered.
    pub(crate) fn recent(&self) -> Vec<Visit> {
        let mut seen = HashSet::new();
        self.recent_order
            .iter()
            .filter_map(|index| self.entries.get(*index))
            .filter(|visit| seen.insert(visit.locator.clone()))
            .cloned()
            .collect()
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != VERSION {
            return Err(format!(
                "navigation_history_unsupported: version {} is not supported",
                self.version
            ));
        }
        if self.entries.len() > MAX_ENTRIES {
            return Err(format!(
                "navigation_history_corrupt: history exceeds {MAX_ENTRIES} entries"
            ));
        }
        match (self.entries.is_empty(), self.cursor) {
            (true, None) => {}
            (false, Some(cursor)) if cursor < self.entries.len() => {}
            _ => return Err(corrupt_cursor()),
        }
        if self.recent_order.len() != self.entries.len() || self.recent_order.len() > MAX_ENTRIES {
            return Err(
                "navigation_history_corrupt: recent order must cover the timeline exactly".into(),
            );
        }
        let mut recent = HashSet::new();
        if self
            .recent_order
            .iter()
            .any(|index| *index >= self.entries.len() || !recent.insert(*index))
        {
            return Err("navigation_history_corrupt: recent order is invalid".into());
        }
        for visit in &self.entries {
            visit.validate()?;
        }
        if serialized_len(self)? > MAX_SERIALIZED_BYTES {
            return Err(format!(
                "navigation_history_corrupt: history exceeds {MAX_SERIALIZED_BYTES} bytes"
            ));
        }
        Ok(())
    }

    fn enforce_retention(&mut self) -> Result<(), String> {
        while self.entries.len() > MAX_ENTRIES || serialized_len(self)? > MAX_SERIALIZED_BYTES {
            let cursor = self.cursor.ok_or_else(corrupt_cursor)?;
            if cursor == 0 || self.entries.len() <= 1 {
                return Err(
                    "navigation_history_corrupt: current visit exceeds the history budget".into(),
                );
            }
            self.entries.remove(0);
            self.cursor = Some(cursor - 1);
            self.recent_order.retain(|index| *index != 0);
            for index in &mut self.recent_order {
                *index -= 1;
            }
        }
        Ok(())
    }

    fn promote(&mut self, index: usize) {
        self.recent_order.retain(|candidate| *candidate != index);
        self.recent_order.insert(0, index);
    }
}

fn serialized_len(history: &History) -> Result<usize, String> {
    serde_json::to_vec(history)
        .map(|encoded| encoded.len())
        .map_err(|error| format!("navigation_history_corrupt: encoding history: {error}"))
}

fn corrupt_cursor() -> String {
    "navigation_history_corrupt: cursor does not identify an entry".into()
}

fn bounded_text(value: &str, maximum: usize, field: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
        Err(format!(
            "navigation_history_corrupt: {field} must be 1-{maximum} bytes without controls"
        ))
    } else {
        Ok(())
    }
}

fn valid_boot(value: &str) -> Result<(), String> {
    if value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
    {
        Ok(())
    } else {
        Err("navigation_history_corrupt: boot identity is invalid".into())
    }
}

fn valid_prefixed_u32(value: &str, prefix: char, field: &str) -> Result<(), String> {
    let valid = value
        .strip_prefix(prefix)
        .filter(|number| {
            !number.is_empty()
                && number.len() <= 10
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|number| number.parse::<u32>().ok())
        .is_some();
    if valid {
        Ok(())
    } else {
        Err(format!("navigation_history_corrupt: {field} is invalid"))
    }
}

fn valid_link(value: &str) -> Result<(), String> {
    let valid = value
        .strip_prefix('l')
        .filter(|number| {
            !number.is_empty()
                && number.len() <= 20
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
        .and_then(|number| number.parse::<u64>().ok())
        .is_some_and(|number| number != 0);
    if valid {
        Ok(())
    } else {
        Err("navigation_history_corrupt: window link ID is invalid".into())
    }
}

fn valid_generation(value: &str) -> Result<(), String> {
    if !value.is_empty()
        && value.len() <= 20
        && value.bytes().all(|byte| byte.is_ascii_digit())
        && value.parse::<u64>().is_ok()
    {
        Ok(())
    } else {
        Err("navigation_history_corrupt: PTY generation is invalid".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BOOT_A: &str = "01234567-89ab-4def-8123-456789abcdef";
    const BOOT_B: &str = "11234567-89ab-4def-8123-456789abcdef";

    fn native(boot: &str, number: u32) -> Locator {
        Locator::Native {
            boot: boot.into(),
            session_id: format!("${number}"),
            window_id: format!("@{number}"),
            window_link_id: format!("l{}", u64::from(number) + 1),
            pane_id: format!("%{number}"),
            generation: number.to_string(),
        }
    }

    fn agent(number: u32) -> Locator {
        Locator::Agent {
            endpoint_key: "local".into(),
            boot: BOOT_A.into(),
            pane_id: format!("%{number}"),
            generation: number.to_string(),
            run: format!("run-{number}"),
        }
    }

    fn visit(label: &str, locator: Locator) -> Visit {
        Visit {
            label: label.into(),
            locator,
        }
    }

    #[test]
    fn back_forward_and_new_branch_preserve_a_real_timeline() {
        let a = visit("A", native(BOOT_A, 1));
        let b = visit("B", native(BOOT_A, 2));
        let c = visit("C", native(BOOT_A, 3));
        let d = visit("D", native(BOOT_A, 4));
        let mut history = History::default();

        history.append(Some(a.clone()), b.clone()).unwrap();
        history.append(None, c.clone()).unwrap();
        assert_eq!(history.entries, [a.clone(), b.clone(), c.clone()]);
        assert_eq!(history.cursor, Some(2));
        assert_eq!(history.recent(), vec![c.clone(), b.clone(), a.clone()]);
        assert_eq!(
            history.candidates(true),
            vec![(1, b.clone()), (0, a.clone())]
        );

        history.traverse(history.revision, 1, &b.locator).unwrap();
        assert_eq!(history.recent(), vec![b.clone(), c.clone(), a.clone()]);
        history.traverse(history.revision, 0, &a.locator).unwrap();
        assert_eq!(history.recent(), vec![a.clone(), b.clone(), c.clone()]);
        history.traverse(history.revision, 1, &b.locator).unwrap();
        assert_eq!(history.recent(), vec![b.clone(), a.clone(), c.clone()]);
        assert_eq!(history.candidates(false), vec![(2, c)]);
        history.append(None, d.clone()).unwrap();
        assert_eq!(history.entries, [a.clone(), b.clone(), d.clone()]);
        assert_eq!(history.cursor, Some(2));
        assert!(history.candidates(false).is_empty());
        assert_eq!(history.recent(), vec![d, b, a]);
    }

    #[test]
    fn strict_schema_and_identifiers_reject_corrupt_state() {
        assert_eq!(History::parse(Value::Null).unwrap(), History::default());
        let unsupported =
            json!({"version":2,"revision":0,"entries":[],"cursor":null,"recent_order":[]});
        assert!(
            History::parse(unsupported)
                .unwrap_err()
                .starts_with("navigation_history_unsupported:")
        );
        let unknown =
            json!({"version":1,"revision":0,"entries":[],"cursor":null,"recent_order":[],"x":1});
        assert!(History::parse(unknown).is_err());
        let unknown_locator = json!({
            "version":1,"revision":0,"cursor":0,"recent_order":[0],
            "entries":[{"label":"x","locator":{"kind":"agent","endpoint_key":"local",
                "boot":BOOT_A,"pane_id":"%1","generation":"1","run":"run-1","x":1}}]
        });
        assert!(History::parse(unknown_locator).is_err());

        for locator in [
            json!({"kind":"native","boot":"bad","session_id":"$1","window_id":"@1","window_link_id":"l1","pane_id":"%1","generation":"1"}),
            json!({"kind":"native","boot":BOOT_A,"session_id":"1","window_id":"@1","window_link_id":"l1","pane_id":"%1","generation":"1"}),
            json!({"kind":"native","boot":BOOT_A,"session_id":"$1","window_id":"@1","window_link_id":"l0","pane_id":"%1","generation":"1"}),
            json!({"kind":"native","boot":BOOT_A,"session_id":"$1","window_id":"@1","window_link_id":"l1","pane_id":"%1","generation":"18446744073709551616"}),
        ] {
            let value = json!({"version":1,"revision":0,"entries":[{"label":"x","locator":locator}],"cursor":0,"recent_order":[0]});
            assert!(History::parse(value).is_err());
        }

        let mut valid = History::default();
        valid
            .append(Some(visit("a", agent(1))), visit("b", agent(2)))
            .unwrap();
        for order in [json!([0]), json!([0, 0]), json!([0, 2])] {
            let mut encoded = valid.encode();
            encoded["recent_order"] = order;
            assert!(History::parse(encoded).is_err());
        }
    }

    #[test]
    fn same_numeric_identity_on_another_boot_is_distinct() {
        let a = visit("old boot", native(BOOT_A, 7));
        let b = visit("new boot", native(BOOT_B, 7));
        let mut history = History::default();
        history.append(Some(a.clone()), b.clone()).unwrap();
        assert_eq!(history.entries, [a.clone(), b.clone()]);
        assert_eq!(history.recent(), vec![b, a]);
    }

    #[test]
    fn retention_enforces_count_and_serialized_byte_limits() {
        let mut history = History::default();
        for number in 1..=60 {
            history
                .append(None, visit(&"x".repeat(128), agent(number)))
                .unwrap();
        }
        assert!(history.entries.len() <= MAX_ENTRIES);
        assert!(serialized_len(&history).unwrap() <= MAX_SERIALIZED_BYTES);
        assert_eq!(history.cursor, Some(history.entries.len() - 1));
        assert_eq!(history.entries.last().unwrap().locator, agent(60));
        assert!(
            !history
                .entries
                .iter()
                .any(|entry| entry.locator == agent(1))
        );

        let entries = (0..=MAX_ENTRIES)
            .map(|number| visit("x", agent(number as u32)))
            .collect::<Vec<_>>();
        let oversized = History {
            version: VERSION,
            revision: 0,
            cursor: Some(entries.len() - 1),
            recent_order: (0..entries.len()).rev().collect(),
            entries,
        };
        assert!(oversized.validate().unwrap_err().contains("32 entries"));
    }

    #[test]
    fn stale_traversal_rejects_without_mutating() {
        let a = visit("A", agent(1));
        let b = visit("B", agent(2));
        let mut history = History::default();
        history.append(Some(a.clone()), b.clone()).unwrap();
        let before = history.clone();
        assert!(
            history
                .traverse(history.revision + 1, 0, &a.locator)
                .unwrap_err()
                .starts_with("revision_mismatch:")
        );
        assert_eq!(history, before);
        assert!(
            history
                .traverse(history.revision, 0, &b.locator)
                .unwrap_err()
                .starts_with("identity_mismatch:")
        );
        assert_eq!(history, before);
    }

    #[test]
    fn consecutive_duplicate_locator_coalesces_and_recent_deduplicates() {
        let a = agent(1);
        let b = agent(2);
        let mut history = History::default();
        history
            .append(None, visit("first label", a.clone()))
            .unwrap();
        history
            .append(None, visit("latest label", a.clone()))
            .unwrap();
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].label, "latest label");
        history.append(None, visit("B", b.clone())).unwrap();
        history.append(None, visit("A again", a.clone())).unwrap();
        let timeline = history.entries.clone();
        assert_eq!(history.recent(), vec![visit("A again", a), visit("B", b)]);
        assert_eq!(history.entries, timeline);

        let mut with_forward = History::default();
        let first = visit("first", agent(3));
        let middle = visit("middle", agent(4));
        let last = visit("last", agent(5));
        with_forward.append(Some(first), middle.clone()).unwrap();
        with_forward.append(None, last.clone()).unwrap();
        with_forward
            .traverse(with_forward.revision, 1, &middle.locator)
            .unwrap();
        with_forward
            .append(None, visit("middle relabeled", middle.locator))
            .unwrap();
        assert_eq!(with_forward.entries.len(), 3);
        assert_eq!(with_forward.candidates(false), vec![(2, last)]);

        let encoded = history.encode();
        assert_eq!(History::parse(encoded).unwrap(), history);
    }
}
