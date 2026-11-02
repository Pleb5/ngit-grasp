//! Durable budget charges and capacity-eviction records. Reclamation plans are
//! computed on a read snapshot, then validated by generation under the writer.

use std::collections::{BTreeMap, BTreeSet};

use nostr_sdk::prelude::{EventId, Timestamp};
use serde::{Deserialize, Serialize};

use super::{codec, Index, IndexEffect, Table, Tx, View};
use crate::blossom::policy::budget::{self, Category, Charge, Decision, Group, Snapshot};
use crate::blossom::types::{Outcome, Ownership, Pool, Reference, Sha256, WorkOrigin};

const GENERATION: &str = "budget_generation";
const REBUILD: &str = "budget_rebuild";
const READY: &str = "budget_ready";
const PENDING_CURSOR: &str = "budget_pending_cursor";

struct PendingPage {
    hashes: Vec<Sha256>,
    events: Vec<EventId>,
    next: Vec<u8>,
    recent: Vec<super::recent::RecentReference>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Rebuild {
    clearing: bool,
    after: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Eviction {
    pub repository: String,
    pub category: Category,
    pub run: String,
    pub hash: Sha256,
    pub at: Timestamp,
}

fn eviction_key(repository: &str, category: Category, run: &str, hash: Sha256) -> Vec<u8> {
    Sha256::digest(&codec::encode(&(repository, category, run, hash)))
        .0
        .to_vec()
}

pub fn category(reference: &Reference) -> Category {
    if reference.rule_id == "ngit-ci" {
        if reference.class == "ci-log" {
            Category::CiLog
        } else {
            Category::CiArtifact
        }
    } else {
        match Pool::from(reference.author_role) {
            Pool::Member => Category::Member,
            Pool::NonMember => Category::NonMember,
        }
    }
}

fn group(reference: &Reference) -> Group {
    let run = reference.budget.as_ref().and_then(|b| b.run.as_ref());
    Group {
        newest_run_at: run.map_or(reference.accepted_at.as_secs(), |r| r.created_at.as_secs()),
        newest_run_id: run.map_or_else(|| reference.event_id.to_hex(), |r| r.id.clone()),
        evictable: category(reference).is_ci() && run.is_some(),
    }
}

fn add_group(charge: &mut Charge, category: Category, repository: String, new: Group) {
    charge
        .groups
        .entry(category)
        .or_default()
        .entry(repository)
        .and_modify(|old| {
            let evictable = old.evictable && new.evictable;
            if (new.newest_run_at, &new.newest_run_id) > (old.newest_run_at, &old.newest_run_id) {
                *old = new.clone();
            }
            old.evictable = evictable;
        })
        .or_insert(new);
}

impl View<'_> {
    fn budget_generation(&self) -> anyhow::Result<u64> {
        self.accounting_meta(GENERATION)
    }

    pub fn budget_ready(&self) -> anyhow::Result<bool> {
        self.accounting_meta(READY)
    }

    pub fn budget_charge(&self, hash: Sha256) -> anyhow::Result<Option<Charge>> {
        self.txn
            .get(Table::BudgetCharges, &hash.0)?
            .map(|bytes| codec::decode(&bytes).map_err(anyhow::Error::msg))
            .transpose()
    }

    pub fn budget_snapshot(&self) -> anyhow::Result<Snapshot> {
        let rows = self.range(Table::BudgetCharges, &[], None, 8193)?;
        anyhow::ensure!(
            rows.len() <= 8192,
            "fair budget snapshot exceeds 8192 hashes; new admissions deferred"
        );
        rows.into_iter()
            .map(|(key, value)| {
                let hash = codec::parse_blob_key(&key)
                    .ok_or_else(|| anyhow::anyhow!("invalid budget hash key"))?;
                let charge = codec::decode(&value).map_err(anyhow::Error::msg)?;
                Ok((hash, charge))
            })
            .collect()
    }

    pub fn capacity_evicted(
        &self,
        reference: &Reference,
        repository: &str,
    ) -> anyhow::Result<bool> {
        let run = group(reference).newest_run_id;
        Ok(self
            .txn
            .get(
                Table::BudgetEvictions,
                &eviction_key(repository, category(reference), &run, reference.sha256),
            )?
            .is_some())
    }

    /// Only newly verified CI reasons can acquire budget; legacy owned reasons
    /// remain counted and protected until their provenance has been resolved.
    fn pending_repositories(
        &self,
        reference: &Reference,
        now: Timestamp,
    ) -> anyhow::Result<BTreeSet<String>> {
        self.unadmitted_repositories(reference, now, true)
    }

    fn unadmitted_repositories(
        &self,
        reference: &Reference,
        now: Timestamp,
        require_fresh_authorization: bool,
    ) -> anyhow::Result<BTreeSet<String>> {
        let Some(budget) = &reference.budget else {
            return Ok(BTreeSet::new());
        };
        let mut lifecycle = reference.clone();
        lifecycle.budget = None;
        if !self.policy.plans.is_reason(&lifecycle, now)
            || (category(reference).is_ci()
                && (budget.run.is_none()
                    || (require_fresh_authorization
                        && budget.authorized_until.is_none_or(|until| until <= now))))
        {
            return Ok(BTreeSet::new());
        }
        let mut repositories = BTreeSet::new();
        for repo in &reference.repositories {
            let address = repo.address();
            if repo.hosted
                && !budget.admitted.contains(&address)
                && !self.capacity_evicted(reference, &address)?
            {
                repositories.insert(address);
            }
        }
        Ok(repositories)
    }

    // Discover stale candidates too. Authorization remains mandatory at
    // admission, but a short lease must not hide work from its revalidator.
    fn pending_budget_page(&self, now: Timestamp, limit: usize) -> anyhow::Result<PendingPage> {
        let after: Vec<u8> = self.meta(PENDING_CURSOR)?.unwrap_or_default();
        let rows = self.range(Table::Refs, &after, None, limit.max(1))?;
        let mut hashes = BTreeSet::new();
        let mut events = BTreeSet::new();
        let recent = self.recent(super::recent::BUDGET)?;
        let mut discarded = BTreeSet::new();
        // Reserve at least half of the eight admissions for the recovery scan.
        // Peek and consume use the same hints, including stale CI leases, so
        // the adapter refreshes the selected events before attempting admission.
        for item in recent.iter().take(limit.clamp(1, 64)) {
            let Some(reference) = self.reference(item.hash, &item.event)? else {
                discarded.insert((item.hash, item.event));
                continue;
            };
            if self
                .unadmitted_repositories(&reference, now, false)?
                .is_empty()
            {
                discarded.insert((item.hash, item.event));
                continue;
            }
            hashes.insert(reference.sha256);
            events.insert(reference.event_id);
            if hashes.len() == 4 {
                break;
            }
        }
        let mut scanned = 0;
        for (_, value) in &rows {
            scanned += 1;
            let reference: Reference = codec::decode(value).map_err(anyhow::Error::msg)?;
            if !self
                .unadmitted_repositories(&reference, now, false)?
                .is_empty()
            {
                hashes.insert(reference.sha256);
                events.insert(reference.event_id);
            }
            if hashes.len() == 8 {
                break;
            }
        }
        let next = if scanned == rows.len() && rows.len() < limit.max(1) {
            Vec::new()
        } else {
            codec::after_key(&rows[scanned - 1].0)
        };
        let (mut attempted, waiting): (Vec<_>, Vec<_>) = recent
            .into_iter()
            .filter(|item| !discarded.contains(&(item.hash, item.event)))
            .partition(|item| hashes.contains(&item.hash));
        // Failed estimates/admissions keep their hint, behind work that has not
        // had a turn. Successfully admitted entries disappear on the next peek.
        let mut recent = waiting;
        recent.append(&mut attempted);
        recent.sort_by_key(|item| !item.live);
        Ok(PendingPage {
            recent,
            hashes: hashes.into_iter().collect(),
            events: events.into_iter().collect(),
            next,
        })
    }

    fn derive_budget_charge(&self, hash: Sha256, now: Timestamp) -> anyhow::Result<Option<Charge>> {
        let Some(blob) = self.blob(hash)? else {
            return Ok(None);
        };
        let reservation = self.reservation(hash)?;
        let owned = matches!(
            blob.ownership,
            Ownership::Owned { .. } | Ownership::Releasing
        );
        let references = self.refs(hash)?;
        let reasons = self.reasons(&references, now);
        let estimate = reasons
            .iter()
            .filter_map(|r| r.budget.as_ref())
            .map(|b| b.bytes)
            .max()
            .unwrap_or(0);
        let reserved = reasons.iter().any(|r| r.budget.is_some()) || reservation.is_some();
        let mut charge = Charge {
            bytes: blob
                .size
                .unwrap_or(if owned { u64::MAX } else { estimate })
                .max(reservation.as_ref().map_or(0, |r| r.budget)),
            physical: owned || reserved,
            pinned: reservation.is_some()
                || !blob.ownership.is_owned()
                || blob.stray_since.is_some(),
            groups: BTreeMap::new(),
        };
        if charge.physical {
            for reference in reasons {
                for repository in reference.repositories.iter().filter(|r| r.hosted) {
                    add_group(
                        &mut charge,
                        category(&reference),
                        repository.address(),
                        group(&reference),
                    );
                }
            }
        }
        Ok(charge.physical.then_some(charge))
    }
}

impl Tx<'_> {
    pub(super) fn flush_budget_charges(&mut self) -> anyhow::Result<()> {
        if self.policy.budget.is_none() || self.budget_touched.is_empty() {
            return Ok(());
        }
        let touched = std::mem::take(&mut self.budget_touched);
        for hash in touched {
            if let Some(charge) = self.view().derive_budget_charge(hash, self.budget_now)? {
                self.put(Table::BudgetCharges, &hash.0, &charge)?;
            } else {
                self.delete(Table::BudgetCharges, &hash.0)?;
            }
        }
        let generation = self
            .view()
            .budget_generation()?
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("budget generation exhausted"))?;
        self.put_meta(GENERATION, &generation)
    }

    fn evict_budget(&mut self, victim: &budget::Victim, now: Timestamp) -> anyhow::Result<()> {
        for reference in self.view().refs(victim.hash)? {
            if !self.policy.plans.is_reason(&reference, now) {
                continue;
            }
            let category = category(&reference);
            if !victim.categories.contains(&category) {
                continue;
            }
            let run = group(&reference).newest_run_id;
            let Some(admission) = &reference.budget else {
                anyhow::bail!("legacy reason cannot be capacity evicted");
            };
            let mut new = reference.clone();
            new.budget.as_mut().expect("budget exists").admitted.clear();
            for repository in &admission.admitted {
                let eviction = Eviction {
                    repository: repository.clone(),
                    category,
                    run: run.clone(),
                    hash: victim.hash,
                    at: now,
                };
                self.put(
                    Table::BudgetEvictions,
                    &eviction_key(repository, category, &run, victim.hash),
                    &eviction,
                )?;
            }
            self.write_reference(Some(&reference), &new)?;
        }
        self.settle(victim.hash, now, WorkOrigin::Live, false)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetAdmission {
    Admitted,
    Waiting,
    Refused,
}

impl Index {
    pub async fn budget_candidates(
        &self,
        hash: Sha256,
        now: Timestamp,
    ) -> anyhow::Result<Vec<Reference>> {
        self.read(move |view| {
            let mut pending = Vec::new();
            for reference in view.refs(hash)? {
                if !view.pending_repositories(&reference, now)?.is_empty() {
                    pending.push(reference);
                }
            }
            Ok(pending)
        })
        .await
    }
    /// Rebuild derived accounting before enabling admissions. Event/lifecycle
    /// writes continue updating the same view throughout this bounded walk.
    pub async fn start_budget_rebuild(&self) -> anyhow::Result<()> {
        if self.policy.budget.is_none() {
            return Ok(());
        }
        self.write(|tx| {
            tx.put_meta(READY, &false)?;
            tx.put_meta(
                REBUILD,
                &Rebuild {
                    clearing: true,
                    after: Vec::new(),
                },
            )
        })
        .await
    }

    pub async fn rebuild_budget_step(&self, now: Timestamp, limit: usize) -> anyhow::Result<bool> {
        if self.policy.budget.is_none() {
            return Ok(false);
        }
        self.write(move |tx| {
            let Some(mut cursor) = tx.view().meta::<Rebuild>(REBUILD)? else {
                return Ok(false);
            };
            tx.budget_now = now;
            let table = if cursor.clearing {
                Table::BudgetCharges
            } else {
                Table::Blobs
            };
            let rows = tx.view().range(table, &cursor.after, None, limit.max(1))?;
            for (key, _) in &rows {
                if cursor.clearing {
                    tx.delete(table, key)?;
                } else if let Some(hash) = codec::parse_blob_key(key) {
                    let blob = tx.view().blob(hash)?;
                    for old in tx.view().refs(hash)? {
                        if old.budget.is_none() {
                            let mut new = old.clone();
                            let owned = blob.as_ref().is_some_and(|b| b.ownership.is_owned())
                                && tx.policy.plans.is_reason(&old, now);
                            new.budget = Some(crate::blossom::types::ReferenceBudget {
                                admitted: if owned {
                                    old.repositories
                                        .iter()
                                        .filter(|r| r.hosted)
                                        .map(|r| r.address())
                                        .collect()
                                } else {
                                    BTreeSet::new()
                                },
                                bytes: blob.as_ref().and_then(|b| b.size).unwrap_or_else(|| {
                                    tx.policy.plans.max_blob_bytes(&old.plan, &old.class)
                                }),
                                ..Default::default()
                            });
                            tx.write_reference(Some(&old), &new)?;
                        }
                    }
                    tx.budget_touched.insert(hash);
                }
                cursor.after = codec::after_key(key);
            }
            if rows.len() < limit.max(1) {
                if cursor.clearing {
                    cursor.clearing = false;
                    cursor.after.clear();
                } else {
                    tx.delete_meta(REBUILD)?;
                    tx.put_meta(READY, &true)?;
                    return Ok(false);
                }
            }
            tx.put_meta(REBUILD, &cursor)?;
            Ok(true)
        })
        .await
    }

    /// Peek at the next bounded admission page without moving its cursor.
    /// The relay refreshes these events' authority immediately before tick;
    /// stale authority never becomes admission permission by discovery alone.
    pub async fn pending_budget_events(
        &self,
        now: Timestamp,
        limit: usize,
    ) -> anyhow::Result<Vec<EventId>> {
        if self.policy.budget.is_none() {
            return Ok(Vec::new());
        }
        self.read(move |view| {
            if !view.budget_ready()? {
                return Ok(Vec::new());
            }
            Ok(view.pending_budget_page(now, limit)?.events)
        })
        .await
    }

    pub async fn pending_budget_hashes(
        &self,
        now: Timestamp,
        limit: usize,
    ) -> anyhow::Result<Vec<Sha256>> {
        if self.policy.budget.is_none() {
            return Ok(Vec::new());
        }
        self.write(move |tx| {
            if !tx.view().budget_ready()? {
                return Ok(Vec::new());
            }
            let page = tx.view().pending_budget_page(now, limit)?;
            tx.put_meta(PENDING_CURSOR, &page.next)?;
            tx.put_meta(super::recent::BUDGET, &page.recent)?;
            Ok(page.hashes)
        })
        .await
    }

    /// Admit the additional scopes of an existing hash or reserve a new hash's
    /// bytes as durable reference intent before scheduling any network mutation.
    pub async fn admit_budget(
        &self,
        hash: Sha256,
        bytes: u64,
        now: Timestamp,
    ) -> anyhow::Result<(BudgetAdmission, Vec<IndexEffect>)> {
        let Some(policy) = self.policy.budget.clone() else {
            return Ok((BudgetAdmission::Admitted, Vec::new()));
        };
        let state = self
            .read(move |view| {
                if !view.budget_ready()? {
                    tracing::info!(sha = %hash, reason = "budget_rebuilding",
                        "Blossom budget admission deferred");
                    return Ok(None);
                }
                let snapshot = view.budget_snapshot()?;
                let mut incoming = snapshot.get(&hash).cloned().unwrap_or_default();
                incoming.bytes = incoming.bytes.max(bytes);
                incoming.physical = true;
                let mut pending = Vec::new();
                for reference in view.refs(hash)? {
                    let repositories = view.pending_repositories(&reference, now)?;
                    for repo in &repositories {
                        add_group(
                            &mut incoming,
                            category(&reference),
                            repo.clone(),
                            group(&reference),
                        );
                    }
                    if !repositories.is_empty() {
                        pending.push((reference, repositories));
                    }
                }
                if pending.is_empty() {
                    tracing::info!(sha = %hash, reason = "no_eligible_pending_scope",
                        "Blossom budget admission deferred");
                    return Ok(None);
                }
                let (decision, refusal_reason) =
                    budget::plan_with_reason(&policy, &snapshot, hash, incoming.clone());
                if !matches!(decision, Decision::Admit) {
                    let current = budget::Usage::of(&snapshot);
                    let category_limits: BTreeMap<_, _> = Category::ALL
                        .into_iter()
                        .map(|category| (category, policy.cap(category)))
                        .collect();
                    let repository_shares: Vec<_> = incoming
                        .groups
                        .iter()
                        .flat_map(|(category, groups)| {
                            let policy = &policy;
                            groups
                                .keys()
                                .map(move |repo| (repo, category, policy.share(repo, *category)))
                        })
                        .collect();
                    let repository_usage: Vec<_> = incoming
                        .groups
                        .iter()
                        .flat_map(|(category, groups)| {
                            let current = &current;
                            groups.keys().map(move |repo| {
                                (
                                    repo,
                                    category,
                                    current
                                        .repositories
                                        .get(&(repo.clone(), *category))
                                        .copied()
                                        .unwrap_or(0),
                                )
                            })
                        })
                        .collect();
                    // This is a snapshot evaluation, not a committed eviction:
                    // the writer still checks generation and pending releases.
                    tracing::info!(
                        sha = %hash, ?decision, refusal_reason,
                        incoming_bytes = incoming.bytes,
                        total_limit_bytes = policy.total_bytes,
                        current_physical_bytes = %current.physical,
                        current_category_bytes = ?current.categories,
                        ?category_limits, ?repository_shares, ?repository_usage,
                        incoming_groups = ?incoming.groups,
                        "Blossom budget admission requires reclamation or refusal"
                    );
                }
                if !matches!(decision, Decision::Admit) {
                    // Already retired victims still occupy disk until their DELETE
                    // succeeds. Do not evict another batch to replace promised space.
                    for sha in snapshot.keys() {
                        if view.blob(*sha)?.is_some_and(|b| {
                            b.work.is_some_and(|(kind, _)| {
                                kind == crate::blossom::types::WorkKind::Release
                            })
                        }) {
                            tracing::info!(sha = %hash, releasing_sha = %sha,
                                reason = "release_pending", "Blossom budget admission deferred");
                            return Ok(None);
                        }
                    }
                }
                Ok(Some((view.budget_generation()?, decision, pending)))
            })
            .await?;
        let Some((generation, decision, pending)) = state else {
            return Ok((BudgetAdmission::Waiting, Vec::new()));
        };
        self.write(move |tx| {
            if tx.view().budget_generation()? != generation {
                tracing::info!(sha = %hash, reason = "snapshot_changed",
                    "Blossom budget admission deferred");
                return Ok((BudgetAdmission::Waiting, Vec::new()));
            }
            tx.budget_now = now;
            let status = match &decision {
                Decision::Refuse => BudgetAdmission::Refused,
                Decision::Reclaim(victims) => {
                    for victim in victims {
                        tx.evict_budget(victim, now)?;
                    }
                    BudgetAdmission::Waiting
                }
                Decision::Admit => {
                    for (old, repositories) in &pending {
                        anyhow::ensure!(
                            tx.view().reference(hash, &old.event_id)?.as_ref() == Some(old),
                            "budget reference changed without generation"
                        );
                        let mut new = old.clone();
                        let admission = new.budget.as_mut().expect("pending has budget state");
                        admission.admitted.extend(repositories.iter().cloned());
                        admission.bytes = bytes;
                        tx.write_reference(Some(old), &new)?;
                    }
                    tx.set_outcome(hash, Outcome::Pending, None, now)?;
                    BudgetAdmission::Admitted
                }
            };
            Ok((status, tx.take_effects()))
        })
        .await
    }

    /// Update provenance only from the trusted relay adapter. Replay preserves
    /// existing admissions; durable run/hash eviction records still apply.
    pub async fn invalidate_budget_run(&self, event: EventId) -> anyhow::Result<()> {
        self.write(move |tx| {
            for hash in tx.view().event_shas(&event)? {
                if let Some(old) = tx.view().reference(hash, &event)? {
                    let mut new = old.clone();
                    if let Some(budget) = &mut new.budget {
                        budget.authorized_until = None;
                    }
                    if new != old {
                        tx.write_reference(Some(&old), &new)?;
                    }
                }
            }
            Ok(())
        })
        .await
    }

    pub async fn set_budget_run(
        &self,
        event: EventId,
        run: crate::blossom::types::CiRun,
        now: Timestamp,
    ) -> anyhow::Result<()> {
        self.write(move |tx| {
            tx.budget_now = now;
            let key = format!("ci_run:{}:{}", run.coordinator, run.id);
            let previous: Option<crate::blossom::types::CiRun> = tx.view().meta(&key)?;
            let run = match previous {
                Some(previous) => {
                    anyhow::ensure!(
                        previous.authorization == run.authorization,
                        "CI run authorization changed"
                    );
                    crate::blossom::types::CiRun {
                        created_at: previous.created_at,
                        ..run.clone()
                    }
                }
                None => {
                    tx.put_meta(&key, &run)?;
                    run.clone()
                }
            };
            for hash in tx.view().event_shas(&event)? {
                let Some(old) = tx.view().reference(hash, &event)? else {
                    continue;
                };
                let mut new = old.clone();
                if old.budget.is_none()
                    && tx
                        .view()
                        .blob(hash)?
                        .is_some_and(|b| b.ownership.is_owned())
                    && tx.policy.plans.is_reason(&old, now)
                {
                    new.budget = Some(crate::blossom::types::ReferenceBudget {
                        run: None,
                        authorized_until: None,
                        admitted: old
                            .repositories
                            .iter()
                            .filter(|r| r.hosted)
                            .map(|r| r.address())
                            .collect(),
                        bytes: tx.view().blob(hash)?.and_then(|b| b.size).unwrap_or(0),
                    });
                }
                let budget = new.budget.get_or_insert_with(Default::default);
                if let Some(previous) = &budget.run {
                    anyhow::ensure!(
                        previous.id == run.id
                            && previous.coordinator == run.coordinator
                            && previous.authorization == run.authorization,
                        "immutable CI provenance changed"
                    );
                    // A completed coordinator attestation can replace an expired
                    // allocation proof. Keep the original reference's evidence.
                } else {
                    budget.run = Some(run.clone());
                }
                budget.authorized_until = Some(Timestamp::from(now.as_secs().saturating_add(60)));
                tx.write_reference(Some(&old), &new)?;
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom::index::{lmdb::LmdbIndex, memory::MemoryIndex, BlobIndex, IndexPolicy};
    use crate::blossom::policy::budget::{BudgetPolicy, Shares, Usage};
    use crate::blossom::types::{AuthorRole, CiRun, ReferenceBudget, ReferenceState};
    use nostr_sdk::prelude::Keys;
    use std::sync::Arc;

    fn now() -> Timestamp {
        Timestamp::from(100)
    }
    fn hash(n: u8) -> Sha256 {
        Sha256([n; 32])
    }
    fn policy() -> IndexPolicy {
        IndexPolicy {
            budget: Some(BudgetPolicy {
                total_bytes: 100,
                member_bytes: 0,
                non_member_bytes: 0,
                log_bytes: 100,
                artifact_bytes: 0,
                default_share: Shares {
                    logs: 40,
                    artifacts: 0,
                },
                repositories: BTreeMap::new(),
            }),
            ..IndexPolicy::default()
        }
    }
    fn reference(repo: &str, n: u8, size: u64) -> Reference {
        let author =
            Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap()
                .public_key();
        let mut reference = crate::blossom::index::tests::reference(
            hash(n),
            EventId::from_byte_array([n; 32]),
            author,
            AuthorRole::Other,
            "ci-log",
            ReferenceState::Served,
            n as u64,
        );
        reference.repositories[0].identifier = repo.into();
        reference.rule_id = "ngit-ci".into();
        reference.declared_size = Some(size);
        reference.budget = Some(ReferenceBudget {
            authorized_until: Some(Timestamp::from(10000)),
            run: Some(CiRun {
                id: format!("run-{n}"),
                created_at: Timestamp::from(n as u64),
                coordinator: author,
                allocation: None,
                authorization: reference.event_id,
            }),
            ..ReferenceBudget::default()
        });
        reference
    }
    async fn ready(index: &Index) {
        index.start_budget_rebuild().await.unwrap();
        for _ in 0..20 {
            if !index.rebuild_budget_step(now(), 2).await.unwrap() {
                return;
            }
        }
        panic!("bounded rebuild failed to finish");
    }
    async fn admit_owned(index: &Index, repo: &str, n: u8, size: u64) {
        index
            .record(vec![reference(repo, n, size)], now(), WorkOrigin::Live)
            .await
            .unwrap();
        assert_eq!(
            index.admit_budget(hash(n), size, now()).await.unwrap().0,
            BudgetAdmission::Admitted
        );
        index
            .set_ownership(
                hash(n),
                Ownership::Owned { since: now() },
                Some(size),
                now(),
            )
            .await
            .unwrap();
    }
    async fn stale_admission_page(store: Arc<dyn BlobIndex>) {
        let index = Index::new(store, policy());
        ready(&index).await;
        let mut references: Vec<_> = (1..=10).map(|n| reference("a", n, 1)).collect();
        for reference in &mut references {
            reference.budget.as_mut().unwrap().authorized_until = Some(Timestamp::from(99));
        }
        index
            .record(references.clone(), now(), WorkOrigin::Live)
            .await
            .unwrap();

        // A census in event-ID order need never overlap this hash-ordered
        // page within the lease. Discover the stale work without admitting it.
        let expected: Vec<_> = references[..8].iter().map(|r| r.event_id).collect();
        assert_eq!(
            index.pending_budget_events(now(), 100).await.unwrap(),
            expected
        );
        assert_eq!(
            index.pending_budget_events(now(), 100).await.unwrap(),
            expected
        );
        assert_eq!(
            index.pending_budget_events(now(), 2).await.unwrap(),
            expected[..2]
        );
        assert!(index
            .budget_candidates(hash(1), now())
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            index.admit_budget(hash(1), 1, now()).await.unwrap().0,
            BudgetAdmission::Waiting
        );

        // Revalidate exactly the peeked page, then consume that same bounded
        // page. Neither the short lease nor the eight-hash bound is weakened.
        for reference in &references[..8] {
            index
                .set_budget_run(
                    reference.event_id,
                    reference.budget.as_ref().unwrap().run.clone().unwrap(),
                    now(),
                )
                .await
                .unwrap();
        }
        assert_eq!(
            index.pending_budget_hashes(now(), 100).await.unwrap(),
            (1..=8).map(hash).collect::<Vec<_>>()
        );
        for n in 1..=8 {
            assert_eq!(
                index.admit_budget(hash(n), 1, now()).await.unwrap().0,
                BudgetAdmission::Admitted
            );
        }
        assert_eq!(
            index.pending_budget_events(now(), 100).await.unwrap(),
            references[8..]
                .iter()
                .map(|r| r.event_id)
                .collect::<Vec<_>>()
        );
        // A revoked proof must not acquire budget just because it appeared in
        // the peeked page. An unrefreshed candidate remains denied too.
        index
            .invalidate_budget_run(references[8].event_id)
            .await
            .unwrap();
        assert_eq!(
            index.admit_budget(hash(9), 1, now()).await.unwrap().0,
            BudgetAdmission::Waiting
        );
        assert_eq!(
            index.admit_budget(hash(10), 1, now()).await.unwrap().0,
            BudgetAdmission::Waiting
        );
    }

    #[tokio::test]
    async fn stale_admission_page_memory() {
        stale_admission_page(Arc::new(MemoryIndex::default())).await;
    }

    #[tokio::test]
    async fn stale_admission_page_lmdb() {
        let dir = tempfile::tempdir().unwrap();
        stale_admission_page(Arc::new(LmdbIndex::open(dir.path()).unwrap())).await;
    }

    async fn exercise(store: Arc<dyn BlobIndex>) {
        let index = Index::new(store, policy());
        ready(&index).await;
        admit_owned(&index, "a", 1, 40).await;
        admit_owned(&index, "a", 2, 10).await;
        admit_owned(&index, "a", 3, 20).await;
        admit_owned(&index, "b", 4, 10).await;
        index
            .record(vec![reference("b", 5, 30)], now(), WorkOrigin::Live)
            .await
            .unwrap();
        let (state, effects) = index.admit_budget(hash(5), 30, now()).await.unwrap();
        assert_eq!(state, BudgetAdmission::Waiting);
        assert!(effects.contains(&IndexEffect::Release(hash(2))));
        // A timeout or restart before DELETE confirmation cannot manufacture
        // capacity or retire a second batch of history.
        assert_eq!(
            index.admit_budget(hash(5), 30, now()).await.unwrap(),
            (BudgetAdmission::Waiting, vec![])
        );
        index
            .read(|view| {
                let snapshot = view.budget_snapshot()?;
                assert_eq!(Usage::of(&snapshot).physical, 80);
                assert!(snapshot[&hash(3)].groups.contains_key(&Category::CiLog));
                Ok(())
            })
            .await
            .unwrap();
        index
            .set_ownership(hash(2), Ownership::NotOwned, None, now())
            .await
            .unwrap();
        assert_eq!(
            index.admit_budget(hash(5), 30, now()).await.unwrap().0,
            BudgetAdmission::Admitted
        );
        index
            .set_ownership(hash(5), Ownership::Owned { since: now() }, Some(30), now())
            .await
            .unwrap();
        // Re-signed results for the same run cannot resurrect capacity victims.
        let mut replay = reference("a", 2, 10);
        replay.event_id = EventId::from_byte_array([42; 32]);
        index
            .record(vec![replay], now(), WorkOrigin::Backfill)
            .await
            .unwrap();
        assert_eq!(
            index.admit_budget(hash(2), 10, now()).await.unwrap().0,
            BudgetAdmission::Waiting
        );
        index
            .read(|view| {
                let snapshot = view.budget_snapshot()?;
                assert_eq!(Usage::of(&snapshot).physical, 100);
                assert!(view.reasons(&view.refs(hash(2))?, now()).is_empty());
                assert_eq!(view.range(Table::BudgetEvictions, &[], None, 100)?.len(), 1);
                Ok(())
            })
            .await
            .unwrap();
        ready(&index).await;
        index
            .read(|view| {
                assert_eq!(Usage::of(&view.budget_snapshot()?).physical, 100);
                Ok(())
            })
            .await
            .unwrap();
        crate::blossom::index::invariants::check(&index, now()).await;
    }

    #[tokio::test]
    async fn memory_accounting_eviction_and_replay() {
        exercise(Arc::new(MemoryIndex::new())).await;
    }
    #[tokio::test]
    async fn lmdb_accounting_eviction_and_replay() {
        exercise(Arc::new(LmdbIndex::open_temporary().unwrap())).await;
    }

    #[tokio::test]
    async fn eviction_and_unconfirmed_release_survive_lmdb_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let index = Index::new(Arc::new(LmdbIndex::open(dir.path()).unwrap()), policy());
            ready(&index).await;
            admit_owned(&index, "a", 1, 40).await;
            admit_owned(&index, "a", 2, 30).await;
            admit_owned(&index, "b", 3, 10).await;
            index
                .record(vec![reference("b", 4, 30)], now(), WorkOrigin::Live)
                .await
                .unwrap();
            assert_eq!(
                index.admit_budget(hash(4), 30, now()).await.unwrap().0,
                BudgetAdmission::Waiting
            );
            index.store().flush().await.unwrap();
        }
        let index = Index::new(Arc::new(LmdbIndex::open(dir.path()).unwrap()), policy());
        ready(&index).await;
        assert_eq!(
            index.admit_budget(hash(4), 30, now()).await.unwrap(),
            (BudgetAdmission::Waiting, vec![])
        );
        index
            .set_ownership(hash(2), Ownership::NotOwned, None, now())
            .await
            .unwrap();
        assert_eq!(
            index.admit_budget(hash(4), 30, now()).await.unwrap().0,
            BudgetAdmission::Admitted
        );
    }

    #[tokio::test]
    async fn concurrent_admissions_cannot_spend_the_same_capacity() {
        let index = Index::new(Arc::new(MemoryIndex::new()), policy());
        ready(&index).await;
        index
            .record(
                vec![reference("a", 1, 70), reference("b", 2, 70)],
                now(),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            index.admit_budget(hash(1), 70, now()),
            index.admit_budget(hash(2), 70, now())
        );
        assert_eq!(
            [a.unwrap().0, b.unwrap().0]
                .iter()
                .filter(|s| **s == BudgetAdmission::Admitted)
                .count(),
            1
        );
        index
            .read(|view| {
                assert_eq!(Usage::of(&view.budget_snapshot()?).physical, 70);
                Ok(())
            })
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn pending_cursor_does_not_starve_later_hashes_and_expired_proof_cannot_admit() {
        let index = Index::new(Arc::new(MemoryIndex::default()), policy());
        ready(&index).await;
        let references: Vec<_> = (1..=20).map(|n| reference("a", n, 1)).collect();
        index
            .record(references, now(), WorkOrigin::Live)
            .await
            .unwrap();
        let mut seen = BTreeSet::new();
        for _ in 0..3 {
            let page = index.pending_budget_hashes(now(), 256).await.unwrap();
            assert!(page.len() <= 8);
            seen.extend(page);
        }
        assert_eq!(seen.len(), 20);
        index
            .invalidate_budget_run(EventId::from_byte_array([1; 32]))
            .await
            .unwrap();
        assert!(index
            .budget_candidates(hash(1), now())
            .await
            .unwrap()
            .is_empty());
        assert!(index
            .budget_candidates(hash(2), Timestamp::from(10000))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            index.admit_budget(hash(1), 1, now()).await.unwrap().0,
            BudgetAdmission::Waiting
        );
    }
    #[tokio::test]
    async fn migration_preserves_owned_legacy_reasons_and_initializes_pending_admission() {
        let store = Arc::new(MemoryIndex::default());
        let legacy = Index::new(store.clone(), IndexPolicy::default());
        let mut old = reference("a", 1, 20);
        old.budget = None;
        old.rule_id = "conversation".into();
        old.class = "other".into();
        legacy
            .record(vec![old.clone()], now(), WorkOrigin::Live)
            .await
            .unwrap();
        legacy
            .set_ownership(hash(1), Ownership::Owned { since: now() }, Some(20), now())
            .await
            .unwrap();
        old.sha256 = hash(2);
        old.event_id = EventId::from_byte_array([2; 32]);
        legacy
            .record(vec![old], now(), WorkOrigin::Live)
            .await
            .unwrap();
        let index = Index::new(store, policy());
        ready(&index).await;
        assert_eq!(
            index.refs(hash(1)).await.unwrap()[0]
                .budget
                .as_ref()
                .unwrap()
                .admitted
                .len(),
            1
        );
        assert!(index.refs(hash(2)).await.unwrap()[0]
            .budget
            .as_ref()
            .unwrap()
            .admitted
            .is_empty());
        assert_eq!(
            index.budget_candidates(hash(2), now()).await.unwrap().len(),
            1
        );
        assert_eq!(
            index
                .read(|v| Ok(Usage::of(&v.budget_snapshot()?).physical))
                .await
                .unwrap(),
            20
        );
    }
}
