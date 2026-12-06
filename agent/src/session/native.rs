//! Provider identity kept separately from a command line so automatic restore
//! can use durable managed launch rather than typing into an interactive shell.

use crate::{managed::Agent, providers};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeResume {
    pub name: String,
    pub provider: String,
    pub session_ref: String,
    pub original_args: Option<Vec<String>>,
    pub boot: String,
    pub generation: String,
    pub run: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
}

impl NativeResume {
    pub fn capture(agent: &Agent) -> Option<Self> {
        if agent.process != "running" || agent.stale {
            return None;
        }
        let saved = Self {
            name: agent.name.clone(),
            provider: agent.provider.clone(),
            session_ref: agent.session_id.clone()?,
            original_args: agent.original_launch_args().map(<[String]>::to_vec),
            boot: agent.boot.clone(),
            generation: agent.generation.clone(),
            run: agent.run.clone(),
            pending: false,
        };
        saved.validate().ok()?;
        Some(saved)
    }

    pub fn resume_argv(&self) -> Result<Vec<String>, String> {
        let argv = providers::resume(&self.provider, &self.session_ref)?;
        if !super::safe_argv(&argv) {
            return Err("invalid saved native resume arguments".into());
        }
        Ok(argv)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty()
            || self.name.len() > 32
            || !self.name.as_bytes()[0].is_ascii_lowercase()
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
            || [
                &self.provider,
                &self.session_ref,
                &self.boot,
                &self.generation,
                &self.run,
            ]
            .iter()
            .any(|s| s.is_empty() || s.len() > super::MAX_TEXT || s.chars().any(char::is_control))
        {
            return Err("invalid saved native identity".into());
        }
        if let Some(args) = &self.original_args
            && (args.len() > super::MAX_ARGS || args.iter().any(|arg| super::plain(arg).is_none()))
        {
            return Err("invalid saved original arguments".into());
        }
        self.resume_argv().map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_reference_preserves_literal_args_and_rejects_control_input() {
        let mut saved = NativeResume {
            name: "builder".into(),
            provider: "codex".into(),
            session_ref: "native-1".into(),
            original_args: Some(vec!["--model".into(), "a model".into()]),
            boot: "boot-1".into(),
            generation: "1".into(),
            run: "run-1".into(),
            pending: false,
        };
        saved.validate().unwrap();
        let argv = saved.resume_argv().unwrap();
        assert!(!argv.contains(&"a model".into()));
        assert_eq!(
            saved.original_args.as_deref().unwrap(),
            &["--model", "a model"]
        );
        let back: NativeResume =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(saved, back);
        saved.original_args = Some(vec!["a\nb".into()]);
        assert!(saved.validate().is_err());
        saved.original_args = None;
        saved.provider = "unrecognized".into();
        assert!(saved.validate().is_err());
    }
}
