//! Read the authoritative lifecycle metadata needed by blob retention.
//! Lookup errors must remain errors: they are never evidence for releasing data.

use super::{
    HoldingStore, ReplaceableHistoryStore, HISTORY_CAPTURED_AT_TAG, HISTORY_METADATA_KIND,
    HOLDING_METADATA_KIND,
};
use nostr_sdk::prelude::{Event, EventId, Filter, Kind, SingleLetterTag, Timestamp};

impl HoldingStore {
    pub(crate) async fn blob_event(
        &self,
        id: EventId,
    ) -> anyhow::Result<Option<(Event, Timestamp)>> {
        let Some(event) = self.db.event_by_id(&id).await? else {
            return Ok(None);
        };
        if event.kind.as_u16() == HOLDING_METADATA_KIND {
            return Ok(None);
        }
        let metadata = self
            .db
            .query(
                Filter::new()
                    .kind(Kind::from(HOLDING_METADATA_KIND))
                    .custom_tag(SingleLetterTag::LOWERCASE_E, id.to_hex()),
            )
            .await?;
        let since = metadata
            .iter()
            .filter_map(Self::parse_holding_deleted_at)
            .max()
            .ok_or_else(|| anyhow::anyhow!("Held event {id} has no lifecycle timestamp"))?;
        Ok(Some((event, since)))
    }

    pub(crate) async fn blob_items(&self) -> anyhow::Result<Vec<(EventId, Timestamp)>> {
        Ok(self.db.negentropy_items(Filter::new()).await?)
    }
}

impl ReplaceableHistoryStore {
    pub(crate) async fn blob_event(
        &self,
        id: EventId,
    ) -> anyhow::Result<Option<(Event, Timestamp)>> {
        let Some(event) = self.db.event_by_id(&id).await? else {
            return Ok(None);
        };
        if event.kind.as_u16() == HISTORY_METADATA_KIND {
            return Ok(None);
        }
        let metadata = self
            .db
            .query(
                Filter::new()
                    .kind(Kind::from(HISTORY_METADATA_KIND))
                    .custom_tag(SingleLetterTag::LOWERCASE_E, id.to_hex()),
            )
            .await?;
        // superseded-at is the original event's creation time in the history
        // store; captured-at records the actual replacement observed here.
        let superseded = metadata
            .iter()
            .filter_map(|row| {
                row.tags.iter().find_map(|tag| {
                    let parts = tag.as_slice();
                    (parts.len() >= 2 && parts[0] == HISTORY_CAPTURED_AT_TAG)
                        .then(|| parts[1].parse::<u64>().ok().map(Timestamp::from_secs))
                        .flatten()
                })
            })
            .max()
            .ok_or_else(|| anyhow::anyhow!("History event {id} has no capture timestamp"))?;
        Ok(Some((event, superseded)))
    }

    pub(crate) async fn blob_items(&self) -> anyhow::Result<Vec<(EventId, Timestamp)>> {
        Ok(self.db.negentropy_items(Filter::new()).await?)
    }
}
