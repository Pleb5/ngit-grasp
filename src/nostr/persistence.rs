//! Central persistence hooks for accepted GRASP events.
//!
//! The normal websocket write path is persisted by `nostr-relay-builder` after
//! `WritePolicyResult::Accept`, while sync/hot-cache paths save directly. This
//! module provides the direct accepted-event save facade for paths outside the
//! relay builder.

use nostr_sdk::prelude::Event;

use crate::nostr::SharedDatabase;

/// Where an accepted event is being prepared/saved from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveContext {
    /// Websocket/local relay path. The database save happens outside this crate
    /// after the write policy returns `Accept`.
    DirectWritePolicyAcceptance,
    /// Placeholder-backed event finalized while its reservation is held.
    DirectWritePolicyFinalization,
    /// Event accepted while consuming a remote relay subscription.
    RelaySync,
    /// Event accepted during rejected hot-cache reprocessing.
    HotCacheReprocess,
}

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
    ) -> anyhow::Result<()> {
        let save_status = self
            .database
            .save_event(event)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to save accepted event {}: {e}", event.id))?;

        match self.database.event_by_id(&event.id).await {
            Ok(Some(stored)) if stored == *event => {}
            Ok(_) => {
                return Err(anyhow::anyhow!(
                    "Accepted event {} is absent after database save returned {:?}",
                    event.id,
                    save_status
                ));
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "Failed to verify accepted event {} after database save returned {:?}: {}",
                    event.id,
                    save_status,
                    e
                ));
            }
        }

        tracing::trace!(
            event_id = %event.id,
            kind = event.kind.as_u16(),
            save_status = ?save_status,
            ?context,
            "Saved accepted event to main database"
        );

        Ok(())
    }
}
