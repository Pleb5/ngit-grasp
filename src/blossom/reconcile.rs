//! Keeper-server-versus-index drift.
//!
//! With `list`, a resumable run pages the keeper's blobs into `recon_seen`,
//! walks `blobs` to find ownership the keeper server lost or the index
//! forgot, records what is left as strays, and clears the scratch set.
//! Without `list`, it is the verification walk at `sweep_batch` per tick,
//! which finds lost blobs but cannot see strays.

use std::sync::Arc;

use nostr_sdk::prelude::Timestamp;
use serde::{Deserialize, Serialize};

use super::index::{codec, meta, Table, Tx};
use super::server::{BlossomError, ListPage};
use super::types::{BlobRecord, Ownership, Sha256, WorkOrigin};
use super::Inner;

/// Entries per list page, at most.
const LIST_PAGE: usize = 1000;
const COMPLETED: &str = "recon_completed";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconMode {
    List,
    HeadOnly,
}

impl ReconMode {
    pub fn label(self) -> &'static str {
        match self {
            ReconMode::List => "list",
            ReconMode::HeadOnly => "head_only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
enum Phase {
    Listing {
        until: Option<u64>,
        cursor: Option<Sha256>,
    },
    Diffing {
        after: Option<Vec<u8>>,
    },
    Strays {
        after: Option<Vec<u8>>,
    },
    Clearing {
        abandoned: bool,
    },
    HeadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ReconCursor {
    phase: Phase,
    started_at: Timestamp,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Seen {
    uploaded: u64,
    size: u64,
}

/// What one reconciliation step found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub mode: Option<ReconMode>,
    pub lost: usize,
    pub verified: usize,
    pub stray: usize,
    pub released_stray: usize,
    pub completed: bool,
    pub abandoned: bool,
}

impl Inner {
    /// Advance reconciliation by one bounded step, starting a run when the
    /// interval has passed. `None` when idle.
    pub(crate) async fn reconcile_step(
        self: &Arc<Self>,
        now: Timestamp,
    ) -> anyhow::Result<Option<ReconcileReport>> {
        let cursor = match self.index.meta::<ReconCursor>(meta::RECON).await? {
            Some(cursor) => cursor,
            None => {
                let last: Option<Timestamp> = self.index.meta(COMPLETED).await?;
                if last.is_some_and(|last| {
                    now.as_secs() < last.as_secs() + self.cfg.reconcile_interval_secs
                }) {
                    return Ok(None);
                }
                let phase = if self.server.configured().list {
                    Phase::Listing {
                        until: None,
                        cursor: None,
                    }
                } else {
                    tracing::info!("Blossom keeper server has no list; reconciling by HEAD, strays cannot be detected");
                    Phase::HeadOnly
                };
                let cursor = ReconCursor {
                    phase,
                    started_at: now,
                };
                self.index.put_meta(meta::RECON, cursor.clone()).await?;
                cursor
            }
        };
        let batch = self.cfg.sweep_batch.max(1);
        let mut report = ReconcileReport::default();
        match cursor.phase.clone() {
            Phase::HeadOnly => {
                report.mode = Some(ReconMode::HeadOnly);
                let (_, wrapped) = self.index.verify_walk(now, batch).await?;
                if wrapped {
                    self.finish_run(now, &mut report, false).await?;
                }
            }
            Phase::Listing {
                until,
                cursor: list_cursor,
            } => {
                report.mode = Some(ReconMode::List);
                self.listing_step(cursor.started_at, until, list_cursor, batch, &mut report)
                    .await?;
            }
            Phase::Diffing { after } => {
                report.mode = Some(ReconMode::List);
                self.diffing_step(now, cursor.started_at, after, batch, &mut report)
                    .await?;
            }
            Phase::Strays { after } => {
                report.mode = Some(ReconMode::List);
                self.strays_step(cursor.started_at, after, batch, &mut report)
                    .await?;
            }
            Phase::Clearing { abandoned } => {
                report.mode = Some(ReconMode::List);
                let cleared = self
                    .index
                    .write(move |tx| {
                        let rows = tx.view().range(Table::ReconSeen, &[], None, batch)?;
                        for (key, _) in &rows {
                            tx.delete(Table::ReconSeen, key)?;
                        }
                        Ok(rows.len() < batch)
                    })
                    .await?;
                if cleared {
                    self.finish_run(now, &mut report, abandoned).await?;
                }
            }
        }
        Ok(Some(report))
    }

    async fn set_phase(&self, started_at: Timestamp, phase: Phase) -> anyhow::Result<()> {
        self.index
            .put_meta(meta::RECON, ReconCursor { phase, started_at })
            .await
    }

    async fn finish_run(
        &self,
        now: Timestamp,
        report: &mut ReconcileReport,
        abandoned: bool,
    ) -> anyhow::Result<()> {
        self.index
            .write(move |tx| {
                tx.delete_meta(meta::RECON)?;
                tx.put_meta(COMPLETED, &now)
            })
            .await?;
        report.completed = !abandoned;
        report.abandoned = abandoned;
        Ok(())
    }

    async fn listing_step(
        &self,
        started_at: Timestamp,
        until: Option<u64>,
        cursor: Option<Sha256>,
        batch: usize,
        report: &mut ReconcileReport,
    ) -> anyhow::Result<()> {
        let limit = LIST_PAGE.min(batch);
        let Ok(_permit) = self.limiter.keeper() else {
            return Ok(());
        };
        let page = ListPage {
            until,
            cursor,
            limit,
        };
        let result = match self.server.list(page).await {
            Ok(result) => result,
            Err(error) if error.is_retryable() => {
                tracing::debug!(%error, "Blossom list failed; reconciliation paused");
                return Ok(());
            }
            Err(error) => return self.abandon(started_at, &error, report).await,
        };
        let short = result.blobs.len() < limit;
        let entries: Vec<(Sha256, Seen)> = result
            .blobs
            .iter()
            .map(|descriptor| {
                (
                    descriptor.sha256,
                    Seen {
                        uploaded: descriptor.uploaded,
                        size: descriptor.size,
                    },
                )
            })
            .collect();
        let repeated = self
            .index
            .write(move |tx| {
                let mut repeated = false;
                for (sha, seen) in &entries {
                    let key = codec::blob_key(*sha);
                    if tx.view().get::<Seen>(Table::ReconSeen, &key)?.is_some() {
                        repeated = true;
                    }
                    tx.put(Table::ReconSeen, &key, seen)?;
                }
                Ok(repeated)
            })
            .await?;
        if repeated {
            let error = BlossomError::permanent(
                super::server::Permanent::BadDescriptor,
                "Blossom list repeated an entry; ownership listing is incomplete",
            );
            return self.abandon(started_at, &error, report).await;
        }
        let next = match result.next {
            Some(next) if !short && !result.blobs.is_empty() => Phase::Listing {
                until: next.until,
                cursor: next.cursor,
            },
            _ => Phase::Diffing { after: None },
        };
        self.set_phase(started_at, next).await
    }

    async fn abandon(
        &self,
        started_at: Timestamp,
        error: &BlossomError,
        report: &mut ReconcileReport,
    ) -> anyhow::Result<()> {
        tracing::warn!(%error, "Blossom reconciliation abandoned");
        report.abandoned = true;
        self.set_phase(started_at, Phase::Clearing { abandoned: true })
            .await
    }

    async fn diffing_step(
        self: &Arc<Self>,
        now: Timestamp,
        started_at: Timestamp,
        after: Option<Vec<u8>>,
        batch: usize,
        report: &mut ReconcileReport,
    ) -> anyhow::Result<()> {
        let stray_grace = self.cfg.stray_grace_secs;
        let release_strays = self.cfg.release_strays;
        let (findings, effects) = self
            .index
            .write(move |tx| {
                let start = match &after {
                    Some(after) => codec::after_key(after),
                    None => Vec::new(),
                };
                let blobs = tx.view().blobs_from(&start, batch)?;
                let done = blobs.len() < batch;
                let mut findings = ReconcileReport::default();
                let mut last = None;
                for blob in blobs {
                    last = Some(codec::blob_key(blob.sha256));
                    diff_one(
                        tx,
                        blob,
                        now,
                        started_at,
                        stray_grace,
                        release_strays,
                        &mut findings,
                    )?;
                }
                let phase = if done {
                    Phase::Strays { after: None }
                } else {
                    Phase::Diffing { after: last }
                };
                tx.put_meta(meta::RECON, &ReconCursor { phase, started_at })?;
                Ok((findings, tx.take_effects()))
            })
            .await?;
        report.lost += findings.lost;
        report.verified += findings.verified;
        report.released_stray += findings.released_stray;
        self.spawn_effects(effects);
        Ok(())
    }

    async fn strays_step(
        &self,
        started_at: Timestamp,
        after: Option<Vec<u8>>,
        batch: usize,
        report: &mut ReconcileReport,
    ) -> anyhow::Result<()> {
        let grace = self.cfg.stray_grace_secs;
        let found = self
            .index
            .write(move |tx| {
                let start = match &after {
                    Some(after) => codec::after_key(after),
                    None => Vec::new(),
                };
                let rows = tx.view().range(Table::ReconSeen, &start, None, batch)?;
                let done = rows.len() < batch;
                let mut found = 0;
                let mut last = None;
                for (key, value) in rows {
                    last = Some(key.clone());
                    let (Some(sha), Ok(seen)) =
                        (codec::parse_blob_key(&key), codec::decode::<Seen>(&value))
                    else {
                        continue;
                    };
                    if tx.view().blob(sha)?.is_some() {
                        continue;
                    }
                    let uploaded = Timestamp::from(seen.uploaded);
                    let mut blob = BlobRecord::new(sha, started_at);
                    blob.size = Some(seen.size);
                    blob.ownership = Ownership::Owned { since: uploaded };
                    blob.stray_since = Some(Timestamp::from(
                        seen.uploaded
                            .max(started_at.as_secs().saturating_sub(grace)),
                    ));
                    tx.put_blob(&blob)?;
                    found += 1;
                }
                let phase = if done {
                    Phase::Clearing { abandoned: false }
                } else {
                    Phase::Strays { after: last }
                };
                tx.put_meta(meta::RECON, &ReconCursor { phase, started_at })?;
                Ok(found)
            })
            .await?;
        if found > 0 {
            tracing::info!(
                count = found,
                "Blossom reconciliation found blobs the keeper owns that the index does not know"
            );
        }
        report.stray += found;
        Ok(())
    }
}

/// Compare one blob row with the listing.
fn diff_one(
    tx: &mut Tx,
    blob: BlobRecord,
    now: Timestamp,
    started_at: Timestamp,
    stray_grace: u64,
    release_strays: bool,
    findings: &mut ReconcileReport,
) -> anyhow::Result<()> {
    let sha = blob.sha256;
    let key = codec::blob_key(sha);
    let seen: Option<Seen> = tx.view().get(Table::ReconSeen, &key)?;
    tx.delete(Table::ReconSeen, &key)?;
    let refs = tx.view().refs(sha)?;
    let has_reasons = !tx.view().reasons(&refs, now).is_empty();
    match (seen, blob.ownership) {
        // Retained after the listing was taken: not evidence of loss.
        (None, Ownership::Owned { since }) if since >= started_at => {}
        (None, Ownership::Owned { .. }) => {
            findings.lost += 1;
            let ownership = if has_reasons {
                Ownership::Lost { at: now }
            } else {
                Ownership::NotOwned
            };
            tx.set_ownership(sha, ownership, None, now)?;
        }
        (Some(seen), Ownership::Owned { .. }) => {
            if let Some(since) = blob.stray_since {
                if refs.is_empty()
                    && release_strays
                    && now.as_secs() >= since.as_secs().saturating_add(stray_grace)
                {
                    findings.released_stray += 1;
                    tx.set_ownership(sha, Ownership::Releasing, None, now)?;
                    return Ok(());
                }
            }
            findings.verified += 1;
            let mut blob = blob;
            blob.last_verified_at = Some(now);
            if blob.size.is_none() {
                blob.size = Some(seen.size);
            }
            tx.put_blob(&blob)?;
        }
        (Some(seen), Ownership::Unknown | Ownership::NotOwned | Ownership::Lost { .. }) => {
            // The keeper owns it although the index thought not: repair.
            findings.verified += 1;
            tx.set_ownership(
                sha,
                Ownership::Owned {
                    since: Timestamp::from(seen.uploaded),
                },
                Some(seen.size),
                now,
            )?;
        }
        (_, Ownership::Releasing) | (None, _) => {
            tx.settle(sha, now, WorkOrigin::Reconcile, false)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use nostr_sdk::prelude::Keys;

    use super::*;
    use crate::blossom::index::lmdb::LmdbIndex;
    use crate::blossom::server::fake::{FakeBlossomServer, Op};
    use crate::blossom::server::{BlossomServer, Permanent, ServerCapabilities};
    use crate::blossom::tests::{config, note, world, world_on, world_with};
    use crate::blossom::types::{AuthorRole, Pool};
    use crate::blossom::BlossomConfig;

    const DAY: u64 = 86_400;

    /// Tick until reconciliation completes or abandons, at most `limit` ticks.
    async fn reconcile(world: &crate::blossom::tests::World, limit: usize) -> ReconcileReport {
        let mut total = ReconcileReport::default();
        for _ in 0..limit {
            let report = world.tick().await;
            if let Some(step) = report.reconcile {
                total.mode = step.mode.or(total.mode);
                total.lost += step.lost;
                total.verified += step.verified;
                total.stray += step.stray;
                total.released_stray += step.released_stray;
                if step.completed || step.abandoned {
                    total.completed = step.completed;
                    total.abandoned = step.abandoned;
                    return total;
                }
            }
        }
        panic!("reconciliation did not finish in {limit} ticks: {total:?}");
    }

    #[tokio::test]
    async fn list_diff_repairs_lost_ownership() {
        // Keep the daily verification sample out of the way.
        let world = world_with(
            ServerCapabilities::ALL,
            BlossomConfig {
                verify_interval_secs: 30 * DAY,
                ..config()
            },
        )
        .await;
        let (sha, url) = world.source(b"lost behind our back");
        let event = note(&Keys::generate(), url.as_str());
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        let first = reconcile(&world, 10).await;
        assert!(first.completed);
        assert!(world.server.keeper_owns(sha));
        world.server.remove_blob(sha);
        world.advance(DAY);
        let report = reconcile(&world, 10).await;
        assert_eq!(report.lost, 1);
        // The lost blob was re-queued and mirrored again.
        world.tick().await;
        assert!(world.server.keeper_owns(sha));
        assert_eq!(world.server.count(Op::Mirror), 2);
    }

    #[tokio::test]
    async fn user_delete_keeps_keeper_copy_and_reconciles_verified() {
        let world = world(ServerCapabilities::ALL).await;
        let user = Keys::generate();
        let sha = world
            .server
            .user_upload(&b"user deleted"[..], user.public_key(), None);
        let url = crate::blossom::server::blob_url_on(world.server.base_url(), sha);
        let event = note(&user, url.as_str());
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        reconcile(&world, 10).await;
        world.server.user_delete(sha, user.public_key());
        world.advance(DAY);
        let report = reconcile(&world, 10).await;
        assert_eq!(report.verified, 1);
        assert_eq!(report.lost, 0);
    }

    #[tokio::test]
    async fn list_diff_records_and_later_releases_stray() {
        let world = world(ServerCapabilities::ALL).await;
        // Owned by the keeper, unknown to the index (a hook lost to a crash).
        let sha = world
            .server
            .user_upload(&b"stray"[..], Keys::generate().public_key(), None);
        world.server.claim(sha).await.unwrap();
        let report = reconcile(&world, 10).await;
        assert_eq!(report.stray, 1);
        let blob = world.blob(sha).await.unwrap();
        assert!(blob.stray_since.is_some());
        assert!(blob.charged.is_none());
        assert_eq!(
            world
                .retention
                .index()
                .pool_usage(Pool::NonMember)
                .await
                .unwrap()
                .bytes,
            0
        );
        // Not yet past the grace.
        world.advance(DAY);
        assert_eq!(reconcile(&world, 10).await.released_stray, 0);
        world.advance(7 * DAY);
        assert_eq!(reconcile(&world, 10).await.released_stray, 1);
        // The release ran in the same tick.
        assert!(!world.server.keeper_owns(sha));
        assert!(world.blob(sha).await.is_none());
    }

    #[tokio::test]
    async fn strays_are_only_counted_when_release_is_off() {
        let world = world_with(
            ServerCapabilities::ALL,
            BlossomConfig {
                release_strays: false,
                ..config()
            },
        )
        .await;
        let sha = world
            .server
            .user_upload(&b"kept stray"[..], Keys::generate().public_key(), None);
        world.server.claim(sha).await.unwrap();
        reconcile(&world, 10).await;
        world.advance(30 * DAY);
        assert_eq!(reconcile(&world, 10).await.released_stray, 0);
        assert!(world.server.keeper_owns(sha));
    }

    #[tokio::test]
    async fn stray_with_new_reason_is_kept() {
        let world = world(ServerCapabilities::ALL).await;
        let sha = world
            .server
            .user_upload(&b"adopted"[..], Keys::generate().public_key(), None);
        world.server.claim(sha).await.unwrap();
        reconcile(&world, 10).await;
        let url = crate::blossom::server::blob_url_on(world.server.base_url(), sha);
        let event = note(&Keys::generate(), url.as_str());
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        let blob = world.blob(sha).await.unwrap();
        assert!(blob.stray_since.is_none());
        assert_eq!(blob.charged, Some((Pool::NonMember, 7)));
        world.advance(30 * DAY);
        assert_eq!(reconcile(&world, 10).await.released_stray, 0);
        assert!(world.server.keeper_owns(sha));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reconcile_resumes_after_restart_mid_listing() {
        let directory = tempfile::tempdir().unwrap();
        let keys = Keys::generate();
        let server = Arc::new(FakeBlossomServer::new(
            keys.clone(),
            ServerCapabilities::ALL,
        ));
        let cfg = BlossomConfig {
            sweep_batch: 2,
            ..config()
        };
        let mut hashes = BTreeSet::new();
        for index in 0..5u8 {
            server.set_now(Timestamp::from(100 + u64::from(index)));
            let sha = server.user_upload(vec![index], Keys::generate().public_key(), None);
            server.claim(sha).await.unwrap();
            hashes.insert(sha);
        }
        {
            let world = world_on(
                server.clone(),
                cfg.clone(),
                Arc::new(LmdbIndex::open_lmdb(directory.path()).unwrap()),
            )
            .await;
            let report = world.tick().await;
            assert_eq!(report.reconcile.unwrap().mode, Some(ReconMode::List));
            world.retention.checkpoint().await.unwrap();
        }
        let world = world_on(
            server.clone(),
            cfg,
            Arc::new(LmdbIndex::open_lmdb(directory.path()).unwrap()),
        )
        .await;
        server.clear_calls();
        let report = reconcile(&world, 20).await;
        assert_eq!(report.stray, 5);
        // The second process continued paging rather than starting over.
        let lists = server.count(Op::List);
        assert_eq!(lists, 2, "two more pages of two after the first");
        for sha in hashes {
            assert!(world.blob(sha).await.unwrap().stray_since.is_some());
        }
    }

    #[tokio::test]
    async fn permanent_list_error_abandons_the_run() {
        let world = world(ServerCapabilities::ALL).await;
        world.server.fail(
            Op::List,
            BlossomError::permanent(Permanent::Forbidden, "no"),
        );
        let report = reconcile(&world, 10).await;
        assert!(report.abandoned);
    }

    #[tokio::test]
    async fn reconcile_head_only_detects_lost() {
        let world = world(ServerCapabilities {
            list: false,
            ..ServerCapabilities::ALL
        })
        .await;
        let (sha, url) = world.source(b"head only");
        let event = note(&Keys::generate(), url.as_str());
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        world.tick().await;
        assert!(world.server.keeper_owns(sha));
        // Removed behind the index's back; strays are invisible in this mode.
        world.server.remove_blob(sha);
        let stray =
            world
                .server
                .user_upload(&b"invisible"[..], Keys::generate().public_key(), None);
        world.server.claim(stray).await.unwrap();
        world.advance(DAY);
        let report = reconcile(&world, 10).await;
        assert_eq!(report.mode, Some(ReconMode::HeadOnly));
        assert_eq!(report.stray, 0);
        for _ in 0..3 {
            world.tick().await;
        }
        assert!(world.server.keeper_owns(sha), "re-retained after loss");
        assert_eq!(world.server.count(Op::Mirror), 2);
        assert!(world.blob(stray).await.is_none());
    }
    #[tokio::test]
    async fn maximum_hash_finishes_diff_and_stray_walks() {
        use crate::blossom::index::tests::reference;
        use crate::blossom::types::ReferenceState;
        use nostr_sdk::prelude::EventId;
        let world = world(ServerCapabilities::ALL).await;
        let sha = Sha256([255; 32]);
        let row = reference(
            sha,
            EventId::from_byte_array([255; 32]),
            Keys::generate().public_key(),
            AuthorRole::Other,
            "other",
            ReferenceState::Served,
            world.now().as_secs(),
        );
        let inner = &world.retention.inner;
        inner
            .index
            .record(vec![row], world.now(), WorkOrigin::Live)
            .await
            .unwrap();
        let mut report = ReconcileReport::default();
        inner
            .diffing_step(world.now(), world.now(), None, 1, &mut report)
            .await
            .unwrap();
        inner
            .diffing_step(
                world.now(),
                world.now(),
                Some(codec::blob_key(sha)),
                1,
                &mut report,
            )
            .await
            .unwrap();
        assert!(matches!(
            inner
                .index
                .meta::<ReconCursor>(meta::RECON)
                .await
                .unwrap()
                .unwrap()
                .phase,
            Phase::Strays { .. }
        ));
        inner
            .index
            .write(move |tx| {
                tx.put(
                    Table::ReconSeen,
                    &codec::blob_key(sha),
                    &Seen {
                        uploaded: 1,
                        size: 1,
                    },
                )
            })
            .await
            .unwrap();
        inner
            .strays_step(world.now(), None, 1, &mut report)
            .await
            .unwrap();
        inner
            .strays_step(world.now(), Some(codec::blob_key(sha)), 1, &mut report)
            .await
            .unwrap();
        assert!(matches!(
            inner
                .index
                .meta::<ReconCursor>(meta::RECON)
                .await
                .unwrap()
                .unwrap()
                .phase,
            Phase::Clearing { .. }
        ));
    }

    #[tokio::test]
    async fn incomplete_http_listing_preserves_ownership_and_quota() {
        use crate::blossom::index::memory::MemoryIndex;
        use crate::blossom::index::tests::reference;
        use crate::blossom::policy::SinglePlanResolver;
        use crate::blossom::server::http::tests::{client_for, descriptor_json, reply, Stub};
        use crate::blossom::types::ReferenceState;
        use crate::blossom::BlossomRetention;
        use nostr_sdk::prelude::{EventId, Url};

        // An invalid descriptor and a provider repeating a full page must
        // both abandon reconciliation, never diff against a partial listing.
        for invalid_descriptor in [true, false] {
            let base = Url::parse("https://keeper.example").unwrap();
            let first: serde_json::Value =
                serde_json::from_str(&descriptor_json(&base, Sha256([1; 32]), 10)).unwrap();
            let mut last: serde_json::Value =
                serde_json::from_str(&descriptor_json(&base, Sha256([3; 32]), 10)).unwrap();
            if invalid_descriptor {
                last["url"] = serde_json::json!("https://keeper.example/wrong-hash");
            }
            let body = serde_json::to_vec(&vec![first, last]).unwrap();
            // Ignores the cursor, repeating the same full page on every call.
            let stub = Stub::start(move |_| reply(200).body(body.clone())).await;
            let server = Arc::new(client_for(&stub, ServerCapabilities::ALL));
            let retention = BlossomRetention::open(
                BlossomConfig {
                    sweep_batch: 2,
                    ..config()
                },
                server,
                Arc::new(MemoryIndex::new()),
                Arc::new(SinglePlanResolver),
            )
            .await
            .unwrap();
            retention.set_immediate_attempts(false);
            let before = Timestamp::from(100);
            let now = Timestamp::from(200);
            let index = retention.index();
            for byte in [1, 2] {
                let sha = Sha256([byte; 32]);
                index
                    .record(
                        vec![reference(
                            sha,
                            EventId::from_byte_array([byte; 32]),
                            Keys::generate().public_key(),
                            AuthorRole::Other,
                            "other",
                            ReferenceState::Served,
                            before.as_secs(),
                        )],
                        before,
                        WorkOrigin::Live,
                    )
                    .await
                    .unwrap();
                index
                    .set_ownership(sha, Ownership::Owned { since: before }, Some(10), before)
                    .await
                    .unwrap();
            }
            let usage = index.pool_usage(Pool::NonMember).await.unwrap();
            assert_eq!(usage.bytes, 20);
            let mut finished = false;
            for _ in 0..10 {
                let report = retention.inner.reconcile_step(now).await.unwrap().unwrap();
                assert_eq!(
                    report.lost, 0,
                    "an incomplete listing is not evidence of loss"
                );
                if index
                    .meta::<ReconCursor>(meta::RECON)
                    .await
                    .unwrap()
                    .is_none()
                {
                    assert!(report.abandoned);
                    assert!(!report.completed);
                    finished = true;
                    break;
                }
            }
            assert!(
                finished,
                "abandoned scratch rows must be cleared in bounded steps"
            );
            assert_eq!(index.pool_usage(Pool::NonMember).await.unwrap(), usage);
            for byte in [1, 2] {
                let blob = index.blob(Sha256([byte; 32])).await.unwrap().unwrap();
                assert_eq!(blob.ownership, Ownership::Owned { since: before });
                assert_eq!(blob.charged, Some((Pool::NonMember, 10)));
                assert!(blob.work.is_none());
            }
            assert!(index
                .read(|view| view.range(Table::ReconSeen, &[], None, 1))
                .await
                .unwrap()
                .is_empty());
            assert!(index.blob(Sha256([3; 32])).await.unwrap().is_none());
        }
    }
}
