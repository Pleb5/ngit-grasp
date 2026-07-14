//! One-time migration for deletion requests stored before ngit-grasp 1.2.
//!
//! Run this with the relay stopped. Dry-run is the default; pass `--execute`
//! only after backing up the relay data directory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use nostr_lmdb::NostrLmdb;
use nostr_relay_builder::prelude::{Event, EventId, Filter, Kind, NostrDatabase};

#[derive(Debug, Parser)]
#[command(about = "Backfill pre-1.2 NIP-09 requests into the tombstone database")]
struct Args {
    /// Main relay LMDB directory.
    #[arg(long, env = "NGIT_RELAY_DATA_PATH", default_value = "./data/relay")]
    relay_data_path: PathBuf,

    /// Write actionable kind-5 requests into <relay-data-path>/tombstones.
    #[arg(long, default_value_t = false)]
    execute: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let main_db = open_lmdb(&args.relay_data_path)
        .await
        .with_context(|| format!("open main LMDB at {}", args.relay_data_path.display()))?;
    let deletion_requests = main_db
        .query(Filter::new().kind(Kind::EventDeletion))
        .await
        .context("query historical kind-5 requests")?;

    let actionable: Vec<Event> = deletion_requests
        .iter()
        .filter(|event| has_actionable_target(event))
        .cloned()
        .collect();

    println!("Relay data: {}", args.relay_data_path.display());
    println!("Historical kind-5 requests: {}", deletion_requests.len());
    println!("Actionable requests: {}", actionable.len());
    println!(
        "Ignored requests without a valid e target or author-owned a target: {}",
        deletion_requests.len().saturating_sub(actionable.len())
    );

    if !args.execute {
        println!("Dry run only. Stop the relay, back up its data, then pass --execute.");
        return Ok(());
    }

    let tombstone_path = args.relay_data_path.join("tombstones");
    std::fs::create_dir_all(&tombstone_path)
        .with_context(|| format!("create {}", tombstone_path.display()))?;
    let tombstone_db = open_lmdb(&tombstone_path)
        .await
        .with_context(|| format!("open tombstone LMDB at {}", tombstone_path.display()))?;

    for event in &actionable {
        tombstone_db
            .save_event(event)
            .await
            .with_context(|| format!("store deletion request {}", event.id.to_hex()))?;
    }

    println!(
        "Backfilled {} request(s) into {}.",
        actionable.len(),
        tombstone_path.display()
    );
    println!("The migration is idempotent and does not replay repository deletion actions.");

    Ok(())
}

async fn open_lmdb(path: &Path) -> Result<NostrLmdb> {
    Ok(NostrLmdb::builder(path)
        .process_nip09(false)
        .process_nip62(false)
        .build()
        .await?)
}

fn has_actionable_target(event: &Event) -> bool {
    let author = event.pubkey.to_hex();

    event.tags.iter().any(|tag| {
        let values = tag.as_slice();
        if values.len() < 2 {
            return false;
        }

        match values[0].as_str() {
            "e" => EventId::from_hex(&values[1]).is_ok(),
            "a" => {
                let mut coordinate = values[1].splitn(3, ':');
                let kind = coordinate.next();
                let owner = coordinate.next();
                let identifier = coordinate.next();
                kind.is_some_and(|value| value.parse::<u16>().is_ok())
                    && owner == Some(author.as_str())
                    && identifier.is_some_and(|value| !value.is_empty())
            }
            _ => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::event::FinalizeEvent;
    use nostr_relay_builder::prelude::{EventBuilder, Keys, Tag};

    #[test]
    fn accepts_event_ids_and_author_owned_coordinates() {
        let keys = Keys::generate();
        let event_id_request = EventBuilder::new(Kind::EventDeletion, "")
            .tags(vec![Tag::event(EventId::all_zeros())])
            .finalize(&keys)
            .unwrap();
        let coordinate_request = EventBuilder::new(Kind::EventDeletion, "")
            .tags(vec![Tag::custom(
                "a",
                vec![format!("30617:{}:repo", keys.public_key().to_hex())],
            )])
            .finalize(&keys)
            .unwrap();

        assert!(has_actionable_target(&event_id_request));
        assert!(has_actionable_target(&coordinate_request));
    }

    #[test]
    fn rejects_cross_author_and_malformed_targets() {
        let keys = Keys::generate();
        let other = Keys::generate();
        let request = EventBuilder::new(Kind::EventDeletion, "")
            .tags(vec![
                Tag::custom(
                    "a",
                    vec![format!("30617:{}:repo", other.public_key().to_hex())],
                ),
                Tag::custom("e", vec!["not-an-event-id"]),
            ])
            .finalize(&keys)
            .unwrap();

        assert!(!has_actionable_target(&request));
    }
}
