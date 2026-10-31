//! The index suite, run against every backend.

use std::sync::Arc;
use std::time::Duration;

use nostr_sdk::prelude::{EventId, Keys, PublicKey, Timestamp};

use super::invariants::check;
use super::*;
use crate::blossom::policy::{Plan, PlanBook};
use crate::blossom::types::{AuthorRole, RepoCoordinate};

const DAY: u64 = 86_400;

fn sha(byte: u8) -> Sha256 {
    Sha256([byte; 32])
}

fn event(byte: u8) -> EventId {
    EventId::from_byte_array([byte; 32])
}

pub fn reference(
    sha: Sha256,
    event: EventId,
    author: PublicKey,
    role: AuthorRole,
    class: &str,
    state: ReferenceState,
    accepted_at: u64,
) -> Reference {
    Reference {
        manifest: None,
        budget: None,
        sha256: sha,
        event_id: event,
        event_kind: 1,
        author,
        author_role: role,
        repositories: vec![RepoCoordinate {
            kind: 30617,
            owner: author,
            identifier: "repo".into(),
            hosted: true,
        }],
        sources: vec![],
        fallback_servers: vec![],
        mime: None,
        declared_size: Some(1),
        class: class.into(),
        plan: "default".into(),
        event_created_at: None,
        accepted_at: Timestamp::from(accepted_at),
        state,
        state_changed_at: Timestamp::from(accepted_at),
        outcome: Outcome::Pending,
        rule_id: "conversation".into(),
    }
}

fn served(sha: Sha256, event: EventId, author: PublicKey, role: AuthorRole, at: u64) -> Reference {
    reference(
        sha,
        event,
        author,
        role,
        "other",
        ReferenceState::Served,
        at,
    )
}

fn ts(secs: u64) -> Timestamp {
    Timestamp::from(secs)
}

async fn blob(index: &Index, sha: Sha256) -> BlobRecord {
    index.blob(sha).await.unwrap().expect("blob row")
}

async fn usage(index: &Index, pool: Pool) -> PoolUsage {
    index.pool_usage(pool).await.unwrap()
}

/// Every test of the suite against one backend.
pub async fn suite(open: impl Fn() -> Arc<dyn BlobIndex>) {
    scripted_operations(Index::new(open(), IndexPolicy::default())).await;
    plan_change_rebuilds_deadlines_in_batches(open()).await;
    usage_rebuild_matches_charges(Index::new(open(), IndexPolicy::default())).await;
    malformed_value_is_skipped_with_warning(Index::new(open(), IndexPolicy::default())).await;
    dequeue_serves_live_first(Index::new(open(), IndexPolicy::default())).await;
}

/// A fixed sequence covering every transition, with the invariants checked
/// after each step.
async fn scripted_operations(index: Index) {
    let alice = Keys::generate().public_key();
    let bob = Keys::generate().public_key();
    let carol = Keys::generate().public_key();
    let mut now = 1_000_000u64;
    macro_rules! step {
        ($op:expr) => {{
            let result = $op;
            check(&index, ts(now)).await;
            result
        }};
    }

    // 1. ∅ → Served queues a retain.
    let effects = step!(index
        .record(
            vec![served(sha(1), event(1), alice, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    assert_eq!(effects, vec![IndexEffect::Retain(sha(1))]);
    assert_eq!(blob(&index, sha(1)).await.work.unwrap().0, WorkKind::Retain);

    // 2. Replay never resets accepted_at.
    now += 10;
    let effects = step!(index
        .record(
            vec![served(sha(1), event(1), alice, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    assert!(effects.is_empty());
    assert_eq!(
        index.refs(sha(1)).await.unwrap()[0].accepted_at,
        ts(1_000_000)
    );

    // 3. ∅ → Provisional.
    let provisional = reference(
        sha(2),
        event(2),
        bob,
        AuthorRole::Other,
        "other",
        ReferenceState::Provisional,
        now,
    );
    step!(index
        .record(vec![provisional], ts(now), WorkOrigin::Live)
        .await
        .unwrap());

    // 4. Provisional → Served keeps accepted_at.
    now += 10;
    step!(index
        .record(
            vec![served(sha(2), event(2), bob, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    let promoted = index.refs(sha(2)).await.unwrap().remove(0);
    assert_eq!(promoted.state, ReferenceState::Served);
    assert_eq!(promoted.accepted_at, ts(now - 10));

    // 5. Owned charges the non-member pool and clears the retain.
    step!(index
        .set_ownership(
            sha(1),
            Ownership::Owned { since: ts(now) },
            Some(100),
            ts(now)
        )
        .await
        .unwrap());
    let owned = blob(&index, sha(1)).await;
    assert_eq!(owned.charged, Some((Pool::NonMember, 100)));
    assert!(owned.work.is_none());
    assert_eq!(owned.outcome, Outcome::Retained);
    assert_eq!(
        usage(&index, Pool::NonMember).await,
        PoolUsage {
            bytes: 100,
            blobs: 1
        }
    );

    // 6. A maintainer reason migrates the charge to the member pool.
    step!(index
        .record(
            vec![served(sha(1), event(3), carol, AuthorRole::Maintainer, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    assert_eq!(
        blob(&index, sha(1)).await.charged,
        Some((Pool::Member, 100))
    );
    assert_eq!(usage(&index, Pool::NonMember).await, PoolUsage::default());

    // 7. Holding the maintainer's event migrates it back.
    now += 10;
    step!(index.hold(event(3), ts(now), ts(now)).await.unwrap());
    assert_eq!(
        blob(&index, sha(1)).await.charged,
        Some((Pool::NonMember, 100))
    );

    // 8. Held → Held is a no-op.
    step!(index.hold(event(3), ts(now + 5), ts(now)).await.unwrap());
    let held = index
        .refs(sha(1))
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.event_id == event(3))
        .unwrap();
    assert_eq!(held.state, ReferenceState::Held { since: ts(now) });

    // 9. Holding the last reason queues a release.
    let effects = step!(index.hold(event(1), ts(now), ts(now)).await.unwrap());
    assert_eq!(effects, vec![IndexEffect::Release(sha(1))]);

    // 10. Held → Served (restoration) keeps accepted_at and drops the release.
    now += 10;
    step!(index
        .record(
            vec![served(sha(1), event(1), alice, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    let restored = index
        .refs(sha(1))
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.event_id == event(1))
        .unwrap();
    assert_eq!(restored.accepted_at, ts(1_000_000));
    assert!(blob(&index, sha(1)).await.work.is_none());

    // 11. Served → History keeps the blob for the history window.
    step!(index
        .supersede(event(1), ts(now), true, ts(now))
        .await
        .unwrap());
    assert!(blob(&index, sha(1)).await.work.is_none());

    // 12. Hold on an unknown event is a no-op.
    step!(index.hold(event(99), ts(now), ts(now)).await.unwrap());

    // 13. The history deadline passes: release queued.
    now += DAY + 1;
    let (expired, effects) = step!(index.expire_deadlines(ts(now), 100).await.unwrap());
    assert_eq!(expired, 1);
    assert_eq!(effects, vec![IndexEffect::Release(sha(1))]);

    // 14. Lease the release.
    let item = step!(index
        .lease(sha(1), WorkKind::Release, ts(now))
        .await
        .unwrap());
    assert!(item.is_some());
    assert!(step!(index
        .lease(sha(1), WorkKind::Release, ts(now))
        .await
        .unwrap())
    .is_none());

    // 15. Releasing keeps its charge until deletion succeeds.
    step!(index
        .set_ownership(sha(1), Ownership::Releasing, None, ts(now))
        .await
        .unwrap());
    assert_eq!(usage(&index, Pool::NonMember).await.bytes, 100);

    // 16. Released: NotOwned, references remain so the row stays.
    step!(index
        .set_ownership(sha(1), Ownership::NotOwned, None, ts(now))
        .await
        .unwrap());
    assert!(blob(&index, sha(1)).await.work.is_none());

    assert_eq!(usage(&index, Pool::NonMember).await, PoolUsage::default());

    // 17. Ending every reference forgets the blob.
    step!(index.end(event(1), ts(now)).await.unwrap());
    step!(index.end(event(3), ts(now)).await.unwrap());
    assert!(index.blob(sha(1)).await.unwrap().is_none());

    // 18. End is idempotent.
    step!(index.end(event(3), ts(now)).await.unwrap());

    // 19. Owned charge for the second blob.
    step!(index
        .set_ownership(
            sha(2),
            Ownership::Owned { since: ts(now) },
            Some(50),
            ts(now)
        )
        .await
        .unwrap());

    // 20. Lost queues a retain and uncharges.
    let effects = step!(index
        .set_ownership(sha(2), Ownership::Lost { at: ts(now) }, None, ts(now))
        .await
        .unwrap());
    assert_eq!(effects, vec![IndexEffect::Retain(sha(2))]);

    // 21. Refused for allowance: no work, one refused row.
    step!(index
        .record(
            vec![served(sha(3), event(4), bob, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    let entry = RefusedEntry {
        usage_at_refusal: 10,
        estimate: 5,
        examined_at: ts(now),
    };
    step!(index
        .set_outcome(
            sha(3),
            Outcome::refused(RefusalReason::Allowance(Pool::NonMember), ts(now)),
            Some(entry),
            ts(now)
        )
        .await
        .unwrap());
    assert!(blob(&index, sha(3)).await.work.is_none());

    // 22. Refused again keeps the original refusal time.
    let first_at = ts(now);
    now += 100;
    step!(index
        .set_outcome(
            sha(3),
            Outcome::refused(RefusalReason::Allowance(Pool::NonMember), ts(now)),
            Some(entry),
            ts(now)
        )
        .await
        .unwrap());
    assert_eq!(
        blob(&index, sha(3)).await.outcome,
        Outcome::refused(RefusalReason::Allowance(Pool::NonMember), first_at)
    );

    // 23. Parked: a new reason re-arms it.
    step!(index
        .set_outcome(
            sha(2),
            Outcome::refused(RefusalReason::Parked, ts(now)),
            None,
            ts(now)
        )
        .await
        .unwrap());
    assert!(blob(&index, sha(2)).await.work.is_none());
    let effects = step!(index
        .record(
            vec![served(sha(2), event(5), carol, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live
        )
        .await
        .unwrap());
    assert_eq!(effects, vec![IndexEffect::Retain(sha(2))]);
    assert_eq!(blob(&index, sha(2)).await.outcome, Outcome::Pending);

    // 24. A ci-log reference with a finite deadline.
    let log = reference(
        sha(4),
        event(6),
        alice,
        AuthorRole::Other,
        "ci-log",
        ReferenceState::Served,
        now,
    );
    step!(index
        .record(vec![log], ts(now), WorkOrigin::Live)
        .await
        .unwrap());

    // 25. Its class expires: the retain is withdrawn, the row stays.
    now += 15 * DAY;
    step!(index.expire_deadlines(ts(now), 100).await.unwrap());
    let expired = blob(&index, sha(4)).await;
    assert!(expired.work.is_none());
    assert_eq!(index.refs(sha(4)).await.unwrap().len(), 1);

    // 26. Supersede without history removes the reference.
    step!(index
        .supersede(event(5), ts(now), false, ts(now))
        .await
        .unwrap());
    assert!(index
        .refs(sha(2))
        .await
        .unwrap()
        .iter()
        .all(|r| r.event_id != event(5)));

    // 27-30. Vanish holds every reference by one author across batches.
    for byte in 10..14u8 {
        step!(index
            .record(
                vec![served(sha(byte), event(byte), bob, AuthorRole::Other, now)],
                ts(now),
                WorkOrigin::Live
            )
            .await
            .unwrap());
    }
    step!(index.hold_author(bob, ts(now), ts(now), 2).await.unwrap());
    for byte in [2u8, 3, 10, 11, 12, 13] {
        for reference in index.refs(sha(byte)).await.unwrap() {
            if reference.author == bob {
                assert!(
                    matches!(reference.state, ReferenceState::Held { .. }),
                    "{byte}"
                );
            }
        }
    }
    assert!(index
        .meta::<serde_json::Value>(meta::VANISH)
        .await
        .unwrap()
        .is_none());

    // 31. Backfill-origin records.
    for byte in 20..23u8 {
        step!(index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    carol,
                    AuthorRole::Member,
                    now
                )],
                ts(now),
                WorkOrigin::Backfill
            )
            .await
            .unwrap());
    }

    // 32. Dequeue takes one backfill item and defers the rest.
    let taken = step!(index
        .dequeue_due(ts(now), 10, 1, 0, ts(now + 60))
        .await
        .unwrap());
    assert_eq!(
        taken
            .iter()
            .filter(|w| w.item.origin == WorkOrigin::Backfill)
            .count(),
        1
    );

    // 33. Requeue with backoff.
    let first = taken[0].clone();
    let mut item = first.item.clone();
    item.attempts += 1;
    step!(index
        .requeue(first.sha256, first.kind, ts(now + 20), item)
        .await
        .unwrap());

    // 34. Owned by a member: charged to the member pool.
    step!(index
        .set_ownership(
            sha(20),
            Ownership::Owned { since: ts(now) },
            Some(7),
            ts(now)
        )
        .await
        .unwrap());
    assert_eq!(blob(&index, sha(20)).await.charged, Some((Pool::Member, 7)));

    // 35. Complete a verify item that was queued on an owned blob.
    step!(index
        .enqueue(sha(20), WorkKind::Verify, ts(now), WorkItem::default())
        .await
        .unwrap());
    step!(index
        .complete(sha(20), WorkKind::Verify, ts(now))
        .await
        .unwrap());
    assert!(blob(&index, sha(20)).await.work.is_none());

    // 36. Size over cap after transfer: owned but unwanted, release queued.
    step!(index
        .set_outcome(
            sha(20),
            Outcome::refused(RefusalReason::SizeCap, ts(now)),
            None,
            ts(now)
        )
        .await
        .unwrap());
    assert_eq!(
        blob(&index, sha(20)).await.work.unwrap().0,
        WorkKind::Release
    );

    // 37. Unknown size reclassifies on ownership.
    let mut image = reference(
        sha(30),
        event(30),
        alice,
        AuthorRole::Other,
        "image",
        ReferenceState::Served,
        now,
    );
    image.mime = Some("image/png".into());
    image.declared_size = None;
    step!(index
        .record(vec![image], ts(now), WorkOrigin::Live)
        .await
        .unwrap());
    step!(index
        .set_ownership(
            sha(30),
            Ownership::Owned { since: ts(now) },
            Some(20 * 1024 * 1024),
            ts(now)
        )
        .await
        .unwrap());
    assert_eq!(index.refs(sha(30)).await.unwrap()[0].class, "other");

    // 38. Held directly (backfill from holding) is not a reason.
    let held = reference(
        sha(31),
        event(31),
        alice,
        AuthorRole::Other,
        "other",
        ReferenceState::Held { since: ts(now) },
        now,
    );
    let effects = step!(index
        .record(vec![held], ts(now), WorkOrigin::Backfill)
        .await
        .unwrap());
    assert!(effects.is_empty());

    // 39. Provisional ends (purgatory expiry).
    let provisional = reference(
        sha(32),
        event(32),
        alice,
        AuthorRole::Other,
        "other",
        ReferenceState::Provisional,
        now,
    );
    step!(index
        .record(vec![provisional], ts(now), WorkOrigin::Live)
        .await
        .unwrap());
    step!(index.end(event(32), ts(now)).await.unwrap());
    assert!(index.blob(sha(32)).await.unwrap().is_none());

    // 40. Served → Provisional is ignored.
    let provisional = reference(
        sha(30),
        event(30),
        alice,
        AuthorRole::Other,
        "other",
        ReferenceState::Provisional,
        now,
    );
    step!(index
        .record(vec![provisional], ts(now), WorkOrigin::Live)
        .await
        .unwrap());
    assert_eq!(
        index.refs(sha(30)).await.unwrap()[0].state,
        ReferenceState::Served
    );
}

async fn plan_change_rebuilds_deadlines_in_batches(store: Arc<dyn BlobIndex>) {
    let author = Keys::generate().public_key();
    let now = 2_000_000u64;
    let index = Index::new(store.clone(), IndexPolicy::default());
    assert!(!index.check_plan_fingerprint().await.unwrap());
    for byte in 1..=5u8 {
        let log = reference(
            sha(byte),
            event(byte),
            author,
            AuthorRole::Other,
            "ci-log",
            ReferenceState::Served,
            now,
        );
        index
            .record(vec![log], ts(now), WorkOrigin::Live)
            .await
            .unwrap();
        index
            .set_ownership(
                sha(byte),
                Ownership::Owned { since: ts(now) },
                Some(1),
                ts(now),
            )
            .await
            .unwrap();
    }
    // A shorter plan: ci-log kept one day.
    let mut plan = Plan::starting_default();
    plan.classes.get_mut("ci-log").unwrap().retention = Some(Duration::from_secs(DAY));
    let shorter = Index::new(
        store.clone(),
        IndexPolicy {
            budget: None,
            plans: PlanBook::single(plan),
            classes: Default::default(),
        },
    );
    assert!(shorter.check_plan_fingerprint().await.unwrap());
    let later = ts(now + 2 * DAY);
    let mut steps = 0;
    loop {
        let (active, _) = shorter.rebuild_deadlines_step(later, 2).await.unwrap();
        if !active {
            break;
        }
        steps += 1;
    }
    assert!(steps > 2, "rebuild ran in batches");
    check(&shorter, later).await;
    for byte in 1..=5u8 {
        assert_eq!(
            blob(&shorter, sha(byte)).await.work.unwrap().0,
            WorkKind::Release
        );
    }

    // Lengthened back: release withdrawn, retain not needed (still owned).
    let longer = Index::new(store, IndexPolicy::default());
    assert!(longer.check_plan_fingerprint().await.unwrap());
    while longer.rebuild_deadlines_step(later, 2).await.unwrap().0 {}
    check(&longer, later).await;
    for byte in 1..=5u8 {
        assert!(blob(&longer, sha(byte)).await.work.is_none());
    }
}

async fn usage_rebuild_matches_charges(index: Index) {
    let author = Keys::generate().public_key();
    let now = 3_000_000u64;
    for byte in 1..=5u8 {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    now,
                )],
                ts(now),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(
                sha(byte),
                Ownership::Owned { since: ts(now) },
                Some(u64::from(byte)),
                ts(now),
            )
            .await
            .unwrap();
    }
    index
        .write(|tx| {
            tx.put_pool(
                Pool::NonMember,
                &PoolUsage {
                    bytes: 999,
                    blobs: 1,
                },
            )?;
            tx.put_meta(meta::USAGE_DIRTY, &true)
        })
        .await
        .unwrap();
    while index.rebuild_usage_step(2).await.unwrap() {}
    assert_eq!(
        usage(&index, Pool::NonMember).await,
        PoolUsage {
            bytes: 15,
            blobs: 5
        }
    );
    check(&index, ts(now)).await;
}

async fn malformed_value_is_skipped_with_warning(index: Index) {
    let author = Keys::generate().public_key();
    let now = 4_000_000u64;
    index
        .record(
            vec![served(sha(1), event(1), author, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live,
        )
        .await
        .unwrap();
    index
        .write(|tx| tx.put_raw(Table::Refs, &codec::ref_key(sha(1), &event(2)), b"not json"))
        .await
        .unwrap();
    let refs = index.refs(sha(1)).await.unwrap();
    assert_eq!(refs.len(), 1);
    // Operations over the blob still succeed.
    index.hold(event(1), ts(now), ts(now)).await.unwrap();
    assert!(blob(&index, sha(1)).await.work.is_none());
}

async fn dequeue_serves_live_first(index: Index) {
    let author = Keys::generate().public_key();
    let now = 5_000_000u64;
    for byte in 1..=4u8 {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    now - 100,
                )],
                ts(now - 100),
                WorkOrigin::Backfill,
            )
            .await
            .unwrap();
    }
    index
        .record(
            vec![served(sha(9), event(9), author, AuthorRole::Other, now)],
            ts(now),
            WorkOrigin::Live,
        )
        .await
        .unwrap();
    let taken = index
        .dequeue_due(ts(now), 2, 1, 0, ts(now + 60))
        .await
        .unwrap();
    assert_eq!(taken[0].sha256, sha(9));
    assert_eq!(taken.len(), 2);
    assert_eq!(taken[1].item.origin, WorkOrigin::Backfill);
    // The remaining backfill items were deferred past now.
    assert!(index
        .dequeue_due(ts(now), 10, 10, 0, ts(now + 60))
        .await
        .unwrap()
        .is_empty());
    let later = index
        .dequeue_due(ts(now + 60), 10, 10, 0, ts(now + 120))
        .await
        .unwrap();
    assert_eq!(later.len(), 3);
    check(&index, ts(now + 60)).await;
}

#[tokio::test]
async fn review_releasing_keeps_charge_until_delete_succeeds() {
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy::default(),
    );
    let author = Keys::generate().public_key();
    index
        .record(
            vec![served(sha(1), event(1), author, AuthorRole::Other, 100)],
            ts(100),
            WorkOrigin::Live,
        )
        .await
        .unwrap();
    index
        .set_ownership(
            sha(1),
            Ownership::Owned { since: ts(100) },
            Some(100),
            ts(100),
        )
        .await
        .unwrap();
    index.hold(event(1), ts(101), ts(101)).await.unwrap();
    index
        .set_ownership(sha(1), Ownership::Releasing, None, ts(101))
        .await
        .unwrap();
    assert_eq!(usage(&index, Pool::NonMember).await.bytes, 100);
}

#[tokio::test]
async fn review_usage_rebuild_with_interleaved_release() {
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy::default(),
    );
    let author = Keys::generate().public_key();
    for byte in 1..=2 {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    100,
                )],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(
                sha(byte),
                Ownership::Owned { since: ts(100) },
                Some(100),
                ts(100),
            )
            .await
            .unwrap();
    }
    index.put_meta(meta::USAGE_DIRTY, true).await.unwrap();
    index.rebuild_usage_step(1).await.unwrap();
    index
        .set_ownership(sha(1), Ownership::NotOwned, None, ts(101))
        .await
        .unwrap();
    while index.rebuild_usage_step(1).await.unwrap() {}
    assert_eq!(usage(&index, Pool::NonMember).await.bytes, 100);
}

#[tokio::test]
async fn review_concurrent_author_holds() {
    let index = Index::new(
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()),
        IndexPolicy::default(),
    );
    let alice = Keys::generate().public_key();
    let bob = Keys::generate().public_key();
    for (byte, author) in [(1, alice), (2, bob)] {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    100,
                )],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
    }
    let (a, b) = tokio::join!(
        index.hold_author(alice, ts(101), ts(101), 1),
        index.hold_author(bob, ts(101), ts(101), 1)
    );
    a.unwrap();
    b.unwrap();
    for byte in 1..=2 {
        assert!(
            matches!(
                index.refs(sha(byte)).await.unwrap()[0].state,
                ReferenceState::Held { .. }
            ),
            "author {byte} was not held"
        );
    }
}

#[tokio::test]
async fn review_refused_walk_reaches_smaller_blob() {
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy {
            budget: None,
            plans: PlanBook::single(plan),
            classes: Default::default(),
        },
    );
    let author = Keys::generate().public_key();
    for (byte, estimate) in [(1, 101), (2, 10)] {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    100,
                )],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_outcome(
                sha(byte),
                Outcome::refused(RefusalReason::Allowance(Pool::NonMember), ts(100)),
                Some(RefusedEntry {
                    usage_at_refusal: 100,
                    estimate,
                    examined_at: ts(100),
                }),
                ts(100),
            )
            .await
            .unwrap();
    }
    for now in 200..205 {
        index.retry_refused(ts(now), 0, 1).await.unwrap();
    }
    assert!(
        blob(&index, sha(2)).await.work.is_some(),
        "smaller blob is permanently hidden behind the first refusal"
    );
}

#[tokio::test]
async fn reservations_share_capacity_and_require_explicit_completion() {
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy {
            budget: None,
            plans: PlanBook::single(plan),
            classes: Default::default(),
        },
    );
    let first = reserve_for_test(&index, sha(1), Pool::NonMember, 60, 60)
        .await
        .unwrap()
        .ok()
        .unwrap();
    let clone = index.clone();
    assert!(reserve_for_test(&clone, sha(2), Pool::NonMember, 41, 41)
        .await
        .unwrap()
        .is_err());
    let second = reserve_for_test(&clone, sha(2), Pool::NonMember, 40, 40)
        .await
        .unwrap()
        .ok()
        .unwrap();
    index
        .finish_safe_reservation(sha(1), first.id)
        .await
        .unwrap();
    let third = reserve_for_test(&index, sha(3), Pool::NonMember, 60, 60)
        .await
        .unwrap()
        .unwrap();
    index
        .finish_safe_reservation(sha(3), third.id)
        .await
        .unwrap();
    index
        .finish_safe_reservation(sha(2), second.id)
        .await
        .unwrap();
    assert!(reserve_for_test(&index, sha(4), Pool::NonMember, 100, 100)
        .await
        .unwrap()
        .is_ok());
    assert_eq!(usage(&index, Pool::NonMember).await.bytes, 0);
}

#[tokio::test]
async fn reservation_still_counts_after_concurrent_uncharge() {
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy {
            budget: None,
            plans: PlanBook::single(plan),
            classes: Default::default(),
        },
    );
    let author = Keys::generate().public_key();
    index
        .record(
            vec![served(sha(1), event(1), author, AuthorRole::Other, 100)],
            ts(100),
            WorkOrigin::Live,
        )
        .await
        .unwrap();
    index
        .set_ownership(
            sha(1),
            Ownership::Owned { since: ts(100) },
            Some(100),
            ts(100),
        )
        .await
        .unwrap();
    let reservation = reserve_for_test(&index, sha(1), Pool::NonMember, 100, 100)
        .await
        .unwrap()
        .ok()
        .unwrap();
    index
        .set_ownership(sha(1), Ownership::NotOwned, None, ts(101))
        .await
        .unwrap();
    assert!(reserve_for_test(&index, sha(2), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .is_err());
    index
        .finish_safe_reservation(sha(1), reservation.id)
        .await
        .unwrap();
    assert!(reserve_for_test(&index, sha(2), Pool::NonMember, 100, 100)
        .await
        .unwrap()
        .is_ok());
}

#[tokio::test]
async fn usage_rebuild_finishes_while_scanned_charges_change() {
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy::default(),
    );
    let author = Keys::generate().public_key();
    for byte in 1..=3 {
        index
            .record(
                vec![served(
                    sha(byte),
                    event(byte),
                    author,
                    AuthorRole::Other,
                    100,
                )],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(
                sha(byte),
                Ownership::Owned { since: ts(100) },
                Some(100),
                ts(100),
            )
            .await
            .unwrap();
    }
    index.put_meta(meta::USAGE_DIRTY, true).await.unwrap();
    for step in 0..5 {
        index.rebuild_usage_step(1).await.unwrap();
        index
            .set_ownership(
                sha(1),
                Ownership::Owned { since: ts(100) },
                Some(101 + step),
                ts(100),
            )
            .await
            .unwrap();
    }
    assert!(!index
        .meta::<bool>(meta::USAGE_DIRTY)
        .await
        .unwrap()
        .unwrap_or(false));
    assert_eq!(usage(&index, Pool::NonMember).await.bytes, 305);
}

#[tokio::test]
async fn independent_coordinators_share_reservations() {
    let store = Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap());
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let policy = IndexPolicy {
        budget: None,
        plans: PlanBook::single(plan),
        classes: Default::default(),
    };
    let first = Index::new(store.clone(), policy.clone());
    let second = Index::new(store, policy);
    let _reservation = reserve_for_test(&first, sha(1), Pool::NonMember, 100, 100)
        .await
        .unwrap()
        .ok()
        .unwrap();
    assert!(reserve_for_test(&second, sha(2), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .is_err());
}

async fn reserve_for_test(
    index: &Index,
    sha: Sha256,
    pool: Pool,
    bytes: u64,
    cap: u64,
) -> anyhow::Result<Result<Reservation, PoolUsage>> {
    Ok(match index.reserve(sha, pool, bytes, cap, ts(100)).await? {
        ReserveResult::Ready(row) => Ok(row),
        ReserveResult::Full(usage) => Err(usage),
        ReserveResult::Busy => panic!("unexpected existing reservation"),
    })
}

#[tokio::test]
async fn reservation_survives_lmdb_reopen_and_fences_old_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let policy = IndexPolicy {
        budget: None,
        plans: PlanBook::single(plan),
        classes: Default::default(),
    };
    let first = Index::new(
        Arc::new(super::lmdb::LmdbIndex::open(dir.path()).unwrap()),
        policy.clone(),
    );
    let row = reserve_for_test(&first, sha(1), Pool::NonMember, 100, 100)
        .await
        .unwrap()
        .unwrap();
    first
        .transfer_started(sha(1), row.id, ts(100))
        .await
        .unwrap();
    first.flush().await.unwrap();
    drop(first);
    let reopened = Index::new(
        Arc::new(super::lmdb::LmdbIndex::open(dir.path()).unwrap()),
        policy,
    );
    assert!(reserve_for_test(&reopened, sha(2), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .is_err());
    let now = ts(100 + LEASE_SECS);
    let jobs = reopened.reservation_recovery(now, 10).await.unwrap();
    assert_eq!(jobs.len(), 1);
    let recovery = reopened
        .claim_reservation_recovery(sha(1), jobs[0].1.id, now)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(recovery.id, row.id);
    assert!(reopened
        .claim_reservation_recovery(sha(1), jobs[0].1.id, now)
        .await
        .unwrap()
        .is_none());
    assert!(reopened
        .transfer_started(sha(1), row.id, ts(100))
        .await
        .is_err());
    assert!(reopened
        .finish_retain(sha(1), row.id, 100, now)
        .await
        .unwrap()
        .is_none());
    reopened
        .finish_safe_reservation(sha(1), row.id)
        .await
        .unwrap();
    assert!(reserve_for_test(&reopened, sha(2), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .is_err());
    reopened
        .finish_reservation_recovery(sha(1), recovery.id, now)
        .await
        .unwrap();
    assert!(
        reserve_for_test(&reopened, sha(2), Pool::NonMember, 100, 100)
            .await
            .unwrap()
            .is_ok()
    );
}

#[tokio::test]
async fn usage_rebuild_tracks_insertions_and_pool_migrations_behind_cursor() {
    for store in [
        Arc::new(super::memory::MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let index = Index::new(store, IndexPolicy::default());
        let author = Keys::generate().public_key();
        for byte in 1..=3 {
            index
                .record(
                    vec![served(
                        sha(byte),
                        event(byte),
                        author,
                        AuthorRole::Other,
                        100,
                    )],
                    ts(100),
                    WorkOrigin::Live,
                )
                .await
                .unwrap();
            index
                .set_ownership(
                    sha(byte),
                    Ownership::Owned { since: ts(100) },
                    Some(100),
                    ts(100),
                )
                .await
                .unwrap();
        }
        index.put_meta(meta::USAGE_DIRTY, true).await.unwrap();
        index.rebuild_usage_step(1).await.unwrap();
        // A new charge before the cursor must be included without a rewind.
        index
            .record(
                vec![served(sha(0), event(0), author, AuthorRole::Other, 100)],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(
                sha(0),
                Ownership::Owned { since: ts(100) },
                Some(50),
                ts(100),
            )
            .await
            .unwrap();
        // A counted charge changes pools; an unscanned charge disappears.
        index
            .record(
                vec![served(sha(1), event(4), author, AuthorRole::Member, 100)],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(sha(2), Ownership::NotOwned, None, ts(100))
            .await
            .unwrap();
        for _ in 0..4 {
            index.rebuild_usage_step(1).await.unwrap();
        }
        assert!(!index
            .meta::<bool>(meta::USAGE_DIRTY)
            .await
            .unwrap()
            .unwrap_or(false));
        assert_eq!(
            usage(&index, Pool::Member).await,
            PoolUsage {
                bytes: 100,
                blobs: 1
            }
        );
        assert_eq!(
            usage(&index, Pool::NonMember).await,
            PoolUsage {
                bytes: 150,
                blobs: 2
            }
        );
        check(&index, ts(100)).await;
    }
}

#[tokio::test]
async fn reservation_recovery_walk_skips_unexpired_rows() {
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy::default(),
    );
    assert!(matches!(
        index
            .reserve(sha(1), Pool::NonMember, 1, 1, ts(100))
            .await
            .unwrap(),
        ReserveResult::Ready(_)
    ));
    assert!(matches!(
        index
            .reserve(sha(2), Pool::NonMember, 1, 1, ts(0))
            .await
            .unwrap(),
        ReserveResult::Ready(_)
    ));
    assert!(index
        .reservation_recovery(ts(LEASE_SECS), 1)
        .await
        .unwrap()
        .is_empty());
    let jobs = index.reservation_recovery(ts(LEASE_SECS), 1).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].0, sha(2));
    let row = index
        .claim_reservation_recovery(sha(2), jobs[0].1.id, ts(LEASE_SECS))
        .await
        .unwrap()
        .unwrap();
    // No remote mutation was begun, so cleanup needs no DELETE.
    index
        .finish_reservation_recovery(sha(2), row.id, ts(LEASE_SECS))
        .await
        .unwrap();
    assert!(index
        .read(|view| view.reservation(sha(2)))
        .await
        .unwrap()
        .is_none());
    assert!(index
        .read(|view| view.reservation(sha(1)))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn reported_transfer_size_remains_reserved_through_usage_rebuild() {
    let mut plan = Plan::starting_default();
    plan.total_non_member_bytes = Some(100);
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy {
            budget: None,
            plans: PlanBook::single(plan),
            classes: Default::default(),
        },
    );
    let row = reserve_for_test(&index, sha(1), Pool::NonMember, 10, 10)
        .await
        .unwrap()
        .unwrap();
    index
        .transfer_started(sha(1), row.id, ts(100))
        .await
        .unwrap();
    index.transfer_reported(sha(1), row.id, 100).await.unwrap();
    index.finish_safe_reservation(sha(1), row.id).await.unwrap();
    index.put_meta(meta::USAGE_DIRTY, true).await.unwrap();
    index.rebuild_usage_step(1).await.unwrap();
    assert!(reserve_for_test(&index, sha(2), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .is_err());
    check(&index, ts(100)).await;
}

#[tokio::test]
async fn active_transfer_renews_recovery_lease() {
    let index = Index::new(
        Arc::new(super::memory::MemoryIndex::new()),
        IndexPolicy::default(),
    );
    let row = reserve_for_test(&index, sha(1), Pool::NonMember, 1, 1)
        .await
        .unwrap()
        .unwrap();
    index
        .transfer_started(sha(1), row.id, ts(100 + LEASE_SECS - 1))
        .await
        .unwrap();
    assert!(index
        .reservation_recovery(ts(100 + LEASE_SECS), 10)
        .await
        .unwrap()
        .is_empty());
    let jobs = index
        .reservation_recovery(ts(100 + 2 * LEASE_SECS), 10)
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].1.id, row.id);
}

#[tokio::test]
async fn hardening_maximum_blob_key_finishes_walks() {
    for store in [
        Arc::new(super::memory::MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let index = Index::new(store, IndexPolicy::default());
        let author = Keys::generate().public_key();
        index
            .record(
                vec![served(sha(255), event(255), author, AuthorRole::Other, 100)],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .set_ownership(
                sha(255),
                Ownership::Owned { since: ts(100) },
                Some(100),
                ts(100),
            )
            .await
            .unwrap();
        index.put_meta(meta::USAGE_DIRTY, true).await.unwrap();
        for _ in 0..2 {
            index.rebuild_usage_step(1).await.unwrap();
        }
        assert!(!index
            .meta::<bool>(meta::USAGE_DIRTY)
            .await
            .unwrap()
            .unwrap_or(false));
        assert_eq!(usage(&index, Pool::NonMember).await.bytes, 100);
        assert!(!index.verify_walk(ts(100), 1).await.unwrap().1);
        assert!(index.verify_walk(ts(100), 1).await.unwrap().1);
        check(&index, ts(100)).await;
    }
}

#[tokio::test]
async fn hardening_maximum_reference_key_finishes_deadline_rebuild() {
    for store in [
        Arc::new(super::memory::MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let index = Index::new(store, IndexPolicy::default());
        let author = Keys::generate().public_key();
        index
            .record(
                vec![served(sha(255), event(255), author, AuthorRole::Other, 100)],
                ts(100),
                WorkOrigin::Live,
            )
            .await
            .unwrap();
        index
            .put_meta(
                meta::DEADLINE_REBUILD,
                RebuildCursor {
                    cleared: true,
                    after: None,
                },
            )
            .await
            .unwrap();
        for _ in 0..2 {
            index.rebuild_deadlines_step(ts(100), 1).await.unwrap();
        }
        assert!(index
            .meta::<RebuildCursor>(meta::DEADLINE_REBUILD)
            .await
            .unwrap()
            .is_none());
        check(&index, ts(100)).await;
    }
}

#[tokio::test]
async fn replay_upgrades_legacy_ci_age_without_resetting_acceptance() {
    for store in [
        Arc::new(super::memory::MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let index = Index::new(store, IndexPolicy::default());
        let now = ts(100 * DAY);
        let mut r = reference(
            sha(9),
            event(9),
            Keys::generate().public_key(),
            AuthorRole::Other,
            "ci-log",
            ReferenceState::Served,
            now.as_secs(),
        );
        let mut legacy = serde_json::to_value(&r).unwrap();
        legacy.as_object_mut().unwrap().remove("event_created_at");
        r = serde_json::from_value(legacy).unwrap();
        index
            .record(vec![r.clone()], now, WorkOrigin::Live)
            .await
            .unwrap();
        index
            .set_ownership(r.sha256, Ownership::Owned { since: now }, Some(1), now)
            .await
            .unwrap();
        r.event_created_at = Some(ts(DAY));
        r.accepted_at = ts(now.as_secs() + DAY);
        index
            .record(vec![r.clone()], now, WorkOrigin::Backfill)
            .await
            .unwrap();
        let stored = index.refs(r.sha256).await.unwrap().pop().unwrap();
        assert_eq!(stored.accepted_at, now);
        assert_eq!(stored.event_created_at, Some(ts(DAY)));
        assert!(!index.policy().plans.is_reason(&stored, now));
        assert!(matches!(
            index.blob(r.sha256).await.unwrap().unwrap().work.unwrap().0,
            WorkKind::Release
        ));
        check(&index, now).await;
    }
}

#[tokio::test]
async fn provisional_ci_deadline_releases_owned_blob() {
    for store in [
        Arc::new(super::memory::MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(super::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let index = Index::new(store, IndexPolicy::default());
        let mut r = reference(
            sha(10),
            event(10),
            Keys::generate().public_key(),
            AuthorRole::Other,
            "ci-log",
            ReferenceState::Provisional,
            100,
        );
        r.event_created_at = Some(ts(0));
        index
            .record(vec![r.clone()], ts(100), WorkOrigin::Live)
            .await
            .unwrap();
        index
            .set_ownership(
                r.sha256,
                Ownership::Owned { since: ts(100) },
                Some(1),
                ts(100),
            )
            .await
            .unwrap();
        check(&index, ts(100)).await;
        assert_eq!(
            index.expire_deadlines(ts(14 * DAY), 100).await.unwrap().0,
            1
        );
        assert_eq!(
            index.blob(r.sha256).await.unwrap().unwrap().work.unwrap().0,
            WorkKind::Release
        );
        check(&index, ts(14 * DAY)).await;
    }
}
