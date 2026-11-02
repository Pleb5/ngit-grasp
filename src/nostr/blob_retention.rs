//! Relay adapter for the standalone Blossom keeper. Lifecycle stores remain
//! authoritative; notifications accelerate repair, and bounded census repairs
//! missed notifications without interpreting an I/O error as a deletion.

mod ci;

use super::{builder::RelayStores, policy::RelatedEventPolicy, SharedDatabase};
use crate::blossom::{
    self,
    index::{codec, lmdb::LmdbIndex, meta, Table},
    policy::SinglePlanResolver,
    server::http::HttpBlossomServer,
    AuthorRole, BackfillCursor, BackfillItem, BackfillState, BlossomRetention, EndCause,
    EventContext, RepoCoordinate,
};
use crate::{config::Config, purgatory::Purgatory};
use nostr_sdk::prelude::*;
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};

#[derive(Debug)]
struct ReferenceGraphLimit;
impl std::fmt::Display for ReferenceGraphLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Blossom repository reference graph exceeds 256 events")
    }
}
impl std::error::Error for ReferenceGraphLimit {}

type ChangeObserver = Arc<dyn Fn(EventId) + Send + Sync>;

#[derive(Clone, Default)]
pub(crate) struct BlobChanges(Arc<OnceLock<ChangeObserver>>);
impl std::fmt::Debug for BlobChanges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlobChanges")
    }
}
impl BlobChanges {
    pub(crate) fn set(&self, f: Arc<dyn Fn(EventId) + Send + Sync>) {
        let _ = self.0.set(f);
    }
    pub(crate) fn changed(&self, id: EventId) {
        if let Some(f) = self.0.get() {
            f(id);
        }
    }
}

#[derive(Default)]
struct Progress {
    source: Option<VecDeque<(EventId, Timestamp)>>,
    census: Vec<u8>,
}

pub struct RelayBlobRetention {
    pub retention: BlossomRetention,
    config: Config,
    database: SharedDatabase,
    holding: super::lifecycle::HoldingStore,
    history: super::lifecycle::ReplaceableHistoryStore,
    purgatory: Arc<Purgatory>,
    scopes: Vec<RepoCoordinate>,
    owners: Vec<PublicKey>,
    operations: AsyncMutex<()>,
    progress: AsyncMutex<Progress>,
    dirty: Mutex<BTreeSet<EventId>>,
    wake: Notify,
    rescan: AtomicBool,
    ci_cache: Mutex<ci::Cache>,
}

impl RelayBlobRetention {
    pub async fn open(
        config: &Config,
        stores: &RelayStores,
        purgatory: Arc<Purgatory>,
    ) -> anyhow::Result<Option<Arc<Self>>> {
        if !config.blossom_enabled {
            return Ok(None);
        }
        let keys = config.blossom_keeper_keys()?;
        let mut cfg = config.blossom_config();
        cfg.budget_policy = config.blossom_budget_policy()?;
        let server = Arc::new(HttpBlossomServer::new(&cfg, keys)?);
        let index = Arc::new(LmdbIndex::open_lmdb(Path::new(&config.relay_data_path))?);
        let retention =
            BlossomRetention::open(cfg, server, index, Arc::new(SinglePlanResolver)).await?;
        // Hooks perform durable index writes only. Network work runs in the
        // background, so an unavailable keeper cannot delay event acceptance.
        retention.set_immediate_attempts(false);
        let scopes = config.blossom_repository_coordinates()?;
        let owners = config.blossom_owner_pubkeys()?;
        Self::begin_scoped_backfill(
            &retention,
            &scopes,
            &owners,
            config.blossom_sync_all,
            Timestamp::now(),
        )
        .await?;
        let this = Arc::new(Self {
            retention,
            config: config.clone(),
            database: stores.database.clone(),
            holding: stores.holding.clone(),
            history: stores.history.clone(),
            purgatory,
            scopes,
            owners,
            operations: AsyncMutex::new(()),
            progress: AsyncMutex::new(Progress::default()),
            dirty: Mutex::new(BTreeSet::new()),
            wake: Notify::new(),
            rescan: AtomicBool::new(false),
            ci_cache: Mutex::new(ci::Cache::default()),
        });
        let weak = Arc::downgrade(&this);
        let observer: Arc<dyn Fn(EventId) + Send + Sync> = Arc::new(move |id| {
            if let Some(this) = weak.upgrade() {
                this.changed(id);
            }
        });
        this.holding.blob_changes.set(observer.clone());
        this.history.blob_changes.set(observer.clone());
        this.purgatory.blob_changes.set(observer);
        Ok(Some(this))
    }

    pub fn changed(&self, id: EventId) {
        let mut dirty = self.dirty.lock().unwrap();
        // All source stores and indexed references are also scanned. Dropping
        // an accelerator under overload must not create an unbounded queue.
        if dirty.len() < 4096 {
            dirty.insert(id);
        } else {
            self.rescan.store(true, Ordering::Release);
        }
        self.wake.notify_one();
    }

    async fn locate(&self, id: EventId) -> anyhow::Result<Option<(Event, BackfillState)>> {
        if let Some(event) = self.database.event_by_id(&id).await? {
            return Ok(Some((event, BackfillState::Served)));
        }
        if let Some(event) = self.purgatory.blob_event(&id) {
            return Ok(Some((event, BackfillState::Provisional)));
        }
        if let Some((event, since)) = self.holding.blob_event(id).await? {
            return Ok(Some((event, BackfillState::Held { since })));
        }
        if let Some((event, superseded_at)) = self.history.blob_event(id).await? {
            return Ok(Some((event, BackfillState::History { superseded_at })));
        }
        Ok(None)
    }

    fn scope_selected(&self, scope: &RepoCoordinate) -> bool {
        self.config.blossom_sync_all
            || self.owners.contains(&scope.owner)
            || self
                .scopes
                .iter()
                .any(|s| s.owner == scope.owner && s.identifier == scope.identifier)
    }

    // Resolve dynamic selections from announcements, including confirmed
    // maintainer aliases. A pubkey in an event tag alone confers no hosting.
    async fn candidate_scopes(
        &self,
        coordinates: &HashSet<String>,
    ) -> anyhow::Result<Vec<RepoCoordinate>> {
        let mut scopes = self.scopes.clone();
        if self.config.blossom_sync_all || !self.owners.is_empty() {
            let identifiers: HashSet<_> = coordinates
                .iter()
                .filter_map(|value| {
                    let mut parts = value.splitn(3, ':');
                    let kind = parts.next()?;
                    PublicKey::from_hex(parts.next()?).ok()?;
                    let identifier = parts.next()?;
                    matches!(kind, "30617" | "30618").then_some(identifier)
                })
                .collect();
            for identifier in identifiers {
                let data = crate::git::authorization::fetch_repository_data_with_purgatory(
                    &self.database,
                    &self.purgatory,
                    identifier,
                )
                .await?;
                for announcement in data.announcements {
                    let scope = RepoCoordinate {
                        kind: 30617,
                        owner: announcement.event.pubkey,
                        identifier: identifier.into(),
                        hosted: false,
                    };
                    if self.scope_selected(&scope) && !scopes.contains(&scope) {
                        scopes.push(scope);
                    }
                }
            }
        }
        Ok(scopes)
    }

    /// Resolve repository relationships from accepted/provisional events only.
    /// An arbitrary unaccepted event cannot lend an opted-in repository's scope.
    async fn context(&self, event: &Event) -> anyhow::Result<EventContext> {
        if self.scopes.is_empty() && self.owners.is_empty() && !self.config.blossom_sync_all {
            return Ok(EventContext {
                author_role: AuthorRole::Other,
                repositories: Vec::new(),
                author_servers: Vec::new(),
                accepted_at: Timestamp::now(),
            });
        }
        let mut coordinates = HashSet::new();
        let mut visited = HashSet::new();
        let mut queue = VecDeque::from([event.clone()]);
        while let Some(current) = queue.pop_front() {
            if !visited.insert(current.id) {
                continue;
            }
            // The limit bounds adversarial chains; reaching it fails closed.
            if visited.len() > 256 {
                return Err(ReferenceGraphLimit.into());
            }
            if matches!(current.kind, Kind::GitRepoAnnouncement | Kind::RepoState) {
                if let Some(id) = current.tags.identifier() {
                    coordinates.insert(format!("30617:{}:{id}", current.pubkey));
                }
            }
            let (addresses, ids) = RelatedEventPolicy::extract_reference_tags(&current);
            let has_repository_address = addresses
                .iter()
                .any(|address| address.starts_with("30617:") || address.starts_with("30618:"));
            coordinates.extend(addresses);
            // File metadata may be admitted by an accepted event pointing TO
            // it. Follow those references too, but do not enumerate every
            // reply to an issue that already names its repository.
            if !has_repository_address
                && !matches!(current.kind, Kind::GitRepoAnnouncement | Kind::RepoState)
            {
                for tag in [
                    SingleLetterTag::LOWERCASE_E,
                    SingleLetterTag::UPPERCASE_E,
                    SingleLetterTag::LOWERCASE_Q,
                ] {
                    let parents = self
                        .database
                        .query(
                            Filter::new()
                                .custom_tag(tag, current.id.to_hex())
                                .limit(257),
                        )
                        .await?;
                    if parents.len() > 256 {
                        return Err(ReferenceGraphLimit.into());
                    }
                    for parent in parents {
                        if !visited.contains(&parent.id)
                            && parent.verify().is_ok()
                            && !parent.is_expired_at(Timestamp::now())
                        {
                            if queue.len() >= 256 {
                                return Err(ReferenceGraphLimit.into());
                            }
                            queue.push_back(parent);
                        }
                    }
                }
            }
            for id in ids {
                if visited.contains(&id) {
                    continue;
                }
                let linked = match self.database.event_by_id(&id).await? {
                    Some(event) => Some(event),
                    None => self.purgatory.blob_event(&id),
                };
                if let Some(linked) = linked {
                    if linked.verify().is_ok() && !linked.is_expired_at(Timestamp::now()) {
                        if queue.len() >= 256 {
                            return Err(ReferenceGraphLimit.into());
                        }
                        queue.push_back(linked);
                    }
                }
            }
        }
        let mut repositories = Vec::new();
        let mut author_role = AuthorRole::Other;
        for scope in &self.candidate_scopes(&coordinates).await? {
            let related: Vec<_> = coordinates
                .iter()
                .filter_map(|value| {
                    let mut parts = value.splitn(3, ':');
                    let kind = parts.next()?;
                    let owner = PublicKey::from_hex(parts.next()?).ok()?;
                    let identifier = parts.next()?;
                    (matches!(kind, "30617" | "30618") && identifier == scope.identifier)
                        .then_some(owner)
                })
                .collect();
            if related.is_empty() {
                continue;
            }
            let mut data = crate::git::authorization::fetch_repository_data_with_purgatory(
                &self.database,
                &self.purgatory,
                &scope.identifier,
            )
            .await?;
            data.announcements.retain(|announcement| {
                announcement.event.verify().is_ok()
                    && !announcement.event.is_expired_at(Timestamp::now())
            });
            let hosted = data.announcements.iter().any(|announcement| {
                announcement.event.pubkey == scope.owner
                    && announcement.lists_service(&self.config.service_address())
                    && announcement.event.verify().is_ok()
            });
            if !hosted {
                continue;
            }
            let membership = crate::git::authorization::compute_membership(
                &data.announcements,
                &scope.owner.to_hex(),
                &scope.identifier,
            );
            if !related.iter().any(|owner| {
                *owner == scope.owner || membership.state_maintainers.contains(&owner.to_hex())
            }) {
                continue;
            }
            if membership
                .state_maintainers
                .contains(&event.pubkey.to_hex())
            {
                author_role = AuthorRole::Maintainer;
            }
            let mut scope = scope.clone();
            scope.hosted = true;
            repositories.push(scope);
        }
        let mut author_servers = Vec::new();
        if !repositories.is_empty() {
            let events = self
                .database
                .query(
                    Filter::new()
                        .kind(Kind::from(10063))
                        .author(event.pubkey)
                        .limit(1),
                )
                .await?;
            if let Some(list) = events.first().filter(|event| event.verify().is_ok()) {
                for tag in list.tags.iter() {
                    let fields = tag.as_slice();
                    if fields.len() >= 2 && fields[0] == "server" {
                        if let Ok(url) =
                            blossom::server::descriptor::validate_server_url(&fields[1])
                        {
                            author_servers.push(url);
                        }
                    }
                }
            }
        }
        Ok(EventContext {
            author_role,
            repositories,
            author_servers,
            accepted_at: Timestamp::now(),
        })
    }

    pub async fn event_saved(&self, event: &Event) -> anyhow::Result<()> {
        // An accepted issue can make previously stored file metadata eligible.
        // Announcements can change hosting and membership for existing events.
        for id in RelatedEventPolicy::extract_reference_tags(event).1 {
            self.changed(id);
        }
        if matches!(
            event.kind.as_u16(),
            30617 | 9840 | 9842 | 9843 | 9844 | 9845 | 39842
        ) {
            self.ci_cache.lock().unwrap().clear();
            self.rescan.store(true, Ordering::Release);
            self.wake.notify_one();
        }
        self.refresh(event.id).await
    }

    // An unresolved graph cannot establish a new scope. It may preserve a
    // recorded scope, but never override an explicit opt-out or hosting loss.
    async fn has_existing_hosted_scope(&self, id: EventId) -> anyhow::Result<bool> {
        let recorded = self
            .retention
            .index()
            .read(move |view| {
                let mut scopes = HashSet::new();
                for hash in view.event_shas(&id)? {
                    if let Some(reference) = view.reference(hash, &id)? {
                        scopes.extend(reference.repositories);
                    }
                }
                Ok(scopes)
            })
            .await?;
        for scope in &recorded {
            if !scope.hosted || !self.scope_selected(scope) {
                continue;
            }
            let data = crate::git::authorization::fetch_repository_data_with_purgatory(
                &self.database,
                &self.purgatory,
                &scope.identifier,
            )
            .await?;
            if data.announcements.iter().any(|announcement| {
                announcement.event.pubkey == scope.owner
                    && announcement.event.verify().is_ok()
                    && !announcement.event.is_expired_at(Timestamp::now())
                    && announcement.lists_service(&self.config.service_address())
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn refresh(&self, id: EventId) -> anyhow::Result<()> {
        let _operation = self.operations.lock().await;
        let Some((event, state)) = self.locate(id).await? else {
            return self
                .retention
                .reference_ended(id, EndCause::EventRemoved)
                .await;
        };
        if event.verify().is_err() || event.is_expired_at(Timestamp::now()) {
            return self
                .retention
                .reference_ended(id, EndCause::EventRemoved)
                .await;
        }
        // Most relay events contain no blob reference; do not resolve their
        // relationship graph or author discovery lists.
        if self.retention.extractor().extract(&event).is_empty() {
            return Ok(());
        }
        let ctx = match self.context(&event).await {
            Ok(ctx) => ctx,
            Err(error) if error.is::<ReferenceGraphLimit>() => {
                if !self.has_existing_hosted_scope(id).await? {
                    return self
                        .retention
                        .reference_ended(id, EndCause::RepositoryIneligible)
                        .await;
                }
                tracing::warn!(event_id = %id, %error, "Blossom scope unresolved; preserving eligible recorded scope");
                // Lifecycle transitions are authoritative even when the
                // relationship graph cannot be resolved again.
                match state {
                    BackfillState::Held { since } => self.retention.event_held(id, since).await?,
                    BackfillState::History { superseded_at } => {
                        self.retention
                            .event_superseded(id, superseded_at, true)
                            .await?
                    }
                    _ => {}
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if ctx.repositories.is_empty() {
            return self
                .retention
                .reference_ended(id, EndCause::RepositoryIneligible)
                .await;
        }
        match state {
            BackfillState::Served => {
                self.retention.event_served(&event, &ctx).await?;
            }
            BackfillState::Provisional => {
                self.retention.event_provisional(&event, &ctx).await?;
            }
            BackfillState::Held { since } => self.retention.event_held(id, since).await?,
            BackfillState::History { superseded_at } => {
                self.retention
                    .event_superseded(id, superseded_at, true)
                    .await?
            }
        }
        self.authorize_ci(&event, &ctx).await?;
        Ok(())
    }

    // Persist scope and cursor together so a restart cannot acknowledge a new
    // scope while leaving its already-scanned events behind the old cursor.
    async fn begin_scoped_backfill(
        retention: &BlossomRetention,
        scopes: &[RepoCoordinate],
        owners: &[PublicKey],
        all: bool,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let mut addresses: Vec<_> = scopes.iter().map(RepoCoordinate::address).collect();
        addresses.extend(owners.iter().map(|owner| format!("owner:{owner}")));
        if all {
            addresses.push("all".into());
        }
        addresses.sort();
        addresses.dedup();
        retention
            .index()
            .write(move |tx| {
                let previous: Option<Vec<String>> = tx.view().meta("relay_backfill_scope")?;
                let cursor: Option<BackfillCursor> = tx.view().meta(meta::BACKFILL)?;
                if previous.as_ref() != Some(&addresses) || cursor.is_none() {
                    tx.put_meta(
                        meta::BACKFILL,
                        &BackfillCursor {
                            started_at: now,
                            last: None,
                        },
                    )?;
                }
                tx.put_meta("relay_backfill_scope", &addresses)
            })
            .await
    }

    async fn backfill(&self) -> anyhow::Result<()> {
        let Some(cursor) = self.retention.backfill_cursor().await? else {
            return Ok(());
        };
        if self.scopes.is_empty() && self.owners.is_empty() && !self.config.blossom_sync_all {
            self.retention.backfill_apply(Vec::new(), None).await?;
            return Ok(());
        }
        let mut progress = self.progress.lock().await;
        if progress.source.is_none() {
            // The database API provides a metadata inventory, not a composite
            // seek cursor. Snapshot IDs/timestamps only, then fetch bounded
            // payload pages. This preserves every same-second event on resume.
            let mut ids = self.database.negentropy_items(Filter::new()).await?;
            ids.extend(self.purgatory.blob_items());
            ids.extend(self.holding.blob_items().await?);
            ids.extend(self.history.blob_items().await?);
            ids.sort_by_key(|item| std::cmp::Reverse((item.1, item.0)));
            ids.dedup();
            ids.retain(|(id, time)| cursor.last.is_none_or(|last| (*time, *id) < last));
            progress.source = Some(ids.into());
        }
        let source = progress.source.as_mut().unwrap();
        let limit = match self.config.blossom_backfill_events_per_tick {
            0 => usize::MAX,
            n => n,
        };
        let selected: Vec<_> = source.iter().take(limit).copied().collect();
        let _operation = self.operations.lock().await;
        let mut page = Vec::new();
        for (id, _) in &selected {
            if let Some((event, state)) = self.locate(*id).await? {
                if event.verify().is_ok()
                    && !event.is_expired_at(Timestamp::now())
                    && !self.retention.extractor().extract(&event).is_empty()
                {
                    let ctx = match self.context(&event).await {
                        Ok(ctx) => ctx,
                        Err(error) if error.is::<ReferenceGraphLimit>() => {
                            tracing::warn!(event_id = %id, %error, "Skipping Blossom backfill event with excessive reference graph");
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if !ctx.repositories.is_empty() {
                        page.push(BackfillItem { event, ctx, state });
                    }
                }
            }
        }
        let next = (selected.len() < source.len()).then(|| BackfillCursor {
            started_at: cursor.started_at,
            last: selected.last().map(|(id, time)| (*time, *id)),
        });
        let ci_events: Vec<_> = page
            .iter()
            .map(|item| (item.event.clone(), item.ctx.clone()))
            .collect();
        self.retention.backfill_apply(page, next).await?;
        for (event, ctx) in ci_events {
            self.authorize_ci(&event, &ctx).await?;
        }
        source.drain(..selected.len());
        if source.is_empty() {
            progress.source = None;
        }
        Ok(())
    }

    async fn census(&self) -> anyhow::Result<()> {
        let mut progress = self.progress.lock().await;
        let from = progress.census.clone();
        let limit = self.config.blossom_sweep_batch;
        let rows = self
            .retention
            .index()
            .read(move |view| view.range(Table::EventRefs, &from, None, limit))
            .await?;
        let ids: BTreeSet<_> = rows
            .iter()
            .filter_map(|(key, _)| codec::parse_event_ref_key(key).map(|(id, _)| id))
            .collect();
        for id in ids {
            self.refresh(id).await?;
        }
        progress.census = rows
            .last()
            .map(|(key, _)| {
                let mut next = key.clone();
                next.push(0);
                next
            })
            .unwrap_or_default();
        Ok(())
    }

    async fn refresh_retention_candidates(&self) -> anyhow::Result<()> {
        if self.config.blossom_budget_file.is_none() {
            return Ok(());
        }
        let now = Timestamp::now();
        let index = self.retention.index();
        let mut events: BTreeSet<_> = index
            .pending_budget_events(now, self.config.blossom_sweep_batch)
            .await?
            .into_iter()
            .collect();
        events.extend(
            index
                .pending_manifest_event(now, self.config.blossom_sweep_batch)
                .await?,
        );
        for id in events {
            self.refresh(id).await?;
        }
        Ok(())
    }

    pub fn spawn(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(error) = this.retention.probe().await {
                tracing::warn!(%error, "Blossom startup probe failed; background work will retry");
            }
            let mut ticks =
                tokio::time::interval(Duration::from_secs(this.config.blossom_tick_interval_secs));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut pressure = crate::purgatory::sync::ResourcePressureMonitor::default();
            loop {
                let periodic =
                    tokio::select! { _ = ticks.tick() => true, _ = this.wake.notified() => false };
                let dirty: Vec<_> = {
                    let mut pending = this.dirty.lock().unwrap();
                    let ids: Vec<_> = pending
                        .iter()
                        .take(this.config.blossom_sweep_batch)
                        .copied()
                        .collect();
                    for id in &ids {
                        pending.remove(id);
                    }
                    ids
                };
                for id in dirty {
                    if let Err(error) = this.refresh(id).await {
                        let mut pending = this.dirty.lock().unwrap();
                        if pending.len() < 4096 {
                            pending.insert(id);
                        } else {
                            this.rescan.store(true, Ordering::Release);
                        }
                        drop(pending);
                        tracing::warn!(%id, %error, "Blossom lifecycle update will retry");
                    }
                }
                if !periodic {
                    continue;
                }
                if this.rescan.load(Ordering::Acquire)
                    && this
                        .retention
                        .backfill_cursor()
                        .await
                        .is_ok_and(|cursor| cursor.is_none())
                {
                    this.rescan.store(false, Ordering::Release);
                    if let Err(error) = this.retention.backfill_begin(Timestamp::now()).await {
                        this.rescan.store(true, Ordering::Release);
                        tracing::warn!(%error, "Blossom overflow rescan will retry");
                    }
                }
                for result in [
                    this.backfill().await,
                    this.census().await,
                    this.refresh_retention_candidates().await,
                ] {
                    if let Err(error) = result {
                        tracing::warn!(%error, "Blossom lifecycle scan will retry");
                    }
                }
                if pressure.pressured() {
                    this.retention.limiter().keeper_pressure();
                }
                if let Err(error) = this.retention.tick(Timestamp::now()).await {
                    tracing::warn!(%error, "Blossom background work will retry");
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom::{
        index::memory::MemoryIndex,
        server::{fake::FakeBlossomServer, ServerCapabilities},
        ReferenceState, Sha256,
    };
    use crate::nostr::lifecycle::{
        DeletionSource, HoldingMetadata, HoldingStore, ReplaceableHistoryStore,
    };

    pub(super) fn announcement(keys: &Keys, service: &str, maintainers: &[PublicKey]) -> Event {
        let mut tags = vec![
            Tag::identifier("repo"),
            Tag::custom("relays", [format!("wss://{service}")]),
            Tag::custom(
                "clone",
                [format!(
                    "https://{service}/{}/repo.git",
                    keys.public_key().to_bech32().unwrap()
                )],
            ),
        ];
        if !maintainers.is_empty() {
            tags.push(Tag::custom(
                "maintainers",
                maintainers.iter().map(PublicKey::to_hex),
            ));
        }
        EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags(tags)
            .finalize(keys)
            .unwrap()
    }

    fn attachment(keys: &Keys, scope: PublicKey, name: &str, time: u64) -> (Event, Sha256) {
        let hash = Sha256::digest(name.as_bytes());
        let event = EventBuilder::new(Kind::GitIssue, format!("https://cdn.example/{hash}.png"))
            .tags([Tag::custom("a", [format!("30617:{scope}:repo")])])
            .custom_created_at(Timestamp::from_secs(time))
            .finalize(keys)
            .unwrap();
        (event, hash)
    }

    pub(super) async fn fixture(owner: PublicKey, enabled: bool) -> RelayBlobRetention {
        let mut config = Config::for_testing();
        config.blossom_enabled = true;
        config.blossom_backfill_events_per_tick = 2;
        config.blossom_sync_whitelist = if enabled {
            vec![format!("{}/repo", owner.to_bech32().unwrap())]
        } else {
            Vec::new()
        };
        let retention = BlossomRetention::open(
            config.blossom_config(),
            Arc::new(FakeBlossomServer::new(
                Keys::generate(),
                ServerCapabilities::ALL,
            )),
            Arc::new(MemoryIndex::default()),
            Arc::new(SinglePlanResolver),
        )
        .await
        .unwrap();
        retention.set_immediate_attempts(false);
        RelayBlobRetention {
            retention,
            scopes: config.blossom_repository_coordinates().unwrap(),
            owners: config.blossom_owner_pubkeys().unwrap(),
            config,
            database: Arc::new(nostr_memory::MemoryDatabase::unbounded()),
            holding: HoldingStore::in_memory(),
            history: ReplaceableHistoryStore::in_memory(),
            purgatory: Arc::new(Purgatory::new("unused-test-path")),
            operations: AsyncMutex::new(()),
            progress: AsyncMutex::new(Progress::default()),
            dirty: Mutex::new(BTreeSet::new()),
            wake: Notify::new(),
            rescan: AtomicBool::new(false),
            ci_cache: Mutex::new(ci::Cache::default()),
        }
    }

    #[tokio::test]
    async fn scope_changes_restart_backfill_but_equivalent_scopes_resume() {
        let owner = Keys::generate();
        let adapter = fixture(owner.public_key(), true).await;
        let scopes = adapter.scopes.clone();
        let begin = |scopes: Vec<RepoCoordinate>, now| {
            let retention = adapter.retention.clone();
            async move {
                RelayBlobRetention::begin_scoped_backfill(
                    &retention,
                    &scopes,
                    &[],
                    false,
                    Timestamp::from_secs(now),
                )
                .await
                .unwrap();
            }
        };
        // An older installation has a cursor but no saved scope: replay once.
        let progressed = BackfillCursor {
            started_at: Timestamp::from_secs(100),
            last: Some((Timestamp::from_secs(50), EventId::from_byte_array([0; 32]))),
        };
        adapter
            .retention
            .index()
            .put_meta(meta::BACKFILL, progressed)
            .await
            .unwrap();
        begin(scopes.clone(), 200).await;
        let cursor = adapter.retention.backfill_cursor().await.unwrap().unwrap();
        assert!(cursor.last.is_none());
        assert_eq!(cursor.started_at, Timestamp::from_secs(200));

        let mut expanded = scopes.clone();
        let mut second = scopes[0].clone();
        second.identifier = "another-repo".into();
        expanded.push(second);
        begin(expanded.clone(), 300).await;
        adapter
            .retention
            .index()
            .put_meta(meta::BACKFILL, progressed)
            .await
            .unwrap();
        expanded.reverse();
        expanded.push(expanded[0].clone());
        begin(expanded, 400).await;
        let cursor = adapter.retention.backfill_cursor().await.unwrap().unwrap();
        assert_eq!(cursor.last, progressed.last);
        assert_eq!(cursor.started_at, progressed.started_at);

        // Both removal and expansion invalidate a partially completed scan.
        for (scope, now) in [(Vec::new(), 500), (scopes.clone(), 600)] {
            adapter
                .retention
                .index()
                .put_meta(meta::BACKFILL, progressed)
                .await
                .unwrap();
            begin(scope, now).await;
            let cursor = adapter.retention.backfill_cursor().await.unwrap().unwrap();
            assert!(cursor.last.is_none());
            assert_eq!(cursor.started_at, Timestamp::from_secs(now));
        }
        adapter
            .retention
            .index()
            .delete_meta(meta::BACKFILL)
            .await
            .unwrap();
        begin(scopes, 700).await;
        assert_eq!(
            adapter
                .retention
                .backfill_cursor()
                .await
                .unwrap()
                .unwrap()
                .started_at,
            Timestamp::from_secs(700)
        );
    }

    #[tokio::test]
    async fn dynamic_scopes_require_hosting_and_release_on_narrowing() {
        for all in [false, true] {
            let owner = Keys::generate();
            let other = Keys::generate();
            let mut adapter = fixture(owner.public_key(), false).await;
            adapter.config.blossom_sync_all = all;
            if !all {
                adapter.owners = vec![owner.public_key()];
            }
            let (event, hash) = attachment(&owner, owner.public_key(), "dynamic", 100);
            adapter.database.save_event(&event).await.unwrap();
            adapter.event_saved(&event).await.unwrap();
            assert!(adapter
                .retention
                .index()
                .refs(hash)
                .await
                .unwrap()
                .is_empty());
            // A newly hosted repo is selected without rebuilding the adapter.
            let ann = announcement(&owner, &adapter.config.service_address(), &[]);
            adapter.database.save_event(&ann).await.unwrap();
            adapter.event_saved(&ann).await.unwrap();
            assert!(adapter.rescan.load(Ordering::Acquire));
            adapter.refresh(event.id).await.unwrap();
            assert_eq!(adapter.retention.index().refs(hash).await.unwrap().len(), 1);
            let ann2 = announcement(&other, &adapter.config.service_address(), &[]);
            adapter.database.save_event(&ann2).await.unwrap();
            let (other_event, other_hash) = attachment(&other, other.public_key(), "other", 100);
            adapter.database.save_event(&other_event).await.unwrap();
            adapter.event_saved(&other_event).await.unwrap();
            assert_eq!(
                !adapter
                    .retention
                    .index()
                    .refs(other_hash)
                    .await
                    .unwrap()
                    .is_empty(),
                all
            );
            adapter
                .database
                .delete(Filter::new().id(ann.id))
                .await
                .unwrap();
            adapter.refresh(event.id).await.unwrap();
            assert!(adapter
                .retention
                .index()
                .refs(hash)
                .await
                .unwrap()
                .is_empty());
            adapter.database.save_event(&ann).await.unwrap();
            adapter.refresh(event.id).await.unwrap();
            assert_eq!(adapter.retention.index().refs(hash).await.unwrap().len(), 1);
            adapter.config.blossom_sync_all = false;
            adapter.owners.clear();
            adapter.refresh(event.id).await.unwrap();
            assert!(adapter
                .retention
                .index()
                .refs(hash)
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn owner_selection_resolves_confirmed_aliases_and_deduplicates_exact_selection() {
        let owner = Keys::generate();
        let alias = Keys::generate();
        let mut adapter = fixture(owner.public_key(), true).await;
        adapter.owners = vec![owner.public_key()];
        for (key, peers) in [
            (&owner, vec![alias.public_key()]),
            (&alias, vec![owner.public_key()]),
        ] {
            adapter
                .database
                .save_event(&announcement(
                    key,
                    &adapter.config.service_address(),
                    &peers,
                ))
                .await
                .unwrap();
        }
        let (event, _) = attachment(&alias, alias.public_key(), "alias", 100);
        let context = adapter.context(&event).await.unwrap();
        assert_eq!(context.repositories.len(), 1);
        assert_eq!(context.repositories[0].owner, owner.public_key());
        assert_eq!(context.author_role, AuthorRole::Maintainer);
    }

    #[tokio::test]
    async fn graph_limit_fallback_obeys_dynamic_scope_removal_and_hosting_loss() {
        for all in [false, true] {
            let owner = Keys::generate();
            let mut adapter = fixture(owner.public_key(), false).await;
            adapter.config.blossom_sync_all = all;
            adapter.owners = if all {
                vec![]
            } else {
                vec![owner.public_key()]
            };
            let ann = announcement(&owner, &adapter.config.service_address(), &[]);
            adapter.database.save_event(&ann).await.unwrap();
            let (event, _) = attachment(&owner, owner.public_key(), "fallback", 100);
            adapter.database.save_event(&event).await.unwrap();
            adapter.refresh(event.id).await.unwrap();
            assert!(adapter.has_existing_hosted_scope(event.id).await.unwrap());
            adapter
                .database
                .delete(Filter::new().id(ann.id))
                .await
                .unwrap();
            assert!(!adapter.has_existing_hosted_scope(event.id).await.unwrap());
            adapter.database.save_event(&ann).await.unwrap();
            adapter.config.blossom_sync_all = false;
            adapter.owners.clear();
            assert!(!adapter.has_existing_hosted_scope(event.id).await.unwrap());
        }
    }

    #[tokio::test]
    async fn dynamic_scope_changes_restart_backfill_and_reordering_resumes() {
        let owner = Keys::generate().public_key();
        let other = Keys::generate().public_key();
        let adapter = fixture(owner, false).await;
        let progressed = BackfillCursor {
            started_at: Timestamp::from_secs(1),
            last: Some((Timestamp::from_secs(1), EventId::from_byte_array([1; 32]))),
        };
        for (owners, all, now) in [
            (vec![owner], false, 10),
            (vec![owner, other], false, 20),
            (vec![], true, 30),
            (vec![], false, 40),
        ] {
            adapter
                .retention
                .index()
                .put_meta(meta::BACKFILL, progressed)
                .await
                .unwrap();
            RelayBlobRetention::begin_scoped_backfill(
                &adapter.retention,
                &[],
                &owners,
                all,
                Timestamp::from_secs(now),
            )
            .await
            .unwrap();
            assert!(adapter
                .retention
                .backfill_cursor()
                .await
                .unwrap()
                .unwrap()
                .last
                .is_none());
            adapter
                .retention
                .index()
                .put_meta(meta::BACKFILL, progressed)
                .await
                .unwrap();
            let mut reordered = owners.clone();
            reordered.reverse();
            reordered.extend(owners);
            RelayBlobRetention::begin_scoped_backfill(
                &adapter.retention,
                &[],
                &reordered,
                all,
                Timestamp::from_secs(now + 1),
            )
            .await
            .unwrap();
            assert_eq!(
                adapter
                    .retention
                    .backfill_cursor()
                    .await
                    .unwrap()
                    .unwrap()
                    .last,
                progressed.last
            );
        }
    }

    #[tokio::test]
    async fn opt_ins_are_exact_and_losing_hosting_ends_existing_reasons() {
        let owner = Keys::generate();
        let other = Keys::generate();
        let mut adapter = fixture(owner.public_key(), false).await;
        let announcement = announcement(&owner, &adapter.config.service_address(), &[]);
        adapter.database.save_event(&announcement).await.unwrap();
        let (event, hash) = attachment(&owner, owner.public_key(), "image", 100);
        adapter.database.save_event(&event).await.unwrap();
        adapter.event_saved(&event).await.unwrap();
        assert!(adapter
            .retention
            .index()
            .refs(hash)
            .await
            .unwrap()
            .is_empty());
        adapter.scopes = vec![RepoCoordinate {
            kind: 30617,
            owner: owner.public_key(),
            identifier: "repo".into(),
            hosted: false,
        }];
        adapter.event_saved(&event).await.unwrap();
        assert_eq!(adapter.retention.index().refs(hash).await.unwrap().len(), 1);
        let (unrelated, unrelated_hash) =
            attachment(&other, other.public_key(), "same name, other owner", 100);
        adapter.database.save_event(&unrelated).await.unwrap();
        adapter.event_saved(&unrelated).await.unwrap();
        assert!(adapter
            .retention
            .index()
            .refs(unrelated_hash)
            .await
            .unwrap()
            .is_empty());
        adapter
            .database
            .delete(Filter::new().id(announcement.id))
            .await
            .unwrap();
        adapter.census().await.unwrap();
        assert!(adapter
            .retention
            .index()
            .refs(hash)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn linked_replies_inherit_scope_but_unaccepted_parents_do_not() {
        let owner = Keys::generate();
        let author = Keys::generate();
        let adapter = fixture(owner.public_key(), true).await;
        adapter
            .database
            .save_event(&announcement(
                &owner,
                &adapter.config.service_address(),
                &[],
            ))
            .await
            .unwrap();
        let (parent, _) = attachment(&author, owner.public_key(), "parent", 100);
        let hash = Sha256::digest(b"reply image");
        let reply = EventBuilder::new(Kind::TextNote, format!("https://cdn.example/{hash}.png"))
            .tags([Tag::event(parent.id)])
            .finalize(&author)
            .unwrap();
        adapter.database.save_event(&reply).await.unwrap();
        adapter.event_saved(&reply).await.unwrap();
        assert!(adapter
            .retention
            .index()
            .refs(hash)
            .await
            .unwrap()
            .is_empty());
        adapter.database.save_event(&parent).await.unwrap();
        adapter.event_saved(&reply).await.unwrap();
        let refs = adapter.retention.index().refs(hash).await.unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].author_role, AuthorRole::Other);
    }

    #[tokio::test]
    async fn accepted_issue_lends_scope_to_file_metadata_and_schedules_it() {
        let owner = Keys::generate();
        let adapter = fixture(owner.public_key(), true).await;
        let announcement = announcement(&owner, &adapter.config.service_address(), &[]);
        adapter.database.save_event(&announcement).await.unwrap();
        let file = EventBuilder::new(Kind::from(1063), "attachment")
            .tags([Tag::custom(
                "url",
                [format!("https://cdn.example/{}", Sha256::digest(b"file"))],
            )])
            .finalize(&owner)
            .unwrap();
        adapter.database.save_event(&file).await.unwrap();
        assert!(adapter
            .context(&file)
            .await
            .unwrap()
            .repositories
            .is_empty());
        let issue = EventBuilder::new(Kind::GitIssue, "see attached file")
            .tags([
                Tag::custom("a", [format!("30617:{}:repo", owner.public_key())]),
                Tag::event(file.id),
            ])
            .finalize(&owner)
            .unwrap();
        adapter.database.save_event(&issue).await.unwrap();
        adapter.event_saved(&issue).await.unwrap();
        assert!(adapter.dirty.lock().unwrap().contains(&file.id));
        assert_eq!(adapter.context(&file).await.unwrap().repositories.len(), 1);
        adapter
            .database
            .delete(Filter::new().id(issue.id))
            .await
            .unwrap();
        assert!(adapter
            .context(&file)
            .await
            .unwrap()
            .repositories
            .is_empty());
    }

    #[tokio::test]
    async fn oversized_graph_preserves_only_still_eligible_recorded_scopes() {
        for opt_out in [false, true] {
            let owner = Keys::generate();
            let other = Keys::generate();
            let mut adapter = fixture(owner.public_key(), true).await;
            let announcement = announcement(&owner, &adapter.config.service_address(), &[]);
            adapter.database.save_event(&announcement).await.unwrap();
            let hash = Sha256::digest(b"popular attachment");
            let file = EventBuilder::new(Kind::from(1063), "attachment")
                .tags([Tag::custom("url", [format!("https://cdn.example/{hash}")])])
                .finalize(&owner)
                .unwrap();
            adapter.database.save_event(&file).await.unwrap();
            for n in 0..257 {
                let issue = EventBuilder::new(Kind::GitIssue, n.to_string())
                    .tags([
                        Tag::custom("a", [format!("30617:{}:repo", owner.public_key())]),
                        Tag::event(file.id),
                    ])
                    .finalize(&owner)
                    .unwrap();
                adapter.database.save_event(&issue).await.unwrap();
                if n == 0 {
                    adapter.refresh(file.id).await.unwrap();
                    assert_eq!(adapter.retention.index().refs(hash).await.unwrap().len(), 1);
                }
            }
            assert!(adapter
                .context(&file)
                .await
                .unwrap_err()
                .is::<ReferenceGraphLimit>());
            adapter.refresh(file.id).await.unwrap();
            assert_eq!(adapter.retention.index().refs(hash).await.unwrap().len(), 1);
            adapter
                .holding
                .archive_event(
                    &file,
                    &HoldingMetadata {
                        deleted_at: Timestamp::now(),
                        source: DeletionSource::Nip09,
                        coordinate: None,
                        identifier: None,
                        owner_pubkey: None,
                        git_archive: None,
                    },
                )
                .await
                .unwrap();
            adapter
                .database
                .delete(Filter::new().id(file.id))
                .await
                .unwrap();
            adapter.refresh(file.id).await.unwrap();
            assert!(matches!(
                adapter.retention.index().refs(hash).await.unwrap()[0].state,
                ReferenceState::Held { .. }
            ));
            if opt_out {
                // Other opt-ins remain: the empty-global-list shortcut cannot
                // implement removal of just this repository.
                adapter.scopes[0].owner = other.public_key();
            } else {
                adapter
                    .database
                    .delete(Filter::new().id(announcement.id))
                    .await
                    .unwrap();
            }
            adapter.refresh(file.id).await.unwrap();
            assert!(adapter
                .retention
                .index()
                .refs(hash)
                .await
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn invitations_do_not_grant_maintainer_retention() {
        let owner = Keys::generate();
        let invitee = Keys::generate();
        let adapter = fixture(owner.public_key(), true).await;
        adapter
            .database
            .save_event(&announcement(
                &owner,
                &adapter.config.service_address(),
                &[invitee.public_key()],
            ))
            .await
            .unwrap();
        let (event, _) = attachment(&invitee, owner.public_key(), "invited", 100);
        assert_eq!(
            adapter.context(&event).await.unwrap().author_role,
            AuthorRole::Other
        );
        adapter
            .database
            .save_event(&announcement(
                &invitee,
                "other.example",
                &[owner.public_key()],
            ))
            .await
            .unwrap();
        assert_eq!(
            adapter.context(&event).await.unwrap().author_role,
            AuthorRole::Maintainer
        );
        let (alias, _) = attachment(
            &invitee,
            invitee.public_key(),
            "co-maintainer coordinate",
            100,
        );
        assert_eq!(adapter.context(&alias).await.unwrap().repositories.len(), 1);
    }

    #[tokio::test]
    async fn backfill_pages_equal_timestamps_and_tracks_hold_restore_and_removal() {
        let owner = Keys::generate();
        let adapter = fixture(owner.public_key(), true).await;
        adapter
            .database
            .save_event(&announcement(
                &owner,
                &adapter.config.service_address(),
                &[],
            ))
            .await
            .unwrap();
        let mut events = Vec::new();
        for name in ["one", "two", "three", "four", "five"] {
            let (event, hash) = attachment(&owner, owner.public_key(), name, 100);
            adapter.database.save_event(&event).await.unwrap();
            events.push((event, hash));
        }
        let start = Timestamp::now();
        adapter.retention.backfill_begin(start).await.unwrap();
        for _ in 0..10 {
            adapter.backfill().await.unwrap();
            if adapter.retention.backfill_cursor().await.unwrap().is_none() {
                break;
            }
        }
        assert!(adapter.retention.backfill_cursor().await.unwrap().is_none());
        for (_, hash) in &events {
            let refs = adapter.retention.index().refs(*hash).await.unwrap();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].accepted_at, start);
        }
        let (event, hash) = &events[0];
        adapter
            .holding
            .archive_event(
                event,
                &HoldingMetadata {
                    deleted_at: start,
                    source: DeletionSource::Nip09,
                    coordinate: None,
                    identifier: None,
                    owner_pubkey: None,
                    git_archive: None,
                },
            )
            .await
            .unwrap();
        adapter
            .database
            .delete(Filter::new().id(event.id))
            .await
            .unwrap();
        adapter.refresh(event.id).await.unwrap();
        assert!(matches!(
            adapter.retention.index().refs(*hash).await.unwrap()[0].state,
            ReferenceState::Held { .. }
        ));
        adapter.database.save_event(event).await.unwrap();
        adapter.refresh(event.id).await.unwrap();
        let refs = adapter.retention.index().refs(*hash).await.unwrap();
        assert_eq!(refs[0].state, ReferenceState::Served);
        assert_eq!(refs[0].accepted_at, start);
        adapter
            .database
            .delete(Filter::new().id(event.id))
            .await
            .unwrap();
        adapter
            .holding
            .delete_archived_payload(&event.id)
            .await
            .unwrap();
        adapter.refresh(event.id).await.unwrap();
        assert!(adapter
            .retention
            .index()
            .refs(*hash)
            .await
            .unwrap()
            .is_empty());
    }
}
