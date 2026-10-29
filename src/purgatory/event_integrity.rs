//! Audit checkpoint payloads without restoring them or touching Git paths.
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::PurgatoryState;
use crate::nostr::lifecycle::event_integrity::{inspect_event, ScanStats};

pub(crate) struct CheckpointAudit {
    path: PathBuf,
    state: Option<PurgatoryState>,
}

impl CheckpointAudit {
    pub fn load(path: &Path) -> Result<Self> {
        let state = match std::fs::read(path) {
            Ok(bytes) => {
                let state: PurgatoryState = serde_json::from_slice(&bytes)?;
                anyhow::ensure!(
                    state.version == 1,
                    "unsupported purgatory checkpoint version"
                );
                Some(state)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            path: path.into(),
            state,
        })
    }

    pub fn inspect(&self, output: &mut dyn Write) -> Result<ScanStats> {
        let mut stats = ScanStats::default();
        if let Some(state) = &self.state {
            for event in state
                .announcement_purgatory
                .values()
                .map(|entry| &entry.event)
                .chain(
                    state
                        .state_events
                        .values()
                        .flatten()
                        .map(|entry| &entry.event),
                )
                .chain(
                    state
                        .pr_events
                        .values()
                        .filter_map(|entry| entry.event.as_ref()),
                )
            {
                inspect_event(event, "purgatory", &mut stats, output)?;
            }
        }
        Ok(stats)
    }

    pub fn purge(&mut self) -> Result<usize> {
        let Some(state) = &mut self.state else {
            return Ok(0);
        };
        let before = serde_json::to_vec(state)?;
        state
            .announcement_purgatory
            .retain(|_, entry| entry.event.verify().is_ok());
        state.state_events.retain(|_, entries| {
            entries.retain(|entry| entry.event.verify().is_ok());
            !entries.is_empty()
        });
        state.pr_events.retain(|_, entry| {
            entry
                .event
                .as_ref()
                .is_none_or(|event| event.verify().is_ok())
        });
        // No payload remains for these decisions, so authenticity cannot be
        // established. Reset them to allow verified recovery after restart.
        let reset = state.expired_events.len();
        state.expired_events.clear();
        let after = serde_json::to_vec(state)?;
        if before != after {
            crate::atomic_file::write(&self.path, &after)?;
        }
        Ok(reset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::*;

    #[test]
    fn checkpoint_audit_preserves_valid_payloads_placeholders_and_timestamps() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("purgatory-state.json");
        let valid = EventBuilder::new(Kind::RepoState, "valid")
            .finalize(&Keys::generate())
            .unwrap();
        let mut forged = valid.clone();
        forged.content = "forged".into();
        let entry = |event: &Event| {
            serde_json::json!({
                "event": event, "identifier": "repo", "author": event.pubkey,
                "created_at_offset_secs": 1, "expires_at_offset_secs": 100,
            })
        };
        let original = serde_json::json!({
            "version": 1, "saved_at": {"secs_since_epoch": 100, "nanos_since_epoch": 0},
            "state_events": {"repo": [entry(&valid), entry(&forged)]},
            "pr_events": {"placeholder": {"event": null, "commit": "abc", "created_at_offset_secs": 2, "expires_at_offset_secs": 120}},
            "expired_events": {(valid.id.to_hex()): {"secs_since_epoch": 100, "nanos_since_epoch": 0}},
        });
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let mut audit = CheckpointAudit::load(&path).unwrap();
        let stats = audit.inspect(&mut Vec::new()).unwrap();
        assert_eq!((stats.checked, stats.invalid), (2, 1));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        audit.purge().unwrap();
        let after: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(after["saved_at"], original["saved_at"]);
        assert_eq!(after["state_events"]["repo"].as_array().unwrap().len(), 1);
        assert_eq!(
            after["state_events"]["repo"][0]["event"],
            original["state_events"]["repo"][0]["event"]
        );
        assert!(after["pr_events"]["placeholder"]["event"].is_null());
        assert_eq!(after["expired_events"], serde_json::json!({}));
        let before_second = std::fs::read(&path).unwrap();
        audit.purge().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before_second);
    }

    #[test]
    fn checkpoint_audit_fails_closed_on_unknown_version() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("purgatory-state.json");
        std::fs::write(&path, r#"{"version":2,"saved_at":{"secs_since_epoch":0,"nanos_since_epoch":0},"state_events":{},"pr_events":{},"expired_events":{}}"#).unwrap();
        assert!(CheckpointAudit::load(&path).is_err());
    }
}
