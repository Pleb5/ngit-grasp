//! Bounded, local CI provenance resolution. Missing evidence defers retention;
//! it never changes whether the relay serves the event.
use super::*;
use crate::blossom::types::CiRun;
use std::collections::BTreeMap;

const CACHE_SECONDS: u64 = 60;
const CACHE_LIMIT: usize = 4096;
const EVIDENCE_LIMIT: usize = 64;

#[derive(Default)]
pub(super) struct Cache(
    BTreeMap<EventId, (Timestamp, Option<CiRun>)>,
    BTreeMap<EventId, (Timestamp, Event, CiRun, String)>,
);
impl Cache {
    pub fn clear(&mut self) {
        self.0.clear();
        self.1.clear();
    }
    fn get(&self, id: EventId, now: Timestamp) -> Option<Option<CiRun>> {
        self.0
            .get(&id)
            .filter(|(until, _)| *until > now)
            .map(|(_, run)| run.clone())
    }
    fn insert(&mut self, id: EventId, now: Timestamp, run: Option<CiRun>) {
        self.0.retain(|_, (until, _)| *until > now);
        if self.0.len() >= CACHE_LIMIT {
            self.0.pop_first();
        }
        self.0.insert(
            id,
            (
                Timestamp::from(now.as_secs().saturating_add(CACHE_SECONDS)),
                run,
            ),
        );
    }
}

fn tags<'a>(event: &'a Event, name: &'a str) -> impl Iterator<Item = &'a [String]> {
    event
        .tags
        .iter()
        .map(Tag::as_slice)
        .filter(move |t| t.first().is_some_and(|v| v == name))
}
fn one<'a>(event: &'a Event, name: &'a str) -> Option<&'a [String]> {
    let mut matches = tags(event, name);
    let first = matches.next()?;
    (matches.next().is_none() && first.len() >= 2).then_some(first)
}
fn marked<'a>(event: &'a Event, marker: &str) -> Option<&'a [String]> {
    let mut matches = tags(event, "q").filter(|t| t.get(4).is_some_and(|v| v == marker));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}
fn run_pointer(event: &Event) -> Option<(PublicKey, String)> {
    let mut matches = tags(event, "q").filter_map(|t| {
        let mut p = t.get(1)?.splitn(3, ':');
        if p.next()? != "39842" {
            return None;
        }
        let coordinator = PublicKey::from_hex(p.next()?).ok()?;
        let run = p.next()?.to_owned();
        (!run.is_empty() && run.len() <= 128).then_some((coordinator, run))
    });
    let result = matches.next()?;
    matches.next().is_none().then_some(result)
}
fn same_binding(left: &Event, right: &Event, job: bool) -> bool {
    ["c", "w", "o"]
        .into_iter()
        .chain(job.then_some("job"))
        .all(|name| one(left, name).is_some_and(|value| Some(value) == one(right, name)))
        && {
            let addresses = |event: &Event| {
                tags(event, "a")
                    .filter_map(|t| t.get(1).cloned())
                    .collect::<BTreeSet<_>>()
            };
            let a = addresses(left);
            !a.is_empty() && a == addresses(right)
        }
}
fn valid(event: &Event, now: Timestamp) -> bool {
    event.created_at <= now && event.verify().is_ok() && !event.is_expired_at(now)
}

impl RelayBlobRetention {
    pub(super) async fn authorize_ci(
        &self,
        event: &Event,
        ctx: &EventContext,
    ) -> anyhow::Result<()> {
        if self.config.blossom_budget_file.is_none() || !matches!(event.kind.as_u16(), 9841 | 39846)
        {
            return Ok(());
        }
        let now = Timestamp::now();
        let cached = self.ci_cache.lock().unwrap().get(event.id, now);
        let run = match cached {
            Some(run) => run,
            None => {
                let run = self.resolve_ci(event, ctx, now).await?;
                self.ci_cache
                    .lock()
                    .unwrap()
                    .insert(event.id, now, run.clone());
                run
            }
        };
        if let Some(run) = run {
            self.retention
                .index()
                .set_budget_run(event.id, run, now)
                .await?;
        } else {
            self.retention
                .index()
                .invalidate_budget_run(event.id)
                .await?;
        }
        Ok(())
    }

    async fn resolve_ci(
        &self,
        event: &Event,
        ctx: &EventContext,
        now: Timestamp,
    ) -> anyhow::Result<Option<CiRun>> {
        // One canonical billing scope per run. Alias announcements must resolve
        // to this scope in context(); multiple opted-in scopes are ambiguous.
        if ctx.repositories.len() != 1 || !valid(event, now) {
            return Ok(None);
        }
        let scope = &ctx.repositories[0];
        let Some((coordinator, run)) = run_pointer(event) else {
            return Ok(None);
        };
        if let Some(id) = marked(event, "job-allocation")
            .filter(|q| q.get(3) == Some(&coordinator.to_hex()))
            .and_then(|q| EventId::from_hex(&q[1]).ok())
        {
            let cache = self.ci_cache.lock().unwrap();
            if let Some((until, delegation, verified, repository)) = cache.1.get(&id) {
                if *until > now
                    && *repository == scope.address()
                    && verified.coordinator == coordinator
                    && verified.id == run
                    && same_binding(event, delegation, true)
                    && tags(delegation, "p").any(|t| {
                        t.get(3).is_some_and(|v| v == "job-provider")
                            && t.get(1) == Some(&event.pubkey.to_hex())
                    })
                    && (event.kind != Kind::from(39846)
                        || event.tags.identifier() == Some(id.to_hex()))
                {
                    return Ok(Some(verified.clone()));
                }
            }
        }
        let Some(job) = one(event, "job").and_then(|t| t.get(1)) else {
            return Ok(None);
        };
        let mut proofs = Vec::new();
        let finals = self
            .database
            .query(
                Filter::new()
                    .kind(Kind::from(9842))
                    .author(coordinator)
                    .custom_tag(SingleLetterTag::LOWERCASE_R, run.clone())
                    .limit(EVIDENCE_LIMIT + 1),
            )
            .await?;
        if finals.len() > EVIDENCE_LIMIT {
            return Ok(None);
        }
        for proof in finals {
            if valid(&proof, now)
                && same_binding(event, &proof, false)
                && tags(&proof, "q").any(|t| {
                    t.get(1) == Some(&event.id.to_hex())
                        && t.get(3) == Some(&event.pubkey.to_hex())
                        && t.get(4) == Some(job)
                })
                && event.kind == Kind::from(9841)
            {
                proofs.push((proof, None));
            }
        }
        // Live progress uses the coordinator's allocation plus its frozen
        // workflow authorization. It is deliberately unavailable after expiry.
        if let Some(quote) = marked(event, "job-allocation") {
            if quote.get(3) == Some(&coordinator.to_hex()) {
                if let Ok(id) = EventId::from_hex(&quote[1]) {
                    if let Some(allocation) = self.database.event_by_id(&id).await? {
                        let providers: Vec<_> = tags(&allocation, "p")
                            .filter(|t| t.get(3).is_some_and(|v| v == "job-provider"))
                            .collect();
                        if valid(&allocation, now)
                            && allocation.kind == Kind::from(9845)
                            && allocation.pubkey == coordinator
                            && same_binding(event, &allocation, true)
                            && run_pointer(&allocation) == Some((coordinator, run.clone()))
                            && providers.len() == 1
                            && providers[0].get(1) == Some(&event.pubkey.to_hex())
                            && (event.kind != Kind::from(39846)
                                || event.tags.identifier() == Some(id.to_hex()))
                        {
                            if marked(&allocation, "manual-trigger").is_some() {
                                proofs.push((allocation, Some(id)));
                            } else {
                                let progress = self
                                    .database
                                    .query(
                                        Filter::new()
                                            .kind(Kind::from(39842))
                                            .author(coordinator)
                                            .identifier(run.clone())
                                            .limit(1),
                                    )
                                    .await?;
                                if let Some(proof) = progress
                                    .first()
                                    .filter(|p| valid(p, now) && same_binding(event, p, false))
                                {
                                    proofs.push((proof.clone(), Some(id)));
                                }
                            }
                        }
                    }
                }
            }
        }
        let data = crate::git::authorization::fetch_repository_data_with_purgatory(
            &self.database,
            &self.purgatory,
            &scope.identifier,
        )
        .await?;
        let announcements: Vec<_> = data
            .announcements
            .into_iter()
            .filter(|a| valid(&a.event, now))
            .collect();
        let membership = crate::git::authorization::compute_membership(
            &announcements,
            &scope.owner.to_hex(),
            &scope.identifier,
        );
        for (proof, allocation) in proofs {
            let manual = marked(&proof, "manual-trigger");
            let standing = marked(&proof, "service-request");
            let (quote, kind) = match (manual, standing) {
                (Some(q), None) => (q, 9840),
                (None, Some(q)) => (q, 9843),
                _ => continue,
            };
            let Ok(id) = EventId::from_hex(&quote[1]) else {
                continue;
            };
            let Some(grant) = self.database.event_by_id(&id).await? else {
                continue;
            };
            if !valid(&grant, now)
                || grant.kind != Kind::from(kind)
                || !grant.content.is_empty()
                || quote.get(3) != Some(&grant.pubkey.to_hex())
                || !membership
                    .state_maintainers
                    .contains(&grant.pubkey.to_hex())
                || one(&grant, "p").and_then(|t| t.get(1)) != Some(&coordinator.to_hex())
                || !tags(&grant, "a").any(|t| t.get(1) == Some(&scope.address()))
            {
                continue;
            }
            if kind == 9840
                && (["c", "w"]
                    .iter()
                    .any(|name| one(&grant, name) != one(event, name))
                    || one(event, "o").and_then(|t| t.get(1)).map(String::as_str) != Some("manual"))
            {
                continue;
            }
            if grant.created_at > proof.created_at {
                continue;
            }
            // Stops close grants for new admission. Existing retained history
            // remains governed by its TTL; an I/O failure is never revocation.
            if kind == 9843 {
                if tags(&grant, "a").count() != 1 {
                    continue;
                }
                let stops = self
                    .database
                    .query(
                        Filter::new()
                            .kind(Kind::from(9844))
                            .custom_tag(SingleLetterTag::LOWERCASE_A, scope.address())
                            .pubkey(coordinator)
                            .since(grant.created_at)
                            .limit(EVIDENCE_LIMIT + 1),
                    )
                    .await?;
                if stops.len() > EVIDENCE_LIMIT {
                    continue;
                }
                if stops.iter().any(|stop| {
                    valid(stop, now)
                        && stop.content.is_empty()
                        && one(stop, "a").and_then(|t| t.get(1)) == Some(&scope.address())
                        && one(stop, "p").and_then(|t| t.get(1)) == Some(&coordinator.to_hex())
                        && (stop.pubkey == grant.pubkey
                            || membership.state_maintainers.contains(&stop.pubkey.to_hex()))
                        && (stop.created_at > grant.created_at
                            || (stop.created_at == grant.created_at && stop.id < grant.id))
                }) {
                    continue;
                }
            }
            // Persist the coordinator's run age once. Later progress, final
            // results and backfill cannot make retained run data younger.
            let created_at = one(&proof, "queued_at")
                .and_then(|t| t[1].parse::<u64>().ok())
                .map(Timestamp::from)
                .filter(|time| *time >= grant.created_at && *time <= proof.created_at)
                .unwrap_or(proof.created_at);
            let verified = CiRun {
                id: run,
                created_at,
                coordinator,
                allocation,
                authorization: grant.id,
            };
            if let Some(id) = allocation {
                if let Some(delegation) = self.database.event_by_id(&id).await? {
                    let mut cache = self.ci_cache.lock().unwrap();
                    cache.1.retain(|_, (until, _, _, _)| *until > now);
                    if cache.1.len() >= CACHE_LIMIT {
                        cache.1.pop_first();
                    }
                    cache.1.insert(
                        id,
                        (
                            Timestamp::from(now.as_secs().saturating_add(CACHE_SECONDS)),
                            delegation,
                            verified.clone(),
                            scope.address(),
                        ),
                    );
                }
            }
            return Ok(Some(verified));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn signed(keys: &Keys, kind: u16, time: u64, tags: Vec<Tag>) -> Event {
        EventBuilder::new(Kind::from(kind), "")
            .tags(tags)
            .custom_created_at(Timestamp::from(time))
            .finalize(keys)
            .unwrap()
    }
    fn common(address: &str) -> Vec<Tag> {
        vec![
            Tag::custom("a", [address]),
            Tag::custom("c", ["commit"]),
            Tag::custom("w", [".ngit/workflow.yaml", "hash"]),
            Tag::custom("o", ["push"]),
        ]
    }
    #[tokio::test]
    async fn completed_results_use_durable_coordinator_attestation_and_current_maintainer_grant() {
        let owner = Keys::generate();
        let coordinator = Keys::generate();
        let provider = Keys::generate();
        let stranger = Keys::generate();
        let adapter = super::super::tests::fixture(owner.public_key(), true).await;
        adapter
            .database
            .save_event(&super::super::tests::announcement(
                &owner,
                &adapter.config.service_address(),
                &[],
            ))
            .await
            .unwrap();
        let address = format!("30617:{}:repo", owner.public_key());
        let mut job_tags = common(&address);
        job_tags.extend([
            Tag::custom("job", ["build"]),
            Tag::custom("q", [format!("39842:{}:run", coordinator.public_key())]),
        ]);
        let job = signed(&provider, 9841, 120, job_tags);
        let ctx = adapter.context(&job).await.unwrap();
        let now = Timestamp::now();
        assert!(adapter.resolve_ci(&job, &ctx, now).await.unwrap().is_none());
        let grant_tags = vec![
            Tag::custom("a", [&address]),
            Tag::public_key(coordinator.public_key()),
        ];
        let unauthorized = signed(&stranger, 9843, 100, grant_tags.clone());
        let grant = signed(&owner, 9843, 100, grant_tags);
        for grant in [&unauthorized, &grant] {
            adapter.database.save_event(grant).await.unwrap();
            let mut final_tags = common(&address);
            final_tags.extend([
                Tag::custom("r", ["run"]),
                Tag::custom("queued_at", ["110"]),
                Tag::custom(
                    "q",
                    [
                        grant.id.to_hex(),
                        String::new(),
                        grant.pubkey.to_hex(),
                        "service-request".into(),
                    ],
                ),
                Tag::custom(
                    "q",
                    [
                        job.id.to_hex(),
                        String::new(),
                        provider.public_key().to_hex(),
                        "build".into(),
                        "success".into(),
                    ],
                ),
            ]);
            let result = signed(&coordinator, 9842, 130, final_tags);
            adapter.database.save_event(&result).await.unwrap();
            let resolved = adapter.resolve_ci(&job, &ctx, now).await.unwrap();
            if grant.pubkey == owner.public_key() {
                let run = resolved.unwrap();
                assert_eq!(run.authorization, grant.id);
                assert_eq!(run.created_at, Timestamp::from(110));
                assert_eq!(run.allocation, None); // Expired allocation is unnecessary.
            } else {
                assert!(resolved.is_none());
            }
        }
        // A different provider cannot reuse the coordinator's quote.
        let forged = signed(&stranger, 9841, 120, job.tags.iter().cloned().collect());
        assert!(adapter
            .resolve_ci(&forged, &ctx, now)
            .await
            .unwrap()
            .is_none());
        // An unrelated author cannot close this grant.
        let stop_tags = vec![
            Tag::custom("a", [&address]),
            Tag::public_key(coordinator.public_key()),
        ];
        let unrelated_stop = signed(&stranger, 9844, 140, stop_tags.clone());
        adapter.database.save_event(&unrelated_stop).await.unwrap();
        assert!(adapter.resolve_ci(&job, &ctx, now).await.unwrap().is_some());
        let stop = signed(&owner, 9844, 150, stop_tags);
        adapter.database.save_event(&stop).await.unwrap();
        assert!(adapter.resolve_ci(&job, &ctx, now).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn live_manual_delegation_cache_rechecks_provider_and_binding() {
        let owner = Keys::generate();
        let coordinator = Keys::generate();
        let provider = Keys::generate();
        let stranger = Keys::generate();
        let adapter = super::super::tests::fixture(owner.public_key(), true).await;
        adapter
            .database
            .save_event(&super::super::tests::announcement(
                &owner,
                &adapter.config.service_address(),
                &[],
            ))
            .await
            .unwrap();
        let now = Timestamp::now();
        let address = format!("30617:{}:repo", owner.public_key());
        let mut bindings = common(&address);
        bindings.retain(|t| t.as_slice()[0] != "o");
        bindings.push(Tag::custom("o", ["manual"]));
        let mut grant_tags = bindings.clone();
        grant_tags.push(Tag::public_key(coordinator.public_key()));
        let grant = signed(&owner, 9840, now.as_secs() - 20, grant_tags);
        adapter.database.save_event(&grant).await.unwrap();
        let mut allocation_tags = bindings.clone();
        allocation_tags.extend([
            Tag::custom("q", [format!("39842:{}:run", coordinator.public_key())]),
            Tag::custom(
                "q",
                [
                    grant.id.to_hex(),
                    String::new(),
                    owner.public_key().to_hex(),
                    "manual-trigger".into(),
                ],
            ),
            Tag::custom(
                "p",
                [
                    provider.public_key().to_hex(),
                    String::new(),
                    "job-provider".into(),
                ],
            ),
            Tag::custom("job", ["build"]),
            Tag::custom("expiration", [(now.as_secs() + 10).to_string()]),
        ]);
        let allocation = signed(&coordinator, 9845, now.as_secs() - 10, allocation_tags);
        adapter.database.save_event(&allocation).await.unwrap();
        let mut result_tags = bindings;
        result_tags.extend([
            Tag::custom("q", [format!("39842:{}:run", coordinator.public_key())]),
            Tag::custom(
                "q",
                [
                    allocation.id.to_hex(),
                    String::new(),
                    coordinator.public_key().to_hex(),
                    "job-allocation".into(),
                ],
            ),
            Tag::custom("job", ["build"]),
            Tag::identifier(allocation.id.to_hex()),
        ]);
        let event = signed(&provider, 39846, now.as_secs(), result_tags.clone());
        let ctx = adapter.context(&event).await.unwrap();
        assert!(adapter
            .resolve_ci(&event, &ctx, now)
            .await
            .unwrap()
            .is_some());
        // Only the complete proven delegation is cached, not arbitrary author
        // claims that happen to name this allocation or run.
        adapter
            .database
            .delete(Filter::new().id(grant.id))
            .await
            .unwrap();
        assert!(adapter
            .resolve_ci(&event, &ctx, now)
            .await
            .unwrap()
            .is_some());
        let impersonator = signed(&stranger, 39846, now.as_secs(), result_tags.clone());
        assert!(adapter
            .resolve_ci(&impersonator, &ctx, now)
            .await
            .unwrap()
            .is_none());
        result_tags.retain(|t| t.as_slice()[0] != "job");
        result_tags.push(Tag::custom("job", ["other"]));
        let wrong_job = signed(&provider, 39846, now.as_secs(), result_tags);
        assert!(adapter
            .resolve_ci(&wrong_job, &ctx, now)
            .await
            .unwrap()
            .is_none());
        assert!(adapter
            .resolve_ci(&event, &ctx, Timestamp::from(now.as_secs() + 61))
            .await
            .unwrap()
            .is_none());
        adapter.ci_cache.lock().unwrap().clear();
        assert!(adapter
            .resolve_ci(&event, &ctx, now)
            .await
            .unwrap()
            .is_none());
    }

    async fn refresh_expired_candidate_authority(manifest: bool) {
        use crate::blossom::{
            index::{budget::BudgetAdmission, memory::MemoryIndex},
            policy::{
                budget::{BudgetPolicy, Shares},
                SinglePlanResolver,
            },
            server::{fake::FakeBlossomServer, ServerCapabilities},
            BlossomRetention, Sha256,
        };
        use std::sync::Arc;

        let owner = Keys::generate();
        let coordinator = Keys::generate();
        let provider = Keys::generate();
        let mut adapter = super::super::tests::fixture(owner.public_key(), true).await;
        adapter.config.blossom_budget_file = Some("test-policy".into());
        let mut config = adapter.config.blossom_config();
        config.budget_policy = Some(BudgetPolicy {
            total_bytes: 100,
            member_bytes: 0,
            non_member_bytes: 0,
            log_bytes: if manifest { 0 } else { 100 },
            artifact_bytes: if manifest { 100 } else { 0 },
            default_share: Shares {
                logs: if manifest { 0 } else { 100 },
                artifacts: if manifest { 100 } else { 0 },
            },
            repositories: Default::default(),
        });
        adapter.retention = BlossomRetention::open(
            config,
            Arc::new(FakeBlossomServer::new(
                Keys::generate(),
                ServerCapabilities::ALL,
            )),
            Arc::new(MemoryIndex::default()),
            Arc::new(SinglePlanResolver),
        )
        .await
        .unwrap();
        adapter.retention.set_immediate_attempts(false);
        let index = adapter.retention.index();
        let now = Timestamp::now();
        index.rebuild_budget_step(now, 100).await.unwrap();
        assert!(!index.rebuild_budget_step(now, 100).await.unwrap());
        adapter
            .database
            .save_event(&super::super::tests::announcement(
                &owner,
                &adapter.config.service_address(),
                &[],
            ))
            .await
            .unwrap();
        let address = format!("30617:{}:repo", owner.public_key());
        let hash = Sha256::digest(b"job log");
        let mut tags = common(&address);
        tags.extend([
            Tag::custom("job", ["build"]),
            Tag::custom("q", [format!("39842:{}:run", coordinator.public_key())]),
            Tag::custom(
                if manifest { "artifacts" } else { "logs" },
                [format!("https://cdn.example/{hash}")],
            ),
        ]);
        let job = signed(&provider, 9841, now.as_secs() - 10, tags);
        let grant = signed(
            &owner,
            9843,
            now.as_secs() - 30,
            vec![
                Tag::custom("a", [&address]),
                Tag::public_key(coordinator.public_key()),
            ],
        );
        let mut tags = common(&address);
        tags.extend([
            Tag::custom("r", ["run"]),
            Tag::custom("queued_at", [(now.as_secs() - 20).to_string()]),
            Tag::custom(
                "q",
                [
                    grant.id.to_hex(),
                    String::new(),
                    owner.public_key().to_hex(),
                    "service-request".into(),
                ],
            ),
            Tag::custom(
                "q",
                [
                    job.id.to_hex(),
                    String::new(),
                    provider.public_key().to_hex(),
                    "build".into(),
                    "success".into(),
                ],
            ),
        ]);
        let finished = signed(&coordinator, 9842, now.as_secs() - 5, tags);
        for event in [&grant, &job, &finished] {
            adapter.database.save_event(event).await.unwrap();
        }
        adapter.refresh(job.id).await.unwrap();
        if manifest {
            assert_eq!(
                index.admit_budget(hash, 7, now).await.unwrap().0,
                BudgetAdmission::Admitted
            );
            index
                .set_ownership(
                    hash,
                    crate::blossom::Ownership::Owned { since: now },
                    Some(7),
                    now,
                )
                .await
                .unwrap();
        }
        let reference = index.refs(hash).await.unwrap().remove(0);
        // Expire the admission lease without sleeping or changing event ages.
        index
            .set_budget_run(
                job.id,
                reference.budget.unwrap().run.unwrap(),
                Timestamp::from(now.as_secs() - 61),
            )
            .await
            .unwrap();
        assert!(index.budget_candidates(hash, now).await.unwrap().is_empty());
        if manifest {
            assert!(index
                .pending_budget_events(now, 100)
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                index.pending_manifest_event(now, 100).await.unwrap(),
                Some(job.id)
            );
        }
        adapter.refresh_retention_candidates().await.unwrap();
        if manifest {
            assert!(index
                .next_manifest(Timestamp::now(), 100)
                .await
                .unwrap()
                .is_some());
            return;
        }
        assert_eq!(
            index
                .budget_candidates(hash, Timestamp::now())
                .await
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            index
                .admit_budget(hash, 7, Timestamp::now())
                .await
                .unwrap()
                .0,
            BudgetAdmission::Admitted
        );
    }

    #[tokio::test]
    async fn admission_page_refreshes_expired_ci_authority_before_tick() {
        refresh_expired_candidate_authority(false).await;
    }

    #[tokio::test]
    async fn owned_manifest_refreshes_expired_ci_authority_before_tick() {
        refresh_expired_candidate_authority(true).await;
    }

    #[test]
    fn cache_is_bounded_expires_and_can_be_invalidated() {
        let mut cache = Cache::default();
        for n in 0..5000_u64 {
            let id = EventId::from_byte_array(crate::blossom::Sha256::digest(&n.to_be_bytes()).0);
            cache.insert(id, Timestamp::from(100), None);
        }
        assert_eq!(cache.0.len(), CACHE_LIMIT);
        let id = *cache.0.keys().next().unwrap();
        assert_eq!(cache.get(id, Timestamp::from(159)), Some(None));
        assert_eq!(cache.get(id, Timestamp::from(160)), None);
        cache.clear();
        assert!(cache.0.is_empty());
    }
}
