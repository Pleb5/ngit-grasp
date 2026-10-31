//! Blossom blob retention.
//!
//! Retains the Blossom blobs referenced by events this relay serves, by
//! adding the relay's dedicated keeper key as an owner on one keeper server,
//! and releases them when the last reason to keep them ends. See
//! `docs/explanation/blossom-retention-design.md` for the model and
//! `docs/explanation/blossom-retention-module.md` for this module's design.
//!
//! Relay types never appear here: the integration passes events and the
//! context it resolved to [`BlossomRetention`], and the module talks to the
//! keeper server only through the [`server::BlossomServer`] trait.

pub mod extract;
pub mod index;
pub mod limiter;
pub mod manifest;
pub mod metrics;
pub mod policy;
pub mod reconcile;
pub mod retain;
pub mod server;
pub mod sweep;
pub mod types;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::{Event, EventId, PublicKey, Timestamp, Url};
use serde::{Deserialize, Serialize};

pub use extract::Extractor;
pub use sweep::TickReport;
pub use types::*;

use index::{meta, BlobIndex, Index, IndexEffect, IndexPolicy};
use limiter::{Limiter, LimiterConfig};
use policy::{ClassInput, ClassTable, Plan, PlanResolver, PolicyTables};
use retain::{AttemptReport, Retainer};
use server::{BlossomServer, Observation, ProbeReport};

use crate::outbound::OutboundTargetPolicy;

/// When the startup capability probe runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerProbe {
    /// Unless the keeper server is an external provider.
    #[default]
    Auto,
    Always,
    Never,
}

/// The module's configuration, mapped from the relay's operator settings.
#[derive(Debug, Clone)]
pub struct BlossomConfig {
    pub enabled: bool,
    pub server_url: Option<Url>,
    /// Used by the HTTP client; the facade receives a constructed server.
    pub keeper_nsec: Option<String>,
    pub release_strays: bool,
    pub auth_server: Option<String>,
    pub server_hash_short_circuit: bool,
    pub server_mirror: bool,
    pub server_list: bool,
    pub policy_file: Option<PathBuf>,
    /// Validated by the relay against its exact repository allowlist.
    pub budget_policy: Option<policy::budget::BudgetPolicy>,
    /// 0 is unlimited.
    pub total_member_bytes: u64,
    /// 0 is unlimited.
    pub total_non_member_bytes: u64,
    pub history_retention_secs: u64,
    pub server_concurrency: usize,
    pub server_per_minute: u32,
    pub source_host_concurrency: usize,
    pub source_host_per_minute: u32,
    pub source_concurrency_total: usize,
    /// 0 disables the minimum throughput rule.
    pub source_min_kib_per_minute: u64,
    pub tick_interval_secs: u64,
    pub sweep_batch: usize,
    pub reconcile_interval_secs: u64,
    pub verify_interval_secs: u64,
    pub verify_sample: usize,
    pub stray_grace_secs: u64,
    pub auth_lifetime_secs: u64,
    pub retain_max_attempts: u32,
    pub server_probe: ServerProbe,
    pub server_external: bool,
    pub server_concurrency_max: usize,
    pub refused_retry_min_secs: u64,
    /// 0 is unlimited.
    pub backfill_events_per_tick: usize,
    /// 0 is unlimited.
    pub backfill_retains_per_minute: u32,
    /// 0 is unlimited.
    pub backfill_bytes_per_hour: u64,
    /// Shared with `NGIT_SYNC_ALLOW_NON_GLOBAL_TARGETS`.
    pub allow_non_global_targets: bool,
}

impl Default for BlossomConfig {
    fn default() -> Self {
        const GIB: u64 = 1024 * 1024 * 1024;
        Self {
            enabled: false,
            server_url: None,
            keeper_nsec: None,
            release_strays: true,
            auth_server: None,
            server_hash_short_circuit: false,
            server_mirror: true,
            server_list: false,
            policy_file: None,
            budget_policy: None,
            total_member_bytes: 50 * GIB,
            total_non_member_bytes: 10 * GIB,
            history_retention_secs: 86_400,
            server_concurrency: 4,
            server_per_minute: 120,
            source_host_concurrency: 2,
            source_host_per_minute: 30,
            source_concurrency_total: 8,
            source_min_kib_per_minute: 64,
            tick_interval_secs: 30,
            sweep_batch: 256,
            reconcile_interval_secs: 86_400,
            verify_interval_secs: 86_400,
            verify_sample: 200,
            stray_grace_secs: 604_800,
            auth_lifetime_secs: 300,
            retain_max_attempts: 8,
            server_probe: ServerProbe::Auto,
            server_external: false,
            server_concurrency_max: 16,
            refused_retry_min_secs: 3_600,
            backfill_events_per_tick: 500,
            backfill_retains_per_minute: 20,
            backfill_bytes_per_hour: 2 * GIB,
            allow_non_global_targets: false,
        }
    }
}

fn unlimited_if_zero(value: u64) -> Option<u64> {
    (value != 0).then_some(value)
}

impl BlossomConfig {
    /// The default plan with the configured pool totals and history window.
    pub fn base_plan(&self) -> Plan {
        let mut plan = Plan::starting_default();
        plan.total_member_bytes = unlimited_if_zero(self.total_member_bytes);
        plan.total_non_member_bytes = unlimited_if_zero(self.total_non_member_bytes);
        plan.history_retention = Duration::from_secs(self.history_retention_secs);
        plan
    }

    /// Built-in tables, or the policy file over them. Errors are fatal.
    pub fn policy_tables(&self) -> anyhow::Result<PolicyTables> {
        match &self.policy_file {
            None => Ok(PolicyTables::builtin(self.base_plan())),
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|error| {
                    anyhow::anyhow!(
                        "Failed to read Blossom policy file {}: {error}",
                        path.display()
                    )
                })?;
                PolicyTables::from_toml(&text, self.base_plan()).map_err(|error| {
                    anyhow::anyhow!("Invalid Blossom policy file {}: {error}", path.display())
                })
            }
        }
    }

    pub fn limiter(&self) -> LimiterConfig {
        LimiterConfig {
            server_concurrency: self.server_concurrency,
            server_concurrency_max: self.server_concurrency_max,
            server_per_minute: self.server_per_minute,
            source_host_concurrency: self.source_host_concurrency,
            source_host_per_minute: self.source_host_per_minute,
            source_concurrency_total: self.source_concurrency_total,
            backfill_retains_per_minute: self.backfill_retains_per_minute,
            backfill_bytes_per_hour: self.backfill_bytes_per_hour,
        }
    }

    pub fn outbound(&self) -> OutboundTargetPolicy {
        OutboundTargetPolicy {
            allow_non_global: self.allow_non_global_targets,
        }
    }
}

/// Where a backfilled event lives; the integration knows which store it is
/// paging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillState {
    Served,
    Provisional,
    Held { since: Timestamp },
    History { superseded_at: Timestamp },
}

impl From<BackfillState> for ReferenceState {
    fn from(state: BackfillState) -> Self {
        match state {
            BackfillState::Served => ReferenceState::Served,
            BackfillState::Provisional => ReferenceState::Provisional,
            BackfillState::Held { since } => ReferenceState::Held { since },
            BackfillState::History { superseded_at } => ReferenceState::History { superseded_at },
        }
    }
}

/// One stored event handed to backfill.
#[derive(Debug, Clone)]
pub struct BackfillItem {
    pub event: Event,
    pub ctx: EventContext,
    pub state: BackfillState,
}

/// Progress of the resumable backfill over stored events, newest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillCursor {
    pub started_at: Timestamp,
    /// The last `(created_at, id)` applied.
    pub last: Option<(Timestamp, EventId)>,
}

/// Index layout version stored in `meta`.
pub const INDEX_VERSION: u32 = 1;

pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

pub(crate) struct Inner {
    pub(crate) cfg: BlossomConfig,
    pub(crate) server: Arc<dyn BlossomServer>,
    pub(crate) index: Index,
    pub(crate) extractor: Extractor,
    pub(crate) resolver: Arc<dyn PlanResolver>,
    pub(crate) limiter: Arc<Limiter>,
    pub(crate) retainer: Retainer,
    pub(crate) clock: Clock,
    pub(crate) ticking: AtomicBool,
    pub(crate) immediate: AtomicBool,
    pub(crate) census: std::sync::Mutex<sweep::CensusWalk>,
}

/// The facade the relay integration calls.
#[derive(Clone)]
pub struct BlossomRetention {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for BlossomRetention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlossomRetention")
            .field("keeper", &self.inner.server.keeper())
            .finish_non_exhaustive()
    }
}

impl BlossomRetention {
    /// Open the module over a keeper server and an index backend. Fails when
    /// the policy file is invalid or the index belongs to another keeper.
    pub async fn open(
        cfg: BlossomConfig,
        server: Arc<dyn BlossomServer>,
        store: Arc<dyn BlobIndex>,
        resolver: Arc<dyn PlanResolver>,
    ) -> anyhow::Result<Self> {
        metrics::register_all();
        let server: Arc<dyn BlossomServer> = Arc::new(metrics::Metered::new(server));
        let tables = cfg.policy_tables()?;
        let index = Index::new(
            store,
            IndexPolicy {
                budget: cfg.budget_policy.clone(),
                plans: tables.plans,
                classes: tables.classes,
            },
        );
        let keeper = server.keeper();
        index.write(move |tx| {
            match tx.view().meta::<PublicKey>(meta::KEEPER)? {
                Some(stored) if stored != keeper => anyhow::bail!(
                    "Blossom index belongs to keeper {stored}, not {keeper}; the keeper key must not change"
                ),
                Some(_) => {}
                None => {
                    tx.put_meta(meta::KEEPER, &keeper)?;
                    tx.put_meta(meta::VERSION, &INDEX_VERSION)?;
                }
            }
            Ok(())
        }).await?;
        if index.check_plan_fingerprint().await? {
            tracing::info!("Blossom plan durations changed; rebuilding the deadline view");
        }
        index.start_budget_rebuild().await?;
        let limiter = Arc::new(Limiter::new(cfg.limiter()));
        let retainer = Retainer::new(
            server.clone(),
            index.clone(),
            limiter.clone(),
            cfg.outbound(),
            cfg.retain_max_attempts,
        );
        Ok(Self {
            inner: Arc::new(Inner {
                extractor: Extractor::new(tables.rules),
                cfg,
                server,
                index,
                resolver,
                limiter,
                retainer,
                clock: Arc::new(Timestamp::now),
                ticking: AtomicBool::new(false),
                immediate: AtomicBool::new(true),
                census: std::sync::Mutex::new(sweep::CensusWalk::default()),
            }),
        })
    }

    /// Replace the clock hooks use for `now`. For tests.
    pub fn with_clock(self, clock: Clock) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_clock must be called before the facade is shared"));
        inner.clock = clock;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Whether hooks start the first attempt at once (default) or leave it
    /// to the next `tick`.
    pub fn set_immediate_attempts(&self, immediate: bool) {
        self.inner.immediate.store(immediate, Ordering::SeqCst);
    }

    pub fn extractor(&self) -> &Extractor {
        &self.inner.extractor
    }

    pub fn index(&self) -> &Index {
        &self.inner.index
    }

    pub fn limiter(&self) -> &Limiter {
        &self.inner.limiter
    }

    pub fn config(&self) -> &BlossomConfig {
        &self.inner.cfg
    }

    fn now(&self) -> Timestamp {
        (self.inner.clock)()
    }

    /// Run the startup capability probe once, under `server_probe`. It only
    /// logs disagreement with the configuration and never changes it.
    pub async fn probe(&self) -> anyhow::Result<ProbeReport> {
        let cfg = &self.inner.cfg;
        let skip = match cfg.server_probe {
            ServerProbe::Never => true,
            ServerProbe::Auto => cfg.server_external,
            ServerProbe::Always => false,
        };
        if skip {
            tracing::info!("Blossom keeper server probe disabled");
            return Ok(ProbeReport::unverifiable("probe disabled"));
        }
        let report = self
            .inner
            .server
            .probe()
            .await
            .map_err(|error| anyhow::anyhow!("Blossom keeper server probe failed: {error}"))?;
        if !report.auth_ok {
            tracing::warn!("Blossom keeper server rejected the keeper's authorization");
        }
        let configured = self.inner.server.configured();
        metrics::set_probe(configured, &report);
        for (name, enabled, observation) in [
            (
                "hash_short_circuit",
                configured.hash_short_circuit,
                &report.hash_short_circuit,
            ),
            ("mirror", configured.mirror, &report.mirror),
            ("list", configured.list, &report.list),
        ] {
            match observation {
                Observation::Confirmed if !enabled => tracing::info!(
                    capability = name,
                    "Blossom keeper server supports a capability that is configured off"
                ),
                Observation::Contradicted if enabled => tracing::warn!(
                    capability = name,
                    "Blossom keeper server does not appear to support a configured capability"
                ),
                Observation::Unverifiable(reason) => {
                    tracing::info!(capability = name, %reason, "Blossom capability not verified")
                }
                _ => {}
            }
        }
        Ok(report)
    }

    /// Build references for an event in a state.
    fn references(
        &self,
        event: &Event,
        ctx: &EventContext,
        state: ReferenceState,
        accepted_at: Timestamp,
    ) -> Vec<Reference> {
        let classes: &ClassTable = &self.inner.index.policy().classes;
        let any_hosted = ctx.repositories.iter().any(|repository| repository.hosted);
        let plan = self
            .inner
            .resolver
            .resolve(&ctx.repositories, &event.pubkey)
            .to_string();
        let now = self.now();
        self.inner
            .extractor
            .extract(event)
            .into_iter()
            .map(|extracted| {
                let mut class = classes
                    .classify(&ClassInput {
                        event_kind: event.kind.as_u16(),
                        author_role: ctx.author_role,
                        mime: extracted.mime.as_deref(),
                        size: extracted.declared_size,
                        any_hosted_repository: any_hosted,
                        rule_id: &extracted.rule_id,
                    })
                    .to_string();
                if self.inner.cfg.budget_policy.is_some() && extracted.rule_id == "ngit-ci" {
                    let references_source = |tag: &[String]| {
                        tag.iter().skip(1).any(|value| {
                            extracted
                                .sources
                                .iter()
                                .any(|source| source.as_str() == value)
                        })
                    };
                    let log = event.tags.iter().any(|tag| {
                        let fields = tag.as_slice();
                        fields[0] == "logs" && references_source(fields)
                    });
                    let artifact = event.tags.iter().any(|tag| {
                        let fields = tag.as_slice();
                        matches!(fields[0].as_str(), "artifact" | "artifacts")
                            && references_source(fields)
                    });
                    // An explicit artifact also quoted as a log uses the
                    // artifact budget; content type cannot bypass that budget.
                    class = if log && !artifact {
                        "ci-log"
                    } else {
                        "ci-artifact"
                    }
                    .into();
                }
                Reference {
                    manifest: manifest::Expansion::from_event(event, extracted.sha256),
                    budget: self
                        .inner
                        .cfg
                        .budget_policy
                        .as_ref()
                        .map(|_| ReferenceBudget::default()),
                    sha256: extracted.sha256,
                    event_id: event.id,
                    event_kind: event.kind.as_u16(),
                    author: event.pubkey,
                    author_role: ctx.author_role,
                    repositories: ctx.repositories.clone(),
                    sources: extracted.sources,
                    fallback_servers: ctx.author_servers.clone(),
                    mime: extracted.mime,
                    declared_size: extracted.declared_size,
                    class,
                    plan: plan.clone(),
                    event_created_at: Some(event.created_at),
                    accepted_at,
                    state,
                    state_changed_at: now,
                    outcome: Outcome::Pending,
                    rule_id: extracted.rule_id,
                }
            })
            .collect()
    }

    async fn record(
        &self,
        event: &Event,
        ctx: &EventContext,
        state: ReferenceState,
    ) -> anyhow::Result<Vec<Sha256>> {
        let references = self.references(event, ctx, state, ctx.accepted_at);
        if references.is_empty() {
            return Ok(Vec::new());
        }
        let hashes = references
            .iter()
            .map(|reference| reference.sha256)
            .collect();
        let effects = self
            .inner
            .index
            .record(references, self.now(), WorkOrigin::Live)
            .await?;
        self.inner.spawn_effects(effects);
        Ok(hashes)
    }

    /// Every reference extracted from `event` is recorded `Served` and
    /// durable; replays are no-ops. Returns the hashes referenced.
    pub async fn event_served(
        &self,
        event: &Event,
        ctx: &EventContext,
    ) -> anyhow::Result<Vec<Sha256>> {
        self.record(event, ctx, ReferenceState::Served).await
    }

    /// As `event_served` with state `Provisional`, for purgatory.
    pub async fn event_provisional(
        &self,
        event: &Event,
        ctx: &EventContext,
    ) -> anyhow::Result<Vec<Sha256>> {
        self.record(event, ctx, ReferenceState::Provisional).await
    }

    /// Every reference of the event is `Held`; blobs left without reasons
    /// are released. Unknown events are no-ops.
    pub async fn event_held(&self, event_id: EventId, since: Timestamp) -> anyhow::Result<()> {
        let effects = self.inner.index.hold(event_id, since, self.now()).await?;
        self.inner.spawn_effects(effects);
        Ok(())
    }

    /// As `event_held` for every reference by `author`, in bounded batches.
    pub async fn author_held(&self, author: PublicKey, since: Timestamp) -> anyhow::Result<()> {
        let effects = self
            .inner
            .index
            .hold_author(author, since, self.now(), self.inner.cfg.sweep_batch)
            .await?;
        self.inner.spawn_effects(effects);
        Ok(())
    }

    /// As `event_served`; class and `accepted_at` come from the existing
    /// rows. Blobs re-enter the retain path.
    pub async fn event_restored(
        &self,
        event: &Event,
        ctx: &EventContext,
    ) -> anyhow::Result<Vec<Sha256>> {
        let hashes = self.record(event, ctx, ReferenceState::Served).await?;
        if !hashes.is_empty() {
            tracing::info!(event = %event.id, blobs = hashes.len(), "Restoring Blossom retention for a restored event");
        }
        Ok(hashes)
    }

    /// Old references become `History` with a deadline, or end when the
    /// history store does not keep the version.
    pub async fn event_superseded(
        &self,
        event_id: EventId,
        superseded_at: Timestamp,
        kept_in_history: bool,
    ) -> anyhow::Result<()> {
        let effects = self
            .inner
            .index
            .supersede(event_id, superseded_at, kept_in_history, self.now())
            .await?;
        self.inner.spawn_effects(effects);
        Ok(())
    }

    /// The event's references are gone from every table. Idempotent.
    pub async fn reference_ended(&self, event_id: EventId, cause: EndCause) -> anyhow::Result<()> {
        tracing::debug!(event = %event_id, ?cause, "Ending Blossom references");
        let effects = self.inner.index.end(event_id, self.now()).await?;
        self.inner.spawn_effects(effects);
        Ok(())
    }

    /// Run each sweep phase once, bounded by `sweep_batch` and the limiters.
    /// A second call while one runs returns `TickReport::busy()`.
    pub async fn tick(&self, now: Timestamp) -> anyhow::Result<TickReport> {
        self.inner.tick(now).await
    }

    /// Returns once the index writer queue is empty.
    pub async fn checkpoint(&self) -> anyhow::Result<()> {
        self.inner.index.flush().await
    }

    pub async fn backfill_cursor(&self) -> anyhow::Result<Option<BackfillCursor>> {
        self.inner.index.meta(meta::BACKFILL).await
    }

    /// Start a backfill unless one is in progress.
    pub async fn backfill_begin(&self, now: Timestamp) -> anyhow::Result<()> {
        self.inner
            .index
            .write(move |tx| {
                if tx.view().meta::<BackfillCursor>(meta::BACKFILL)?.is_none() {
                    tx.put_meta(
                        meta::BACKFILL,
                        &BackfillCursor {
                            started_at: now,
                            last: None,
                        },
                    )?;
                }
                Ok(())
            })
            .await
    }

    /// Record one page of stored events with `accepted_at` = the backfill
    /// start, and advance the cursor in the same transaction (`None` clears
    /// it). Replay preserves first-seen time and upgrades missing legacy metadata.
    /// Signed event time remains the CI retention origin. Returns the number of
    /// references recorded or confirmed.
    pub async fn backfill_apply(
        &self,
        page: Vec<BackfillItem>,
        next: Option<BackfillCursor>,
    ) -> anyhow::Result<usize> {
        let Some(cursor) = self.backfill_cursor().await? else {
            anyhow::bail!("backfill_apply without backfill_begin");
        };
        let mut references = Vec::new();
        for item in &page {
            references.extend(self.references(
                &item.event,
                &item.ctx,
                item.state.into(),
                cursor.started_at,
            ));
        }
        let count = references.len();
        let now = self.now();
        let next = next.map(|next| BackfillCursor {
            started_at: cursor.started_at,
            last: next.last,
        });
        self.inner
            .index
            .write(move |tx| {
                tx.record(&references, now, WorkOrigin::Backfill)?;
                match next {
                    Some(next) => tx.put_meta(meta::BACKFILL, &next)?,
                    None => tx.delete_meta(meta::BACKFILL)?,
                }
                Ok(())
            })
            .await?;
        metrics::record_backfill_events(page.len());
        Ok(count)
    }
}

impl Inner {
    /// Start the first attempt of prompt effects, subject to the limiter.
    /// The work table already holds each item, so skipping is safe.
    pub(crate) fn spawn_effects(self: &Arc<Self>, effects: Vec<IndexEffect>) {
        if !self.immediate.load(Ordering::SeqCst) {
            return;
        }
        for effect in effects {
            let (sha, kind) = match effect {
                IndexEffect::Retain(sha) => (sha, WorkKind::Retain),
                IndexEffect::Release(sha) => (sha, WorkKind::Release),
                IndexEffect::Nothing => continue,
            };
            let inner = self.clone();
            tokio::spawn(async move {
                let now = (inner.clock)();
                match inner.index.lease(sha, kind, now).await {
                    Ok(Some(item)) => {
                        let work = index::DueWork {
                            sha256: sha,
                            kind,
                            item,
                        };
                        match inner.retainer.run(work, now).await {
                            Ok(report) => inner.finish(report),
                            Err(error) => {
                                tracing::warn!(%sha, %error, "Blossom attempt failed")
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!(%sha, %error, "Blossom lease failed"),
                }
            });
        }
    }

    /// Record an attempt and start its follow-ups.
    pub(crate) fn finish(self: &Arc<Self>, report: AttemptReport) {
        metrics::record_attempt(&report);
        self.spawn_effects(report.effects);
    }
}

#[cfg(test)]
mod tests;
