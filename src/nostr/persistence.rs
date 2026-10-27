//! Central persistence hooks for accepted GRASP events.
//!
//! Admission persists accepted events before returning success to the relay
//! builder. Sync/hot-cache and purgatory promotion also use this facade; the
//! write-policy owner journals transient failures for bounded background retry.

use nostr_sdk::prelude::{Event, RejectedReason, SaveEventStatus};

use crate::nostr::SharedDatabase;

/// Where an accepted event is being prepared/saved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveContext {
    /// Websocket/local relay path, saved before policy reports acceptance.
    DirectWritePolicyAcceptance,
    /// Event accepted while consuming a remote relay subscription.
    RelaySync,
    /// Event accepted during rejected hot-cache reprocessing.
    HotCacheReprocess,
}

/// Durable outcome of saving an event that already passed write policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedEventSaveOutcome {
    /// The database inserted the event.
    Saved,
    /// The exact event is already stored.
    ///
    /// Write-policy admission may intentionally pre-save an event when
    /// subsequent policy work needs to query it. Callers that established the
    /// event was absent before admission must still run their post-save hooks.
    Duplicate,
    /// The database retained a newer replaceable event instead.
    Replaced,
}

/// A definitive backend rejection, as opposed to a transient write error.
#[derive(Debug)]
pub(crate) struct SaveRejected(pub RejectedReason);
impl std::fmt::Display for SaveRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "database rejected event: {:?}", self.0)
    }
}
impl std::error::Error for SaveRejected {}

/// Nostr-owned facade for accepted-event persistence side effects.
pub struct EventPersistence<'a> {
    database: &'a SharedDatabase,
}

impl<'a> EventPersistence<'a> {
    pub fn new(database: &'a SharedDatabase) -> Self {
        Self { database }
    }

    /// Save an already-accepted event to the main database via the central
    /// persistence path.
    pub async fn save_accepted_event(
        &self,
        event: &Event,
        context: SaveContext,
    ) -> anyhow::Result<AcceptedEventSaveOutcome> {
        let status = self
            .database
            .save_event(event)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to save accepted event {}: {e}", event.id))?;

        let outcome = match status {
            SaveEventStatus::Success => AcceptedEventSaveOutcome::Saved,
            SaveEventStatus::Rejected(RejectedReason::Duplicate) => {
                AcceptedEventSaveOutcome::Duplicate
            }
            SaveEventStatus::Rejected(RejectedReason::Replaced) => {
                AcceptedEventSaveOutcome::Replaced
            }
            SaveEventStatus::Rejected(reason) => {
                return Err(SaveRejected(reason).into());
            }
        };

        tracing::trace!(
            event_id = %event.id,
            kind = event.kind.as_u16(),
            ?context,
            ?outcome,
            "Applied accepted event to main database"
        );

        Ok(outcome)
    }
}
