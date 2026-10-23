//! `tick`: one bounded pass over every periodic phase.
//!
//! Each phase's cost is set by `sweep_batch` and the limiters, not by the
//! size of the index; progress lives in persisted cursors.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures_util::future::join_all;
use nostr_sdk::prelude::Timestamp;
use serde::{Deserialize, Serialize};

use super::reconcile::ReconcileReport;
use super::retain::{Attempt, AttemptReport};
use super::types::{WorkKind, WorkOrigin};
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

        // Plan change: rebuild the deadline view before trusting it.
        let (rebuilding, effects) = self.index.rebuild_deadlines_step(now, batch).await?;
        report.deadline_rebuild_active = rebuilding;
        self.spawn_effects(effects);

        self.index.rebuild_usage_step(batch).await?;

        // A vanish interrupted by a crash resumes here.
        if let Some(effects) = self.index.vanish_step(now, batch).await? {
            self.spawn_effects(effects);
        }

        if !rebuilding {
            let (expired, effects) = self.index.expire_deadlines(now, batch).await?;
            report.expired_deadlines = expired;
            self.spawn_effects(effects);
        }

        report.refused_requeued = self
            .index
            .retry_refused(now, self.cfg.refused_retry_min_secs, batch)
            .await?;

        report.verify_queued = self.verify_sample(now).await?;

        report.reconcile = self.reconcile_step(now).await?;

        self.run_work(now, batch, &mut report).await?;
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

/// Record an attempt's outcome. Metrics are registered in a later change.
pub(crate) fn record_attempt(report: &AttemptReport) {
    tracing::debug!(sha = %report.sha256, kind = ?report.kind, attempt = ?report.attempt, "Blossom attempt");
}

pub(crate) fn record_backfill_events(count: usize) {
    tracing::debug!(count, "Blossom backfill page applied");
}
