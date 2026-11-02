//! Bounded durable scheduling hints. The full-index cursors remain the recovery
//! path for overflow, deferred admissions, and indexes created before these hints.
use super::*;

pub(super) const BUDGET: &str = "recent_budget_references";
pub(super) const MANIFEST: &str = "recent_manifest_references";
const CAPACITY: usize = 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecentReference {
    pub hash: Sha256,
    pub event: EventId,
}

impl View<'_> {
    pub(super) fn recent(&self, queue: &str) -> anyhow::Result<Vec<RecentReference>> {
        Ok(self.meta(queue)?.unwrap_or_default())
    }
}

impl Tx<'_> {
    fn enqueue_recent(&mut self, queue: &str, reference: &Reference) -> anyhow::Result<()> {
        let item = RecentReference {
            hash: reference.sha256,
            event: reference.event_id,
        };
        let mut entries = self.view().recent(queue)?;
        if entries.contains(&item) {
            return Ok(());
        }
        if entries.len() >= CAPACITY {
            entries.remove(0);
        }
        entries.push(item);
        self.put_meta(queue, &entries)
    }

    pub(super) fn prioritize_reference(&mut self, reference: &Reference) -> anyhow::Result<()> {
        if self.policy.budget.is_some() {
            self.enqueue_recent(BUDGET, reference)?;
        }
        if reference.manifest.as_ref().is_some_and(|m| !m.complete) {
            self.enqueue_recent(MANIFEST, reference)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom::policy::budget::{BudgetPolicy, Shares};
    use crate::blossom::{manifest, AuthorRole, CiRun, ReferenceBudget};
    use nostr_sdk::prelude::Keys;

    fn policy() -> IndexPolicy {
        IndexPolicy {
            budget: Some(BudgetPolicy {
                total_bytes: 1_000_000,
                member_bytes: 0,
                non_member_bytes: 0,
                log_bytes: 0,
                artifact_bytes: 1_000_000,
                default_share: Shares {
                    logs: 0,
                    artifacts: 1_000_000,
                },
                repositories: Default::default(),
            }),
            ..Default::default()
        }
    }

    fn reference(prefix: u8, n: u32) -> Reference {
        let mut bytes = [prefix; 32];
        bytes[28..].copy_from_slice(&n.to_be_bytes());
        let author =
            Keys::parse("0000000000000000000000000000000000000000000000000000000000000001")
                .unwrap()
                .public_key();
        let mut r = super::super::tests::reference(
            Sha256(bytes),
            EventId::from_byte_array(bytes),
            author,
            AuthorRole::Other,
            "ci-artifact",
            ReferenceState::Served,
            900,
        );
        r.rule_id = "ngit-ci".into();
        r.budget = Some(ReferenceBudget {
            run: Some(CiRun {
                id: format!("run-{prefix}-{n}"),
                created_at: Timestamp::from(900),
                coordinator: author,
                allocation: None,
                authorization: r.event_id,
            }),
            authorized_until: Some(Timestamp::from(2000)),
            ..Default::default()
        });
        r
    }

    async fn exercise(store: Arc<dyn BlobIndex>) {
        let now = Timestamp::from(1000);
        let index = Index::new(store.clone(), policy());
        index.start_budget_rebuild().await.unwrap();
        for _ in 0..8 {
            if !index.rebuild_budget_step(now, 16).await.unwrap() {
                break;
            }
        }
        assert!(index.read(|view| view.budget_ready()).await.unwrap());
        // The full index remains large after historic transfers have finished.
        let mut history: Vec<_> = (0..2048).map(|n| reference(128, n)).collect();
        for r in &mut history {
            r.budget
                .as_mut()
                .unwrap()
                .admitted
                .insert(r.repositories[0].address());
        }
        index
            .record(history, now, WorkOrigin::Backfill)
            .await
            .unwrap();
        index
            .write(|tx| {
                tx.put_meta("budget_pending_cursor", &vec![128u8])?;
                tx.put_meta("ci_manifest_cursor", &vec![128u8])
            })
            .await
            .unwrap();
        let mut parent = reference(1, 0);
        parent.manifest = Some(manifest::Expansion {
            count: Some(1),
            next: 0,
            complete: false,
        });
        parent.budget.as_mut().unwrap().authorized_until = Some(Timestamp::from(999));
        index
            .record(vec![parent.clone()], now, WorkOrigin::Live)
            .await
            .unwrap();
        // Reconstruct the facade: the queues must not rely on process memory.
        drop(index);
        let index = Index::new(store, policy());
        for _ in 0..2 {
            assert_eq!(
                index.pending_budget_events(now, 16).await.unwrap(),
                vec![parent.event_id]
            );
        }
        assert!(index
            .budget_candidates(parent.sha256, now)
            .await
            .unwrap()
            .is_empty());
        index
            .set_budget_run(
                parent.event_id,
                parent.budget.as_ref().unwrap().run.clone().unwrap(),
                now,
            )
            .await
            .unwrap();
        assert_eq!(
            index.pending_budget_hashes(now, 16).await.unwrap(),
            vec![parent.sha256]
        );
        assert_eq!(
            index.admit_budget(parent.sha256, 1, now).await.unwrap().0,
            budget::BudgetAdmission::Admitted
        );
        assert!(index.next_manifest(now, 16).await.unwrap().is_none());
        index
            .set_ownership(parent.sha256, Ownership::Owned { since: now }, Some(1), now)
            .await
            .unwrap();
        assert_eq!(
            index.pending_manifest_event(now, 16).await.unwrap(),
            Some(parent.event_id)
        );
        let parent = index.next_manifest(now, 16).await.unwrap().unwrap();
        let child = Sha256([2; 32]);
        index
            .record_manifest_page(
                parent,
                vec![(
                    child,
                    format!("https://files.example/{child}").parse().unwrap(),
                )],
                1,
                true,
                now,
            )
            .await
            .unwrap();
        assert_eq!(
            index.pending_budget_hashes(now, 16).await.unwrap(),
            vec![child]
        );
        assert_eq!(
            index.admit_budget(child, 1, now).await.unwrap().0,
            budget::BudgetAdmission::Admitted
        );
        assert!(index.next_manifest(now, 16).await.unwrap().is_none());

        // Live arrivals cannot starve pending historical admissions.
        let old = reference(129, 0);
        index
            .record(vec![old.clone()], now, WorkOrigin::Backfill)
            .await
            .unwrap();
        index
            .write(|tx| tx.put_meta("budget_pending_cursor", &vec![129u8]))
            .await
            .unwrap();
        let fresh: Vec<_> = (0..12).map(|n| reference(3, n)).collect();
        index.record(fresh, now, WorkOrigin::Live).await.unwrap();
        let selected = index.pending_budget_hashes(now, 16).await.unwrap();
        assert!(selected.contains(&old.sha256));
        assert!(selected.iter().filter(|h| h.0[0] == 3).count() >= 4);
        assert!(selected.len() <= 8);

        // Ready historical manifests receive a turn under sustained live work.
        let mut parents = [reference(4, 0), reference(130, 0)];
        for (i, p) in parents.iter_mut().enumerate() {
            p.manifest = Some(manifest::Expansion {
                count: Some(1),
                next: 0,
                complete: false,
            });
            p.budget
                .as_mut()
                .unwrap()
                .admitted
                .insert(p.repositories[0].address());
            index
                .record(
                    vec![p.clone()],
                    now,
                    if i == 0 {
                        WorkOrigin::Live
                    } else {
                        WorkOrigin::Backfill
                    },
                )
                .await
                .unwrap();
            index
                .set_ownership(p.sha256, Ownership::Owned { since: now }, Some(1), now)
                .await
                .unwrap();
        }
        index
            .write(|tx| {
                tx.put_meta("ci_manifest_recent_turn", &0u8)?;
                tx.put_meta("ci_manifest_cursor", &vec![130u8])
            })
            .await
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                index.next_manifest(now, 16).await.unwrap().unwrap().sha256,
                parents[0].sha256
            );
        }
        assert_eq!(
            index.next_manifest(now, 16).await.unwrap().unwrap().sha256,
            parents[1].sha256
        );

        let mut another = reference(5, 0);
        another.manifest = Some(manifest::Expansion {
            count: Some(2),
            next: 0,
            complete: false,
        });
        another
            .budget
            .as_mut()
            .unwrap()
            .admitted
            .insert(another.repositories[0].address());
        index
            .record(vec![another.clone()], now, WorkOrigin::Live)
            .await
            .unwrap();
        index
            .set_ownership(
                another.sha256,
                Ownership::Owned { since: now },
                Some(1),
                now,
            )
            .await
            .unwrap();
        // Leaving the first manifest incomplete models a failed fetch/parse.
        assert_eq!(
            index.next_manifest(now, 16).await.unwrap().unwrap().sha256,
            parents[0].sha256
        );
        let selected = index.next_manifest(now, 16).await.unwrap().unwrap();
        assert_eq!(
            selected.sha256, another.sha256,
            "failed parents rotate behind peers"
        );
        let cursor = index.meta::<Vec<u8>>("ci_manifest_cursor").await.unwrap();
        index
            .record_manifest_page(selected, vec![], 1, false, now)
            .await
            .unwrap();
        assert_eq!(
            index.meta::<Vec<u8>>("ci_manifest_cursor").await.unwrap(),
            cursor,
            "a partial recent manifest cannot rewind historical progress"
        );
    }

    #[tokio::test]
    async fn recent_work_bypasses_history_memory() {
        exercise(Arc::new(memory::MemoryIndex::new())).await;
    }

    #[tokio::test]
    async fn recent_work_bypasses_history_lmdb() {
        let dir = tempfile::tempdir().unwrap();
        exercise(Arc::new(lmdb::LmdbIndex::open_lmdb(dir.path()).unwrap())).await;
    }

    #[tokio::test]
    async fn recent_queue_is_bounded_deduplicated_and_durable() {
        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp::from(1000);
        {
            let store = Arc::new(lmdb::LmdbIndex::open_lmdb(dir.path()).unwrap());
            let index = Index::new(store.clone(), policy());
            let rows: Vec<_> = (0..1100).map(|n| reference(1, n)).collect();
            index
                .record(rows.clone(), now, WorkOrigin::Live)
                .await
                .unwrap();
            index.record(rows, now, WorkOrigin::Live).await.unwrap();
            store.flush().await.unwrap();
        }
        let index = Index::new(
            Arc::new(lmdb::LmdbIndex::open_lmdb(dir.path()).unwrap()),
            policy(),
        );
        index
            .read(|view| {
                let queue = view.recent(BUDGET)?;
                assert_eq!(queue.len(), CAPACITY);
                assert_eq!(queue[0].hash, reference(1, 76).sha256);
                assert_eq!(queue.last().unwrap().hash, reference(1, 1099).sha256);
                // Overflow only drops hints, never authoritative references.
                assert!(view
                    .reference(reference(1, 0).sha256, &reference(1, 0).event_id)?
                    .is_some());
                Ok(())
            })
            .await
            .unwrap();
    }
}
