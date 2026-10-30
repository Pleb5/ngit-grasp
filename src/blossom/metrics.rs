//! Prometheus metrics, registered on the relay's shared registry.
//!
//! Label values come only from closed enums in this module or from class
//! table ids: never a hash, pubkey, repository coordinate, host, URL, or
//! error message. Per-repository and per-author usage is not a metric.

use std::collections::BTreeMap;
use std::time::Instant;

use async_trait::async_trait;
use lazy_static::lazy_static;
use nostr_sdk::prelude::{PublicKey, Url};
use prometheus::{CounterVec, Gauge, GaugeVec, HistogramOpts, HistogramVec, IntCounter, Opts};

use super::reconcile::ReconcileReport;
use super::retain::{Attempt, AttemptReport};
use super::server::{
    BlobDescriptor, BlobHead, BlossomError, BlossomServer, ClaimOutcome, ListPage, ListResult,
    Observation, Permanent, ProbeReport, ReleaseOutcome, ServerCapabilities, VerifiedBody,
};
use super::types::{Pool, Sha256, WorkKind};
use crate::metrics::REGISTRY;

fn register<T: prometheus::core::Collector + Clone + 'static>(metric: T) -> T {
    REGISTRY
        .register(Box::new(metric.clone()))
        .expect("register Blossom metric");
    metric
}

fn gauge_vec(name: &str, help: &str, labels: &[&str]) -> GaugeVec {
    register(GaugeVec::new(Opts::new(name, help), labels).expect("build Blossom metric"))
}

fn counter_vec(name: &str, help: &str, labels: &[&str]) -> CounterVec {
    register(CounterVec::new(Opts::new(name, help), labels).expect("build Blossom metric"))
}

lazy_static! {
    static ref BUDGET_BYTES: GaugeVec = gauge_vec(
        "ngit_blossom_budget_bytes",
        "Physical and category budget charges, including reservations",
        &["category"],
    );
    static ref BUDGET_ADMISSIONS: CounterVec = counter_vec(
        "ngit_blossom_budget_admissions_total",
        "Budget admission decisions",
        &["result"],
    );
    static ref RETAINED_BLOBS: GaugeVec = gauge_vec(
        "ngit_blossom_retained_blobs",
        "Blobs the keeper owns, by retention class",
        &["class"],
    );
    static ref RETAINED_BYTES: GaugeVec = gauge_vec(
        "ngit_blossom_retained_bytes",
        "Bytes the keeper owns, by retention class",
        &["class"],
    );
    static ref POOL_BYTES: GaugeVec = gauge_vec(
        "ngit_blossom_pool_bytes",
        "Bytes charged to each relay-total pool",
        &["pool"],
    );
    static ref POOL_ALLOWANCE_BYTES: GaugeVec = gauge_vec(
        "ngit_blossom_pool_allowance_bytes",
        "Allowance of each relay-total pool (absent when unlimited)",
        &["pool"],
    );
    static ref REFERENCES: GaugeVec = gauge_vec(
        "ngit_blossom_references",
        "Blob references by state",
        &["state"],
    );
    static ref RETAIN_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_retain_total",
        "Retain attempts that reached an outcome",
        &["result"],
    );
    static ref RETAIN_PENDING: Gauge = register(
        Gauge::with_opts(Opts::new(
            "ngit_blossom_retain_pending",
            "Blobs with a queued retain",
        ))
        .expect("build Blossom metric"),
    );
    static ref RELEASE_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_release_total",
        "Release attempts by result",
        &["result"],
    );
    static ref RESTORE_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_restore_total",
        "Retains of restored references by result",
        &["result"],
    );
    static ref SERVER_REQUESTS_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_server_requests_total",
        "Keeper server requests by operation and result",
        &["operation", "result"],
    );
    static ref SERVER_REQUEST_SECONDS: HistogramVec = register(
        HistogramVec::new(
            HistogramOpts::new(
                "ngit_blossom_server_request_seconds",
                "Keeper server request duration",
            )
            .buckets(vec![
                0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 15.0, 60.0, 300.0, 1800.0
            ]),
            &["operation"],
        )
        .expect("build Blossom metric"),
    );
    static ref SOURCE_FETCH_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_source_fetch_total",
        "Source fetches of the re-upload fallback by result",
        &["result"],
    );
    static ref RECONCILE_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_reconcile_total",
        "Reconciliation findings",
        &["finding"],
    );
    static ref RECONCILE_RUNS_TOTAL: CounterVec = counter_vec(
        "ngit_blossom_reconcile_runs_total",
        "Reconciliation runs by mode and result",
        &["mode", "result"],
    );
    static ref BACKFILL_EVENTS_TOTAL: IntCounter = register(
        IntCounter::with_opts(Opts::new(
            "ngit_blossom_backfill_events_total",
            "Stored events passed through backfill",
        ))
        .expect("build Blossom metric"),
    );
    static ref SWEEP_SECONDS: HistogramVec = register(
        HistogramVec::new(
            HistogramOpts::new("ngit_blossom_sweep_seconds", "Duration of each tick phase"),
            &["phase"],
        )
        .expect("build Blossom metric"),
    );
    static ref PROBE_MISMATCH: GaugeVec = gauge_vec(
        "ngit_blossom_probe_mismatch",
        "1 when the probe contradicts a configured capability",
        &["capability"],
    );
    static ref SOURCE_MODE: GaugeVec = gauge_vec(
        "ngit_blossom_source_mode",
        "1 for the current source handling mode",
        &["mode"],
    );
    static ref LIAR_HOSTS: Gauge = register(
        Gauge::with_opts(Opts::new(
            "ngit_blossom_liar_hosts",
            "Source hosts routed to re-upload for lying about size",
        ))
        .expect("build Blossom metric"),
    );
}

/// Force registration, so the metrics appear before first use.
pub fn register_all() {
    lazy_static::initialize(&RETAINED_BLOBS);
    lazy_static::initialize(&RETAINED_BYTES);
    lazy_static::initialize(&POOL_BYTES);
    lazy_static::initialize(&POOL_ALLOWANCE_BYTES);
    lazy_static::initialize(&REFERENCES);
    lazy_static::initialize(&RETAIN_TOTAL);
    lazy_static::initialize(&RETAIN_PENDING);
    lazy_static::initialize(&RELEASE_TOTAL);
    lazy_static::initialize(&RESTORE_TOTAL);
    lazy_static::initialize(&SERVER_REQUESTS_TOTAL);
    lazy_static::initialize(&SERVER_REQUEST_SECONDS);
    lazy_static::initialize(&SOURCE_FETCH_TOTAL);
    lazy_static::initialize(&RECONCILE_TOTAL);
    lazy_static::initialize(&RECONCILE_RUNS_TOTAL);
    lazy_static::initialize(&BACKFILL_EVENTS_TOTAL);
    lazy_static::initialize(&SWEEP_SECONDS);
    lazy_static::initialize(&PROBE_MISMATCH);
    lazy_static::initialize(&SOURCE_MODE);
    lazy_static::initialize(&LIAR_HOSTS);
}

/// Count one attempt's outcome.
pub fn record_attempt(report: &AttemptReport) {
    match report.kind {
        WorkKind::Retain => {
            if let Some(label) = report.attempt.retain_label() {
                RETAIN_TOTAL.with_label_values(&[label]).inc();
            }
            if report.restoration {
                let restored = match report.attempt {
                    Attempt::Claimed => Some("claimed"),
                    Attempt::Mirrored | Attempt::Reuploaded => Some("mirrored"),
                    Attempt::NoSource | Attempt::FailedPermanent | Attempt::Parked => Some("lost"),
                    _ => None,
                };
                if let Some(label) = restored {
                    RESTORE_TOTAL.with_label_values(&[label]).inc();
                }
            }
        }
        WorkKind::Release => {
            let label = match report.attempt {
                Attempt::Released => Some("released"),
                Attempt::NotOwned => Some("not_owned"),
                Attempt::ReleaseFailed => Some("failed"),
                _ => None,
            };
            if let Some(label) = label {
                RELEASE_TOTAL.with_label_values(&[label]).inc();
            }
        }
        WorkKind::Verify => {}
    }
}

pub fn record_backfill_events(count: usize) {
    BACKFILL_EVENTS_TOTAL.inc_by(count as u64);
}

pub fn record_reconcile(report: &ReconcileReport) {
    for (finding, count) in [
        ("lost", report.lost),
        ("verified", report.verified),
        ("stray", report.stray),
        ("released_stray", report.released_stray),
    ] {
        if count > 0 {
            RECONCILE_TOTAL
                .with_label_values(&[finding])
                .inc_by(count as f64);
        }
    }
    if let Some(mode) = report.mode {
        if report.completed {
            RECONCILE_RUNS_TOTAL
                .with_label_values(&[mode.label(), "completed"])
                .inc();
        } else if report.abandoned {
            RECONCILE_RUNS_TOTAL
                .with_label_values(&[mode.label(), "abandoned"])
                .inc();
        }
    }
}

/// Time a tick phase.
pub fn sweep_timer(phase: &'static str) -> prometheus::HistogramTimer {
    SWEEP_SECONDS.with_label_values(&[phase]).start_timer()
}

pub fn set_pool(pool: Pool, bytes: u64, allowance: Option<u64>) {
    POOL_BYTES
        .with_label_values(&[pool.label()])
        .set(bytes as f64);
    match allowance {
        Some(allowance) => POOL_ALLOWANCE_BYTES
            .with_label_values(&[pool.label()])
            .set(allowance as f64),
        None => {
            let _ = POOL_ALLOWANCE_BYTES.remove_label_values(&[pool.label()]);
        }
    }
}

pub fn set_source_mode(cautious: bool, liar_hosts: usize) {
    SOURCE_MODE
        .with_label_values(&["normal"])
        .set(if cautious { 0.0 } else { 1.0 });
    SOURCE_MODE
        .with_label_values(&["cautious"])
        .set(if cautious { 1.0 } else { 0.0 });
    LIAR_HOSTS.set(liar_hosts as f64);
}

pub fn set_probe(configured: ServerCapabilities, report: &ProbeReport) {
    for (name, enabled, observation) in [
        (
            "hash_short_circuit",
            configured.hash_short_circuit,
            &report.hash_short_circuit,
        ),
        ("mirror", configured.mirror, &report.mirror),
        ("list", configured.list, &report.list),
    ] {
        let mismatch = enabled && *observation == Observation::Contradicted;
        PROBE_MISMATCH
            .with_label_values(&[name])
            .set(if mismatch { 1.0 } else { 0.0 });
    }
}

/// Totals of one full walk over the blob table.
#[derive(Debug, Clone, Default)]
pub struct Census {
    pub retained: BTreeMap<String, (u64, u64)>,
    pub references: BTreeMap<&'static str, u64>,
    pub retain_pending: u64,
}

/// Publish a finished census. Classes absent from it are set to zero.
pub fn publish_census(census: &Census, classes: &[&str]) {
    for class in classes {
        let (blobs, bytes) = census.retained.get(*class).copied().unwrap_or_default();
        RETAINED_BLOBS.with_label_values(&[class]).set(blobs as f64);
        RETAINED_BYTES.with_label_values(&[class]).set(bytes as f64);
    }
    for state in ["served", "provisional", "history", "held"] {
        REFERENCES
            .with_label_values(&[state])
            .set(census.references.get(state).copied().unwrap_or(0) as f64);
    }
    RETAIN_PENDING.set(census.retain_pending as f64);
}

/// A [`BlossomServer`] that counts and times every request.
pub struct Metered<S> {
    inner: S,
}

impl<S> Metered<S> {
    pub fn new(inner: S) -> Self {
        Self { inner }
    }
}

fn observe<T>(operation: &str, started: Instant, result: &Result<T, BlossomError>) {
    let label = match result {
        Ok(_) => "ok",
        Err(error) => error.label(),
    };
    SERVER_REQUESTS_TOTAL
        .with_label_values(&[operation, label])
        .inc();
    SERVER_REQUEST_SECONDS
        .with_label_values(&[operation])
        .observe(started.elapsed().as_secs_f64());
}

#[async_trait]
impl<S: BlossomServer> BlossomServer for Metered<S> {
    fn keeper(&self) -> PublicKey {
        self.inner.keeper()
    }

    fn configured(&self) -> ServerCapabilities {
        self.inner.configured()
    }

    fn base_url(&self) -> &Url {
        self.inner.base_url()
    }

    async fn probe(&self) -> Result<ProbeReport, BlossomError> {
        let started = Instant::now();
        let result = self.inner.probe().await;
        observe("probe", started, &result);
        result
    }

    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError> {
        let started = Instant::now();
        let result = self.inner.head(sha).await;
        observe("head", started, &result);
        result
    }

    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError> {
        if !self.inner.configured().hash_short_circuit {
            return self.inner.claim(sha).await;
        }
        let started = Instant::now();
        let result = self.inner.claim(sha).await;
        observe("claim", started, &result);
        result
    }

    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError> {
        let started = Instant::now();
        let result = self.inner.mirror(sha, source).await;
        observe("mirror", started, &result);
        result
    }

    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError> {
        let started = Instant::now();
        let result = self.inner.upload(body).await;
        observe("upload", started, &result);
        result
    }

    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError> {
        let started = Instant::now();
        let result = self.inner.release(sha).await;
        observe("delete", started, &result);
        result
    }

    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError> {
        let started = Instant::now();
        let result = self.inner.list(page).await;
        observe("list", started, &result);
        result
    }

    async fn fetch(&self, sha: Sha256, max_bytes: u64) -> Result<VerifiedBody, BlossomError> {
        let started = Instant::now();
        let result = self.inner.fetch(sha, max_bytes).await;
        observe("fetch", started, &result);
        result
    }

    async fn fetch_source(
        &self,
        sha: Sha256,
        url: &Url,
        max_bytes: u64,
    ) -> Result<VerifiedBody, BlossomError> {
        let result = self.inner.fetch_source(sha, url, max_bytes).await;
        let label = match &result {
            Ok(_) => "ok",
            Err(error) if error.is_permanent(Permanent::TargetRefused) => "refused_policy",
            Err(error) if error.is_permanent(Permanent::SourceTooLarge) => "too_large",
            Err(error) if error.is_permanent(Permanent::HashMismatch) => "hash_mismatch",
            Err(_) => "failed",
        };
        SOURCE_FETCH_TOTAL.with_label_values(&[label]).inc();
        result
    }

    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError> {
        self.inner.head_source(url).await
    }
}

#[async_trait]
impl BlossomServer for std::sync::Arc<dyn BlossomServer> {
    fn keeper(&self) -> PublicKey {
        (**self).keeper()
    }

    fn configured(&self) -> ServerCapabilities {
        (**self).configured()
    }

    fn base_url(&self) -> &Url {
        (**self).base_url()
    }

    async fn probe(&self) -> Result<ProbeReport, BlossomError> {
        (**self).probe().await
    }

    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError> {
        (**self).head(sha).await
    }

    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError> {
        (**self).claim(sha).await
    }

    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError> {
        (**self).mirror(sha, source).await
    }

    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError> {
        (**self).upload(body).await
    }

    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError> {
        (**self).release(sha).await
    }

    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError> {
        (**self).list(page).await
    }

    async fn fetch(&self, sha: Sha256, max_bytes: u64) -> Result<VerifiedBody, BlossomError> {
        (**self).fetch(sha, max_bytes).await
    }

    async fn fetch_source(
        &self,
        sha: Sha256,
        url: &Url,
        max_bytes: u64,
    ) -> Result<VerifiedBody, BlossomError> {
        (**self).fetch_source(sha, url, max_bytes).await
    }

    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError> {
        (**self).head_source(url).await
    }
}

/// Fixed category labels only; repository usage remains in the durable index.
pub fn set_budget(usage: &super::policy::budget::Usage) {
    BUDGET_BYTES
        .with_label_values(&["physical"])
        .set(usage.physical as f64);
    for category in super::policy::budget::Category::ALL {
        BUDGET_BYTES
            .with_label_values(&[category.label()])
            .set(usage.categories.get(&category).copied().unwrap_or(0) as f64);
    }
}
pub fn record_budget(result: super::index::budget::BudgetAdmission) {
    use super::index::budget::BudgetAdmission;
    let label = match result {
        BudgetAdmission::Admitted => "admitted",
        BudgetAdmission::Waiting => "waiting",
        BudgetAdmission::Refused => "refused",
    };
    BUDGET_ADMISSIONS.with_label_values(&[label]).inc();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use prometheus::proto::MetricType;

    use super::*;

    const EXPECTED: [(&str, MetricType); 19] = [
        ("ngit_blossom_retained_blobs", MetricType::GAUGE),
        ("ngit_blossom_retained_bytes", MetricType::GAUGE),
        ("ngit_blossom_pool_bytes", MetricType::GAUGE),
        ("ngit_blossom_pool_allowance_bytes", MetricType::GAUGE),
        ("ngit_blossom_references", MetricType::GAUGE),
        ("ngit_blossom_retain_total", MetricType::COUNTER),
        ("ngit_blossom_retain_pending", MetricType::GAUGE),
        ("ngit_blossom_release_total", MetricType::COUNTER),
        ("ngit_blossom_restore_total", MetricType::COUNTER),
        ("ngit_blossom_server_requests_total", MetricType::COUNTER),
        ("ngit_blossom_server_request_seconds", MetricType::HISTOGRAM),
        ("ngit_blossom_source_fetch_total", MetricType::COUNTER),
        ("ngit_blossom_reconcile_total", MetricType::COUNTER),
        ("ngit_blossom_reconcile_runs_total", MetricType::COUNTER),
        ("ngit_blossom_backfill_events_total", MetricType::COUNTER),
        ("ngit_blossom_sweep_seconds", MetricType::HISTOGRAM),
        ("ngit_blossom_probe_mismatch", MetricType::GAUGE),
        ("ngit_blossom_source_mode", MetricType::GAUGE),
        ("ngit_blossom_liar_hosts", MetricType::GAUGE),
    ];

    #[test]
    fn registry_snapshot_has_every_metric_with_closed_labels() {
        register_all();
        // Touch labelled metrics so they appear in the snapshot.
        set_pool(Pool::Member, 1, Some(2));
        set_source_mode(false, 0);
        publish_census(&Census::default(), &["other"]);
        record_backfill_events(0);
        let _timer = sweep_timer("work");
        SERVER_REQUESTS_TOTAL
            .with_label_values(&["head", "ok"])
            .inc_by(0.0);
        SERVER_REQUEST_SECONDS
            .with_label_values(&["head"])
            .observe(0.0);
        let families = REGISTRY.gather();
        let present: BTreeSet<(String, i32)> = families
            .iter()
            .filter(|family| family.name().starts_with("ngit_blossom_"))
            .map(|family| (family.name().to_string(), family.get_field_type() as i32))
            .collect();
        for (name, kind) in EXPECTED {
            let registered = families.iter().any(|family| family.name() == name);
            if registered {
                assert!(
                    present.contains(&(name.to_string(), kind as i32)),
                    "{name} has the wrong type"
                );
            }
        }
        // Label values never carry hashes, keys, hosts, or URLs.
        for family in families
            .iter()
            .filter(|family| family.name().starts_with("ngit_blossom_"))
        {
            for metric in family.get_metric() {
                for label in metric.get_label() {
                    let value = label.value();
                    assert!(
                        value.len() < 32,
                        "{}: label {value} too long",
                        family.name()
                    );
                    assert!(
                        !value.contains('/') && !value.contains(':'),
                        "{}: {value}",
                        family.name()
                    );
                }
            }
        }
        for name in [
            "ngit_blossom_pool_bytes",
            "ngit_blossom_source_mode",
            "ngit_blossom_retained_blobs",
            "ngit_blossom_references",
            "ngit_blossom_retain_pending",
            "ngit_blossom_liar_hosts",
            "ngit_blossom_backfill_events_total",
        ] {
            assert!(
                present.iter().any(|(present, _)| present == name),
                "{name} missing"
            );
        }
    }

    #[test]
    fn attempts_map_to_their_labels() {
        register_all();
        let before = RETAIN_TOTAL.with_label_values(&["claimed"]).get();
        let restored = RESTORE_TOTAL.with_label_values(&["lost"]).get();
        record_attempt(&AttemptReport {
            sha256: Sha256([0; 32]),
            kind: WorkKind::Retain,
            attempt: Attempt::Claimed,
            restoration: false,
            origin: Default::default(),
            effects: vec![],
        });
        record_attempt(&AttemptReport {
            sha256: Sha256([0; 32]),
            kind: WorkKind::Retain,
            attempt: Attempt::NoSource,
            restoration: true,
            origin: Default::default(),
            effects: vec![],
        });
        assert_eq!(
            RETAIN_TOTAL.with_label_values(&["claimed"]).get(),
            before + 1.0
        );
        assert_eq!(
            RESTORE_TOTAL.with_label_values(&["lost"]).get(),
            restored + 1.0
        );
    }
}
