//! Durable retention state and its invariants. No network.
//!
//! Two layers:
//!
//! - [`BlobIndex`] is the storage backend: eleven named tables of byte keys and
//!   values, written in atomic transactions. [`memory::MemoryIndex`] and the
//!   LMDB backend implement it.
//! - [`Index`] is the retention logic over any backend: every public
//!   operation is one transaction that keeps references, reverse indexes,
//!   the deadline view, blob ownership, pool charges, and the work queue
//!   consistent (see the invariants in the module design, section 6.7).

pub mod budget;
pub mod codec;
#[cfg(test)]
pub mod invariants;
pub mod lmdb;
mod manifests;
pub mod memory;
mod recent;

use std::any::Any;
use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use nostr_sdk::prelude::{EventId, PublicKey, Timestamp};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::blossom::policy::{pool_for, ClassInput, ClassTable, PlanBook, PoolUsage};
use crate::blossom::types::{
    BlobRecord, Outcome, Ownership, Pool, Reference, ReferenceState, RefusalReason, Sha256,
    WorkKind, WorkOrigin,
};

/// The eleven tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Table {
    Meta,
    Blobs,
    Refs,
    EventRefs,
    AuthorRefs,
    Deadlines,
    Work,
    Refused,
    Pools,
    ReconSeen,
    Reservations,
    BudgetCharges,
    BudgetEvictions,
}

impl Table {
    pub const ALL: [Table; 13] = [
        Table::Meta,
        Table::Blobs,
        Table::Refs,
        Table::EventRefs,
        Table::AuthorRefs,
        Table::Deadlines,
        Table::Work,
        Table::Refused,
        Table::Pools,
        Table::ReconSeen,
        Table::Reservations,
        Table::BudgetCharges,
        Table::BudgetEvictions,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Table::Meta => "meta",
            Table::Blobs => "blobs",
            Table::Refs => "refs",
            Table::EventRefs => "event_refs",
            Table::AuthorRefs => "author_refs",
            Table::Deadlines => "deadlines",
            Table::Work => "work",
            Table::Refused => "refused",
            Table::Pools => "pools",
            Table::ReconSeen => "recon_seen",
            Table::Reservations => "reservations",
            Table::BudgetCharges => "budget_charges",
            Table::BudgetEvictions => "budget_evictions",
        }
    }
}

pub type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Read access within one transaction.
pub trait ReadTxn {
    fn get(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>>;
    /// Rows with `start <= key < end` (unbounded above when `end` is
    /// `None`), in key order, at most `limit`.
    fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows>;
}

/// Write access within one transaction.
pub trait WriteTxn: ReadTxn {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> anyhow::Result<()>;
    /// Idempotent: `false` when the key was absent.
    fn delete(&mut self, table: Table, key: &[u8]) -> anyhow::Result<bool>;
}

pub type Erased = Box<dyn Any + Send>;
/// A write operation. May run more than once (a failed batch is replayed
/// one operation at a time), so it must not consume what it captures.
pub type WriteFn = Box<dyn FnMut(&mut dyn WriteTxn) -> anyhow::Result<Erased> + Send>;
pub type ReadFn = Box<dyn FnOnce(&dyn ReadTxn) -> anyhow::Result<Erased> + Send>;

/// A storage backend. Each `write` is atomic and durable on return.
#[async_trait]
pub trait BlobIndex: Send + Sync {
    async fn write(&self, op: WriteFn) -> anyhow::Result<Erased>;
    async fn read(&self, op: ReadFn) -> anyhow::Result<Erased>;
    /// Returns once every write queued before the call is durable.
    async fn flush(&self) -> anyhow::Result<()>;
}

/// The one queued item of a blob.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkItem {
    pub attempts: u32,
    pub last_error: Option<String>,
    pub source_index: usize,
    pub origin: WorkOrigin,
    /// Queued because a held reference was restored.
    #[serde(default)]
    pub restoration: bool,
}

impl WorkItem {
    pub fn new(origin: WorkOrigin) -> Self {
        Self {
            origin,
            ..Self::default()
        }
    }
}

/// The value of a `refused` row: what the refusal was measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusedEntry {
    pub usage_at_refusal: u64,
    pub estimate: u64,
    pub examined_at: Timestamp,
}

/// What an operation asks the facade to schedule promptly. The `work` table
/// persists the same item, so dropping an effect loses nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexEffect {
    Retain(Sha256),
    Release(Sha256),
    Nothing,
}

/// A due work item handed to the facade, already leased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueWork {
    pub sha256: Sha256,
    pub kind: WorkKind,
    pub item: WorkItem,
}

/// The policy the index evaluates reasons, deadlines, and classes with.
#[derive(Debug, Clone, Default)]
pub struct IndexPolicy {
    pub plans: PlanBook,
    pub classes: ClassTable,
    pub budget: Option<crate::blossom::policy::budget::BudgetPolicy>,
}

/// Meta keys.
pub mod meta {
    pub const VERSION: &str = "version";
    pub const KEEPER: &str = "keeper";
    pub const PLAN_FINGERPRINT: &str = "plan_fingerprint";
    pub const USAGE_DIRTY: &str = "usage_dirty";
    pub const DEADLINE_REBUILD: &str = "deadline_rebuild";
    pub const USAGE_REBUILD: &str = "usage_rebuild";
    pub const VANISH: &str = "vanish";
    pub const VERIFY: &str = "verify";
    pub const RECON: &str = "recon";
    pub const BACKFILL: &str = "backfill";
}

/// How a reference changes in `record`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transition {
    Insert,
    Change,
    Keep,
}

fn transition(old: Option<&ReferenceState>, new: &ReferenceState) -> Transition {
    use ReferenceState::*;
    match (old, new) {
        (None, _) => Transition::Insert,
        (Some(Served), Served)
        | (Some(Provisional), Provisional)
        | (Some(History { .. }), History { .. })
        | (Some(Held { .. }), Held { .. }) => Transition::Keep,
        // A served or superseded event does not move back into purgatory.
        (Some(Served | History { .. }), Provisional) => Transition::Keep,
        // History is reached through supersede; a served row stays served.
        (Some(Provisional | Held { .. }), History { .. }) => Transition::Keep,
        _ => Transition::Change,
    }
}

fn warn_malformed(table: Table, key: &[u8], error: &str) {
    tracing::warn!(
        table = table.name(),
        key = %key.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        %error,
        "Skipping malformed Blossom index row"
    );
}

fn decode_row<T: DeserializeOwned>(table: Table, key: &[u8], value: &[u8]) -> Option<T> {
    match codec::decode(value) {
        Ok(value) => Some(value),
        Err(error) => {
            warn_malformed(table, key, &error);
            None
        }
    }
}

/// Typed reads over any transaction.
pub struct View<'a> {
    txn: &'a dyn ReadTxn,
    policy: &'a IndexPolicy,
}

impl<'a> View<'a> {
    pub fn new(txn: &'a dyn ReadTxn, policy: &'a IndexPolicy) -> Self {
        Self { txn, policy }
    }

    fn accounting_meta<T: DeserializeOwned + Default>(&self, name: &str) -> anyhow::Result<T> {
        self.txn
            .get(Table::Meta, &codec::meta_key(name))?
            .map(|bytes| codec::decode(&bytes).map_err(anyhow::Error::msg))
            .transpose()
            .map(|value| value.unwrap_or_default())
    }

    pub fn reservation(&self, sha: Sha256) -> anyhow::Result<Option<Reservation>> {
        // Fail closed on corrupt accounting instead of silently skipping it.
        self.txn
            .get(Table::Reservations, &codec::blob_key(sha))?
            .map(|bytes| codec::decode(&bytes).map_err(anyhow::Error::msg))
            .transpose()
    }

    pub fn policy(&self) -> &IndexPolicy {
        self.policy
    }

    pub fn get<T: DeserializeOwned>(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<T>> {
        Ok(self
            .txn
            .get(table, key)?
            .and_then(|value| decode_row(table, key, &value)))
    }

    pub fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows> {
        self.txn.range(table, start, end, limit)
    }

    pub fn prefix(&self, table: Table, prefix: &[u8], limit: usize) -> anyhow::Result<Rows> {
        let end = codec::prefix_end(prefix);
        self.txn.range(table, prefix, end.as_deref(), limit)
    }

    pub fn blob(&self, sha: Sha256) -> anyhow::Result<Option<BlobRecord>> {
        self.get(Table::Blobs, &codec::blob_key(sha))
    }

    pub fn reference(&self, sha: Sha256, event: &EventId) -> anyhow::Result<Option<Reference>> {
        self.get(Table::Refs, &codec::ref_key(sha, event))
    }

    /// Every reference of a blob, in event-id order.
    pub fn refs(&self, sha: Sha256) -> anyhow::Result<Vec<Reference>> {
        Ok(self
            .prefix(Table::Refs, &sha.0, usize::MAX)?
            .into_iter()
            .filter_map(|(key, value)| decode_row(Table::Refs, &key, &value))
            .collect())
    }

    /// The hashes an event references.
    pub fn event_shas(&self, event: &EventId) -> anyhow::Result<Vec<Sha256>> {
        Ok(self
            .prefix(Table::EventRefs, &codec::event_bytes(event), usize::MAX)?
            .into_iter()
            .filter_map(|(key, _)| codec::parse_event_ref_key(&key).map(|(_, sha)| sha))
            .collect())
    }

    pub fn reasons(&self, refs: &[Reference], now: Timestamp) -> Vec<Reference> {
        refs.iter()
            .filter(|reference| self.policy.plans.is_reason(reference, now))
            .cloned()
            .map(|mut reference| {
                if let Some(budget) = &reference.budget {
                    reference
                        .repositories
                        .retain(|repo| budget.admitted.contains(&repo.address()));
                }
                reference
            })
            .collect()
    }

    pub fn pool_usage(&self, pool: Pool) -> anyhow::Result<PoolUsage> {
        Ok(self
            .get(Table::Pools, &codec::pool_key(pool))?
            .unwrap_or_default())
    }

    pub fn meta<T: DeserializeOwned>(&self, name: &str) -> anyhow::Result<Option<T>> {
        self.get(Table::Meta, &codec::meta_key(name))
    }

    /// Blobs from `start` (inclusive) in key order.
    pub fn blobs_from(&self, start: &[u8], limit: usize) -> anyhow::Result<Vec<BlobRecord>> {
        Ok(self
            .range(Table::Blobs, start, None, limit)?
            .into_iter()
            .filter_map(|(key, value)| decode_row(Table::Blobs, &key, &value))
            .collect())
    }

    pub fn work_item(&self, blob: &BlobRecord) -> anyhow::Result<Option<WorkItem>> {
        match blob.work {
            Some((kind, due)) => self.get(Table::Work, &codec::work_key(due, kind, blob.sha256)),
            None => Ok(None),
        }
    }

    /// The class a reference would get with a known size.
    pub fn reclassify(&self, reference: &Reference, size: u64) -> String {
        Self::reclassify_with(&self.policy.classes, reference, size)
    }

    pub fn reclassify_with(classes: &ClassTable, reference: &Reference, size: u64) -> String {
        if reference.budget.is_some() && reference.rule_id == "ngit-ci" {
            return reference.class.clone();
        }
        classes
            .classify(&ClassInput {
                event_kind: reference.event_kind,
                author_role: reference.author_role,
                mime: reference.mime.as_deref(),
                size: Some(size),
                any_hosted_repository: reference.any_hosted_repository(),
                rule_id: &reference.rule_id,
            })
            .to_string()
    }
}

/// Typed writes within one transaction.
pub struct Tx<'a> {
    txn: &'a mut dyn WriteTxn,
    policy: &'a IndexPolicy,
    effects: Vec<IndexEffect>,
    budget_touched: BTreeSet<Sha256>,
    budget_now: Timestamp,
}

impl<'a> Tx<'a> {
    pub fn new(txn: &'a mut dyn WriteTxn, policy: &'a IndexPolicy) -> Self {
        Self {
            txn,
            policy,
            effects: Vec::new(),
            budget_touched: BTreeSet::new(),
            budget_now: Timestamp::now(),
        }
    }

    pub fn view(&self) -> View<'_> {
        View::new(&*self.txn, self.policy)
    }

    pub fn take_effects(&mut self) -> Vec<IndexEffect> {
        let mut effects = std::mem::take(&mut self.effects);
        effects.retain(|effect| *effect != IndexEffect::Nothing);
        effects.dedup();
        effects
    }

    pub fn put<T: Serialize>(&mut self, table: Table, key: &[u8], value: &T) -> anyhow::Result<()> {
        self.txn.put(table, key, &codec::encode(value))
    }

    pub fn put_raw(&mut self, table: Table, key: &[u8], value: &[u8]) -> anyhow::Result<()> {
        self.txn.put(table, key, value)
    }

    pub fn delete(&mut self, table: Table, key: &[u8]) -> anyhow::Result<bool> {
        if table == Table::Blobs {
            if let Some(sha) = codec::parse_blob_key(key) {
                self.budget_touched.insert(sha);
            }
        }
        self.txn.delete(table, key)
    }

    pub fn put_meta<T: Serialize>(&mut self, name: &str, value: &T) -> anyhow::Result<()> {
        self.put(Table::Meta, &codec::meta_key(name), value)
    }

    pub fn delete_meta(&mut self, name: &str) -> anyhow::Result<()> {
        self.delete(Table::Meta, &codec::meta_key(name)).map(|_| ())
    }

    fn next_reservation_id(&mut self) -> anyhow::Result<u64> {
        let id: u64 = self.view().accounting_meta(RESERVATION_ID)?;
        let next = id
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("reservation id exhausted"))?;
        self.put_meta(RESERVATION_ID, &next)?;
        Ok(id)
    }

    fn adjust_reservation_total(&mut self, pool: Pool, old: u64, new: u64) -> anyhow::Result<()> {
        let mut totals: [u64; 2] = self.view().accounting_meta(RESERVATION_TOTALS)?;
        let slot = pool_slot(pool);
        totals[slot] = totals[slot]
            .checked_sub(old)
            .and_then(|sum| sum.checked_add(new))
            .ok_or_else(|| anyhow::anyhow!("reservation accounting overflow or underflow"))?;
        self.put_meta(RESERVATION_TOTALS, &totals)
    }

    fn put_reservation(&mut self, sha: Sha256, new: Option<&Reservation>) -> anyhow::Result<()> {
        self.budget_touched.insert(sha);
        let charge = self.view().blob(sha)?.and_then(|blob| blob.charged);
        if let Some(old) = self.view().reservation(sha)? {
            self.adjust_reservation_total(old.pool, reservation_extra(&old, charge), 0)?;
        }
        if let Some(new) = new {
            self.adjust_reservation_total(new.pool, 0, reservation_extra(new, charge))?;
            self.put(Table::Reservations, &codec::blob_key(sha), new)?;
        } else {
            self.delete(Table::Reservations, &codec::blob_key(sha))?;
        }
        Ok(())
    }

    pub fn put_blob(&mut self, blob: &BlobRecord) -> anyhow::Result<()> {
        self.budget_touched.insert(blob.sha256);
        let previous = self.view().blob(blob.sha256)?.and_then(|old| old.charged);
        if previous != blob.charged {
            if let Some(reservation) = self.view().reservation(blob.sha256)? {
                self.adjust_reservation_total(
                    reservation.pool,
                    reservation_extra(&reservation, previous),
                    reservation_extra(&reservation, blob.charged),
                )?;
            }
            if let Some(mut cursor) = self.view().meta::<UsageCursor>(meta::USAGE_REBUILD)? {
                if cursor
                    .after
                    .as_ref()
                    .is_some_and(|after| codec::blob_key(blob.sha256) <= *after)
                {
                    // Rows behind the cursor already contributed to the partial
                    // sum. Apply their delta atomically instead of restarting.
                    if let Some((pool, bytes)) = previous {
                        cursor.pool_mut(pool).uncharge(bytes);
                    }
                    if let Some((pool, bytes)) = blob.charged {
                        cursor.pool_mut(pool).charge(bytes);
                    }
                    self.put_meta(meta::USAGE_REBUILD, &cursor)?;
                }
            }
        }
        self.put(Table::Blobs, &codec::blob_key(blob.sha256), blob)
    }

    fn put_pool(&mut self, pool: Pool, usage: &PoolUsage) -> anyhow::Result<()> {
        self.put(Table::Pools, &codec::pool_key(pool), usage)
    }

    fn deadline_row(&self, reference: &Reference) -> Option<Vec<u8>> {
        self.policy
            .plans
            .deadline(reference)
            .map(|deadline| codec::deadline_key(deadline, reference.sha256, &reference.event_id))
    }

    /// Write a reference and keep its reverse indexes and deadline row in
    /// step with the previous version.
    fn write_reference(&mut self, old: Option<&Reference>, new: &Reference) -> anyhow::Result<()> {
        self.budget_touched.insert(new.sha256);
        if let Some(key) = old.and_then(|old| self.deadline_row(old)) {
            self.delete(Table::Deadlines, &key)?;
        }
        self.put(Table::Refs, &codec::ref_key(new.sha256, &new.event_id), new)?;
        if old.is_none() {
            self.put_raw(
                Table::EventRefs,
                &codec::event_ref_key(&new.event_id, new.sha256),
                &[],
            )?;
            self.put_raw(
                Table::AuthorRefs,
                &codec::author_ref_key(&new.author, &new.event_id, new.sha256),
                &[],
            )?;
        }
        if let Some(key) = self.deadline_row(new) {
            self.put_raw(Table::Deadlines, &key, &[])?;
        }
        Ok(())
    }

    fn remove_reference(&mut self, old: &Reference) -> anyhow::Result<()> {
        self.budget_touched.insert(old.sha256);
        if let Some(key) = self.deadline_row(old) {
            self.delete(Table::Deadlines, &key)?;
        }
        self.delete(Table::Refs, &codec::ref_key(old.sha256, &old.event_id))?;
        self.delete(
            Table::EventRefs,
            &codec::event_ref_key(&old.event_id, old.sha256),
        )?;
        self.delete(
            Table::AuthorRefs,
            &codec::author_ref_key(&old.author, &old.event_id, old.sha256),
        )?;
        Ok(())
    }

    fn charge(&mut self, blob: &mut BlobRecord, pool: Pool, bytes: u64) -> anyhow::Result<()> {
        self.uncharge(blob)?;
        let mut usage = self.view().pool_usage(pool)?;
        usage.charge(bytes);
        self.put_pool(pool, &usage)?;
        blob.charged = Some((pool, bytes));
        Ok(())
    }

    fn uncharge(&mut self, blob: &mut BlobRecord) -> anyhow::Result<()> {
        if let Some((pool, bytes)) = blob.charged.take() {
            let mut usage = self.view().pool_usage(pool)?;
            usage.uncharge(bytes);
            self.put_pool(pool, &usage)?;
        }
        Ok(())
    }

    fn clear_work(&mut self, blob: &mut BlobRecord) -> anyhow::Result<()> {
        if let Some((kind, due)) = blob.work.take() {
            self.delete(Table::Work, &codec::work_key(due, kind, blob.sha256))?;
        }
        Ok(())
    }

    /// Queue `kind` for the blob unless an item of that kind is already
    /// queued, in which case its due time and attempts are kept.
    fn ensure_work(
        &mut self,
        blob: &mut BlobRecord,
        kind: WorkKind,
        due: Timestamp,
        item: WorkItem,
    ) -> anyhow::Result<bool> {
        if blob.work.is_some_and(|(queued, _)| queued == kind) {
            return Ok(false);
        }
        self.clear_work(blob)?;
        self.set_work(blob, kind, due, &item)?;
        Ok(true)
    }

    /// Replace the blob's item with `item` due at `due`.
    pub fn set_work(
        &mut self,
        blob: &mut BlobRecord,
        kind: WorkKind,
        due: Timestamp,
        item: &WorkItem,
    ) -> anyhow::Result<()> {
        self.clear_work(blob)?;
        self.put(Table::Work, &codec::work_key(due, kind, blob.sha256), item)?;
        blob.work = Some((kind, due));
        Ok(())
    }

    fn refused_row(blob: &BlobRecord) -> Option<Vec<u8>> {
        match &blob.outcome {
            Outcome::Refused {
                reason: RefusalReason::Allowance(pool),
                at,
            } => Some(codec::refused_key(*pool, *at, blob.sha256)),
            _ => None,
        }
    }

    /// Set the outcome on the blob and every reference, keeping the refused
    /// queue in step. A blob refused again for the same pool keeps its
    /// original refusal time, so it does not jump the queue.
    fn apply_outcome(
        &mut self,
        blob: &mut BlobRecord,
        outcome: Outcome,
        entry: Option<RefusedEntry>,
    ) -> anyhow::Result<()> {
        let mut outcome = outcome;
        if let (Some(old_pool), Some(new_pool)) =
            (blob.outcome.allowance_pool(), outcome.allowance_pool())
        {
            if old_pool == new_pool {
                if let Outcome::Refused { at, .. } = &blob.outcome {
                    outcome = Outcome::refused(RefusalReason::Allowance(new_pool), *at);
                }
            }
        }
        if let Some(old_key) = Self::refused_row(blob) {
            self.delete(Table::Refused, &old_key)?;
        }
        blob.outcome = outcome;
        if let Some(key) = Self::refused_row(blob) {
            let entry = entry.unwrap_or(RefusedEntry {
                usage_at_refusal: 0,
                estimate: 0,
                examined_at: Timestamp::from(0),
            });
            self.put(Table::Refused, &key, &entry)?;
        }
        let refs = self.view().refs(blob.sha256)?;
        for mut reference in refs {
            if reference.outcome != blob.outcome {
                reference.outcome = blob.outcome.clone();
                self.put(
                    Table::Refs,
                    &codec::ref_key(reference.sha256, &reference.event_id),
                    &reference,
                )?;
            }
        }
        Ok(())
    }

    /// Bring a blob's charge, work item, and row in line with its reasons.
    pub fn settle(
        &mut self,
        sha: Sha256,
        now: Timestamp,
        origin: WorkOrigin,
        restoration: bool,
    ) -> anyhow::Result<()> {
        self.budget_now = now;
        let Some(mut blob) = self.view().blob(sha)? else {
            return Ok(());
        };
        let refs = self.view().refs(sha)?;
        let reasons = self.view().reasons(&refs, now);
        let pool = pool_for(reasons.iter().map(|reason| reason.author_role));
        if !reasons.is_empty() && blob.stray_since.is_some() {
            blob.stray_since = None;
        }
        let wanted = !reasons.is_empty() && !blob.outcome.is_size_cap();
        let mut item = WorkItem::new(origin);
        item.restoration = restoration;
        let mut effect = IndexEffect::Nothing;

        match blob.ownership {
            Ownership::Owned { .. } => {
                if wanted {
                    let size = blob.size.unwrap_or(0);
                    if blob.charged.is_none_or(|(charged, _)| charged != pool) {
                        // Migration never refuses and may push a pool over.
                        self.charge(&mut blob, pool, size)?;
                    }
                    if blob.work.is_some_and(|(kind, _)| kind != WorkKind::Verify) {
                        self.clear_work(&mut blob)?;
                    }
                    if blob.outcome != Outcome::Retained {
                        self.apply_outcome(&mut blob, Outcome::Retained, None)?;
                    }
                } else if blob.stray_since.is_some() {
                    // Strays are released only by reconciliation.
                } else {
                    if self.ensure_work(&mut blob, WorkKind::Release, now, item)? {
                        effect = IndexEffect::Release(sha);
                    }
                    if blob
                        .work
                        .is_some_and(|(kind, due)| kind == WorkKind::Release && due <= now)
                    {
                        effect = IndexEffect::Release(sha);
                    }
                }
            }
            Ownership::Releasing => {
                let kind = if wanted {
                    WorkKind::Retain
                } else {
                    WorkKind::Release
                };
                self.ensure_work(&mut blob, kind, now, item)?;
                if blob.work.is_some_and(|(_, due)| due <= now) {
                    effect = if wanted {
                        IndexEffect::Retain(sha)
                    } else {
                        IndexEffect::Release(sha)
                    };
                }
            }
            Ownership::Unknown | Ownership::NotOwned | Ownership::Lost { .. } => {
                if wanted && !blob.outcome.is_refused() {
                    self.ensure_work(&mut blob, WorkKind::Retain, now, item)?;
                    if blob.work.is_some_and(|(_, due)| due <= now) {
                        effect = IndexEffect::Retain(sha);
                    }
                } else if blob.work.is_some() && !wanted {
                    self.clear_work(&mut blob)?;
                }
                if reasons.is_empty() && blob.outcome != Outcome::Pending {
                    self.apply_outcome(&mut blob, Outcome::Pending, None)?;
                }
                if refs.is_empty() && blob.stray_since.is_none() {
                    self.clear_work(&mut blob)?;
                    if let Some(key) = Self::refused_row(&blob) {
                        self.delete(Table::Refused, &key)?;
                    }
                    self.delete(Table::Blobs, &codec::blob_key(sha))?;
                    self.effects.push(effect);
                    return Ok(());
                }
            }
        }
        self.put_blob(&blob)?;
        self.effects.push(effect);
        Ok(())
    }

    /// Record references in a state. See [`Index::record`].
    pub fn record(
        &mut self,
        references: &[Reference],
        now: Timestamp,
        origin: WorkOrigin,
    ) -> anyhow::Result<()> {
        let mut touched: Vec<(Sha256, bool)> = Vec::new();
        for incoming in references {
            let sha = incoming.sha256;
            let old = self.view().reference(sha, &incoming.event_id)?;
            let was_reason = old
                .as_ref()
                .is_some_and(|old| self.policy.plans.is_reason(old, now));
            let restored = old
                .as_ref()
                .is_some_and(|old| matches!(old.state, ReferenceState::Held { .. }))
                && matches!(incoming.state, ReferenceState::Served);
            let new = match transition(old.as_ref().map(|old| &old.state), &incoming.state) {
                Transition::Keep => {
                    let old = old.as_ref().expect("keep has an old row");
                    let mut new = old.clone();
                    if new.manifest.is_none() {
                        new.manifest = incoming.manifest.clone();
                    }
                    if new.event_created_at.is_none() {
                        new.event_created_at = incoming.event_created_at;
                    }
                    if &new == old {
                        continue;
                    }
                    new
                }
                Transition::Insert => {
                    let mut new = incoming.clone();
                    new.state_changed_at = now;
                    new
                }
                Transition::Change => {
                    let old = old.as_ref().expect("change has an old row");
                    let mut new = old.clone();
                    new.state = incoming.state;
                    if new.event_created_at.is_none() {
                        new.event_created_at = incoming.event_created_at;
                    }
                    if restored {
                        if let Some(manifest) = &mut new.manifest {
                            manifest.next = 0;
                            manifest.complete = false;
                        }
                    }
                    new.state_changed_at = now;
                    new.author_role = incoming.author_role;
                    new.repositories = incoming.repositories.clone();
                    for source in &incoming.sources {
                        if !new.sources.contains(source) {
                            new.sources.push(source.clone());
                        }
                    }
                    for server in &incoming.fallback_servers {
                        if !new.fallback_servers.contains(server) {
                            new.fallback_servers.push(server.clone());
                        }
                    }
                    new
                }
            };

            let mut blob = self
                .view()
                .blob(sha)?
                .unwrap_or_else(|| BlobRecord::new(sha, now));
            if blob.mime.is_none() {
                blob.mime = new.mime.clone();
            }
            let becomes_reason = self.policy.plans.is_reason(&new, now) && !was_reason;
            // A new reason re-arms a blob refused for a reason other than the
            // pool: a parked blob, a lost source, or a cap the new class
            // may not share. Allowance refusals keep their place in the queue.
            if becomes_reason
                && blob.outcome.is_refused()
                && blob.outcome.allowance_pool().is_none()
            {
                self.apply_outcome(&mut blob, Outcome::Pending, None)?;
            }
            let mut new = new;
            new.outcome = blob.outcome.clone();
            self.put_blob(&blob)?;
            self.write_reference(old.as_ref(), &new)?;
            if origin == WorkOrigin::Live {
                self.prioritize_reference(&new, true)?;
            }
            match touched.iter_mut().find(|(touched, _)| *touched == sha) {
                Some(entry) => entry.1 |= restored,
                None => touched.push((sha, restored)),
            }
        }
        for (sha, restored) in touched {
            self.settle(sha, now, origin, restored)?;
        }
        Ok(())
    }

    /// Move an event's references to `Held`.
    pub fn hold(
        &mut self,
        event: &EventId,
        since: Timestamp,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        for sha in self.view().event_shas(event)? {
            self.hold_one(sha, event, since, now)?;
        }
        Ok(())
    }

    fn hold_one(
        &mut self,
        sha: Sha256,
        event: &EventId,
        since: Timestamp,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let Some(old) = self.view().reference(sha, event)? else {
            return Ok(());
        };
        if matches!(old.state, ReferenceState::Held { .. }) {
            return Ok(());
        }
        let mut new = old.clone();
        new.state = ReferenceState::Held { since };
        new.state_changed_at = now;
        self.write_reference(Some(&old), &new)?;
        self.settle(sha, now, WorkOrigin::Live, false)
    }

    /// Supersede an event: its references become history, or end.
    pub fn supersede(
        &mut self,
        event: &EventId,
        superseded_at: Timestamp,
        kept_in_history: bool,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        for sha in self.view().event_shas(event)? {
            let Some(old) = self.view().reference(sha, event)? else {
                continue;
            };
            if !matches!(
                old.state,
                ReferenceState::Served | ReferenceState::Provisional
            ) {
                continue;
            }
            if kept_in_history {
                let mut new = old.clone();
                new.state = ReferenceState::History { superseded_at };
                new.state_changed_at = now;
                self.write_reference(Some(&old), &new)?;
            } else {
                self.remove_reference(&old)?;
            }
            self.settle(sha, now, WorkOrigin::Live, false)?;
        }
        Ok(())
    }

    /// Remove an event's references from every table.
    pub fn end(&mut self, event: &EventId, now: Timestamp) -> anyhow::Result<()> {
        for sha in self.view().event_shas(event)? {
            if let Some(old) = self.view().reference(sha, event)? {
                self.remove_reference(&old)?;
            }
            self.settle(sha, now, WorkOrigin::Live, false)?;
        }
        Ok(())
    }

    /// Set ownership after a server observation, charging or uncharging in
    /// the same write. `size` is the keeper server's size when known.
    pub fn set_ownership(
        &mut self,
        sha: Sha256,
        ownership: Ownership,
        size: Option<u64>,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let Some(mut blob) = self.view().blob(sha)? else {
            return Ok(());
        };
        if let Some(size) = size {
            blob.size = Some(size);
            // A reference whose size was unknown at extraction is classed
            // again with the keeper server's size.
            for reference in self.view().refs(sha)? {
                if reference.declared_size.is_none() {
                    let class = self.view().reclassify(&reference, size);
                    if class != reference.class {
                        let mut new = reference.clone();
                        new.class = class;
                        self.write_reference(Some(&reference), &new)?;
                    }
                }
            }
        }
        blob.ownership = ownership;
        match ownership {
            Ownership::Owned { .. } => {
                let refs = self.view().refs(sha)?;
                let reasons = self.view().reasons(&refs, now);
                let pool = pool_for(reasons.iter().map(|reason| reason.author_role));
                let bytes = blob.size.unwrap_or(0);
                if blob.stray_since.is_none() {
                    self.charge(&mut blob, pool, bytes)?;
                }
                if !blob.outcome.is_size_cap() {
                    self.apply_outcome(&mut blob, Outcome::Retained, None)?;
                }
                blob.last_verified_at = Some(now);
            }
            Ownership::Releasing => {}
            Ownership::NotOwned | Ownership::Lost { .. } | Ownership::Unknown => {
                self.uncharge(&mut blob)?;
                if matches!(ownership, Ownership::NotOwned | Ownership::Lost { .. })
                    && blob.outcome == Outcome::Retained
                {
                    self.apply_outcome(&mut blob, Outcome::Pending, None)?;
                }
                if matches!(ownership, Ownership::NotOwned) {
                    blob.stray_since = None;
                }
            }
        }
        self.put_blob(&blob)?;
        self.settle(sha, now, WorkOrigin::Live, false)
    }

    /// Set the blob's outcome and settle.
    pub fn set_outcome(
        &mut self,
        sha: Sha256,
        outcome: Outcome,
        entry: Option<RefusedEntry>,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        let Some(mut blob) = self.view().blob(sha)? else {
            return Ok(());
        };
        if outcome.is_refused() {
            self.clear_work(&mut blob)?;
        }
        self.apply_outcome(&mut blob, outcome, entry)?;
        self.put_blob(&blob)?;
        self.settle(sha, now, WorkOrigin::Live, false)
    }
}

/// The retention logic over a backend.
#[derive(Clone)]
pub struct Index {
    store: Arc<dyn BlobIndex>,
    policy: Arc<IndexPolicy>,
}

/// Durable capacity for a retain attempt. Expiry authorizes recovery, never
/// uncharging. Tokens fence delayed workers after recovery takes over.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reservation {
    pub id: u64,
    pub pool: Pool,
    pub budget: u64,
    pub recover_after: Timestamp,
    pub uncertain: bool,
}

pub enum ReserveResult {
    Ready(Reservation),
    Busy,
    Full(PoolUsage),
}

const RESERVATION_TOTALS: &str = "reservation_totals";
const RESERVATION_ID: &str = "reservation_id";
const RESERVATION_WALK: &str = "reservation_walk";

fn pool_slot(pool: Pool) -> usize {
    match pool {
        Pool::Member => 0,
        Pool::NonMember => 1,
    }
}

fn reservation_extra(reservation: &Reservation, charge: Option<(Pool, u64)>) -> u64 {
    let charged = charge
        .filter(|(pool, _)| *pool == reservation.pool)
        .map_or(0, |(_, bytes)| bytes);
    reservation.budget.saturating_sub(charged)
}

/// A lease long enough for any one attempt; a crash mid-attempt re-runs the
/// item after it.
pub const LEASE_SECS: u64 = 30 * 60;

impl Index {
    pub fn new(store: Arc<dyn BlobIndex>, policy: IndexPolicy) -> Self {
        Self {
            store,
            policy: Arc::new(policy),
        }
    }

    /// Allocate persisted capacity in the same transaction as admission.
    pub async fn reserve(
        &self,
        sha: Sha256,
        pool: Pool,
        bytes: u64,
        cap: u64,
        now: Timestamp,
    ) -> anyhow::Result<ReserveResult> {
        anyhow::ensure!(bytes <= cap, "reservation estimate exceeds cap");
        self.write(move |tx| {
            if tx.view().reservation(sha)?.is_some() {
                return Ok(ReserveResult::Busy);
            }
            if tx.policy.budget.is_some() {
                if !tx.view().budget_ready()? {
                    return Ok(ReserveResult::Busy);
                }
                let reasons = tx.view().reasons(&tx.view().refs(sha)?, now);
                let admitted = reasons
                    .iter()
                    .filter_map(|r| r.budget.as_ref())
                    .map(|b| b.bytes)
                    .max()
                    .unwrap_or(0);
                if reasons.is_empty() || bytes > admitted {
                    return Ok(ReserveResult::Full(PoolUsage {
                        bytes: admitted,
                        blobs: 0,
                    }));
                }
                let reservation = Reservation {
                    id: tx.next_reservation_id()?,
                    pool,
                    budget: cap.min(admitted),
                    recover_after: Timestamp::from(now.as_secs().saturating_add(LEASE_SECS)),
                    uncertain: false,
                };
                tx.put_reservation(sha, Some(&reservation))?;
                return Ok(ReserveResult::Ready(reservation));
            }
            let mut usage = tx.view().pool_usage(pool)?;
            let totals: [u64; 2] = tx.view().accounting_meta(RESERVATION_TOTALS)?;
            usage.bytes = usage.bytes.saturating_add(totals[pool_slot(pool)]);
            let charged = tx
                .view()
                .blob(sha)?
                .and_then(|blob| blob.charged)
                .filter(|(charged_pool, _)| *charged_pool == pool)
                .map_or(0, |(_, bytes)| bytes);
            let allowance = tx.policy.plans.default_plan().allowance(pool);
            if matches!(
                crate::blossom::policy::admit(
                    pool,
                    &usage,
                    allowance,
                    bytes.saturating_sub(charged)
                ),
                crate::blossom::policy::Admission::Refuse(_)
            ) {
                return Ok(ReserveResult::Full(usage));
            }
            let budget = cap.min(allowance.map_or(u64::MAX, |limit| {
                limit.saturating_sub(usage.bytes).saturating_add(charged)
            }));
            let reservation = Reservation {
                id: tx.next_reservation_id()?,
                pool,
                budget,
                recover_after: Timestamp::from(now.as_secs().saturating_add(LEASE_SECS)),
                uncertain: false,
            };
            tx.put_reservation(sha, Some(&reservation))?;
            Ok(ReserveResult::Ready(reservation))
        })
        .await
    }

    /// Persist uncertainty before issuing any ownership-changing request.
    pub async fn transfer_started(
        &self,
        sha: Sha256,
        id: u64,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        self.write(move |tx| {
            let mut reservation = tx
                .view()
                .reservation(sha)?
                .filter(|row| row.id == id)
                .ok_or_else(|| anyhow::anyhow!("retain reservation superseded"))?;
            reservation.uncertain = true;
            reservation.recover_after = Timestamp::from(now.as_secs().saturating_add(LEASE_SECS));
            tx.put_reservation(sha, Some(&reservation))
        })
        .await
    }

    /// A successful descriptor protects its actual bytes even if HEAD fails.
    pub async fn transfer_reported(&self, sha: Sha256, id: u64, size: u64) -> anyhow::Result<()> {
        self.write(move |tx| {
            let mut reservation = tx
                .view()
                .reservation(sha)?
                .filter(|row| row.id == id)
                .ok_or_else(|| anyhow::anyhow!("retain reservation superseded"))?;
            reservation.budget = reservation.budget.max(size);
            tx.put_reservation(sha, Some(&reservation))
        })
        .await
    }

    pub async fn finish_safe_reservation(&self, sha: Sha256, id: u64) -> anyhow::Result<()> {
        self.write(move |tx| {
            if tx
                .view()
                .reservation(sha)?
                .is_some_and(|row| row.id == id && !row.uncertain)
            {
                tx.put_reservation(sha, None)?;
            }
            Ok(())
        })
        .await
    }

    /// Convert capacity to an ownership charge without an accounting gap.
    pub async fn finish_retain(
        &self,
        sha: Sha256,
        id: u64,
        size: u64,
        now: Timestamp,
    ) -> anyhow::Result<Option<Vec<IndexEffect>>> {
        self.write(move |tx| {
            if tx.view().reservation(sha)?.is_none_or(|row| row.id != id) {
                return Ok(None);
            }
            if tx.view().blob(sha)?.is_none() {
                return Ok(None);
            }
            tx.set_ownership(sha, Ownership::Owned { since: now }, Some(size), now)?;
            tx.put_reservation(sha, None)?;
            Ok(Some(tx.take_effects()))
        })
        .await
    }

    /// Find candidates with a bounded cyclic walk. Expiry never frees capacity.
    pub async fn reservation_recovery(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Vec<(Sha256, Reservation)>> {
        self.write(move |tx| {
            let cursor: WalkCursor = tx.view().meta(RESERVATION_WALK)?.unwrap_or_default();
            let start = cursor
                .after
                .map(|key| codec::after_key(&key))
                .unwrap_or_default();
            let rows = tx.view().range(Table::Reservations, &start, None, batch)?;
            let after = if rows.len() < batch {
                None
            } else {
                rows.last().map(|(key, _)| key.clone())
            };
            tx.put_meta(RESERVATION_WALK, &WalkCursor { after })?;
            let mut jobs = Vec::new();
            for (key, value) in rows {
                let sha = codec::parse_blob_key(&key)
                    .ok_or_else(|| anyhow::anyhow!("invalid reservation key"))?;
                let row: Reservation = codec::decode(&value).map_err(anyhow::Error::msg)?;
                if row.recover_after > now {
                    continue;
                }
                jobs.push((sha, row));
            }
            Ok(jobs)
        })
        .await
    }

    /// Claim only after a keeper permit is available, fencing other recoverers
    /// and the abandoned worker before retrying retention or cleaning up.
    pub async fn claim_reservation_recovery(
        &self,
        sha: Sha256,
        id: u64,
        now: Timestamp,
    ) -> anyhow::Result<Option<Reservation>> {
        self.write(move |tx| {
            let Some(mut row) = tx
                .view()
                .reservation(sha)?
                .filter(|row| row.id == id && row.recover_after <= now)
            else {
                return Ok(None);
            };
            row.id = tx.next_reservation_id()?;
            row.recover_after = Timestamp::from(now.as_secs().saturating_add(LEASE_SECS));
            tx.put_reservation(sha, Some(&row))?;
            Ok(Some(row))
        })
        .await
    }

    /// Called only after successful DELETE, or when no mutation was started.
    pub async fn finish_reservation_recovery(
        &self,
        sha: Sha256,
        id: u64,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            let Some(row) = tx.view().reservation(sha)?.filter(|row| row.id == id) else {
                return Ok(Vec::new());
            };
            if row.uncertain {
                tx.set_ownership(sha, Ownership::NotOwned, None, now)?;
            }
            tx.put_reservation(sha, None)?;
            tx.settle(sha, now, WorkOrigin::Live, false)?;
            Ok(tx.take_effects())
        })
        .await
    }

    pub fn policy(&self) -> &IndexPolicy {
        &self.policy
    }

    pub fn store(&self) -> &Arc<dyn BlobIndex> {
        &self.store
    }

    /// Run `f` in one write transaction.
    pub async fn write<R, F>(&self, mut f: F) -> anyhow::Result<R>
    where
        R: Send + 'static,
        F: FnMut(&mut Tx) -> anyhow::Result<R> + Send + 'static,
    {
        let policy = self.policy.clone();
        let erased = self
            .store
            .write(Box::new(move |txn| {
                let mut tx = Tx::new(txn, &policy);
                let value = f(&mut tx)?;
                tx.flush_budget_charges()?;
                Ok(Box::new(value) as Erased)
            }))
            .await?;
        Ok(*erased
            .downcast::<R>()
            .expect("index write returns its closure's type"))
    }

    /// Run `f` in one read transaction.
    pub async fn read<R, F>(&self, f: F) -> anyhow::Result<R>
    where
        R: Send + 'static,
        F: FnOnce(&View) -> anyhow::Result<R> + Send + 'static,
    {
        let policy = self.policy.clone();
        let erased = self
            .store
            .read(Box::new(move |txn| {
                let view = View::new(txn, &policy);
                f(&view).map(|value| Box::new(value) as Erased)
            }))
            .await?;
        Ok(*erased
            .downcast::<R>()
            .expect("index read returns its closure's type"))
    }

    /// Record references. `∅ → state` stamps `accepted_at` from the row;
    /// `Provisional → Served`, `Held → Served`, and `History → Served` keep
    /// `accepted_at`, class, and plan; a replay is a no-op.
    pub async fn record(
        &self,
        references: Vec<Reference>,
        now: Timestamp,
        origin: WorkOrigin,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.record(&references, now, origin)?;
            Ok(tx.take_effects())
        })
        .await
    }

    pub async fn hold(
        &self,
        event: EventId,
        since: Timestamp,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.hold(&event, since, now)?;
            Ok(tx.take_effects())
        })
        .await
    }

    /// Hold every reference by `author`, in batches, persisting progress in
    /// the `vanish` cursor so a crash resumes. Returns once all are held.
    pub async fn hold_author(
        &self,
        author: PublicKey,
        since: Timestamp,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        let mut effects = Vec::new();
        self.write(move |tx| {
            let job = VanishCursor {
                author,
                since,
                after: None,
            };
            if tx.view().meta::<VanishCursor>(meta::VANISH)?.is_some() {
                let mut pending: Vec<VanishCursor> =
                    tx.view().meta("vanish_pending")?.unwrap_or_default();
                pending.push(job);
                tx.put_meta("vanish_pending", &pending)?;
            } else {
                tx.put_meta(meta::VANISH, &job)?;
            }
            Ok(())
        })
        .await?;
        while let Some(more) = self.vanish_step(now, batch).await? {
            effects.extend(more);
        }
        Ok(effects)
    }

    /// Advance the `vanish` cursor by one batch. `None` when idle.
    pub async fn vanish_step(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Option<Vec<IndexEffect>>> {
        self.write(move |tx| {
            let Some(cursor) = tx.view().meta::<VanishCursor>(meta::VANISH)? else {
                return Ok(None);
            };
            let prefix = codec::pubkey_bytes(&cursor.author);
            let start = match &cursor.after {
                Some(after) => codec::after_key(after),
                None => prefix.to_vec(),
            };
            let end = codec::prefix_end(&prefix);
            let rows = tx
                .view()
                .range(Table::AuthorRefs, &start, end.as_deref(), batch.max(1))?;
            let done = rows.len() < batch.max(1);
            let mut last = None;
            for (key, _) in rows {
                if let Some((event, sha)) = codec::parse_author_ref_key(&key) {
                    tx.hold_one(sha, &event, cursor.since, now)?;
                }
                last = Some(key);
            }
            if done {
                let mut pending: Vec<VanishCursor> =
                    tx.view().meta("vanish_pending")?.unwrap_or_default();
                if pending.is_empty() {
                    tx.delete_meta(meta::VANISH)?;
                } else {
                    let next = pending.remove(0);
                    tx.put_meta(meta::VANISH, &next)?;
                    tx.put_meta("vanish_pending", &pending)?;
                }
            } else {
                tx.put_meta(
                    meta::VANISH,
                    &VanishCursor {
                        after: last,
                        ..cursor
                    },
                )?;
            }
            Ok(Some(tx.take_effects()))
        })
        .await
    }

    pub async fn supersede(
        &self,
        event: EventId,
        superseded_at: Timestamp,
        kept_in_history: bool,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.supersede(&event, superseded_at, kept_in_history, now)?;
            Ok(tx.take_effects())
        })
        .await
    }

    pub async fn end(&self, event: EventId, now: Timestamp) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.end(&event, now)?;
            Ok(tx.take_effects())
        })
        .await
    }

    /// Delete passed deadline rows, at most `batch`, and settle each blob.
    /// Reference rows stay: expiry is derived, not stored.
    pub async fn expire_deadlines(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<(usize, Vec<IndexEffect>)> {
        self.write(move |tx| {
            let rows =
                tx.view()
                    .range(Table::Deadlines, &[], Some(&codec::time_bound(now)), batch)?;
            let count = rows.len();
            let mut shas = BTreeSet::new();
            for (key, _) in rows {
                tx.delete(Table::Deadlines, &key)?;
                if let Some((_, sha, _)) = codec::parse_deadline_key(&key) {
                    shas.insert(sha);
                }
            }
            for sha in shas {
                tx.settle(sha, now, WorkOrigin::Live, false)?;
            }
            Ok((count, tx.take_effects()))
        })
        .await
    }

    pub async fn set_ownership(
        &self,
        sha: Sha256,
        ownership: Ownership,
        size: Option<u64>,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.set_ownership(sha, ownership, size, now)?;
            Ok(tx.take_effects())
        })
        .await
    }

    pub async fn set_outcome(
        &self,
        sha: Sha256,
        outcome: Outcome,
        entry: Option<RefusedEntry>,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            tx.set_outcome(sha, outcome.clone(), entry, now)?;
            Ok(tx.take_effects())
        })
        .await
    }

    /// Lease the blob's item of `kind` if it is due, moving it to `now +
    /// LEASE_SECS` so a crash mid-attempt re-runs it.
    pub async fn lease(
        &self,
        sha: Sha256,
        kind: WorkKind,
        now: Timestamp,
    ) -> anyhow::Result<Option<WorkItem>> {
        self.write(move |tx| {
            let Some(mut blob) = tx.view().blob(sha)? else {
                return Ok(None);
            };
            match blob.work {
                Some((queued, due)) if queued == kind && due <= now => {}
                _ => return Ok(None),
            }
            let Some(item) = tx.view().work_item(&blob)? else {
                return Ok(None);
            };
            let lease = Timestamp::from(now.as_secs() + LEASE_SECS);
            tx.set_work(&mut blob, kind, lease, &item)?;
            tx.put_blob(&blob)?;
            Ok(Some(item))
        })
        .await
    }

    /// Lease up to `batch` due items. `Live` items are taken first; at most
    /// `backfill_allowance` backfill and `reconcile_allowance` reconcile
    /// items are taken, and the rest of those met in the scan are deferred
    /// to `defer_to`, so a long backlog cannot bury live work.
    pub async fn dequeue_due(
        &self,
        now: Timestamp,
        batch: usize,
        backfill_allowance: usize,
        reconcile_allowance: usize,
        defer_to: Timestamp,
    ) -> anyhow::Result<Vec<DueWork>> {
        self.write(move |tx| {
            let rows = tx.view().range(
                Table::Work,
                &[],
                Some(&codec::time_bound(now)),
                batch.max(1) * 4,
            )?;
            let mut due: Vec<(Sha256, WorkKind, WorkItem)> = Vec::new();
            for (key, value) in rows {
                let Some((_, kind, sha)) = codec::parse_work_key(&key) else {
                    warn_malformed(Table::Work, &key, "bad key");
                    tx.delete(Table::Work, &key)?;
                    continue;
                };
                let Some(item) = decode_row::<WorkItem>(Table::Work, &key, &value) else {
                    tx.delete(Table::Work, &key)?;
                    continue;
                };
                due.push((sha, kind, item));
            }
            // Stable: live items first, each group in due order.
            due.sort_by_key(|(_, _, item)| item.origin != WorkOrigin::Live);
            let mut taken = Vec::new();
            let mut backfill = backfill_allowance;
            let mut reconcile = reconcile_allowance;
            let lease = Timestamp::from(now.as_secs() + LEASE_SECS);
            for (sha, kind, item) in due {
                let Some(mut blob) = tx.view().blob(sha)? else {
                    continue;
                };
                let allowance = match item.origin {
                    WorkOrigin::Live => None,
                    WorkOrigin::Backfill => Some(&mut backfill),
                    WorkOrigin::Reconcile => Some(&mut reconcile),
                };
                let take = taken.len() < batch
                    && match allowance {
                        None => true,
                        Some(left) if *left > 0 => {
                            *left -= 1;
                            true
                        }
                        Some(_) => false,
                    };
                if take {
                    tx.set_work(&mut blob, kind, lease, &item)?;
                    tx.put_blob(&blob)?;
                    taken.push(DueWork {
                        sha256: sha,
                        kind,
                        item,
                    });
                } else if item.origin != WorkOrigin::Live {
                    tx.set_work(&mut blob, kind, defer_to, &item)?;
                    tx.put_blob(&blob)?;
                }
            }
            Ok(taken)
        })
        .await
    }

    /// Put an item back with a new due time and item state.
    pub async fn requeue(
        &self,
        sha: Sha256,
        kind: WorkKind,
        due: Timestamp,
        item: WorkItem,
    ) -> anyhow::Result<()> {
        self.write(move |tx| {
            let Some(mut blob) = tx.view().blob(sha)? else {
                return Ok(());
            };
            tx.set_work(&mut blob, kind, due, &item)?;
            tx.put_blob(&blob)
        })
        .await
    }

    /// Queue an item of `kind` unless one of that kind is already queued.
    pub async fn enqueue(
        &self,
        sha: Sha256,
        kind: WorkKind,
        due: Timestamp,
        item: WorkItem,
    ) -> anyhow::Result<bool> {
        self.write(move |tx| {
            let Some(mut blob) = tx.view().blob(sha)? else {
                return Ok(false);
            };
            let queued = tx.ensure_work(&mut blob, kind, due, item.clone())?;
            tx.put_blob(&blob)?;
            Ok(queued)
        })
        .await
    }

    /// Finish the blob's item of `kind` and settle, which may queue the next.
    pub async fn complete(
        &self,
        sha: Sha256,
        kind: WorkKind,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            let Some(mut blob) = tx.view().blob(sha)? else {
                return Ok(Vec::new());
            };
            if blob.work.is_some_and(|(queued, _)| queued == kind) {
                tx.clear_work(&mut blob)?;
                tx.put_blob(&blob)?;
            }
            tx.settle(sha, now, WorkOrigin::Live, false)?;
            Ok(tx.take_effects())
        })
        .await
    }

    /// Record a successful verification.
    pub async fn mark_verified(
        &self,
        sha: Sha256,
        size: Option<u64>,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        self.write(move |tx| {
            let Some(mut blob) = tx.view().blob(sha)? else {
                return Ok(());
            };
            blob.last_verified_at = Some(now);
            if blob.size.is_none() {
                blob.size = size;
            }
            tx.put_blob(&blob)
        })
        .await
    }

    /// Re-queue refused-for-allowance blobs whose pool has room again: the
    /// pool dropped by at least the blob's estimate since the refusal, or the
    /// blob now fits. Oldest refusal first, never more often than
    /// `min_secs` per blob, at most `batch` in total.
    pub async fn retry_refused(
        &self,
        now: Timestamp,
        min_secs: u64,
        batch: usize,
    ) -> anyhow::Result<usize> {
        self.write(move |tx| {
            let mut queued = 0;
            let cursor: WalkCursor = tx.view().meta("refused_walk")?.unwrap_or_default();
            let start = cursor
                .after
                .as_ref()
                .map(|key| codec::after_key(key))
                .unwrap_or_default();
            let rows = tx.view().range(Table::Refused, &start, None, batch)?;
            let after = if rows.len() < batch {
                None
            } else {
                rows.last().map(|(key, _)| key.clone())
            };
            tx.put_meta("refused_walk", &WalkCursor { after })?;
            for (key, value) in rows {
                let Some((pool, _, sha)) = codec::parse_refused_key(&key) else {
                    continue;
                };
                let allowance = tx.policy.plans.default_plan().allowance(pool);
                let usage = tx.view().pool_usage(pool)?;
                let Some(mut entry) = decode_row::<RefusedEntry>(Table::Refused, &key, &value)
                else {
                    continue;
                };
                if now.as_secs() < entry.examined_at.as_secs().saturating_add(min_secs) {
                    continue;
                }
                entry.examined_at = now;
                tx.put(Table::Refused, &key, &entry)?;
                let dropped = usage.bytes.saturating_add(entry.estimate) <= entry.usage_at_refusal;
                let fits = allowance.is_none_or(|allowance| {
                    usage.bytes.saturating_add(entry.estimate) <= allowance
                });
                if !(dropped || fits) {
                    continue;
                }
                let Some(mut blob) = tx.view().blob(sha)? else {
                    continue;
                };
                if blob.work.is_some() {
                    continue;
                }
                tx.set_work(
                    &mut blob,
                    WorkKind::Retain,
                    now,
                    &WorkItem::new(WorkOrigin::Live),
                )?;
                tx.put_blob(&blob)?;
                queued += 1;
            }
            Ok(queued)
        })
        .await
    }

    /// One step of the verification walk over `blobs`: queue `Verify` for
    /// owned blobs and re-arm parked blobs that still have reasons. Returns
    /// how many were queued and whether the walk wrapped to the start.
    pub async fn verify_walk(
        &self,
        now: Timestamp,
        budget: usize,
    ) -> anyhow::Result<(usize, bool)> {
        self.write(move |tx| {
            let mut cursor: WalkCursor = tx.view().meta(meta::VERIFY)?.unwrap_or_default();
            let start = match &cursor.after {
                Some(after) => codec::after_key(after),
                None => Vec::new(),
            };
            let blobs = tx.view().blobs_from(&start, budget.max(1))?;
            let wrapped = blobs.len() < budget.max(1);
            let mut queued = 0;
            for blob in blobs {
                cursor.after = Some(codec::blob_key(blob.sha256));
                let parked = matches!(
                    blob.outcome,
                    Outcome::Refused {
                        reason: RefusalReason::Parked,
                        ..
                    }
                );
                if parked {
                    tx.set_outcome(blob.sha256, Outcome::Pending, None, now)?;
                    queued += 1;
                } else if blob.ownership.is_owned()
                    && blob.work.is_none()
                    && blob.stray_since.is_none()
                {
                    let mut blob = blob;
                    tx.set_work(
                        &mut blob,
                        WorkKind::Verify,
                        now,
                        &WorkItem::new(WorkOrigin::Reconcile),
                    )?;
                    tx.put_blob(&blob)?;
                    queued += 1;
                }
            }
            if wrapped {
                cursor.after = None;
            }
            tx.put_meta(meta::VERIFY, &cursor)?;
            Ok((queued, wrapped))
        })
        .await
    }

    pub async fn blob(&self, sha: Sha256) -> anyhow::Result<Option<BlobRecord>> {
        self.read(move |view| view.blob(sha)).await
    }

    pub async fn refs(&self, sha: Sha256) -> anyhow::Result<Vec<Reference>> {
        self.read(move |view| view.refs(sha)).await
    }

    pub async fn pool_usage(&self, pool: Pool) -> anyhow::Result<PoolUsage> {
        self.read(move |view| view.pool_usage(pool)).await
    }

    pub async fn meta<T: DeserializeOwned + Send + 'static>(
        &self,
        name: &'static str,
    ) -> anyhow::Result<Option<T>> {
        self.read(move |view| view.meta(name)).await
    }

    pub async fn put_meta<T: Serialize + Clone + Send + 'static>(
        &self,
        name: &'static str,
        value: T,
    ) -> anyhow::Result<()> {
        self.write(move |tx| tx.put_meta(name, &value)).await
    }

    pub async fn delete_meta(&self, name: &'static str) -> anyhow::Result<()> {
        self.write(move |tx| tx.delete_meta(name)).await
    }

    /// Mark the deadline view for rebuilding when the plan durations have
    /// changed since the index last saw them.
    pub async fn check_plan_fingerprint(&self) -> anyhow::Result<bool> {
        let fingerprint = self.policy.plans.fingerprint();
        self.write(move |tx| {
            let stored: Option<String> = tx.view().meta(meta::PLAN_FINGERPRINT)?;
            if stored.as_deref() == Some(fingerprint.as_str()) {
                return Ok(false);
            }
            tx.put_meta(meta::PLAN_FINGERPRINT, &fingerprint)?;
            if stored.is_some() {
                tx.put_meta(meta::DEADLINE_REBUILD, &RebuildCursor::default())?;
                return Ok(true);
            }
            Ok(false)
        })
        .await
    }

    /// One batch of the deadline rebuild: first clear the old view, then
    /// walk `refs` writing rows under the current plan and settling each
    /// blob. `false` when no rebuild is in progress.
    pub async fn rebuild_deadlines_step(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<(bool, Vec<IndexEffect>)> {
        self.write(move |tx| {
            let Some(mut cursor) = tx.view().meta::<RebuildCursor>(meta::DEADLINE_REBUILD)? else {
                return Ok((false, Vec::new()));
            };
            if !cursor.cleared {
                let rows = tx.view().range(Table::Deadlines, &[], None, batch.max(1))?;
                if rows.is_empty() {
                    cursor.cleared = true;
                } else {
                    for (key, _) in rows {
                        tx.delete(Table::Deadlines, &key)?;
                    }
                }
                tx.put_meta(meta::DEADLINE_REBUILD, &cursor)?;
                return Ok((true, Vec::new()));
            }
            let start = match &cursor.after {
                Some(after) => codec::after_key(after),
                None => Vec::new(),
            };
            let rows = tx.view().range(Table::Refs, &start, None, batch.max(1))?;
            let done = rows.len() < batch.max(1);
            let mut shas = BTreeSet::new();
            for (key, value) in rows {
                if let Some(reference) = decode_row::<Reference>(Table::Refs, &key, &value) {
                    if let Some(row) = tx.deadline_row(&reference) {
                        tx.put_raw(Table::Deadlines, &row, &[])?;
                    }
                    shas.insert(reference.sha256);
                }
                cursor.after = Some(key);
            }
            for sha in shas {
                tx.settle(sha, now, WorkOrigin::Live, false)?;
            }
            if done {
                tx.delete_meta(meta::DEADLINE_REBUILD)?;
            } else {
                tx.put_meta(meta::DEADLINE_REBUILD, &cursor)?;
            }
            Ok((true, tx.take_effects()))
        })
        .await
    }

    /// One batch of the usage rebuild, run while `usage_dirty` is set.
    /// `false` when idle.
    pub async fn rebuild_usage_step(&self, batch: usize) -> anyhow::Result<bool> {
        self.write(move |tx| {
            let dirty: bool = tx.view().meta(meta::USAGE_DIRTY)?.unwrap_or(false);
            if !dirty {
                return Ok(false);
            }
            let mut cursor: UsageCursor = tx.view().meta(meta::USAGE_REBUILD)?.unwrap_or_default();
            let start = match &cursor.after {
                Some(after) => codec::after_key(after),
                None => Vec::new(),
            };
            let blobs = tx.view().blobs_from(&start, batch.max(1))?;
            let done = blobs.len() < batch.max(1);
            for blob in &blobs {
                if let Some((pool, bytes)) = blob.charged {
                    match pool {
                        Pool::Member => cursor.member.charge(bytes),
                        Pool::NonMember => cursor.non_member.charge(bytes),
                    }
                }
                cursor.after = Some(codec::blob_key(blob.sha256));
            }
            if done {
                tx.put_pool(Pool::Member, &cursor.member)?;
                tx.put_pool(Pool::NonMember, &cursor.non_member)?;
                tx.delete_meta(meta::USAGE_REBUILD)?;
                tx.delete_meta(meta::USAGE_DIRTY)?;
            } else {
                tx.put_meta(meta::USAGE_REBUILD, &cursor)?;
            }
            Ok(true)
        })
        .await
    }

    pub async fn flush(&self) -> anyhow::Result<()> {
        self.store.flush().await
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VanishCursor {
    author: PublicKey,
    since: Timestamp,
    after: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RebuildCursor {
    pub cleared: bool,
    pub after: Option<Vec<u8>>,
}

/// A resumable walk over a table by key.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WalkCursor {
    pub after: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct UsageCursor {
    member: PoolUsage,
    non_member: PoolUsage,
    after: Option<Vec<u8>>,
}

#[cfg(test)]
pub mod tests;

impl UsageCursor {
    fn pool_mut(&mut self, pool: Pool) -> &mut PoolUsage {
        match pool {
            Pool::Member => &mut self.member,
            Pool::NonMember => &mut self.non_member,
        }
    }
}
