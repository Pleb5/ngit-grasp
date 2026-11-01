//! One blob's retain, release, and verify attempts.
//!
//! Each attempt starts from a leased work item, re-checks its precondition
//! against the index, talks to the keeper server under the limiter, and
//! ends by completing, re-queuing with backoff, or recording a refusal.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nostr_sdk::prelude::{Timestamp, Url};

use crate::blossom::index::{
    DueWork, Index, IndexEffect, RefusedEntry, Reservation, ReserveResult, WorkItem,
};
use crate::blossom::policy::pool_for;
use crate::blossom::server::{
    blob_url_on, BlobDescriptor, BlossomError, BlossomServer, ClaimOutcome, Permanent,
    ReleaseOutcome, Retryable,
};
use crate::blossom::types::{
    BlobRecord, Outcome, Ownership, Pool, Reference, RefusalReason, Sha256, WorkKind, WorkOrigin,
};
use crate::outbound::{OutboundTargetKind, OutboundTargetPolicy};

// Bound the whole attempt, including legacy-auth retries, source fallbacks,
// and verification. Leave headroom before a recovery worker can claim its lease.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(25 * 60);
const _: () = assert!(ATTEMPT_TIMEOUT.as_secs() < crate::blossom::index::LEASE_SECS);

const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;
/// Oversize outcomes within an hour that switch to cautious mode.
const CAUTION_THRESHOLD: usize = 3;

/// Delay before retry `attempt` (1-based) of the same item, or `None` once
/// the item should be parked.
pub fn backoff_delay(attempt: u32, max_attempts: u32) -> Option<Duration> {
    if attempt > max_attempts {
        return None;
    }
    let secs = match attempt {
        0 => 0,
        1..=4 => (20u64 << (attempt - 1)).min(120),
        5 => 10 * 60,
        6 => HOUR,
        7 => 6 * HOUR,
        _ => DAY,
    };
    Some(Duration::from_secs(secs))
}

/// What one attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Claimed,
    Mirrored,
    Reuploaded,
    RefusedAllowance(Pool),
    RefusedSize,
    NoSource,
    FailedPermanent,
    Parked,
    Backoff,
    Deferred,
    Dropped,
    Released,
    NotOwned,
    ReleaseFailed,
    Verified,
    Lost,
}

impl Attempt {
    /// The `result` label of `ngit_blossom_retain_total`, for retain outcomes.
    pub fn retain_label(self) -> Option<&'static str> {
        Some(match self {
            Attempt::Claimed => "claimed",
            Attempt::Mirrored => "mirrored",
            Attempt::Reuploaded => "reuploaded",
            Attempt::RefusedAllowance(_) => "refused_allowance",
            Attempt::RefusedSize => "refused_size",
            Attempt::NoSource => "no_source",
            Attempt::FailedPermanent => "failed_permanent",
            Attempt::Parked => "parked",
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptReport {
    pub sha256: Sha256,
    pub kind: WorkKind,
    pub attempt: Attempt,
    pub restoration: bool,
    pub origin: WorkOrigin,
    /// Follow-up work the facade may start at once.
    pub effects: Vec<IndexEffect>,
}

/// Normal or cautious source handling (module design, section 8.7).
#[derive(Debug, Default)]
pub struct Caution {
    oversize: VecDeque<Timestamp>,
    cautious_since: Option<Timestamp>,
    last_oversize: Option<Timestamp>,
}

impl Caution {
    pub fn is_cautious(&mut self, now: Timestamp) -> bool {
        if self.cautious_since.is_some()
            && self
                .last_oversize
                .is_some_and(|last| now.as_secs() >= last.as_secs() + DAY)
        {
            self.cautious_since = None;
            tracing::info!("Blossom retention returned to normal source mode");
        }
        self.cautious_since.is_some()
    }

    /// Record a `Refused(SizeCap)` after transfer.
    pub fn record_oversize(&mut self, now: Timestamp) {
        self.last_oversize = Some(now);
        self.oversize.push_back(now);
        while self
            .oversize
            .front()
            .is_some_and(|at| now.as_secs() >= at.as_secs() + HOUR)
        {
            self.oversize.pop_front();
        }
        if self.oversize.len() >= CAUTION_THRESHOLD && self.cautious_since.is_none() {
            self.cautious_since = Some(now);
            tracing::warn!(
                "Blossom retention entered cautious source mode after repeated oversize sources"
            );
        }
    }
}

pub struct Retainer {
    pub server: Arc<dyn BlossomServer>,
    pub index: Index,
    pub limiter: Arc<crate::blossom::limiter::Limiter>,
    pub outbound: OutboundTargetPolicy,
    pub max_attempts: u32,
    pub caution: Mutex<Caution>,
    unauthorized_logged: Mutex<Option<Timestamp>>,
}

struct Report {
    attempt: Attempt,
    effects: Vec<IndexEffect>,
}

impl From<Attempt> for Report {
    fn from(attempt: Attempt) -> Self {
        Self {
            attempt,
            effects: Vec::new(),
        }
    }
}

/// A source URL that passed the outbound policy.
struct Source {
    url: Url,
    host: String,
}

#[derive(Clone, Copy)]
struct TransferLimit {
    reservation_id: u64,
    started: tokio::time::Instant,
    at: Timestamp,
    cap: u64,
    bytes: u64,
}

impl TransferLimit {
    fn lease_now(self) -> Timestamp {
        Timestamp::from(
            self.at
                .as_secs()
                .saturating_add(self.started.elapsed().as_secs()),
        )
    }
}

enum Step {
    Done(Report),
    /// The keeper server has the bytes after all: claim them.
    Present,
}

impl Retainer {
    /// Resolve a conservative size before admitting pending scopes. HEAD does
    /// not change ownership; all mutations still require durable reservation.
    pub async fn admit_budget(
        &self,
        sha: Sha256,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        let reasons = self.index.budget_candidates(sha, now).await?;
        if reasons.is_empty() {
            return Ok(Vec::new());
        }
        let Ok(permit) = self.limiter.keeper() else {
            return Ok(Vec::new());
        };
        let head = self.server.head(sha).await;
        drop(permit);
        let head = match head {
            Ok(head) => head,
            Err(error) => {
                tracing::info!(%sha, %error, reason = "keeper_head_failed", "Blossom budget admission deferred");
                return Ok(Vec::new());
            }
        };
        let known = head.map(|h| h.size);
        let indexed = self.index.blob(sha).await?.and_then(|blob| blob.size);
        let declared = reasons
            .iter()
            .filter_map(|reason| reason.declared_size)
            .max();
        let (estimate, size_source) = if let Some(bytes) = known {
            (Some(bytes), "keeper_head")
        } else if let Some(bytes) = indexed {
            (Some(bytes), "verified_index")
        } else if let Some(bytes) = declared {
            (Some(bytes), "event_declared")
        } else {
            // Bound external discovery so a slow source cannot monopolize the
            // sweep. Rate limits/timeouts defer admission rather than forcing
            // destructive reclamation based on a larger fallback estimate.
            match tokio::time::timeout(
                Duration::from_secs(5),
                self.admission_source_size(sha, &reasons),
            )
            .await
            {
                Ok(Some(size)) => (
                    size,
                    if size.is_some() {
                        "source_head"
                    } else {
                        "class_cap_estimate"
                    },
                ),
                _ => {
                    tracing::info!(%sha, reason = "source_size_deferred", "Blossom budget admission deferred");
                    return Ok(Vec::new());
                }
            }
        };
        let cap = self.cap_for(&reasons, known.or(indexed));
        let bytes = estimate.unwrap_or(cap);
        if bytes > cap {
            tracing::info!(%sha, known_bytes = bytes, class_cap_bytes = cap,
                reason = "class_size_cap", "Blossom budget admission refused before planning");
            return Ok(Vec::new());
        }
        let (result, effects) = self.index.admit_budget(sha, bytes, now).await?;
        super::metrics::record_budget(result);
        tracing::info!(%sha, ?result, admission_bytes = bytes, class_cap_bytes = cap,
            size_source,
            "Blossom budget admission completed");
        Ok(effects)
    }
    /// Outer None means retry later; inner None preserves the unknown-size
    /// policy when reachable sources provide no usable length. Source lengths
    /// are hints only: retain must reserve and verify the bounded body.
    async fn admission_source_size(
        &self,
        sha: Sha256,
        reasons: &[Reference],
    ) -> Option<Option<u64>> {
        for url in self.candidates(sha, reasons).into_iter().take(3) {
            let Ok(source) = self.authorize(&url).await else {
                continue;
            };
            let Ok(_permit) = self.limiter.source(&source.host) else {
                return None;
            };
            match self.server.head_source(&source.url).await {
                Ok(Some(bytes)) => return Some(Some(bytes)),
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%sha, %error, "Blossom admission source HEAD unavailable")
                }
            }
        }
        Some(None)
    }

    pub fn new(
        server: Arc<dyn BlossomServer>,
        index: Index,
        limiter: Arc<crate::blossom::limiter::Limiter>,
        outbound: OutboundTargetPolicy,
        max_attempts: u32,
    ) -> Self {
        Self {
            server,
            index,
            limiter,
            outbound,
            max_attempts,
            caution: Mutex::new(Caution::default()),
            unauthorized_logged: Mutex::new(None),
        }
    }

    /// Run one leased item.
    pub async fn run(&self, work: DueWork, now: Timestamp) -> anyhow::Result<AttemptReport> {
        self.run_with_reservation(work, now, None).await
    }

    async fn run_with_reservation(
        &self,
        work: DueWork,
        now: Timestamp,
        reservation: Option<Reservation>,
    ) -> anyhow::Result<AttemptReport> {
        let started = tokio::time::Instant::now();
        let attempt = async {
            match work.kind {
                WorkKind::Retain => {
                    self.retain(work.sha256, work.item.clone(), now, reservation)
                        .await
                }
                WorkKind::Release => self.release(work.sha256, work.item.clone(), now).await,
                WorkKind::Verify => self.verify(work.sha256, work.item.clone(), now).await,
            }
        };
        let report = match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            Ok(result) => result?,
            Err(_) => {
                // Cancellation leaves any reservation intact, including uncertainty
                // persisted before a remote mutation. Only recovery may free it.
                let at = Timestamp::from(now.as_secs().saturating_add(started.elapsed().as_secs()));
                let error = BlossomError::retryable(
                    Retryable::Timeout,
                    "Blossom attempt exceeded its overall deadline",
                    true,
                );
                self.backoff(work.sha256, work.kind, work.item.clone(), &error, at)
                    .await?
            }
        };
        Ok(AttemptReport {
            sha256: work.sha256,
            kind: work.kind,
            attempt: report.attempt,
            restoration: work.item.restoration,
            origin: work.item.origin,
            effects: report.effects,
        })
    }

    /// Retry wanted blobs with their existing capacity. Only unwanted blobs
    /// need compensating DELETE; public HEAD alone never frees quota.
    pub async fn recover_reservations(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        let candidates = self.index.reservation_recovery(now, batch).await?;
        let results = futures_util::future::join_all(candidates.into_iter().map(|(sha, candidate)| async move {
            let _permit = match self.limiter.keeper() {
                Ok(permit) => permit,
                Err(_) => return Ok(Vec::new()),
            };
            let Some(reservation) = self.index.claim_reservation_recovery(sha, candidate.id, now).await? else {
                return Ok(Vec::new());
            };
            if self.load(sha, now).await?.is_some_and(|(blob, reasons)| {
                !reasons.is_empty() && !blob.outcome.is_size_cap()
            }) {
                // The new generation fences the abandoned attempt. Keep its
                // capacity while the normal claim/fallback path confirms ownership.
                drop(_permit);
                let report = self.run_with_reservation(
                    DueWork { sha256: sha, kind: WorkKind::Retain, item: WorkItem::new(WorkOrigin::Reconcile) },
                    now,
                    Some(reservation),
                ).await?;
                crate::blossom::metrics::record_attempt(&report);
                return Ok(report.effects);
            }
            if reservation.uncertain {
                match self.server.release(sha).await {
                    Ok(ReleaseOutcome::Released | ReleaseOutcome::NotOwned) => {}
                    Err(error) => {
                        tracing::warn!(%sha, %error, "Uncertain Blossom transfer cleanup failed; retaining reservation");
                        return Ok(Vec::new());
                    }
                }
            }
            self.index.finish_reservation_recovery(sha, reservation.id, now).await
        })).await;
        let mut effects = Vec::new();
        for result in results {
            effects.extend(result?);
        }
        Ok(effects)
    }

    async fn requeue_after(
        &self,
        sha: Sha256,
        kind: WorkKind,
        item: WorkItem,
        now: Timestamp,
        delay: Duration,
    ) -> anyhow::Result<Report> {
        let due = Timestamp::from(now.as_secs() + delay.as_secs().max(1));
        self.index.requeue(sha, kind, due, item).await?;
        Ok(Attempt::Deferred.into())
    }

    /// Retry later under the backoff schedule, parking after the last.
    async fn backoff(
        &self,
        sha: Sha256,
        kind: WorkKind,
        mut item: WorkItem,
        error: &BlossomError,
        now: Timestamp,
    ) -> anyhow::Result<Report> {
        if error.is_retryable_kind(Retryable::RateLimited)
            || error.is_retryable_kind(Retryable::Timeout)
            || error.status == Some(503)
        {
            self.limiter.keeper_pressure();
        }
        item.attempts += 1;
        item.last_error = Some(error.to_string());
        match backoff_delay(item.attempts, self.max_attempts) {
            Some(delay) => {
                let due = Timestamp::from(now.as_secs() + delay.as_secs());
                self.index.requeue(sha, kind, due, item).await?;
                Ok(Attempt::Backoff.into())
            }
            None if kind == WorkKind::Retain => {
                tracing::warn!(%sha, error = %error, "Parking Blossom retain after repeated failures");
                let effects = self
                    .index
                    .set_outcome(sha, Outcome::refused(RefusalReason::Parked, now), None, now)
                    .await?;
                Ok(Report {
                    attempt: Attempt::Parked,
                    effects,
                })
            }
            None => {
                // Releases and verifies are never dropped: retry daily.
                let due = Timestamp::from(now.as_secs() + DAY);
                self.index.requeue(sha, kind, due, item).await?;
                Ok(Attempt::Backoff.into())
            }
        }
    }

    async fn refuse(
        &self,
        sha: Sha256,
        reason: RefusalReason,
        now: Timestamp,
    ) -> anyhow::Result<Report> {
        let attempt = match &reason {
            RefusalReason::Allowance(pool) => Attempt::RefusedAllowance(*pool),
            RefusalReason::SizeCap => Attempt::RefusedSize,
            RefusalReason::NoSource => Attempt::NoSource,
            RefusalReason::Permanent(_) => Attempt::FailedPermanent,
            RefusalReason::Parked => Attempt::Parked,
        };
        let effects = self
            .index
            .set_outcome(sha, Outcome::refused(reason, now), None, now)
            .await?;
        Ok(Report { attempt, effects })
    }

    async fn load(
        &self,
        sha: Sha256,
        now: Timestamp,
    ) -> anyhow::Result<Option<(BlobRecord, Vec<Reference>)>> {
        self.index
            .read(move |view| {
                let Some(blob) = view.blob(sha)? else {
                    return Ok(None);
                };
                let refs = view.refs(sha)?;
                let reasons = view.reasons(&refs, now);
                Ok(Some((blob, reasons)))
            })
            .await
    }

    /// The largest cap among the reasons' classes; a reference whose size
    /// was unknown at extraction is classed with `size` when known.
    fn cap_for(&self, reasons: &[Reference], size: Option<u64>) -> u64 {
        let policy = self.index.policy();
        reasons
            .iter()
            .map(|reason| {
                let class = match (reason.declared_size, size) {
                    (None, Some(size)) => {
                        crate::blossom::index::View::reclassify_with(&policy.classes, reason, size)
                    }
                    _ => reason.class.clone(),
                };
                policy.plans.max_blob_bytes(&reason.plan, &class)
            })
            .max()
            .unwrap_or(u64::MAX)
    }

    async fn retain(
        &self,
        sha: Sha256,
        item: WorkItem,
        now: Timestamp,
        reservation: Option<Reservation>,
    ) -> anyhow::Result<Report> {
        let Some((blob, reasons)) = self.load(sha, now).await? else {
            return Ok(Attempt::Dropped.into());
        };
        if reasons.is_empty()
            || blob.outcome.is_size_cap()
            || (blob.ownership.is_owned() && reservation.is_none())
        {
            let effects = self.index.complete(sha, WorkKind::Retain, now).await?;
            return Ok(Report {
                attempt: Attempt::Dropped,
                effects,
            });
        }

        let permit = match self.limiter.keeper() {
            Ok(permit) => permit,
            Err(delay) => {
                return self
                    .requeue_after(sha, WorkKind::Retain, item, now, delay)
                    .await
            }
        };
        let head = match self.server.head(sha).await {
            Ok(head) => head,
            Err(error) if error.is_retryable() => {
                return self.backoff(sha, WorkKind::Retain, item, &error, now).await
            }
            Err(error) => {
                return self
                    .refuse(sha, RefusalReason::Permanent(error.to_string()), now)
                    .await
            }
        };
        drop(permit);

        // Admission: class cap, then pool, before any transfer.
        let known = head.as_ref().map(|head| head.size);
        let cap = self.cap_for(&reasons, known);
        let declared = reasons
            .iter()
            .filter_map(|reason| reason.declared_size)
            .max();
        // A fair-budget admission may be based on a source HEAD rather than
        // a keeper copy. Use that durable estimate for reservation too; the
        // smaller reservation forces bounded, hash-verified re-upload below.
        let admitted = self.index.policy().budget.as_ref().and_then(|_| {
            reasons
                .iter()
                .filter_map(|reason| reason.budget.as_ref())
                .map(|budget| budget.bytes)
                .max()
        });
        let estimate = known.or(admitted).or(declared).unwrap_or(cap);
        if estimate > cap {
            return self.refuse(sha, RefusalReason::SizeCap, now).await;
        }
        let pool = pool_for(reasons.iter().map(|reason| reason.author_role));
        // Reserve as much of the class cap as fits. If only the declared
        // estimate fits, enforce the reserved byte limit before uploading.
        let admission = match reservation {
            Some(reservation) => ReserveResult::Ready(reservation),
            None => {
                self.index
                    .reserve(sha, pool, estimate, known.unwrap_or(cap), now)
                    .await?
            }
        };
        let reservation = match admission {
            ReserveResult::Ready(reservation) => reservation,
            ReserveResult::Busy => {
                return self
                    .requeue_after(sha, WorkKind::Retain, item, now, Duration::from_secs(60))
                    .await;
            }
            ReserveResult::Full(usage) => {
                let entry = RefusedEntry {
                    usage_at_refusal: usage.bytes,
                    estimate,
                    examined_at: now,
                };
                let effects = self
                    .index
                    .set_outcome(
                        sha,
                        Outcome::refused(RefusalReason::Allowance(pool), now),
                        Some(entry),
                        now,
                    )
                    .await?;
                return Ok(Report {
                    attempt: Attempt::RefusedAllowance(pool),
                    effects,
                });
            }
        };
        let limit = TransferLimit {
            reservation_id: reservation.id,
            started: tokio::time::Instant::now(),
            at: now,
            cap,
            bytes: reservation.budget.min(cap),
        };
        let result = self
            .retain_reserved(sha, item, &reasons, limit, head.is_some(), now)
            .await;
        self.index
            .finish_safe_reservation(sha, reservation.id)
            .await?;
        result
    }

    async fn retain_reserved(
        &self,
        sha: Sha256,
        item: WorkItem,
        reasons: &[Reference],
        limit: TransferLimit,
        present: bool,
        now: Timestamp,
    ) -> anyhow::Result<Report> {
        if item.origin == WorkOrigin::Backfill && !present {
            if let Err(delay) = self.limiter.spend_backfill_bytes(limit.bytes) {
                return self
                    .requeue_after(sha, WorkKind::Retain, item, now, delay)
                    .await;
            }
        }

        if present {
            return self.claim_present(sha, item, reasons, limit, now).await;
        }
        match self
            .retain_from_sources(sha, item.clone(), reasons, limit, now)
            .await?
        {
            Step::Done(report) => Ok(report),
            Step::Present => self.claim_present(sha, item, reasons, limit, now).await,
        }
    }

    /// The keeper server has the bytes: add keeper ownership without
    /// moving them where possible.
    async fn claim_present(
        &self,
        sha: Sha256,
        item: WorkItem,
        reasons: &[Reference],
        limit: TransferLimit,
        now: Timestamp,
    ) -> anyhow::Result<Report> {
        let cap = limit.cap;
        let _permit = match self.limiter.keeper() {
            Ok(permit) => permit,
            Err(delay) => {
                return self
                    .requeue_after(sha, WorkKind::Retain, item, now, delay)
                    .await
            }
        };
        if self.server.configured().hash_short_circuit {
            self.index
                .transfer_started(sha, limit.reservation_id, limit.lease_now())
                .await?;
            match self.server.claim(sha).await {
                Ok(ClaimOutcome::Claimed(descriptor)) => {
                    return self
                        .own(
                            sha,
                            item,
                            &descriptor,
                            reasons,
                            None,
                            Attempt::Claimed,
                            limit,
                            now,
                        )
                        .await
                }
                Ok(ClaimOutcome::NotPresent) => {
                    // Gone between HEAD and claim: treat as absent.
                    return match self
                        .retain_from_sources(sha, item.clone(), reasons, limit, now)
                        .await?
                    {
                        Step::Done(report) => Ok(report),
                        Step::Present => {
                            let error = BlossomError::retryable(
                                Retryable::ServerError,
                                "blob flickered between present and absent",
                                true,
                            );
                            self.backoff(sha, WorkKind::Retain, item, &error, now).await
                        }
                    };
                }
                Ok(ClaimOutcome::Unsupported) => {}
                Err(error) if error.is_retryable() => {
                    return self.backoff(sha, WorkKind::Retain, item, &error, now).await
                }
                Err(error) => {
                    tracing::debug!(%sha, %error, "Blossom claim failed; using the claim fallback");
                }
            }
        }

        // Claim fallback: the keeper server mirrors its own public copy.
        if self.server.configured().mirror {
            let own = blob_url_on(self.server.base_url(), sha);
            self.index
                .transfer_started(sha, limit.reservation_id, limit.lease_now())
                .await?;
            match self.server.mirror(sha, &own).await {
                Ok(descriptor) => {
                    return self
                        .own(
                            sha,
                            item,
                            &descriptor,
                            reasons,
                            None,
                            Attempt::Claimed,
                            limit,
                            now,
                        )
                        .await
                }
                Err(error) if error.is_retryable() => {
                    return self.backoff(sha, WorkKind::Retain, item, &error, now).await
                }
                Err(error) => {
                    tracing::debug!(%sha, %error, "Blossom self-mirror failed; re-uploading");
                }
            }
        }

        // Last resort: download the keeper server's copy and upload it.
        let body = match self.server.fetch(sha, cap).await {
            Ok(body) => body,
            Err(error) if error.is_retryable() => {
                return self.backoff(sha, WorkKind::Retain, item, &error, now).await
            }
            Err(error) if error.is_permanent(Permanent::SourceTooLarge) => {
                return self.refuse(sha, RefusalReason::SizeCap, now).await
            }
            Err(error) => {
                return self
                    .refuse(sha, RefusalReason::Permanent(error.to_string()), now)
                    .await
            }
        };
        self.index
            .transfer_started(sha, limit.reservation_id, limit.lease_now())
            .await?;
        match self.server.upload(body).await {
            Ok(descriptor) => {
                self.own(
                    sha,
                    item,
                    &descriptor,
                    reasons,
                    None,
                    Attempt::Reuploaded,
                    limit,
                    now,
                )
                .await
            }
            Err(error) if error.is_retryable() => {
                self.backoff(sha, WorkKind::Retain, item, &error, now).await
            }
            Err(error) => {
                self.refuse(sha, RefusalReason::Permanent(error.to_string()), now)
                    .await
            }
        }
    }

    /// Candidate sources: the references' sources in order, then the
    /// authors' BUD-03 servers, deduplicated, skipping the keeper server.
    fn candidates(&self, sha: Sha256, reasons: &[Reference]) -> Vec<Url> {
        let keeper = self.server.base_url();
        let mut urls: Vec<Url> = Vec::new();
        let sources = reasons
            .iter()
            .flat_map(|reason| reason.sources.iter().cloned());
        let fallbacks = reasons.iter().flat_map(|reason| {
            reason
                .fallback_servers
                .iter()
                .map(|server| blob_url_on(server, sha))
        });
        for url in sources.chain(fallbacks) {
            let same_server = url.scheme() == keeper.scheme()
                && url.host_str() == keeper.host_str()
                && url.port_or_known_default() == keeper.port_or_known_default();
            if !same_server && !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls
    }

    async fn authorize(&self, url: &Url) -> Result<Source, String> {
        let resolved = self
            .outbound
            .authorize_resolved(OutboundTargetKind::EventBlob, url.as_str())
            .await?;
        Ok(Source {
            url: url.clone(),
            host: resolved.target.host,
        })
    }

    /// The keeper server lacks the blob: mirror or re-upload from sources.
    async fn retain_from_sources(
        &self,
        sha: Sha256,
        mut item: WorkItem,
        reasons: &[Reference],
        limit: TransferLimit,
        now: Timestamp,
    ) -> anyhow::Result<Step> {
        let cap = limit.cap;
        let candidates = self.candidates(sha, reasons);
        if candidates.is_empty() {
            return Ok(Step::Done(
                self.refuse(sha, RefusalReason::NoSource, now).await?,
            ));
        }
        let mut last_error = String::from("no source passed the outbound policy");
        let start = item.source_index.min(candidates.len());
        for (index, url) in candidates.iter().enumerate().skip(start) {
            item.source_index = index;
            let source = match self.authorize(url).await {
                Ok(source) => source,
                Err(reason) => {
                    tracing::debug!(%sha, %url, %reason, "Skipping Blossom source refused by policy");
                    last_error = format!("{url}: {reason}");
                    continue;
                }
            };
            let permit = match self.limiter.source(&source.host) {
                Ok(permit) => permit,
                Err(delay) => {
                    return Ok(Step::Done(
                        self.requeue_after(sha, WorkKind::Retain, item, now, delay)
                            .await?,
                    ))
                }
            };
            let _keeper = match self.limiter.keeper() {
                Ok(permit) => permit,
                Err(delay) => {
                    return Ok(Step::Done(
                        self.requeue_after(sha, WorkKind::Retain, item, now, delay)
                            .await?,
                    ))
                }
            };
            let mut reupload = !self.server.configured().mirror
                || self.limiter.is_liar(&source.host)
                || limit.bytes < cap;
            let mut claimed = None;
            let cautious = self.caution.lock().expect("caution lock").is_cautious(now);
            if !reupload && cautious {
                match self.server.head_source(&source.url).await {
                    Ok(Some(length)) if length > cap => {
                        return Ok(Step::Done(
                            self.refuse(sha, RefusalReason::SizeCap, now).await?,
                        ))
                    }
                    Ok(Some(length)) => claimed = Some(length),
                    Ok(None) => reupload = true,
                    Err(error) if error.is_retryable() => {
                        return Ok(Step::Done(
                            self.backoff(sha, WorkKind::Retain, item, &error, now)
                                .await?,
                        ))
                    }
                    Err(error) => {
                        last_error = format!("{url}: {error}");
                        continue;
                    }
                }
            }

            let result = if reupload {
                match self
                    .server
                    .fetch_source(sha, &source.url, limit.bytes)
                    .await
                {
                    Ok(body) => {
                        drop(permit);
                        self.index
                            .transfer_started(sha, limit.reservation_id, limit.lease_now())
                            .await?;
                        self.server
                            .upload(body)
                            .await
                            .map(|descriptor| (descriptor, Attempt::Reuploaded))
                    }
                    Err(error) => {
                        drop(permit);
                        if error.exceeded_claimed_length() && self.limiter.mark_liar(&source.host) {
                            tracing::warn!(host = %source.host, "Blossom source host served more than it claimed; re-uploading from it from now on");
                        }
                        if error.is_permanent(Permanent::SourceTooLarge) {
                            if limit.bytes < cap {
                                let pool =
                                    pool_for(reasons.iter().map(|reason| reason.author_role));
                                let usage = self.index.pool_usage(pool).await?;
                                let effects = self
                                    .index
                                    .set_outcome(
                                        sha,
                                        Outcome::refused(RefusalReason::Allowance(pool), now),
                                        Some(RefusedEntry {
                                            usage_at_refusal: usage.bytes,
                                            estimate: limit.bytes.saturating_add(1),
                                            examined_at: now,
                                        }),
                                        now,
                                    )
                                    .await?;
                                return Ok(Step::Done(Report {
                                    attempt: Attempt::RefusedAllowance(pool),
                                    effects,
                                }));
                            }
                            return Ok(Step::Done(
                                self.refuse(sha, RefusalReason::SizeCap, now).await?,
                            ));
                        }
                        if error.is_retryable_kind(Retryable::RateLimited) {
                            self.limiter.source_rate_limited(&source.host);
                        }
                        if error.is_retryable_kind(Retryable::Timeout)
                            && self.limiter.source_cut_off(&source.host)
                        {
                            tracing::warn!(host = %source.host, "Parking slow Blossom source host for an hour");
                        }
                        if error.is_retryable() {
                            return Ok(Step::Done(
                                self.backoff(sha, WorkKind::Retain, item, &error, now)
                                    .await?,
                            ));
                        }
                        last_error = format!("{url}: {error}");
                        continue;
                    }
                }
            } else {
                self.index
                    .transfer_started(sha, limit.reservation_id, limit.lease_now())
                    .await?;
                let result = self
                    .server
                    .mirror(sha, &source.url)
                    .await
                    .map(|descriptor| (descriptor, Attempt::Mirrored));
                drop(permit);
                result
            };

            match result {
                Ok((descriptor, attempt)) => {
                    let liar_host = claimed.map(|_| source.host.clone());
                    return Ok(Step::Done(
                        self.own(
                            sha,
                            item,
                            &descriptor,
                            reasons,
                            liar_host,
                            attempt,
                            limit,
                            now,
                        )
                        .await?,
                    ));
                }
                Err(error) if error.is_retryable() => {
                    if error.uncertain {
                        if let Ok(Some(_)) = self.server.head(sha).await {
                            return Ok(Step::Present);
                        }
                    }
                    return Ok(Step::Done(
                        self.backoff(sha, WorkKind::Retain, item, &error, now)
                            .await?,
                    ));
                }
                Err(error) => {
                    last_error = format!("{url}: {error}");
                }
            }
        }
        tracing::info!(%sha, error = %last_error, "Every Blossom source failed");
        Ok(Step::Done(
            self.refuse(sha, RefusalReason::Permanent(last_error), now)
                .await?,
        ))
    }

    /// After a successful claim, mirror, or upload: confirm with HEAD,
    /// record ownership and charge, and release at once if the keeper
    /// server's size exceeds the cap.
    #[allow(clippy::too_many_arguments)]
    async fn own(
        &self,
        sha: Sha256,
        item: WorkItem,
        descriptor: &BlobDescriptor,
        reasons: &[Reference],
        claimed_by: Option<String>,
        attempt: Attempt,
        limit: TransferLimit,
        now: Timestamp,
    ) -> anyhow::Result<Report> {
        self.index
            .transfer_reported(sha, limit.reservation_id, descriptor.size)
            .await?;
        let size = match self.server.head(sha).await {
            Ok(Some(head)) if head.size == descriptor.size => head.size,
            Ok(Some(head)) => {
                self.index
                    .transfer_reported(sha, limit.reservation_id, head.size)
                    .await?;
                let error = BlossomError::retryable(
                    Retryable::ServerError,
                    format!(
                        "HEAD size {} differs from descriptor size {}",
                        head.size, descriptor.size
                    ),
                    true,
                );
                return self.backoff(sha, WorkKind::Retain, item, &error, now).await;
            }
            Ok(None) => {
                let error = BlossomError::retryable(
                    Retryable::ServerError,
                    "blob missing on HEAD after a successful store",
                    true,
                );
                return self.backoff(sha, WorkKind::Retain, item, &error, now).await;
            }
            Err(error) => return self.backoff(sha, WorkKind::Retain, item, &error, now).await,
        };
        let Some(mut effects) = self
            .index
            .finish_retain(sha, limit.reservation_id, size, now)
            .await?
        else {
            return Ok(Attempt::Deferred.into());
        };
        if size > self.cap_for(reasons, Some(size)) {
            tracing::warn!(%sha, size, "Blossom blob exceeds its class cap after transfer; releasing");
            self.caution
                .lock()
                .expect("caution lock")
                .record_oversize(now);
            if let Some(host) = claimed_by {
                if self.limiter.mark_liar(&host) {
                    tracing::warn!(%host, "Blossom source host served more than it claimed; re-uploading from it from now on");
                }
            }
            effects.extend(
                self.index
                    .set_outcome(
                        sha,
                        Outcome::refused(RefusalReason::SizeCap, now),
                        None,
                        now,
                    )
                    .await?,
            );
            return Ok(Report {
                attempt: Attempt::RefusedSize,
                effects,
            });
        }
        Ok(Report { attempt, effects })
    }

    async fn release(&self, sha: Sha256, item: WorkItem, now: Timestamp) -> anyhow::Result<Report> {
        let Some((blob, reasons)) = self.load(sha, now).await? else {
            return Ok(Attempt::Dropped.into());
        };
        let wanted = !reasons.is_empty() && !blob.outcome.is_size_cap();
        if wanted {
            // A hook won the race.
            let effects = self.index.complete(sha, WorkKind::Release, now).await?;
            return Ok(Report {
                attempt: Attempt::Dropped,
                effects,
            });
        }
        if !matches!(
            blob.ownership,
            Ownership::Owned { .. } | Ownership::Releasing
        ) {
            let mut effects = self
                .index
                .set_ownership(sha, Ownership::NotOwned, None, now)
                .await?;
            effects.extend(self.index.complete(sha, WorkKind::Release, now).await?);
            return Ok(Report {
                attempt: Attempt::NotOwned,
                effects,
            });
        }
        let _permit = match self.limiter.keeper() {
            Ok(permit) => permit,
            Err(delay) => {
                return self
                    .requeue_after(sha, WorkKind::Release, item, now, delay)
                    .await
            }
        };
        self.index
            .set_ownership(sha, Ownership::Releasing, None, now)
            .await?;
        match self.server.release(sha).await {
            Ok(outcome) => {
                let mut effects = self
                    .index
                    .set_ownership(sha, Ownership::NotOwned, None, now)
                    .await?;
                effects.extend(self.index.complete(sha, WorkKind::Release, now).await?);
                tracing::debug!(%sha, ?outcome, "Released Blossom blob");
                Ok(Report {
                    attempt: match outcome {
                        ReleaseOutcome::Released => Attempt::Released,
                        ReleaseOutcome::NotOwned => Attempt::NotOwned,
                    },
                    effects,
                })
            }
            Err(error) if error.is_retryable() => {
                self.backoff(sha, WorkKind::Release, item, &error, now)
                    .await?;
                Ok(Attempt::ReleaseFailed.into())
            }
            Err(error) if error.is_permanent(Permanent::NotFound) => {
                let mut effects = self
                    .index
                    .set_ownership(sha, Ownership::NotOwned, None, now)
                    .await?;
                effects.extend(self.index.complete(sha, WorkKind::Release, now).await?);
                Ok(Report {
                    attempt: Attempt::NotOwned,
                    effects,
                })
            }
            Err(error) => {
                {
                    let mut logged = self.unauthorized_logged.lock().expect("log lock");
                    let quiet = error.is_permanent(Permanent::Unauthorized)
                        && logged.is_some_and(|at| now.as_secs() < at.as_secs() + HOUR);
                    if !quiet {
                        tracing::error!(%sha, %error, "Blossom release refused; retrying daily");
                        if error.is_permanent(Permanent::Unauthorized) {
                            *logged = Some(now);
                        }
                    }
                }
                let mut item = item;
                item.last_error = Some(error.to_string());
                self.index
                    .requeue(
                        sha,
                        WorkKind::Release,
                        Timestamp::from(now.as_secs() + DAY),
                        item,
                    )
                    .await?;
                Ok(Attempt::ReleaseFailed.into())
            }
        }
    }

    async fn verify(&self, sha: Sha256, item: WorkItem, now: Timestamp) -> anyhow::Result<Report> {
        let Some((blob, _)) = self.load(sha, now).await? else {
            return Ok(Attempt::Dropped.into());
        };
        if !blob.ownership.is_owned() {
            let effects = self.index.complete(sha, WorkKind::Verify, now).await?;
            return Ok(Report {
                attempt: Attempt::Dropped,
                effects,
            });
        }
        let _permit = match self.limiter.keeper() {
            Ok(permit) => permit,
            Err(delay) => {
                return self
                    .requeue_after(sha, WorkKind::Verify, item, now, delay)
                    .await
            }
        };
        match self.server.head(sha).await {
            Ok(Some(head)) if blob.size.is_none_or(|size| size == head.size) => {
                self.index.mark_verified(sha, Some(head.size), now).await?;
                let effects = self.index.complete(sha, WorkKind::Verify, now).await?;
                Ok(Report {
                    attempt: Attempt::Verified,
                    effects,
                })
            }
            Ok(_) => {
                tracing::warn!(%sha, "Blossom blob owned by the keeper is gone from the keeper server");
                let mut effects = self
                    .index
                    .set_ownership(sha, Ownership::Lost { at: now }, None, now)
                    .await?;
                effects.extend(self.index.complete(sha, WorkKind::Verify, now).await?);
                Ok(Report {
                    attempt: Attempt::Lost,
                    effects,
                })
            }
            Err(error) if error.is_retryable() => {
                self.backoff(sha, WorkKind::Verify, item, &error, now).await
            }
            Err(error) => {
                tracing::warn!(%sha, %error, "Blossom verify failed");
                let effects = self.index.complete(sha, WorkKind::Verify, now).await?;
                Ok(Report {
                    attempt: Attempt::Dropped,
                    effects,
                })
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeSet;

    use bytes::Bytes;
    use nostr_sdk::prelude::{EventId, Keys};

    use super::*;
    use crate::blossom::index::memory::MemoryIndex;
    use crate::blossom::index::{invariants, IndexPolicy};
    use crate::blossom::limiter::{Limiter, LimiterConfig};
    use crate::blossom::policy::{Plan, PlanBook};
    use crate::blossom::server::fake::{FakeBlossomServer, FakeSource, Fault, Op};
    use crate::blossom::server::ServerCapabilities;
    use crate::blossom::types::{AuthorRole, ReferenceState, RepoCoordinate};

    /// Caps small enough to exceed in a test: `other` 100 bytes.
    pub(crate) fn small_plan() -> Plan {
        let mut plan = Plan::starting_default();
        for terms in plan.classes.values_mut() {
            terms.max_blob_bytes = 100;
        }
        plan.total_member_bytes = Some(1_000);
        plan.total_non_member_bytes = Some(300);
        plan
    }

    struct Harness {
        server: Arc<FakeBlossomServer>,
        index: Index,
        retainer: Retainer,
        author: Keys,
        now: std::cell::Cell<u64>,
        next_event: std::cell::Cell<u8>,
    }

    fn harness(caps: ServerCapabilities) -> Harness {
        harness_with(
            caps,
            OutboundTargetPolicy {
                allow_non_global: true,
            },
        )
    }

    fn harness_with(caps: ServerCapabilities, outbound: OutboundTargetPolicy) -> Harness {
        let server = Arc::new(FakeBlossomServer::new(Keys::generate(), caps));
        let index = Index::new(
            Arc::new(MemoryIndex::new()),
            IndexPolicy {
                budget: None,
                plans: PlanBook::single(small_plan()),
                classes: Default::default(),
            },
        );
        let limiter = Arc::new(Limiter::new(LimiterConfig {
            server_per_minute: 0,
            source_host_per_minute: 0,
            ..LimiterConfig::default()
        }));
        let retainer = Retainer::new(server.clone(), index.clone(), limiter, outbound, 8);
        Harness {
            server,
            index,
            retainer,
            author: Keys::generate(),
            now: std::cell::Cell::new(1_000_000),
            next_event: std::cell::Cell::new(1),
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    impl Harness {
        fn now(&self) -> Timestamp {
            Timestamp::from(self.now.get())
        }

        fn advance(&self, secs: u64) {
            self.now.set(self.now.get() + secs);
        }

        async fn serve(
            &self,
            sha: Sha256,
            sources: Vec<Url>,
            role: AuthorRole,
            declared: Option<u64>,
        ) {
            let event = self.next_event.get();
            self.next_event.set(event + 1);
            let author = self.author.public_key();
            let reference = Reference {
                manifest: None,
                budget: None,
                sha256: sha,
                event_id: EventId::from_byte_array([event; 32]),
                event_kind: 1,
                author,
                author_role: role,
                repositories: vec![RepoCoordinate {
                    kind: 30617,
                    owner: author,
                    identifier: "repo".into(),
                    hosted: true,
                }],
                sources,
                fallback_servers: vec![],
                mime: None,
                declared_size: declared,
                class: "other".into(),
                plan: "default".into(),
                event_created_at: None,
                accepted_at: self.now(),
                state: ReferenceState::Served,
                state_changed_at: self.now(),
                outcome: Outcome::Pending,
                rule_id: "conversation".into(),
            };
            self.index
                .record(vec![reference], self.now(), WorkOrigin::Live)
                .await
                .unwrap();
        }

        /// Run every due item once.
        async fn run_due(&self) -> Vec<AttemptReport> {
            let now = self.now();
            let due = self
                .index
                .dequeue_due(now, 100, 100, 100, now)
                .await
                .unwrap();
            let mut reports = Vec::new();
            for work in due {
                reports.push(self.retainer.run(work, now).await.unwrap());
            }
            invariants::check(&self.index, now).await;
            reports
        }

        async fn run_one(&self) -> Attempt {
            let reports = self.run_due().await;
            assert_eq!(reports.len(), 1, "{reports:?}");
            reports[0].attempt
        }

        async fn blob(&self, sha: Sha256) -> BlobRecord {
            self.index.blob(sha).await.unwrap().unwrap()
        }

        fn source(&self, host: &str, bytes: &'static [u8]) -> (Sha256, Url) {
            let sha = Sha256::digest(bytes);
            let source = url(&format!("https://{host}/{sha}"));
            self.server
                .add_source(source.clone(), Bytes::from_static(bytes));
            (sha, source)
        }
    }

    #[tokio::test]
    async fn served_reference_claims_in_place() {
        let h = harness(ServerCapabilities::ALL);
        let user = Keys::generate().public_key();
        let sha = h.server.user_upload(&b"present"[..], user, None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Claimed);
        assert_eq!(
            h.server.owners(sha),
            BTreeSet::from([user, h.server.keeper()])
        );
        assert!(!h.server.ops().contains(&Op::Upload) && !h.server.ops().contains(&Op::Mirror));
        assert_eq!(h.blob(sha).await.charged, Some((Pool::NonMember, 7)));
    }

    #[tokio::test]
    async fn served_reference_mirrors_from_first_passing_source() {
        let h = harness_with(ServerCapabilities::ALL, OutboundTargetPolicy::default());
        let bytes: &'static [u8] = b"elsewhere";
        let sha = Sha256::digest(bytes);
        let refused = url(&format!("http://127.0.0.1/{sha}"));
        let first = url(&format!("https://1.1.1.1/{sha}"));
        let second = url(&format!("https://8.8.8.8/{sha}"));
        h.server
            .add_source(first.clone(), Bytes::from_static(bytes));
        h.serve(
            sha,
            vec![refused, first.clone(), second],
            AuthorRole::Other,
            None,
        )
        .await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        let mirrors: Vec<_> = h
            .server
            .calls()
            .into_iter()
            .filter(|c| c.op == Op::Mirror)
            .collect();
        assert_eq!(mirrors.len(), 1);
        assert_eq!(mirrors[0].url.as_ref(), Some(&first));
        assert_eq!(h.server.owners(sha), BTreeSet::from([h.server.keeper()]));
    }

    #[tokio::test]
    async fn no_source_is_refused() {
        let h = harness(ServerCapabilities::ALL);
        h.serve(Sha256([4; 32]), vec![], AuthorRole::Other, None)
            .await;
        assert_eq!(h.run_one().await, Attempt::NoSource);
    }

    #[tokio::test]
    async fn claim_fallback_self_mirrors_first() {
        let caps = ServerCapabilities {
            hash_short_circuit: false,
            ..ServerCapabilities::ALL
        };
        let h = harness(caps);
        let sha = h
            .server
            .user_upload(&b"present"[..], Keys::generate().public_key(), None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Claimed);
        let mirrors: Vec<_> = h
            .server
            .calls()
            .into_iter()
            .filter(|c| c.op == Op::Mirror)
            .collect();
        assert_eq!(mirrors[0].url, Some(blob_url_on(h.server.base_url(), sha)));
        assert_eq!(h.server.count(Op::Fetch) + h.server.count(Op::Upload), 0);
        assert!(h.server.keeper_owns(sha));
    }

    #[tokio::test]
    async fn claim_fallback_reuploads_when_self_mirror_fails() {
        let caps = ServerCapabilities {
            hash_short_circuit: false,
            ..ServerCapabilities::ALL
        };
        let h = harness(caps);
        let sha = h
            .server
            .user_upload(&b"present!"[..], Keys::generate().public_key(), None);
        h.server.fail(
            Op::Mirror,
            BlossomError::permanent(Permanent::Forbidden, "no"),
        );
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        let ops = h.server.ops();
        assert!(ops.contains(&Op::Fetch) && ops.contains(&Op::Upload));
        assert!(!ops.contains(&Op::FetchSource));
        assert_eq!(h.blob(sha).await.charged, Some((Pool::NonMember, 8)));
    }

    #[tokio::test]
    async fn mirror_fallback_fetches_and_uploads() {
        let h = harness(ServerCapabilities::NONE);
        let (sha, source) = h.source("cdn.example", b"fetch me");
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        let ops = h.server.ops();
        assert_eq!(ops.iter().filter(|op| **op == Op::FetchSource).count(), 1);
        assert!(ops.contains(&Op::Upload) && !ops.contains(&Op::Mirror));
        assert!(h.server.keeper_owns(sha));

        // Too large: the body is cut off at the cap.
        let big: &'static [u8] = &[7u8; 150];
        let (big_sha, big_source) = h.source("cdn.example", big);
        h.server.add_source_with(
            big_source.clone(),
            FakeSource::Bytes {
                bytes: Bytes::from_static(big),
                content_length: Some(None),
            },
        );
        h.serve(big_sha, vec![big_source], AuthorRole::Other, None)
            .await;
        assert_eq!(h.run_one().await, Attempt::RefusedSize);

        // Wrong bytes: the next source is tried, then the blob is refused.
        let wanted = Sha256::digest(b"wanted bytes");
        let wrong = url(&format!("https://cdn.example/{wanted}"));
        h.server.add_source(wrong.clone(), &b"other bytes"[..]);
        h.serve(wanted, vec![wrong], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::FailedPermanent);
        assert!(h.blob(wanted).await.outcome.is_refused());
    }

    #[tokio::test]
    async fn provider_without_any_optional_capability() {
        let h = harness(ServerCapabilities::NONE);
        let sha = h
            .server
            .user_upload(&b"on keeper"[..], Keys::generate().public_key(), None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        assert!(h.server.keeper_owns(sha));
        let (other, source) = h.source("cdn.example", b"elsewhere");
        h.serve(other, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        assert!(h.server.keeper_owns(other));
    }

    #[tokio::test]
    async fn backoff_schedule_and_parking() {
        let h = harness(ServerCapabilities::ALL);
        let sha = Sha256([9; 32]);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        let expected = [20u64, 40, 80, 120, 600, 3600, 21600, 86400];
        for delay in expected {
            h.server.fail(
                Op::Head,
                BlossomError::retryable(Retryable::ServerError, "down", true),
            );
            assert_eq!(h.run_one().await, Attempt::Backoff);
            let (_, due) = h.blob(sha).await.work.unwrap();
            assert_eq!(due.as_secs(), h.now.get() + delay);
            h.advance(delay);
        }
        h.server.fail(
            Op::Head,
            BlossomError::retryable(Retryable::ServerError, "down", true),
        );
        assert_eq!(h.run_one().await, Attempt::Parked);
        let blob = h.blob(sha).await;
        assert!(blob.work.is_none());
        assert_eq!(
            blob.outcome,
            Outcome::refused(RefusalReason::Parked, h.now())
        );
        // A new reason re-arms it at attempt 1.
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        let blob = h.blob(sha).await;
        assert_eq!(blob.work.unwrap().0, WorkKind::Retain);
        assert_eq!(
            h.index
                .read(move |v| v.work_item(&blob))
                .await
                .unwrap()
                .unwrap()
                .attempts,
            0
        );
    }

    #[tokio::test]
    async fn uncertain_mirror_error_checks_head_before_backoff() {
        let h = harness(ServerCapabilities::ALL);
        let (sha, source) = h.source("cdn.example", b"stored anyway");
        h.server.inject(Fault::FailAfter {
            op: Op::Mirror,
            error: BlossomError::retryable(Retryable::Timeout, "timed out", true),
        });
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Claimed);
        let ops = h.server.ops();
        let mirror = ops.iter().position(|op| *op == Op::Mirror).unwrap();
        assert_eq!(ops[mirror + 1], Op::Head);
        assert!(h.server.keeper_owns(sha));

        // Not stored: back off.
        let (other, source) = h.source("cdn.example", b"not stored");
        h.server.fail(
            Op::Mirror,
            BlossomError::retryable(Retryable::Timeout, "timed out", true),
        );
        h.serve(other, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Backoff);
    }

    #[tokio::test]
    async fn size_cap_refuses_before_transfer() {
        let h = harness(ServerCapabilities::ALL);
        let sha = h
            .server
            .user_upload(vec![1u8; 150], Keys::generate().public_key(), None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::RefusedSize);
        assert!(!h.server.ops().contains(&Op::Claim));
        // Declared size over the cap, absent from the keeper server.
        let (other, source) = h.source("cdn.example", b"small really");
        h.serve(other, vec![source], AuthorRole::Other, Some(1_000))
            .await;
        assert_eq!(h.run_one().await, Attempt::RefusedSize);
        assert!(!h.server.ops().contains(&Op::Mirror));
    }

    #[tokio::test]
    async fn server_size_over_cap_releases_after_transfer() {
        let h = harness(ServerCapabilities::ALL);
        let (sha, source) = h.source("cdn.example", &[2u8; 150]);
        h.serve(sha, vec![source], AuthorRole::Other, Some(10))
            .await;
        assert_eq!(h.run_one().await, Attempt::RefusedSize);
        assert_eq!(h.blob(sha).await.work.unwrap().0, WorkKind::Release);
        assert_eq!(h.run_one().await, Attempt::Released);
        assert!(!h.server.has(sha));
        let blob = h.blob(sha).await;
        assert!(blob.outcome.is_size_cap());
        assert!(blob.charged.is_none());
    }

    #[tokio::test]
    async fn refused_for_allowance_records_the_pool() {
        let h = harness(ServerCapabilities::ALL);
        let (first, source) = h.source("cdn.example", &[3u8; 100]);
        h.serve(first, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        let (second, source) = h.source("cdn.example", &[4u8; 100]);
        h.serve(second, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        let (third, source) = h.source("cdn.example", &[5u8; 100]);
        h.serve(third, vec![source.clone()], AuthorRole::Other, None)
            .await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        let (fourth, source) = h.source("cdn.example", &[6u8; 100]);
        h.serve(fourth, vec![source], AuthorRole::Other, None).await;
        assert_eq!(
            h.run_one().await,
            Attempt::RefusedAllowance(Pool::NonMember)
        );
        // The member pool is unaffected.
        let (member, source) = h.source("cdn.example", &[7u8; 100]);
        h.serve(member, vec![source], AuthorRole::Maintainer, None)
            .await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
    }

    #[tokio::test]
    async fn three_oversize_outcomes_enter_cautious_mode() {
        let h = harness(ServerCapabilities::ALL);
        for byte in 0..3u8 {
            let bytes: &'static [u8] = Box::leak(vec![byte; 150].into_boxed_slice());
            let (sha, source) = h.source("big.example", bytes);
            h.serve(sha, vec![source], AuthorRole::Other, None).await;
            assert_eq!(h.run_one().await, Attempt::RefusedSize);
            h.run_due().await; // the release
        }
        h.server.clear_calls();
        let (sha, source) = h.source("fine.example", b"fits");
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        let ops = h.server.ops();
        assert_eq!(ops[1..3], [Op::HeadSource, Op::Mirror]);

        // Missing Content-Length routes to the re-upload path.
        let bytes: &'static [u8] = b"no length";
        let sha = Sha256::digest(bytes);
        let source = url(&format!("https://fine.example/{sha}"));
        h.server.add_source_with(
            source.clone(),
            FakeSource::Bytes {
                bytes: Bytes::from_static(bytes),
                content_length: Some(None),
            },
        );
        h.server.clear_calls();
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        assert!(h.server.ops().contains(&Op::FetchSource));

        // Normal mode returns 24 h after the last oversize outcome.
        h.advance(DAY);
        let (sha, source) = h.source("fine.example", b"normal again");
        h.server.clear_calls();
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        assert!(!h.server.ops().contains(&Op::HeadSource));
    }

    #[tokio::test]
    async fn lying_host_is_routed_to_reupload_permanently() {
        let h = harness(ServerCapabilities::ALL);
        for _ in 0..3 {
            h.retainer.caution.lock().unwrap().record_oversize(h.now());
        }
        let bytes: &'static [u8] = &[8u8; 150];
        let sha = Sha256::digest(bytes);
        let source = url(&format!("https://liar.example/{sha}"));
        h.server.add_source_with(
            source.clone(),
            FakeSource::Bytes {
                bytes: Bytes::from_static(bytes),
                content_length: Some(Some(10)),
            },
        );
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::RefusedSize);
        assert!(h.retainer.limiter.is_liar("liar.example"));
        h.run_due().await;

        h.advance(2 * DAY);
        let (sha, source) = h.source("liar.example", b"small now");
        h.server.clear_calls();
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Reuploaded);
        assert!(!h.server.ops().contains(&Op::Mirror));
    }

    #[tokio::test(start_paused = true)]
    async fn dripping_source_is_cut_off() {
        let h = harness(ServerCapabilities::NONE);
        let bytes: &'static [u8] = b"drip";
        let sha = Sha256::digest(bytes);
        let source = url(&format!("https://drip.example/{sha}"));
        h.server.add_source_with(
            source.clone(),
            FakeSource::Drip {
                bytes: Bytes::from_static(bytes),
                chunk: 1,
                interval: Duration::from_secs(50),
            },
        );
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        let started = tokio::time::Instant::now();
        assert_eq!(h.run_one().await, Attempt::Backoff);
        assert!(started.elapsed() <= Duration::from_secs(120));
        assert!(!h.retainer.limiter.host_parked("drip.example"));
        h.advance(20);
        assert_eq!(h.run_one().await, Attempt::Backoff);
        assert!(h.retainer.limiter.host_parked("drip.example"));
        h.advance(40);
        assert_eq!(h.run_one().await, Attempt::Deferred);
    }

    #[tokio::test]
    async fn release_races_with_new_reason_drops_item() {
        let h = harness(ServerCapabilities::ALL);
        let sha = h
            .server
            .user_upload(&b"raced"[..], Keys::generate().public_key(), None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Claimed);
        h.index
            .hold(EventId::from_byte_array([1; 32]), h.now(), h.now())
            .await
            .unwrap();
        // Lease the release, then a hook adds a reason before it runs.
        let leased = h
            .index
            .dequeue_due(h.now(), 10, 0, 0, h.now())
            .await
            .unwrap();
        assert_eq!(leased[0].kind, WorkKind::Release);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        let report = h.retainer.run(leased[0].clone(), h.now()).await.unwrap();
        assert_eq!(report.attempt, Attempt::Dropped);
        assert!(h.server.keeper_owns(sha));
        invariants::check(&h.index, h.now()).await;
    }

    #[tokio::test]
    async fn verify_detects_loss_and_requeues_retain() {
        let h = harness(ServerCapabilities::ALL);
        let (sha, source) = h.source("cdn.example", b"to lose");
        h.serve(sha, vec![source], AuthorRole::Other, None).await;
        assert_eq!(h.run_one().await, Attempt::Mirrored);
        h.index
            .enqueue(sha, WorkKind::Verify, h.now(), WorkItem::default())
            .await
            .unwrap();
        assert_eq!(h.run_one().await, Attempt::Verified);
        h.server.remove_blob(sha);
        h.index
            .enqueue(sha, WorkKind::Verify, h.now(), WorkItem::default())
            .await
            .unwrap();
        assert_eq!(h.run_one().await, Attempt::Lost);
        assert_eq!(h.blob(sha).await.work.unwrap().0, WorkKind::Retain);
        assert_eq!(h.run_one().await, Attempt::Mirrored);
    }

    #[tokio::test]
    async fn release_permanent_error_retries_daily() {
        let h = harness(ServerCapabilities::ALL);
        let sha = h
            .server
            .user_upload(&b"stuck"[..], Keys::generate().public_key(), None);
        h.serve(sha, vec![], AuthorRole::Other, None).await;
        h.run_one().await;
        h.index
            .hold(EventId::from_byte_array([1; 32]), h.now(), h.now())
            .await
            .unwrap();
        h.server.fail(
            Op::Release,
            BlossomError::permanent(Permanent::Unauthorized, "no"),
        );
        assert_eq!(h.run_one().await, Attempt::ReleaseFailed);
        let blob = h.blob(sha).await;
        assert_eq!(blob.ownership, Ownership::Releasing);
        assert_eq!(blob.work.unwrap().1.as_secs(), h.now.get() + DAY);
    }

    #[test]
    fn backoff_schedule() {
        let delays: Vec<u64> = (1..=8)
            .map(|attempt| backoff_delay(attempt, 8).unwrap().as_secs())
            .collect();
        assert_eq!(delays, vec![20, 40, 80, 120, 600, 3600, 21600, 86400]);
        assert!(backoff_delay(9, 8).is_none());
        assert!(backoff_delay(4, 3).is_none());
    }

    #[test]
    fn caution_enters_after_three_and_leaves_after_a_day() {
        let mut caution = Caution::default();
        let at = |secs: u64| Timestamp::from(1_000_000 + secs);
        caution.record_oversize(at(0));
        caution.record_oversize(at(10));
        assert!(!caution.is_cautious(at(20)));
        // The first falls out of the hour window.
        caution.record_oversize(at(HOUR));
        assert!(!caution.is_cautious(at(HOUR)));
        caution.record_oversize(at(HOUR + 1));
        assert!(caution.is_cautious(at(HOUR + 1)));
        assert!(caution.is_cautious(at(HOUR + 1 + DAY - 1)));
        assert!(!caution.is_cautious(at(HOUR + 1 + DAY)));
    }
    #[tokio::test]
    async fn review_declared_size_cannot_overfill_pool() {
        let h = harness(ServerCapabilities::ALL);
        for (i, bytes) in [(1, &b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"[..]), (2, &b"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"[..]), (3, &b"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"[..])] {
            let (sha, source) = h.source(&format!("host{i}.example"), bytes);
            h.serve(sha, vec![source], AuthorRole::Other, Some(bytes.len() as u64)).await;
            assert_eq!(h.run_one().await, Attempt::Mirrored);
        }
        let (sha, source) = h.source("last.example", &[7u8; 100]);
        h.serve(sha, vec![source], AuthorRole::Other, Some(1)).await;
        assert_eq!(
            h.run_one().await,
            Attempt::RefusedAllowance(Pool::NonMember)
        );
        assert!(!h.server.keeper_owns(sha));
        assert!(h.index.pool_usage(Pool::NonMember).await.unwrap().bytes <= 300);
    }

    #[tokio::test]
    async fn review_concurrent_admission_reserves_pool() {
        let mut h = harness(ServerCapabilities::ALL);
        h.index = Index::new(
            Arc::new(crate::blossom::index::lmdb::LmdbIndex::open_temporary().unwrap()),
            IndexPolicy {
                budget: None,
                plans: PlanBook::single(small_plan()),
                classes: Default::default(),
            },
        );
        h.retainer.index = h.index.clone();
        for byte in 1..=4 {
            let bytes: &'static [u8] = Box::leak(vec![byte; 100].into_boxed_slice());
            let (sha, source) = h.source(&format!("host{byte}.example"), bytes);
            h.serve(sha, vec![source], AuthorRole::Other, Some(100))
                .await;
        }
        let due = h
            .index
            .dequeue_due(h.now(), 4, 0, 0, h.now())
            .await
            .unwrap();
        let results = futures_util::future::join_all(
            due.into_iter().map(|work| h.retainer.run(work, h.now())),
        )
        .await;
        for result in results {
            result.unwrap();
        }
        assert!(h.index.pool_usage(Pool::NonMember).await.unwrap().bytes <= 300);
    }
    async fn fill_two_blobs(h: &Harness) {
        for bytes in [&[31u8; 100][..], &[32u8; 100][..]] {
            let (sha, source) = h.source("filler.example", bytes);
            h.serve(sha, vec![source], AuthorRole::Other, Some(100))
                .await;
            assert_eq!(h.run_one().await, Attempt::Reuploaded);
        }
    }

    #[tokio::test]
    async fn successful_upload_failed_head_keeps_capacity_through_retry() {
        let h = harness(ServerCapabilities::NONE);
        fill_two_blobs(&h).await;
        let (sha, source) = h.source("uncertain.example", &[33u8; 100]);
        h.serve(sha, vec![source], AuthorRole::Other, Some(100))
            .await;
        h.server.inject(Fault::Pass { op: Op::Head });
        h.server.fail(
            Op::Head,
            BlossomError::retryable(Retryable::Timeout, "verification failed", true),
        );
        assert_eq!(h.run_one().await, Attempt::Backoff);
        assert!(h.server.keeper_owns(sha));
        assert_eq!(
            h.index.pool_usage(Pool::NonMember).await.unwrap().bytes,
            200
        );
        let other = Sha256([99; 32]);
        assert!(matches!(
            h.index
                .reserve(other, Pool::NonMember, 1, 1, h.now())
                .await
                .unwrap(),
            ReserveResult::Full(_)
        ));
        // Expiry alone, and another failed verification, must not free bytes.
        h.advance(crate::blossom::index::LEASE_SECS);
        h.server.fail(
            Op::Head,
            BlossomError::retryable(Retryable::Timeout, "still unavailable", false),
        );
        h.retainer.recover_reservations(h.now(), 10).await.unwrap();
        assert!(h.server.keeper_owns(sha));
        assert!(matches!(
            h.index
                .reserve(other, Pool::NonMember, 1, 1, h.now())
                .await
                .unwrap(),
            ReserveResult::Full(_)
        ));
        h.advance(crate::blossom::index::LEASE_SECS);
        h.retainer.recover_reservations(h.now(), 10).await.unwrap();
        assert!(h.server.keeper_owns(sha));
        assert_eq!(h.server.count(Op::Release), 0);
        assert!(h
            .index
            .read(move |view| view.reservation(sha))
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            h.index.pool_usage(Pool::NonMember).await.unwrap().bytes,
            300
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_verification_keeps_capacity_after_coordinator_restart() {
        let mut h = harness(ServerCapabilities::NONE);
        fill_two_blobs(&h).await;
        let (sha, source) = h.source("cancelled.example", &[34u8; 100]);
        h.serve(sha, vec![source], AuthorRole::Other, Some(100))
            .await;
        h.server.inject(Fault::Pass { op: Op::Head });
        h.server.inject(Fault::Hang { op: Op::Head });
        assert!(tokio::time::timeout(Duration::from_secs(1), h.run_one())
            .await
            .is_err());
        assert!(h.server.keeper_owns(sha));
        h.index = Index::new(h.index.store().clone(), h.index.policy().clone());
        h.retainer.index = h.index.clone();
        assert!(matches!(
            h.index
                .reserve(Sha256([99; 32]), Pool::NonMember, 1, 1, h.now())
                .await
                .unwrap(),
            ReserveResult::Full(_)
        ));
        // Even ending every reference must leave uncertain capacity recoverable.
        h.index
            .end(EventId::from_byte_array([3; 32]), h.now())
            .await
            .unwrap();
        h.advance(crate::blossom::index::LEASE_SECS);
        h.retainer.recover_reservations(h.now(), 10).await.unwrap();
        assert!(!h.server.keeper_owns(sha));
        assert!(matches!(
            h.index
                .reserve(Sha256([99; 32]), Pool::NonMember, 100, 100, h.now())
                .await
                .unwrap(),
            ReserveResult::Ready(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn attempt_deadline_precedes_recovery_and_preserves_uncertain_capacity() {
        for verification in [false, true] {
            let h = harness(ServerCapabilities::NONE);
            fill_two_blobs(&h).await;
            let (sha, source) = h.source("deadline.example", &[35u8; 100]);
            // Spend part of the shared deadline fetching, before hanging in
            // upload or verification. A fresh per-step timeout would be unsafe.
            h.server.set_min_bytes_per_minute(0);
            h.server.add_source_with(
                source.clone(),
                FakeSource::Drip {
                    bytes: Bytes::from_static(&[35u8; 100]),
                    chunk: 100,
                    interval: Duration::from_secs(10 * 60),
                },
            );
            h.serve(sha, vec![source], AuthorRole::Other, Some(100))
                .await;
            if verification {
                h.server.inject(Fault::Pass { op: Op::Head });
            }
            h.server.inject(Fault::Hang {
                op: if verification { Op::Head } else { Op::Upload },
            });
            let started = tokio::time::Instant::now();
            let report = tokio::time::timeout(
                Duration::from_secs(crate::blossom::index::LEASE_SECS),
                h.run_one(),
            )
            .await
            .expect("attempt must end before recovery takes over");
            assert_eq!(report, Attempt::Backoff);
            assert_eq!(started.elapsed(), ATTEMPT_TIMEOUT);
            assert!(started.elapsed().as_secs() < crate::blossom::index::LEASE_SECS);
            h.advance(started.elapsed().as_secs());
            let reservation = h
                .index
                .read(move |view| view.reservation(sha))
                .await
                .unwrap()
                .unwrap();
            assert!(reservation.uncertain);
            assert!(reservation.recover_after > h.now());
            assert_eq!(h.server.keeper_owns(sha), verification);
            assert!(matches!(
                h.index
                    .reserve(Sha256([99; 32]), Pool::NonMember, 1, 1, h.now())
                    .await
                    .unwrap(),
                ReserveResult::Full(_)
            ));
            h.retainer.recover_reservations(h.now(), 10).await.unwrap();
            assert_eq!(h.server.count(Op::Release), 0);
            h.advance(reservation.recover_after.as_secs() - h.now().as_secs());
            h.retainer.recover_reservations(h.now(), 10).await.unwrap();
            assert_eq!(h.server.count(Op::Release), 0);
            assert!(h.server.keeper_owns(sha));
            assert_eq!(
                h.index.pool_usage(Pool::NonMember).await.unwrap().bytes,
                300
            );
        }
    }
    #[tokio::test]
    async fn recovery_preserves_only_wanted_copy_after_restart() {
        for caps in [
            ServerCapabilities::ALL,
            ServerCapabilities {
                hash_short_circuit: false,
                ..ServerCapabilities::ALL
            },
            ServerCapabilities::NONE,
        ] {
            let mut h = harness(caps);
            let user = Keys::generate().public_key();
            let sha = h.server.user_upload(&b"only copy"[..], user, None);
            h.serve(sha, vec![], AuthorRole::Other, None).await;
            h.server.inject(Fault::Pass { op: Op::Head });
            h.server.fail(
                Op::Head,
                BlossomError::retryable(
                    Retryable::Timeout,
                    "verification temporarily unavailable",
                    true,
                ),
            );
            assert_eq!(h.run_one().await, Attempt::Backoff);
            assert!(h.server.keeper_owns(sha));
            h.server.user_delete(sha, user);
            assert!(h.server.has(sha));
            h.index = Index::new(h.index.store().clone(), h.index.policy().clone());
            h.retainer.index = h.index.clone();
            h.retainer.limiter = Arc::new(Limiter::new(LimiterConfig {
                server_concurrency: 1,
                server_concurrency_max: 1,
                ..LimiterConfig::default()
            }));
            h.advance(crate::blossom::index::LEASE_SECS);
            h.retainer.recover_reservations(h.now(), 10).await.unwrap();
            assert_eq!(h.server.count(Op::Release), 0);
            assert!(h.server.keeper_owns(sha));
            assert_eq!(h.blob(sha).await.outcome, Outcome::Retained);
            assert_eq!(h.index.pool_usage(Pool::NonMember).await.unwrap().bytes, 9);
            assert!(h
                .index
                .read(move |view| view.reservation(sha))
                .await
                .unwrap()
                .is_none());
            invariants::check(&h.index, h.now()).await;
        }
    }
}
