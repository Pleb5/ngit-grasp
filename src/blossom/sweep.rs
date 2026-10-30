//! `tick`: one bounded pass over every periodic phase.
//!
//! Each phase's cost is set by `sweep_batch` and the limiters, not by the
//! size of the index; progress lives in persisted cursors.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures_util::future::join_all;
use nostr_sdk::prelude::Timestamp;
use serde::{Deserialize, Serialize};

use super::index::codec;
use super::metrics::{self, Census};
use super::reconcile::ReconcileReport;
use super::retain::{Attempt, AttemptReport};
use super::types::{Pool, WorkKind, WorkOrigin};
use super::Inner;

/// What one `tick` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickReport {
    /// Another tick was running; nothing was done.
    pub busy: bool,
    pub deadline_rebuild_active: bool,
    pub expired_deadlines: usize,
    pub refused_requeued: usize,
    pub verify_queued: usize,
    pub reconcile: Option<ReconcileReport>,
    pub attempts: Vec<AttemptReport>,
}

impl TickReport {
    pub fn busy() -> Self {
        Self {
            busy: true,
            ..Self::default()
        }
    }

    pub fn count(&self, attempt: Attempt) -> usize {
        self.attempts
            .iter()
            .filter(|report| report.attempt == attempt)
            .count()
    }
}

/// When the verification sample last ran.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct VerifySchedule {
    last_run: Option<Timestamp>,
}

const VERIFY_SCHEDULE: &str = "verify_schedule";

struct Busy<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Inner {
    pub(crate) async fn tick(self: &Arc<Self>, now: Timestamp) -> anyhow::Result<TickReport> {
        if self
            .ticking
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok(TickReport::busy());
        }
        let _busy = Busy(&self.ticking);
        let batch = self.cfg.sweep_batch.max(1);
        let mut report = TickReport::default();

        let effects = self.retainer.recover_reservations(now, batch).await?;
        self.spawn_effects(effects);

        // Plan change: rebuild the deadline view before trusting it.
        let timer = metrics::sweep_timer("rebuild");
        let (rebuilding, effects) = self.index.rebuild_deadlines_step(now, batch).await?;
        report.deadline_rebuild_active = rebuilding;
        self.spawn_effects(effects);
        self.index.rebuild_usage_step(batch).await?;
        // A vanish interrupted by a crash resumes here.
        if let Some(effects) = self.index.vanish_step(now, batch).await? {
            self.spawn_effects(effects);
        }
        timer.observe_duration();

        if !rebuilding {
            let timer = metrics::sweep_timer("deadlines");
            let (expired, effects) = self.index.expire_deadlines(now, batch).await?;
            report.expired_deadlines = expired;
            self.spawn_effects(effects);
            timer.observe_duration();
        }

        // Expand at most one already-retained CI manifest, in bounded pages.
        if let Err(error) = self.expand_manifest(now, batch).await {
            tracing::warn!(%error, "CI artifact manifest expansion will retry");
        }

        let budget_rebuilding = self.index.rebuild_budget_step(now, batch).await?;
        if !budget_rebuilding {
            let hashes = self.index.pending_budget_hashes(now, batch).await?;
            // Serialize planning snapshots and bound work independently from
            // the lifecycle scan batch. Cursor wrap retries deferred hashes.
            for sha in hashes.into_iter().take(8) {
                match self.retainer.admit_budget(sha, now).await {
                    Ok(effects) => self.spawn_effects(effects),
                    Err(error) => tracing::warn!(%sha, %error, "Budget admission deferred"),
                }
            }
        }

        let timer = metrics::sweep_timer("refused");
        report.refused_requeued = self
            .index
            .retry_refused(now, self.cfg.refused_retry_min_secs, batch)
            .await?;
        timer.observe_duration();

        let timer = metrics::sweep_timer("verify");
        report.verify_queued = self.verify_sample(now).await?;
        timer.observe_duration();

        let timer = metrics::sweep_timer("reconcile");
        report.reconcile = self.reconcile_step(now).await?;
        if let Some(reconcile) = &report.reconcile {
            metrics::record_reconcile(reconcile);
        }
        timer.observe_duration();

        let timer = metrics::sweep_timer("work");
        self.run_work(now, batch, &mut report).await?;
        timer.observe_duration();

        let timer = metrics::sweep_timer("census");
        self.census_step(now, batch).await?;
        self.publish_gauges(now).await?;
        if self.cfg.budget_policy.is_some() {
            match self
                .index
                .read(|view| Ok(super::policy::budget::Usage::of(&view.budget_snapshot()?)))
                .await
            {
                Ok(usage) => metrics::set_budget(&usage),
                Err(error) => tracing::warn!(%error, "Budget usage snapshot unavailable"),
            }
        }
        timer.observe_duration();
        Ok(report)
    }

    /// Once per `verify_interval`, queue `Verify` for up to `verify_sample`
    /// owned blobs from the persisted cursor, re-arming parked blobs.
    async fn verify_sample(self: &Arc<Self>, now: Timestamp) -> anyhow::Result<usize> {
        let schedule: VerifySchedule = self.index.meta(VERIFY_SCHEDULE).await?.unwrap_or_default();
        if schedule
            .last_run
            .is_some_and(|last| now.as_secs() < last.as_secs() + self.cfg.verify_interval_secs)
        {
            return Ok(0);
        }
        let (queued, _) = self.index.verify_walk(now, self.cfg.verify_sample).await?;
        self.index
            .put_meta(
                VERIFY_SCHEDULE,
                VerifySchedule {
                    last_run: Some(now),
                },
            )
            .await?;
        Ok(queued)
    }

    /// Lease due items, live first, backfill within its budget, and run them
    /// concurrently under the limiters.
    async fn run_work(
        self: &Arc<Self>,
        now: Timestamp,
        batch: usize,
        report: &mut TickReport,
    ) -> anyhow::Result<()> {
        let backfill = self.limiter.backfill_retain_allowance(batch);
        let defer_to = Timestamp::from(now.as_secs() + 60);
        let due = self
            .index
            .dequeue_due(now, batch, backfill, batch, defer_to)
            .await?;
        let backfill_taken = due
            .iter()
            .filter(|work| {
                work.item.origin == WorkOrigin::Backfill && work.kind == WorkKind::Retain
            })
            .count();
        self.limiter.spend_backfill_retains(backfill_taken);
        let attempts = join_all(due.into_iter().map(|work| {
            let inner = self.clone();
            async move {
                let sha = work.sha256;
                match inner.retainer.run(work, now).await {
                    Ok(report) => Some(report),
                    Err(error) => {
                        tracing::warn!(%sha, %error, "Blossom attempt failed");
                        None
                    }
                }
            }
        }))
        .await;
        for attempt in attempts.into_iter().flatten() {
            self.finish(attempt.clone());
            report.attempts.push(attempt);
        }
        Ok(())
    }
}

/// Progress of the metrics census over `blobs`, in memory: a restart only
/// delays the next publication.
#[derive(Debug, Default)]
pub(crate) struct CensusWalk {
    after: Option<Vec<u8>>,
    totals: Census,
}

impl Inner {
    /// Walk one batch of blobs for the gauges that need a full pass, and
    /// publish when the walk wraps.
    async fn census_step(self: &Arc<Self>, now: Timestamp, batch: usize) -> anyhow::Result<()> {
        let after = self.census.lock().expect("census lock").after.clone();
        let (rows, wrapped) = self
            .index
            .read(move |view| {
                let start = match &after {
                    Some(after) => codec::after_key(after),
                    None => Vec::new(),
                };
                let blobs = view.blobs_from(&start, batch)?;
                let wrapped = blobs.len() < batch;
                let mut rows = Vec::with_capacity(blobs.len());
                for blob in blobs {
                    let refs = view.refs(blob.sha256)?;
                    let reasons = view.reasons(&refs, now);
                    rows.push((
                        blob,
                        refs,
                        reasons.first().map(|reason| reason.class.clone()),
                    ));
                }
                Ok((rows, wrapped))
            })
            .await?;
        let mut walk = self.census.lock().expect("census lock");
        for (blob, refs, class) in rows {
            walk.after = Some(codec::blob_key(blob.sha256));
            if let (Some((_, bytes)), Some(class)) = (blob.charged, class) {
                let entry = walk.totals.retained.entry(class).or_default();
                entry.0 += 1;
                entry.1 += bytes;
            }
            if blob.work.is_some_and(|(kind, _)| kind == WorkKind::Retain) {
                walk.totals.retain_pending += 1;
            }
            for reference in refs {
                *walk
                    .totals
                    .references
                    .entry(reference.state.label())
                    .or_default() += 1;
            }
        }
        if wrapped {
            metrics::publish_census(&walk.totals, &self.index.policy().classes.ids());
            *walk = CensusWalk::default();
        }
        Ok(())
    }

    async fn publish_gauges(&self, now: Timestamp) -> anyhow::Result<()> {
        for pool in Pool::ALL {
            let usage = self.index.pool_usage(pool).await?;
            let allowance = self.index.policy().plans.default_plan().allowance(pool);
            metrics::set_pool(pool, usage.bytes, allowance);
        }
        let cautious = self
            .retainer
            .caution
            .lock()
            .expect("caution lock")
            .is_cautious(now);
        metrics::set_source_mode(cautious, self.limiter.liar_count());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom::index::tests::reference;
    use crate::blossom::server::ServerCapabilities;
    use crate::blossom::tests::world;
    use crate::blossom::types::{AuthorRole, ReferenceState, Sha256};
    use nostr_sdk::prelude::{EventId, Keys};

    #[tokio::test]
    async fn maximum_hash_census_wraps_without_counting_twice() {
        let world = world(ServerCapabilities::ALL).await;
        let row = reference(
            Sha256([255; 32]),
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
        inner.census_step(world.now(), 1).await.unwrap();
        assert!(inner.census.lock().unwrap().after.is_some());
        inner.census_step(world.now(), 1).await.unwrap();
        assert!(inner.census.lock().unwrap().after.is_none());
    }
}
