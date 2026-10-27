//! Offline authenticity audit and exact-payload removal for persisted events.
//!
//! Invalid payloads are not authoritative deletion requests. Never derive a
//! cascade, filesystem path, or a permanent ID tombstone from their tags.

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::Args;
use nostr_lmdb::NostrLmdb;
use nostr_sdk::prelude::*;
use serde::Serialize;

use super::{
    HoldingStore, ReplaceableHistoryStore, Tombstones, HISTORY_DIR, HISTORY_METADATA_KIND,
    HOLDING_DIR, HOLDING_METADATA_KIND,
};

#[derive(Debug, Args)]
pub struct EventIntegrityArgs {
    /// Existing LMDB relay directory. Stop the relay before scanning.
    #[arg(long, env = "NGIT_RELAY_DATA_PATH", default_value = "./data/relay")]
    pub relay_data_path: String,
    /// Git directory containing purgatory-state.json.
    #[arg(long, env = "NGIT_GIT_DATA_PATH", default_value = "./data/git")]
    pub git_data_path: String,
    /// Purge invalid payloads and their lifecycle metadata; default is report-only.
    /// Stop the relay and back up both directories before using this option.
    #[arg(long)]
    pub execute: bool,
}

#[derive(Default, Debug, Serialize)]
pub(crate) struct ScanStats {
    pub checked: usize,
    pub invalid: usize,
    pub purged: usize,
    pub cache_entries_reset: usize,
}

pub(crate) fn inspect_event(
    event: &Event,
    store: &str,
    stats: &mut ScanStats,
    output: &mut dyn Write,
) -> Result<bool> {
    stats.checked += 1;
    if let Err(error) = event.verify() {
        stats.invalid += 1;
        serde_json::to_writer(
            &mut *output,
            &serde_json::json!({
                "type": "invalid_event", "store": store, "claimed_id": event.id.to_hex(),
                "claimed_author": event.pubkey.to_hex(), "kind": event.kind.as_u16(),
                "claimed_identifier": event.tags.identifier(),
                "error": error.to_string(),
            }),
        )?;
        writeln!(output)?;
        return Ok(false);
    }
    Ok(true)
}

enum Store<'a> {
    Main(&'a dyn NostrDatabase),
    Holding(&'a HoldingStore),
    History(&'a ReplaceableHistoryStore),
    Tombstones(&'a Tombstones),
}

impl Store<'_> {
    fn database(&self) -> &dyn NostrDatabase {
        match self {
            Self::Main(db) => *db,
            Self::Holding(store) => store.db.as_ref(),
            Self::History(store) => store.db.as_ref(),
            Self::Tombstones(store) => store.db.as_ref(),
        }
    }

    async fn purge(&self, event: &Event) -> Result<()> {
        if let Self::Tombstones(store) = self {
            let _guard = store.lock_lifecycle().await;
            store.permanently_delete_request_locked(&event.id).await?;
            // Also covers invalid internal metadata (not a request payload).
            store.db.delete(Filter::new().id(event.id)).await?;
            return Ok(());
        }
        let metadata_kind = match self {
            Self::Holding(_) => Some(HOLDING_METADATA_KIND),
            Self::History(_) => Some(HISTORY_METADATA_KIND),
            _ => None,
        };
        if let Some(kind) = metadata_kind {
            // Select metadata in this store only; never follow a forged event's
            // e/a tags or archive paths to delete other payloads or Git data.
            let metadata = self
                .database()
                .query(
                    Filter::new()
                        .kind(Kind::from(kind))
                        .custom_tag(SingleLetterTag::LOWERCASE_E, event.id.to_hex()),
                )
                .await?;
            let ids: Vec<_> = metadata.iter().map(|record| record.id).collect();
            if !ids.is_empty() {
                self.database().delete(Filter::new().ids(ids)).await?;
            }
        }
        self.database().delete(Filter::new().id(event.id)).await?;
        Ok(())
    }
}

/// Page by timestamp, fetching the entire boundary second so tied timestamps
/// cannot be skipped. Memory is bounded by a page plus the largest such bucket.
async fn scan_store(
    store: Store<'_>,
    name: &str,
    execute: bool,
    output: &mut dyn Write,
) -> Result<ScanStats> {
    const PAGE: usize = 512;
    let mut stats = ScanStats::default();
    let mut until = Timestamp::from_secs(u64::MAX);
    loop {
        let page = store
            .database()
            .query(Filter::new().until(until).limit(PAGE))
            .await?;
        let Some(oldest) = page.iter().map(|event| event.created_at).min() else {
            break;
        };
        let full = page.len() == PAGE;
        // Query, rather than negentropy_items, also includes expired payloads.
        let boundary = if full {
            store
                .database()
                .query(Filter::new().since(oldest).until(oldest))
                .await?
                .into_iter()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        for event in page
            .iter()
            .filter(|event| !full || event.created_at > oldest)
            .chain(boundary.iter())
        {
            if !inspect_event(event, name, &mut stats, output)? && execute {
                store
                    .purge(event)
                    .await
                    .with_context(|| format!("purge {} from {name}", event.id))?;
                stats.purged += 1;
            }
        }
        if !full || oldest.as_secs() == 0 {
            break;
        }
        until = Timestamp::from_secs(oldest.as_secs() - 1);
    }
    Ok(stats)
}

pub async fn run(args: &EventIntegrityArgs) -> Result<()> {
    let relay = Path::new(&args.relay_data_path);
    let git = Path::new(&args.git_data_path);
    // Do not silently create and report an empty database for a mistyped path.
    anyhow::ensure!(
        relay.join("data.mdb").is_file(),
        "no LMDB data.mdb at {}",
        relay.display()
    );
    anyhow::ensure!(
        git.is_dir(),
        "Git data directory does not exist: {}",
        git.display()
    );
    for directory in ["tombstones", HOLDING_DIR, HISTORY_DIR] {
        let path = relay.join(directory);
        anyhow::ensure!(
            !path.exists() || path.join("data.mdb").is_file(),
            "existing auxiliary store has no data.mdb: {}",
            path.display()
        );
    }
    let mut output = std::io::stdout();
    let mut reports = std::collections::BTreeMap::new();
    // Parse the checkpoint before changing any store, failing closed on unknown formats.
    let checkpoint_path = git.join("purgatory-state.json");
    let mut checkpoint =
        crate::purgatory::event_integrity::CheckpointAudit::load(&checkpoint_path)?;
    let mut rejected = crate::sync::rejected_index::CheckpointAudit::load(
        &git.join("rejected-events-cache.json"),
    )?;
    let mut pending = crate::purgatory::pending_saves::PendingSaveAudit::load(git)?;
    reports.insert("pending-saves", pending.inspect(&mut output)?);
    reports.insert("purgatory", checkpoint.inspect(&mut output)?);
    reports.insert("rejected-cache", rejected.inspect(&mut output)?);
    let main = NostrLmdb::builder(relay)
        .process_nip09(false)
        .process_nip62(false)
        .build()
        .await?;
    reports.insert(
        "main",
        scan_store(Store::Main(&main), "main", args.execute, &mut output).await?,
    );
    if relay.join("tombstones").join("data.mdb").is_file() {
        let store = Tombstones::open_lmdb(relay).await?;
        reports.insert(
            "tombstones",
            scan_store(
                Store::Tombstones(&store),
                "tombstones",
                args.execute,
                &mut output,
            )
            .await?,
        );
    }
    if relay.join(HOLDING_DIR).join("data.mdb").is_file() {
        let store = HoldingStore::open_lmdb(relay, git).await?;
        reports.insert(
            "holding",
            scan_store(Store::Holding(&store), "holding", args.execute, &mut output).await?,
        );
    }
    if relay.join(HISTORY_DIR).join("data.mdb").is_file() {
        let store = ReplaceableHistoryStore::open_lmdb(relay).await?;
        reports.insert(
            "history",
            scan_store(Store::History(&store), "history", args.execute, &mut output).await?,
        );
    }
    if args.execute {
        pending.purge()?;
        let purgatory_reset = checkpoint.purge()?;
        let rejected_reset = rejected.purge()?;
        reports.get_mut("purgatory").unwrap().cache_entries_reset = purgatory_reset;
        reports
            .get_mut("rejected-cache")
            .unwrap()
            .cache_entries_reset = rejected_reset;
        for name in ["purgatory", "rejected-cache", "pending-saves"] {
            let stats = reports.get_mut(name).expect("checkpoint report exists");
            stats.purged = stats.invalid;
        }
    }
    let invalid: usize = reports.values().map(|stats| stats.invalid).sum();
    serde_json::to_writer(
        &mut output,
        &serde_json::json!({"type": "summary", "execute": args.execute, "stores": reports}),
    )?;
    writeln!(output)?;
    if invalid > 0 && !args.execute {
        bail!(
            "found {invalid} invalid payloads; review the report and rerun with --execute to purge"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn audit_pages_timestamp_ties_and_purges_without_poisoning_ids() {
        let directory = tempfile::tempdir().unwrap();
        let db = NostrLmdb::builder(directory.path())
            .process_nip09(false)
            .process_nip62(false)
            .build()
            .await
            .unwrap();
        let keys = Keys::generate();
        let genuine = EventBuilder::new(Kind::TextNote, "genuine")
            .custom_created_at(Timestamp::from_secs(100))
            .finalize(&keys)
            .unwrap();
        let mut forged = genuine.clone();
        forged.content = "forged".into();
        db.save_event(&forged).await.unwrap();
        // More than one page in the same timestamp bucket, including epoch 0.
        for i in 0..520 {
            let event = EventBuilder::new(Kind::TextNote, format!("valid {i}"))
                .custom_created_at(Timestamp::from_secs(100))
                .finalize(&keys)
                .unwrap();
            db.save_event(&event).await.unwrap();
        }
        let mut forged_delete = EventBuilder::new(Kind::EventDeletion, "")
            .tags([
                Tag::event(genuine.id),
                Tag::expiration(Timestamp::from_secs(1)),
            ])
            .custom_created_at(Timestamp::from_secs(0))
            .finalize(&keys)
            .unwrap();
        forged_delete.sig = genuine.sig;
        db.save_event(&forged_delete).await.unwrap();
        let mut report = Vec::new();
        let dry = scan_store(Store::Main(&db), "main", false, &mut report)
            .await
            .unwrap();
        assert_eq!((dry.checked, dry.invalid, dry.purged), (522, 2, 0));
        assert_eq!(db.event_by_id(&genuine.id).await.unwrap(), Some(forged));
        let repaired = scan_store(Store::Main(&db), "main", true, &mut report)
            .await
            .unwrap();
        assert_eq!((repaired.invalid, repaired.purged), (2, 2));
        assert_eq!(db.count(Filter::new()).await.unwrap(), 520);
        db.save_event(&genuine).await.unwrap();
        assert_eq!(db.event_by_id(&genuine.id).await.unwrap(), Some(genuine));
        let again = scan_store(Store::Main(&db), "main", true, &mut report)
            .await
            .unwrap();
        assert_eq!((again.checked, again.invalid, again.purged), (521, 0, 0));
    }

    #[tokio::test]
    async fn audit_purges_invalid_lifecycle_payloads_and_linked_metadata_only() {
        let directory = tempfile::tempdir().unwrap();
        let holding = HoldingStore::open_lmdb(directory.path(), directory.path())
            .await
            .unwrap();
        let history = ReplaceableHistoryStore::open_lmdb(directory.path())
            .await
            .unwrap();
        let tombstones = Tombstones::open_lmdb(directory.path()).await.unwrap();
        let main_path = directory.path().join("main");
        std::fs::create_dir(&main_path).unwrap();
        let main = NostrLmdb::builder(&main_path)
            .process_nip09(false)
            .process_nip62(false)
            .build()
            .await
            .unwrap();
        let keys = Keys::generate();
        let valid = EventBuilder::new(Kind::TextNote, "keep")
            .finalize(&keys)
            .unwrap();
        main.save_event(&valid).await.unwrap();
        let mut invalid = valid.clone();
        invalid.content = "forged".into();
        holding
            .archive_event(
                &invalid,
                &super::super::HoldingMetadata {
                    source: super::super::DeletionSource::Nip09,
                    deleted_at: Timestamp::now(),
                    coordinate: None,
                    owner_pubkey: None,
                    git_archive: None,
                    identifier: None,
                },
            )
            .await
            .unwrap();
        history
            .archive_superseded_event(&invalid, &valid, "coordinate")
            .await
            .unwrap();
        let mut request = EventBuilder::new(Kind::EventDeletion, "")
            .tags([Tag::event(valid.id)])
            .finalize(&keys)
            .unwrap();
        request.sig = valid.sig;
        tombstones
            .record_request(
                &request,
                Timestamp::now(),
                super::super::RequestClassification::LocallyActionable,
            )
            .await
            .unwrap();
        assert_eq!(
            tombstones
                .event_deletion_candidates(&valid.id, &valid.pubkey)
                .await
                .unwrap()
                .len(),
            1
        );
        let unrelated = EventBuilder::new(Kind::TextNote, "unrelated")
            .finalize(&keys)
            .unwrap();
        for db in [&holding.db, &history.db, &tombstones.db] {
            db.save_event(&unrelated).await.unwrap();
        }
        for store in [
            Store::Holding(&holding),
            Store::History(&history),
            Store::Tombstones(&tombstones),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                scan_store(store, "test", true, &mut output)
                    .await
                    .unwrap()
                    .purged,
                1
            );
        }
        for db in [&holding.db, &history.db, &tombstones.db] {
            assert_eq!(db.count(Filter::new()).await.unwrap(), 1);
            assert_eq!(
                db.event_by_id(&unrelated.id).await.unwrap(),
                Some(unrelated.clone())
            );
        }
        assert_eq!(
            scan_store(Store::Main(&main), "main", true, &mut Vec::new())
                .await
                .unwrap()
                .purged,
            0
        );
        assert_eq!(
            main.event_by_id(&valid.id).await.unwrap(),
            Some(valid.clone())
        );
        assert!(tombstones
            .event_deletion_candidates(&valid.id, &valid.pubkey)
            .await
            .unwrap()
            .is_empty());
    }
}
