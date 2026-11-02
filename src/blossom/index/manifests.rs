//! Manifest references are inserted only while the authoritative parent still
//! exists with exactly the lifecycle/provenance used for the fetch.
use super::*;
use crate::blossom::{manifest, ReferenceBudget};
use nostr_sdk::prelude::Url;
const CURSOR: &str = "ci_manifest_cursor";

impl View<'_> {
    fn manifest_page(
        &self,
        now: Timestamp,
        batch: usize,
        require_fresh_authorization: bool,
    ) -> anyhow::Result<(Option<Reference>, Vec<u8>)> {
        let start: Vec<u8> = self.meta(CURSOR)?.unwrap_or_default();
        let rows = self.range(Table::Refs, &start, None, batch.clamp(1, 256))?;
        let mut next = Vec::new();
        let mut selected = None;
        for (key, value) in &rows {
            next = codec::after_key(key);
            let reference: Reference = codec::decode(value).map_err(anyhow::Error::msg)?;
            if manifest::candidate(&reference)
                && (!require_fresh_authorization || manifest::eligible(&reference, now))
                && self.policy.plans.is_reason(&reference, now)
                && self
                    .blob(reference.sha256)?
                    .is_some_and(|b| b.ownership.is_owned())
            {
                selected = Some(reference);
                break;
            }
        }
        if selected.is_none() && rows.len() < batch.clamp(1, 256) {
            next.clear();
        }
        Ok((selected, next))
    }
}

impl Index {
    /// Peek at the next owned, incomplete manifest without advancing its
    /// cursor. The caller can refresh its event's authority before expansion;
    /// selecting and recording a page still require a current lease.
    pub async fn pending_manifest_event(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Option<EventId>> {
        self.read(move |view| Ok(view.manifest_page(now, batch, false)?.0.map(|r| r.event_id)))
            .await
    }

    pub(crate) async fn next_manifest(
        &self,
        now: Timestamp,
        batch: usize,
    ) -> anyhow::Result<Option<Reference>> {
        self.write(move |tx| {
            let (selected, next) = tx.view().manifest_page(now, batch, true)?;
            tx.put_meta(CURSOR, &next)?;
            Ok(selected)
        })
        .await
    }

    pub(crate) async fn record_manifest_page(
        &self,
        parent: Reference,
        files: Vec<(Sha256, Url)>,
        end: usize,
        complete: bool,
        now: Timestamp,
    ) -> anyhow::Result<Vec<IndexEffect>> {
        self.write(move |tx| {
            if tx
                .view()
                .reference(parent.sha256, &parent.event_id)?
                .as_ref()
                != Some(&parent)
                || !manifest::eligible(&parent, now)
                || !tx.policy.plans.is_reason(&parent, now)
            {
                return Ok(Vec::new());
            }
            let mut children = Vec::new();
            for (hash, url) in &files {
                if *hash == parent.sha256 {
                    continue;
                }
                let mut child = parent.clone();
                child.sha256 = *hash;
                child.sources = vec![url.clone()];
                child.mime = None;
                child.declared_size = None;
                child.manifest = None;
                child.outcome = Outcome::Pending;
                child.budget = Some(ReferenceBudget {
                    run: parent.budget.as_ref().and_then(|b| b.run.clone()),
                    authorized_until: parent.budget.as_ref().and_then(|b| b.authorized_until),
                    ..Default::default()
                });
                children.push(child);
            }
            tx.record(&children, now, WorkOrigin::Backfill)?;
            let mut new = parent.clone();
            let expansion = new.manifest.as_mut().expect("selected manifest");
            expansion.next = end;
            expansion.complete = complete;
            tx.write_reference(Some(&parent), &new)?;
            if !complete {
                tx.put_meta(CURSOR, &codec::ref_key(parent.sha256, &parent.event_id))?;
            }
            Ok(tx.take_effects())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blossom::{AuthorRole, CiRun, ReferenceState};
    use nostr_sdk::prelude::Keys;

    async fn exercise(store: Arc<dyn BlobIndex>) {
        let index = Index::new(store, IndexPolicy::default());
        let now = Timestamp::from(1000);
        let keys = Keys::generate();
        let id = EventId::from_byte_array([1; 32]);
        let hash = Sha256([2; 32]);
        let mut parent = super::super::tests::reference(
            hash,
            id,
            keys.public_key(),
            AuthorRole::Other,
            "ci-artifact",
            ReferenceState::Served,
            900,
        );
        parent.event_created_at = Some(Timestamp::from(800));
        parent.rule_id = "ngit-ci".into();
        parent.event_kind = 9841;
        parent.manifest = Some(manifest::Expansion {
            count: Some(2),
            next: 0,
            complete: false,
        });
        parent.budget = Some(ReferenceBudget {
            run: Some(CiRun {
                id: "verified-run".into(),
                created_at: Timestamp::from(800),
                coordinator: keys.public_key(),
                allocation: None,
                authorization: id,
            }),
            authorized_until: Some(Timestamp::from(2000)),
            admitted: [parent.repositories[0].address()].into(),
            bytes: 10,
        });
        index
            .record(vec![parent.clone()], now, WorkOrigin::Live)
            .await
            .unwrap();
        assert!(
            index.next_manifest(now, 100).await.unwrap().is_none(),
            "unowned parents are not fetched"
        );
        index
            .set_ownership(hash, Ownership::Owned { since: now }, Some(10), now)
            .await
            .unwrap();
        // Discovery must find an expired lease without advancing the cursor,
        // but neither selection nor child insertion may use that lease.
        let run = parent.budget.as_ref().unwrap().run.clone().unwrap();
        index
            .set_budget_run(id, run.clone(), Timestamp::from(900))
            .await
            .unwrap();
        let expired = index.refs(hash).await.unwrap().remove(0);
        for _ in 0..2 {
            assert_eq!(
                index.pending_manifest_event(now, 100).await.unwrap(),
                Some(id)
            );
        }
        let rejected_child = Sha256([9; 32]);
        index
            .record_manifest_page(
                expired,
                vec![(
                    rejected_child,
                    format!("https://files.example/{rejected_child}")
                        .parse()
                        .unwrap(),
                )],
                1,
                false,
                now,
            )
            .await
            .unwrap();
        assert!(index.refs(rejected_child).await.unwrap().is_empty());
        assert!(index.next_manifest(now, 100).await.unwrap().is_none());
        index.set_budget_run(id, run, now).await.unwrap();
        assert_eq!(
            index.pending_manifest_event(now, 100).await.unwrap(),
            Some(id)
        );
        let parent = index.next_manifest(now, 100).await.unwrap().unwrap();
        let child = Sha256([3; 32]);
        let url: Url = format!("https://files.example/{child}").parse().unwrap();
        index
            .record_manifest_page(parent.clone(), vec![(child, url.clone())], 1, false, now)
            .await
            .unwrap();
        let refs = index.refs(child).await.unwrap();
        assert_eq!(refs[0].event_created_at, parent.event_created_at);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].event_id, id);
        assert_eq!(refs[0].accepted_at, parent.accepted_at);
        assert_eq!(
            refs[0].budget.as_ref().unwrap().run,
            parent.budget.as_ref().unwrap().run
        );
        assert!(refs[0].budget.as_ref().unwrap().admitted.is_empty());
        assert_eq!(refs[0].sources, [url]);
        assert!(refs[0].manifest.is_none(), "no recursive expansion");
        let progressed = index.next_manifest(now, 100).await.unwrap().unwrap();
        assert_eq!(progressed.manifest.as_ref().unwrap().next, 1);
        // A stale page must not reset progress or create another child.
        let stale = Sha256([4; 32]);
        let url: Url = format!("https://files.example/{stale}").parse().unwrap();
        index
            .record_manifest_page(parent, vec![(stale, url.clone())], 1, false, now)
            .await
            .unwrap();
        assert!(index.refs(stale).await.unwrap().is_empty());
        index.hold(id, now, now).await.unwrap();
        index
            .record_manifest_page(progressed.clone(), vec![(stale, url.clone())], 2, true, now)
            .await
            .unwrap();
        assert!(
            index.refs(stale).await.unwrap().is_empty(),
            "hold racing fetch wins"
        );
        assert!(matches!(
            index.refs(child).await.unwrap()[0].state,
            ReferenceState::Held { .. }
        ));
        // Restoration replays bounded pages so child lifecycles are restored too.
        index
            .record(vec![progressed.clone()], now, WorkOrigin::Live)
            .await
            .unwrap();
        let mut restored = None;
        for _ in 0..3 {
            if let Some(parent) = index.next_manifest(now, 100).await.unwrap() {
                restored = Some(parent);
                break;
            }
        }
        let restored = restored.expect("cursor wraps to restored parent");
        assert_eq!(restored.manifest.as_ref().unwrap().next, 0);
        index
            .record_manifest_page(
                restored,
                vec![(
                    child,
                    format!("https://files.example/{child}").parse().unwrap(),
                )],
                1,
                false,
                now,
            )
            .await
            .unwrap();
        assert_eq!(
            index.refs(child).await.unwrap()[0].state,
            ReferenceState::Served
        );
        let pending = index.next_manifest(now, 100).await.unwrap().unwrap();
        index.end(id, now).await.unwrap();
        index
            .record_manifest_page(pending, vec![(stale, url)], 2, true, now)
            .await
            .unwrap();
        assert!(index.refs(child).await.unwrap().is_empty());
        assert!(
            index.refs(stale).await.unwrap().is_empty(),
            "deletion racing fetch cannot resurrect children"
        );
    }

    #[tokio::test]
    async fn manifest_lifecycle_memory() {
        exercise(Arc::new(memory::MemoryIndex::new())).await;
    }

    #[tokio::test]
    async fn manifest_lifecycle_lmdb() {
        let dir = tempfile::tempdir().unwrap();
        exercise(Arc::new(lmdb::LmdbIndex::open_lmdb(dir.path()).unwrap())).await;
    }
}
