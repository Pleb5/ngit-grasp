//! Lifecycle tests of the facade against the fake server and the memory
//! index: one test per row of the design's lifecycle table, and the state
//! machine rules that span hooks and sweeps.

use std::collections::BTreeSet;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use bytes::Bytes;
use nostr_sdk::prelude::*;

use super::index::invariants;
use super::index::memory::MemoryIndex;
use super::policy::SinglePlanResolver;
use super::retain::Attempt;
use super::server::fake::{FakeBlossomServer, Fault, Op};
use super::server::ServerCapabilities;
use super::*;

const DAY: u64 = 86_400;

pub(crate) struct World {
    pub server: Arc<FakeBlossomServer>,
    pub retention: BlossomRetention,
    pub clock: Arc<AtomicU64>,
}

pub(crate) fn config() -> BlossomConfig {
    BlossomConfig {
        enabled: true,
        allow_non_global_targets: true,
        ..BlossomConfig::default()
    }
}

pub(crate) async fn world(caps: ServerCapabilities) -> World {
    world_with(caps, config()).await
}

pub(crate) async fn world_with(caps: ServerCapabilities, cfg: BlossomConfig) -> World {
    let server = Arc::new(FakeBlossomServer::new(Keys::generate(), caps));
    world_on(server, cfg, Arc::new(MemoryIndex::new())).await
}

pub(crate) async fn world_on(
    server: Arc<FakeBlossomServer>,
    cfg: BlossomConfig,
    store: Arc<dyn BlobIndex>,
) -> World {
    let clock = Arc::new(AtomicU64::new(1_000_000));
    server.set_now(Timestamp::from(1_000_000));
    let reader = clock.clone();
    let retention = BlossomRetention::open(
        cfg,
        server.clone(),
        store.clone(),
        Arc::new(SinglePlanResolver),
    )
    .await
    .unwrap()
    .with_clock(Arc::new(move || {
        Timestamp::from(reader.load(Ordering::SeqCst))
    }));
    retention.set_immediate_attempts(false);
    World {
        server,
        retention,
        clock,
    }
}

impl World {
    pub fn now(&self) -> Timestamp {
        Timestamp::from(self.clock.load(Ordering::SeqCst))
    }

    pub fn advance(&self, secs: u64) {
        self.clock.fetch_add(secs, Ordering::SeqCst);
        self.server.set_now(self.now());
    }

    pub fn ctx(&self, role: AuthorRole) -> EventContext {
        EventContext {
            author_role: role,
            repositories: vec![RepoCoordinate {
                kind: 30617,
                owner: Keys::generate().public_key(),
                identifier: "repo".into(),
                hosted: true,
            }],
            author_servers: vec![],
            accepted_at: self.now(),
        }
    }

    pub async fn tick(&self) -> TickReport {
        let report = self.retention.tick(self.now()).await.unwrap();
        invariants::check(self.retention.index(), self.now()).await;
        report
    }

    /// A source on the fake internet and its URL.
    pub fn source(&self, bytes: &[u8]) -> (Sha256, Url) {
        let sha = Sha256::digest(bytes);
        let url = Url::parse(&format!("https://cdn.example/{sha}.bin")).unwrap();
        self.server
            .add_source(url.clone(), Bytes::copy_from_slice(bytes));
        (sha, url)
    }

    pub async fn blob(&self, sha: Sha256) -> Option<BlobRecord> {
        self.retention.index().blob(sha).await.unwrap()
    }

    pub async fn refs(&self, sha: Sha256) -> Vec<Reference> {
        self.retention.index().refs(sha).await.unwrap()
    }
}

pub(crate) fn note(keys: &Keys, text: &str) -> Event {
    EventBuilder::new(Kind::TextNote, text)
        .finalize(keys)
        .unwrap()
}

/// A note attaching `url` with a declared size, so admission has an estimate
/// better than the class cap.
pub(crate) fn sized_note(keys: &Keys, url: &Url, size: u64) -> Event {
    EventBuilder::new(Kind::TextNote, "")
        .tags([Tag::parse(["imeta", &format!("url {url}"), &format!("size {size}")]).unwrap()])
        .finalize(keys)
        .unwrap()
}

fn keeper_url(world: &World, sha: Sha256) -> String {
    server::blob_url_on(world.server.base_url(), sha).to_string()
}

#[tokio::test]
async fn unreferenced_upload_is_swept_by_server_only() {
    let world = world(ServerCapabilities::ALL).await;
    let sha = world.server.user_upload(
        &b"never referenced"[..],
        Keys::generate().public_key(),
        None,
    );
    world.tick().await;
    world.advance(2 * DAY);
    world.server.sweep_unkept(world.now());
    assert!(!world.server.has(sha));
    assert!(world.blob(sha).await.is_none());
    // Reconciliation lists the keeper's blobs; nothing else touches the server.
    assert!(world.server.ops().iter().all(|op| *op == Op::List));
}

#[tokio::test]
async fn served_reference_claims_in_place() {
    let world = world(ServerCapabilities::ALL).await;
    let user = Keys::generate();
    let sha = world
        .server
        .user_upload(&b"screenshot"[..], user.public_key(), Some("image/png"));
    let event = note(&user, &format!("bug: {}", keeper_url(&world, sha)));
    let hashes = world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    assert_eq!(hashes, vec![sha]);
    let report = world.tick().await;
    assert_eq!(report.count(Attempt::Claimed), 1);
    assert_eq!(
        world.server.owners(sha),
        BTreeSet::from([user.public_key(), world.server.keeper()])
    );
    let ops = world.server.ops();
    assert!(ops.contains(&Op::Claim) && !ops.contains(&Op::Upload) && !ops.contains(&Op::Mirror));
    assert_eq!(
        world.blob(sha).await.unwrap().charged,
        Some((Pool::NonMember, 10))
    );
}

#[tokio::test]
async fn served_reference_mirrors_from_source() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"release tarball");
    let event = note(&Keys::generate(), &format!("download {url}"));
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    assert_eq!(world.tick().await.count(Attempt::Mirrored), 1);
    let mirror = world
        .server
        .calls()
        .into_iter()
        .find(|call| call.op == Op::Mirror)
        .unwrap();
    assert_eq!(mirror.url, Some(url));
    assert_eq!(
        world.server.owners(sha),
        BTreeSet::from([world.server.keeper()])
    );
}

#[tokio::test]
async fn user_delete_keeps_keeper_copy() {
    let world = world(ServerCapabilities::ALL).await;
    let user = Keys::generate();
    let sha = world
        .server
        .user_upload(&b"attachment"[..], user.public_key(), None);
    let event = note(&user, &keeper_url(&world, sha));
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert!(world.server.user_delete(sha, user.public_key()));
    assert_eq!(
        world.server.owners(sha),
        BTreeSet::from([world.server.keeper()])
    );
    world.advance(2 * DAY);
    world.server.sweep_unkept(world.now());
    assert!(world.server.has(sha));
    // The daily verification sample still finds it.
    let report = world.tick().await;
    assert_eq!(report.count(Attempt::Verified), 1);
}

#[tokio::test]
async fn held_reference_releases_last_reason() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"held");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert!(world.server.keeper_owns(sha));
    world
        .retention
        .event_held(event.id, world.now())
        .await
        .unwrap();
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
    assert!(!world.server.has(sha), "keeper was the last owner");
    let refs = world.refs(sha).await;
    assert!(matches!(refs[0].state, ReferenceState::Held { .. }));
    assert_eq!(
        world.blob(sha).await.unwrap().ownership,
        Ownership::NotOwned
    );
}

#[tokio::test]
async fn restored_reference_claims_or_mirrors() {
    let world = world(ServerCapabilities::ALL).await;
    let user = Keys::generate();
    // Present on the keeper server: claimed in place.
    let present = world
        .server
        .user_upload(&b"still here"[..], user.public_key(), None);
    let first = note(&user, &keeper_url(&world, present));
    let ctx = world.ctx(AuthorRole::Other);
    world.retention.event_served(&first, &ctx).await.unwrap();
    world.tick().await;
    world
        .retention
        .event_held(first.id, world.now())
        .await
        .unwrap();
    world.tick().await;
    world.advance(100);
    world
        .retention
        .event_restored(&first, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let report = world.tick().await;
    assert_eq!(report.count(Attempt::Claimed), 1);
    assert!(report.attempts[0].restoration);
    assert_eq!(world.refs(present).await[0].accepted_at, ctx.accepted_at);

    // Gone from the keeper server: mirrored from the recorded source.
    let (gone, url) = world.source(b"mirrored back");
    let second = note(&user, url.as_str());
    world
        .retention
        .event_served(&second, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_held(second.id, world.now())
        .await
        .unwrap();
    world.tick().await;
    assert!(!world.server.has(gone));
    world
        .retention
        .event_restored(&second, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let report = world.tick().await;
    assert_eq!(report.count(Attempt::Mirrored), 1);
    assert!(world.server.keeper_owns(gone));
}

#[tokio::test]
async fn restored_reference_lost_when_no_source() {
    let world = world(ServerCapabilities::ALL).await;
    let user = Keys::generate();
    let sha = world
        .server
        .user_upload(&b"uploaded to keeper"[..], user.public_key(), None);
    let event = note(&user, &keeper_url(&world, sha));
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_held(event.id, world.now())
        .await
        .unwrap();
    world.tick().await;
    // The uploader's copy is past grace and goes on the next sweep.
    world.advance(2 * DAY);
    world.server.sweep_unkept(world.now());
    world
        .retention
        .event_restored(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let report = world.tick().await;
    assert_eq!(report.count(Attempt::NoSource), 1);
    assert!(report.attempts[0].restoration);
    assert_eq!(
        world.blob(sha).await.unwrap().outcome,
        Outcome::refused(RefusalReason::NoSource, world.now())
    );
}

fn short_class_policy() -> tempfile::NamedTempFile {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    std::io::Write::write_all(
        &mut file,
        br#"
        [[class]]
        id = "short"
        kinds = [1]

        [[class]]
        id = "other"

        [plan.default.classes.short]
        retention_secs = 86400
        max_blob_bytes = 1000
        "#,
    )
    .unwrap();
    file
}

#[tokio::test]
async fn class_expiry_releases() {
    let policy = short_class_policy();
    let world = world_with(
        ServerCapabilities::ALL,
        BlossomConfig {
            policy_file: Some(policy.path().to_path_buf()),
            ..config()
        },
    )
    .await;
    let (sha, url) = world.source(b"ci log");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert_eq!(world.refs(sha).await[0].class, "short");
    world.advance(DAY - 1);
    assert_eq!(world.tick().await.expired_deadlines, 0);
    world.advance(1);
    let report = world.tick().await;
    assert_eq!(report.expired_deadlines, 1);
    assert_eq!(report.count(Attempt::Released), 1);
    let blob = world.blob(sha).await.unwrap();
    assert_eq!(blob.ownership, Ownership::NotOwned);
    assert!(blob.charged.is_none());
    assert!(!world.server.keeper_owns(sha));
}

#[tokio::test]
async fn history_deadline_releases() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"old announcement image");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_superseded(event.id, world.now(), true)
        .await
        .unwrap();
    world.advance(DAY - 1);
    assert!(world.tick().await.attempts.is_empty());
    world.advance(1);
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
    assert!(!world.server.keeper_owns(sha));
    assert_eq!(world.blob(sha).await.unwrap().charged, None);
}

#[tokio::test]
async fn purgatory_expiry_releases() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"waiting for git");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_provisional(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert!(world.server.keeper_owns(sha));
    world
        .retention
        .reference_ended(event.id, EndCause::PurgatoryExpired)
        .await
        .unwrap();
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
    assert!(!world.server.keeper_owns(sha));
    assert!(world.blob(sha).await.is_none(), "no references remain");
}

#[tokio::test]
async fn holding_cleanup_removes_row() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"deleted later");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_held(event.id, world.now())
        .await
        .unwrap();
    world.tick().await;
    assert_eq!(world.refs(sha).await.len(), 1);
    world
        .retention
        .reference_ended(event.id, EndCause::HoldingCleanup)
        .await
        .unwrap();
    world
        .retention
        .reference_ended(event.id, EndCause::HoldingCleanup)
        .await
        .unwrap();
    world.tick().await;
    assert!(world.blob(sha).await.is_none());
    assert!(!world.server.keeper_owns(sha));
}

#[tokio::test]
async fn two_keepers_share_one_blob() {
    let first = world(ServerCapabilities::ALL).await;
    let second_server = Arc::new(
        first
            .server
            .second_keeper(Keys::generate(), ServerCapabilities::ALL),
    );
    let second = world_on(second_server, config(), Arc::new(MemoryIndex::new())).await;
    let (sha, url) = first.source(b"shared by two relays");
    let event = note(&Keys::generate(), url.as_str());
    first
        .retention
        .event_served(&event, &first.ctx(AuthorRole::Other))
        .await
        .unwrap();
    second
        .retention
        .event_served(&event, &second.ctx(AuthorRole::Other))
        .await
        .unwrap();
    first.tick().await;
    second.tick().await;
    assert_eq!(
        first.server.owners(sha),
        BTreeSet::from([first.server.keeper(), second.server.keeper()])
    );
    first
        .retention
        .event_held(event.id, first.now())
        .await
        .unwrap();
    first.tick().await;
    assert_eq!(
        first.server.owners(sha),
        BTreeSet::from([second.server.keeper()])
    );
    assert!(first.server.has(sha));
}

#[tokio::test]
async fn probe_skipped_for_external_server() {
    let world = world_with(
        ServerCapabilities::NONE,
        BlossomConfig {
            server_external: true,
            ..config()
        },
    )
    .await;
    let report = world.retention.probe().await.unwrap();
    assert_eq!(report, ProbeReport::unverifiable("probe disabled"));
    // Reconciliation lists the keeper's blobs; nothing else touches the server.
    assert!(world.server.ops().iter().all(|op| *op == Op::List));

    let probed = world_with(ServerCapabilities::ALL, config()).await;
    probed.retention.probe().await.unwrap();
    assert_eq!(probed.server.count(Op::Probe), 1);
}

#[tokio::test]
async fn backfill_items_yield_to_live_work() {
    let world = world_with(
        ServerCapabilities::ALL,
        BlossomConfig {
            sweep_batch: 3,
            backfill_retains_per_minute: 2,
            ..config()
        },
    )
    .await;
    world.retention.backfill_begin(world.now()).await.unwrap();
    let author = Keys::generate();
    let mut page = Vec::new();
    for index in 0..6u8 {
        let (_, url) = world.source(&[index; 3]);
        page.push(BackfillItem {
            event: note(&author, url.as_str()),
            ctx: world.ctx(AuthorRole::Other),
            state: BackfillState::Served,
        });
    }
    let cursor = world.retention.backfill_cursor().await.unwrap().unwrap();
    let next = BackfillCursor {
        started_at: cursor.started_at,
        last: Some((world.now(), page[5].event.id)),
    };
    assert_eq!(
        world
            .retention
            .backfill_apply(page, Some(next))
            .await
            .unwrap(),
        6
    );
    world.advance(10);
    let (live, url) = world.source(b"live");
    let event = note(&author, url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();

    let report = world.tick().await;
    assert_eq!(report.attempts[0].sha256, live);
    assert_eq!(report.attempts[0].origin, WorkOrigin::Live);
    let backfill = report
        .attempts
        .iter()
        .filter(|a| a.origin == WorkOrigin::Backfill)
        .count();
    assert_eq!(backfill, 2, "within backfill_retains_per_minute");
    // Within the same minute no more backfill retains start.
    world.advance(30);
    let report = world.tick().await;
    assert!(report
        .attempts
        .iter()
        .all(|a| a.origin != WorkOrigin::Backfill));
    // Accepted time is the backfill start, not the event time.
    let refs = world.refs(Sha256::digest(&[0u8; 3])).await;
    assert_eq!(refs[0].accepted_at, cursor.started_at);
}

#[tokio::test]
async fn backfill_resumes_from_cursor_and_ignores_replays() {
    let world = world(ServerCapabilities::ALL).await;
    world.retention.backfill_begin(world.now()).await.unwrap();
    let started = world.retention.backfill_cursor().await.unwrap().unwrap();
    world.advance(10);
    world.retention.backfill_begin(world.now()).await.unwrap();
    assert_eq!(
        world.retention.backfill_cursor().await.unwrap().unwrap(),
        started
    );
    let (sha, url) = world.source(b"stored before enabling");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let live_accepted = world.refs(sha).await[0].accepted_at;
    let item = BackfillItem {
        event: event.clone(),
        ctx: world.ctx(AuthorRole::Other),
        state: BackfillState::Served,
    };
    let next = BackfillCursor {
        started_at: started.started_at,
        last: Some((event.created_at, event.id)),
    };
    world
        .retention
        .backfill_apply(vec![item.clone()], Some(next))
        .await
        .unwrap();
    assert_eq!(
        world.refs(sha).await[0].accepted_at,
        live_accepted,
        "replay is a no-op"
    );
    assert_eq!(
        world
            .retention
            .backfill_cursor()
            .await
            .unwrap()
            .unwrap()
            .last,
        next.last
    );
    world.retention.backfill_apply(vec![], None).await.unwrap();
    assert!(world.retention.backfill_cursor().await.unwrap().is_none());
}

#[tokio::test]
async fn replay_never_resets_accepted_at() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"replayed");
    let event = note(&Keys::generate(), url.as_str());
    let first = world.ctx(AuthorRole::Other);
    world.retention.event_served(&event, &first).await.unwrap();
    world.advance(500);
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    assert_eq!(world.refs(sha).await[0].accepted_at, first.accepted_at);
}

#[tokio::test]
async fn provisional_promotion_keeps_accepted_at() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"promoted");
    let event = note(&Keys::generate(), url.as_str());
    let first = world.ctx(AuthorRole::Other);
    world
        .retention
        .event_provisional(&event, &first)
        .await
        .unwrap();
    world.advance(500);
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let reference = &world.refs(sha).await[0];
    assert_eq!(reference.state, ReferenceState::Served);
    assert_eq!(reference.accepted_at, first.accepted_at);
}

#[tokio::test]
async fn held_then_served_resumes_original_class() {
    let policy = short_class_policy();
    let world = world_with(
        ServerCapabilities::ALL,
        BlossomConfig {
            policy_file: Some(policy.path().to_path_buf()),
            ..config()
        },
    )
    .await;
    let (sha, url) = world.source(b"resumed");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_held(event.id, world.now())
        .await
        .unwrap();
    world.tick().await;
    world.advance(DAY / 2);
    world
        .retention
        .event_restored(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert!(world.server.keeper_owns(sha));
    // The class clock runs from the original acceptance, not the restore.
    world.advance(DAY / 2);
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
}

#[tokio::test]
async fn superseded_kept_in_history_gets_history_deadline() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"superseded");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let at = world.now();
    world
        .retention
        .event_superseded(event.id, at, true)
        .await
        .unwrap();
    let reference = &world.refs(sha).await[0];
    assert_eq!(
        reference.state,
        ReferenceState::History { superseded_at: at }
    );
    assert_eq!(
        world.retention.index().policy().plans.deadline(reference),
        Some(Timestamp::from(at.as_secs() + DAY))
    );
}

#[tokio::test]
async fn superseded_without_history_ends_reference() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"replaced");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    world
        .retention
        .event_superseded(event.id, world.now(), false)
        .await
        .unwrap();
    assert!(world.refs(sha).await.is_empty());
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
    assert!(world.blob(sha).await.is_none());
}

#[tokio::test]
async fn refused_for_allowance_retries_when_usage_drops() {
    let world = world_with(
        ServerCapabilities::ALL,
        BlossomConfig {
            total_non_member_bytes: 15,
            refused_retry_min_secs: 60,
            ..config()
        },
    )
    .await;
    let author = Keys::generate();
    let (first, url) = world.source(b"0123456789");
    let filler = sized_note(&author, &url, 10);
    world
        .retention
        .event_served(&filler, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    let (refused, url) = world.source(b"abcdefghij");
    let waiting = sized_note(&author, &url, 10);
    world
        .retention
        .event_served(&waiting, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    assert_eq!(
        world
            .tick()
            .await
            .count(Attempt::RefusedAllowance(Pool::NonMember)),
        1
    );
    // Usage has not dropped: not re-examined.
    world.advance(120);
    assert_eq!(world.tick().await.refused_requeued, 0);
    // Release the filler; the refused blob is retained on a later tick.
    world
        .retention
        .event_held(filler.id, world.now())
        .await
        .unwrap();
    assert_eq!(world.tick().await.count(Attempt::Released), 1);
    assert!(!world.server.keeper_owns(first));
    world.advance(60); // The previous examination still observes the retry interval.
    let report = world.tick().await;
    assert_eq!(report.refused_requeued, 1);
    assert_eq!(report.count(Attempt::Reuploaded), 1);
    assert!(world.server.keeper_owns(refused));
    assert_eq!(
        world.blob(refused).await.unwrap().outcome,
        Outcome::Retained
    );
}

#[tokio::test]
async fn member_reference_migrates_charge_to_member_pool() {
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"migrating");
    let other = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&other, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.tick().await;
    assert_eq!(
        world.blob(sha).await.unwrap().charged,
        Some((Pool::NonMember, 9))
    );
    let maintainer = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&maintainer, &world.ctx(AuthorRole::Maintainer))
        .await
        .unwrap();
    assert_eq!(
        world.blob(sha).await.unwrap().charged,
        Some((Pool::Member, 9))
    );
    // And back when the member reason ends.
    world
        .retention
        .event_held(maintainer.id, world.now())
        .await
        .unwrap();
    assert_eq!(
        world.blob(sha).await.unwrap().charged,
        Some((Pool::NonMember, 9))
    );
    invariants::check(world.retention.index(), world.now()).await;
}

#[tokio::test]
async fn role_affects_pool_not_class() {
    let world = world(ServerCapabilities::ALL).await;
    let mut pools = Vec::new();
    for (index, role) in [
        AuthorRole::Other,
        AuthorRole::Member,
        AuthorRole::Maintainer,
    ]
    .into_iter()
    .enumerate()
    {
        let (sha, url) = world.source(&[index as u8; 4]);
        let event = EventBuilder::new(Kind::TextNote, "")
            .tags([Tag::parse(["imeta", &format!("url {url}"), "m image/png"]).unwrap()])
            .finalize(&Keys::generate())
            .unwrap();
        world
            .retention
            .event_served(&event, &world.ctx(role))
            .await
            .unwrap();
        world.tick().await;
        assert_eq!(world.refs(sha).await[0].class, "image");
        pools.push(world.blob(sha).await.unwrap().charged.unwrap().0);
    }
    assert_eq!(pools, vec![Pool::NonMember, Pool::Member, Pool::Member]);
    // A member's file metadata is not a release artifact.
    let (sha, url) = world.source(b"file metadata");
    let event = EventBuilder::new(Kind::from_u16(1063), "")
        .tags([
            Tag::parse(["x", &sha.to_hex()]).unwrap(),
            Tag::parse(["url", url.as_str()]).unwrap(),
        ])
        .finalize(&Keys::generate())
        .unwrap();
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Member))
        .await
        .unwrap();
    assert_eq!(world.refs(sha).await[0].class, "other");
}

#[tokio::test]
async fn author_held_releases_every_blob_of_the_author() {
    let world = world_with(
        ServerCapabilities::ALL,
        BlossomConfig {
            sweep_batch: 2,
            ..config()
        },
    )
    .await;
    let author = Keys::generate();
    let mut hashes = Vec::new();
    for index in 0..5u8 {
        let (sha, url) = world.source(&[index; 2]);
        let event = note(&author, url.as_str());
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        hashes.push(sha);
    }
    for _ in 0..3 {
        world.tick().await;
    }
    world
        .retention
        .author_held(author.public_key(), world.now())
        .await
        .unwrap();
    for _ in 0..3 {
        world.tick().await;
    }
    for sha in hashes {
        assert!(!world.server.keeper_owns(sha));
    }
}

#[tokio::test(start_paused = true)]
async fn immediate_attempt_runs_without_tick() {
    let world = world(ServerCapabilities::ALL).await;
    world.retention.set_immediate_attempts(true);
    let (sha, url) = world.source(b"right away");
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !world.server.keeper_owns(sha) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("retained without a tick");
}

#[tokio::test(start_paused = true)]
async fn tick_while_running_returns_busy() {
    let world = world(ServerCapabilities::ALL).await;
    let (_, url) = world.source(b"slow");
    world.server.inject(Fault::Hang { op: Op::Head });
    let event = note(&Keys::generate(), url.as_str());
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    let retention = world.retention.clone();
    let now = world.now();
    let running = tokio::spawn(async move { retention.tick(now).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while world.server.count(Op::Head) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(world.retention.tick(now).await.unwrap().busy);
    running.abort();
    let _ = running.await;
    assert!(!world.retention.tick(now).await.unwrap().busy);
}

#[tokio::test]
async fn index_of_another_keeper_is_refused() {
    let store: Arc<dyn BlobIndex> = Arc::new(MemoryIndex::new());
    world_on(
        Arc::new(FakeBlossomServer::new(
            Keys::generate(),
            ServerCapabilities::ALL,
        )),
        config(),
        store.clone(),
    )
    .await;
    let other = Arc::new(FakeBlossomServer::new(
        Keys::generate(),
        ServerCapabilities::ALL,
    ));
    let error = BlossomRetention::open(config(), other, store, Arc::new(SinglePlanResolver))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("keeper key must not change"));
}

#[tokio::test]
async fn tick_recovers_an_uncertain_transfer_after_lease_expiry() {
    use super::server::fake::{Fault, Op};
    use super::server::{BlossomError, Retryable};
    let world = world(ServerCapabilities::ALL).await;
    let (sha, url) = world.source(b"uncertain tick");
    let event = sized_note(&Keys::generate(), &url, 14);
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world.server.inject(Fault::Pass { op: Op::Head });
    world.server.fail(
        Op::Head,
        BlossomError::retryable(Retryable::Timeout, "verification failed", true),
    );
    assert_eq!(world.tick().await.count(Attempt::Backoff), 1);
    assert!(world.server.keeper_owns(sha));
    world.advance(super::index::LEASE_SECS);
    world.tick().await;
    assert_eq!(world.server.count(Op::Release), 0);
    assert_eq!(world.server.count(Op::Claim), 1);
    assert!(world.server.keeper_owns(sha));
    assert!(world
        .retention
        .index()
        .read(move |view| view.reservation(sha))
        .await
        .unwrap()
        .is_none());
}

// Force both pre-fix read/check operations to finish before either caller can
// initialize the keeper. Transactional initialization bypasses these reads.
struct InitialReadBarrier {
    store: Arc<dyn BlobIndex>,
    reads: std::sync::atomic::AtomicUsize,
    barrier: tokio::sync::Barrier,
}

#[async_trait::async_trait]
impl BlobIndex for InitialReadBarrier {
    async fn read(&self, op: index::ReadFn) -> anyhow::Result<index::Erased> {
        let result = self.store.read(op).await;
        if self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2 {
            self.barrier.wait().await;
        }
        result
    }

    async fn write(&self, op: index::WriteFn) -> anyhow::Result<index::Erased> {
        self.store.write(op).await
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.store.flush().await
    }
}

#[tokio::test]
async fn hardening_concurrent_keeper_initialization_has_one_winner() {
    for store in [
        Arc::new(MemoryIndex::new()) as Arc<dyn BlobIndex>,
        Arc::new(index::lmdb::LmdbIndex::open_temporary().unwrap()) as Arc<dyn BlobIndex>,
    ] {
        let gated: Arc<dyn BlobIndex> = Arc::new(InitialReadBarrier {
            store: store.clone(),
            reads: Default::default(),
            barrier: tokio::sync::Barrier::new(2),
        });
        let first = Arc::new(FakeBlossomServer::new(
            Keys::generate(),
            ServerCapabilities::ALL,
        ));
        let second = Arc::new(FakeBlossomServer::new(
            Keys::generate(),
            ServerCapabilities::ALL,
        ));
        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                BlossomRetention::open(
                    config(),
                    first.clone(),
                    gated.clone(),
                    Arc::new(SinglePlanResolver)
                ),
                BlossomRetention::open(
                    config(),
                    second.clone(),
                    gated,
                    Arc::new(SinglePlanResolver)
                ),
            )
        })
        .await
        .unwrap();
        let (winner, error) = match (a, b) {
            (Ok(_), Err(error)) => (first, error),
            (Err(error), Ok(_)) => (second, error),
            _ => panic!("exactly one keeper may initialize an index"),
        };
        assert!(error.to_string().contains("keeper key must not change"));
        let index = index::Index::new(store.clone(), index::IndexPolicy::default());
        assert_eq!(
            index.meta::<PublicKey>(index::meta::KEEPER).await.unwrap(),
            Some(winner.keeper())
        );
        assert_eq!(
            index.meta::<u32>(index::meta::VERSION).await.unwrap(),
            Some(INDEX_VERSION)
        );
        // Matching identities may reopen concurrently without replacing metadata.
        let (a, b) = tokio::join!(
            BlossomRetention::open(
                config(),
                winner.clone(),
                store.clone(),
                Arc::new(SinglePlanResolver)
            ),
            BlossomRetention::open(config(), winner, store, Arc::new(SinglePlanResolver)),
        );
        a.unwrap();
        b.unwrap();
    }
}

#[tokio::test]
async fn budget_tick_retains_authorized_logs_and_reclaims_only_borrowed_history() {
    use super::policy::budget::{BudgetPolicy, Shares, Usage};
    let cfg = BlossomConfig {
        budget_policy: Some(BudgetPolicy {
            total_bytes: 100,
            member_bytes: 0,
            non_member_bytes: 0,
            log_bytes: 100,
            artifact_bytes: 0,
            default_share: Shares {
                logs: 40,
                artifacts: 0,
            },
            repositories: Default::default(),
        }),
        ..config()
    };
    let world = world_with(ServerCapabilities::ALL, cfg).await;
    let author = Keys::generate();
    let mut a = world.ctx(AuthorRole::Other);
    a.repositories[0].identifier = "a".into();
    let mut b = a.clone();
    b.repositories[0].identifier = "b".into();
    let mut hashes = Vec::new();
    let mut events = Vec::new();
    for (n, size, ctx) in [
        (1, 40, &a),
        (2, 10, &a),
        (3, 20, &a),
        (4, 10, &b),
        (5, 30, &b),
    ] {
        let hash = world
            .server
            .user_upload(vec![n; size], author.public_key(), Some("text/plain"));
        let event = EventBuilder::new(Kind::from(9841), "")
            .tags([Tag::custom("logs", [keeper_url(&world, hash)])])
            .finalize(&author)
            .unwrap();
        world.retention.event_served(&event, ctx).await.unwrap();
        assert_eq!(world.refs(hash).await[0].class, "ci-log");
        // Kind and repository tags alone do not authorize CI allowance.
        for _ in 0..3 {
            world.tick().await;
        }
        assert!(!world.blob(hash).await.unwrap().ownership.is_owned());
        world
            .retention
            .index()
            .set_budget_run(
                event.id,
                CiRun {
                    id: format!("run-{n}"),
                    created_at: Timestamp::from(999000 + n as u64),
                    coordinator: author.public_key(),
                    allocation: None,
                    authorization: event.id,
                },
                world.now(),
            )
            .await
            .unwrap();
        for _ in 0..8 {
            world.tick().await;
            if world.blob(hash).await.unwrap().ownership.is_owned() {
                break;
            }
        }
        assert!(
            world.blob(hash).await.unwrap().ownership.is_owned(),
            "admit run {n}"
        );
        hashes.push(hash);
        events.push(event);
    }
    assert!(world.blob(hashes[0]).await.unwrap().ownership.is_owned());
    assert!(!world.blob(hashes[1]).await.unwrap().ownership.is_owned());
    assert!(world.blob(hashes[2]).await.unwrap().ownership.is_owned());
    let usage = world
        .retention
        .index()
        .read(|v| Ok(Usage::of(&v.budget_snapshot()?)))
        .await
        .unwrap();
    assert_eq!(usage.physical, 100);
    // Replaying the retired event cannot reclaim its former borrowed capacity.
    world.retention.event_served(&events[1], &a).await.unwrap();
    for _ in 0..3 {
        world.tick().await;
    }
    assert!(!world.blob(hashes[1]).await.unwrap().ownership.is_owned());
}

#[tokio::test]
async fn historical_ci_events_do_not_fetch_expired_blobs_live_or_in_backfill() {
    for backfill in [false, true] {
        let world = world(ServerCapabilities::ALL).await;
        world.advance(100 * DAY);
        let author = Keys::generate();
        let (hash, url) = world.source(b"expired CI artifact");
        let event = EventBuilder::new(Kind::from(9841), "")
            .custom_created_at(Timestamp::from(world.now().as_secs() - 61 * DAY))
            .tags([Tag::custom("artifact", [url.as_str()])])
            .finalize(&author)
            .unwrap();
        let ctx = world.ctx(AuthorRole::Other);
        if backfill {
            world.retention.backfill_begin(world.now()).await.unwrap();
            world
                .retention
                .backfill_apply(
                    vec![BackfillItem {
                        event: event.clone(),
                        ctx: ctx.clone(),
                        state: BackfillState::Served,
                    }],
                    None,
                )
                .await
                .unwrap();
        } else {
            world.retention.event_served(&event, &ctx).await.unwrap();
        }
        world.tick().await;
        assert_eq!(
            world.refs(hash).await[0].event_created_at,
            Some(event.created_at)
        );
        assert_eq!(world.refs(hash).await[0].class, "ci-artifact");
        assert!(!world.server.has(hash));
        assert!(world.server.ops().iter().all(|op| *op == Op::List));
        // An independent current reference still makes the shared hash wanted.
        let fresh = EventBuilder::new(Kind::from(9841), "")
            .custom_created_at(world.now())
            .tags([Tag::custom("artifact", [url.as_str()])])
            .finalize(&author)
            .unwrap();
        world.retention.event_served(&fresh, &ctx).await.unwrap();
        world.tick().await;
        assert!(world.server.has(hash));
    }
}

#[tokio::test]
async fn budget_source_lengths_keep_multiple_small_external_blobs_without_eviction() {
    use super::policy::budget::{BudgetPolicy, Shares, Usage};
    for (tag, class) in [("logs", "ci-log"), ("artifacts", "ci-artifact")] {
        let cfg = BlossomConfig {
            budget_policy: Some(BudgetPolicy {
                total_bytes: 100,
                member_bytes: 0,
                non_member_bytes: 0,
                log_bytes: 100,
                artifact_bytes: 100,
                default_share: Shares {
                    logs: 100,
                    artifacts: 100,
                },
                repositories: Default::default(),
            }),
            ..config()
        };
        let world = world_with(ServerCapabilities::ALL, cfg).await;
        let author = Keys::generate();
        let ctx = world.ctx(AuthorRole::Other);
        let mut hashes = Vec::new();
        for byte in [1, 2] {
            let (hash, url) = world.source(&[byte; 40]);
            let event = EventBuilder::new(Kind::from(9841), "")
                .tags([Tag::custom(tag, [url.to_string()])])
                .finalize(&author)
                .unwrap();
            world.retention.event_served(&event, &ctx).await.unwrap();
            assert_eq!(world.refs(hash).await[0].class, class);
            world
                .retention
                .index()
                .set_budget_run(
                    event.id,
                    CiRun {
                        id: event.id.to_hex(),
                        created_at: world.now(),
                        coordinator: author.public_key(),
                        allocation: None,
                        authorization: event.id,
                    },
                    world.now(),
                )
                .await
                .unwrap();
            for _ in 0..8 {
                world.tick().await;
                if world.blob(hash).await.unwrap().ownership.is_owned() {
                    break;
                }
            }
            assert!(world.blob(hash).await.unwrap().ownership.is_owned());
            hashes.push(hash);
        }
        for hash in hashes {
            assert!(world.blob(hash).await.unwrap().ownership.is_owned());
        }
        let usage = world
            .retention
            .index()
            .read(|view| Ok(Usage::of(&view.budget_snapshot()?)))
            .await
            .unwrap();
        assert_eq!(usage.physical, 80);
        let calls = world.server.calls();
        assert!(calls.iter().any(|call| call.op == Op::HeadSource));
        assert!(calls.iter().any(|call| call.op == Op::FetchSource));
        assert!(!calls
            .iter()
            .any(|call| matches!(call.op, Op::Mirror | Op::Release)));
    }
}

#[tokio::test]
async fn budget_source_hints_cannot_bypass_transfer_limits_or_outbound_policy() {
    use super::policy::budget::{BudgetPolicy, Shares};
    use super::server::fake::FakeSource;
    // A lying size, missing Content-Length, and forbidden address must all
    // fail closed under a pool far smaller than the unknown-size class cap.
    for (advertised, allow_source) in [(Some(1), true), (None, true), (Some(40), false)] {
        let cfg = BlossomConfig {
            allow_non_global_targets: allow_source,
            budget_policy: Some(BudgetPolicy {
                total_bytes: 100,
                member_bytes: 0,
                non_member_bytes: 0,
                log_bytes: 100,
                artifact_bytes: 0,
                default_share: Shares {
                    logs: 100,
                    artifacts: 0,
                },
                repositories: Default::default(),
            }),
            ..config()
        };
        let world = world_with(ServerCapabilities::ALL, cfg).await;
        let author = Keys::generate();
        let bytes = Bytes::from(vec![7; 40]);
        let hash = Sha256::digest(&bytes);
        let url = Url::parse(&format!("http://127.0.0.1/{hash}.txt")).unwrap();
        world.server.add_source_with(
            url.clone(),
            FakeSource::Bytes {
                bytes,
                content_length: Some(advertised),
            },
        );
        let event = EventBuilder::new(Kind::from(9841), "")
            .tags([Tag::custom("logs", [url.to_string()])])
            .finalize(&author)
            .unwrap();
        world
            .retention
            .event_served(&event, &world.ctx(AuthorRole::Other))
            .await
            .unwrap();
        world
            .retention
            .index()
            .set_budget_run(
                event.id,
                CiRun {
                    id: event.id.to_hex(),
                    created_at: world.now(),
                    coordinator: author.public_key(),
                    allocation: None,
                    authorization: event.id,
                },
                world.now(),
            )
            .await
            .unwrap();
        for _ in 0..8 {
            world.tick().await;
        }
        assert!(!world.blob(hash).await.unwrap().ownership.is_owned());
        let calls = world.server.calls();
        assert!(!calls
            .iter()
            .any(|call| matches!(call.op, Op::Upload | Op::Mirror | Op::Release)));
        if !allow_source {
            assert!(!calls.iter().any(|call| call.op == Op::HeadSource));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn budget_source_probe_timeout_defers_without_reserving_and_retries() {
    use super::policy::budget::{BudgetPolicy, Shares, Usage};
    let cfg = BlossomConfig {
        budget_policy: Some(BudgetPolicy {
            total_bytes: 100,
            member_bytes: 0,
            non_member_bytes: 0,
            log_bytes: 100,
            artifact_bytes: 0,
            default_share: Shares {
                logs: 100,
                artifacts: 0,
            },
            repositories: Default::default(),
        }),
        ..config()
    };
    let world = world_with(ServerCapabilities::ALL, cfg).await;
    let author = Keys::generate();
    let (hash, url) = world.source(&[1; 40]);
    let event = EventBuilder::new(Kind::from(9841), "")
        .tags([Tag::custom("logs", [url.to_string()])])
        .finalize(&author)
        .unwrap();
    world
        .retention
        .event_served(&event, &world.ctx(AuthorRole::Other))
        .await
        .unwrap();
    world
        .retention
        .index()
        .set_budget_run(
            event.id,
            CiRun {
                id: event.id.to_hex(),
                created_at: world.now(),
                coordinator: author.public_key(),
                allocation: None,
                authorization: event.id,
            },
            world.now(),
        )
        .await
        .unwrap();
    world.server.inject(Fault::Hang { op: Op::HeadSource });
    world.tick().await;
    assert!(!world.blob(hash).await.unwrap().ownership.is_owned());
    let usage = world
        .retention
        .index()
        .read(|view| Ok(Usage::of(&view.budget_snapshot()?)))
        .await
        .unwrap();
    assert_eq!(usage.physical, 0);
    for _ in 0..8 {
        world.tick().await;
        if world.blob(hash).await.unwrap().ownership.is_owned() {
            break;
        }
    }
    assert!(world.blob(hash).await.unwrap().ownership.is_owned());
}
