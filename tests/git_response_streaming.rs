//! Integration coverage for Git Smart HTTP response streaming.

use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use clap::Parser;
use http_body_util::BodyExt;
use hyper::body::{Bytes, Frame};
use ngit_grasp::config::Config;
use ngit_grasp::git::handlers::{handle_info_refs, handle_receive_pack};
use ngit_grasp::git::protocol::GitService;
use ngit_grasp::git::storage::{FamilyKey, LocalGitStorage};
use ngit_grasp::git::sync::{
    process_newly_available_git_data, PurgatoryPromotionHooks, PurgatorySaveContext,
};
use ngit_grasp::grasp06::endpoint::PrsUrl;
use ngit_grasp::grasp06::paths::prs_repo_path;
use ngit_grasp::grasp06::receive::{handle_prs_receive_pack, new_repo_init_locks};
use ngit_grasp::nostr::builder::Nip34WritePolicy;
use ngit_grasp::nostr::lifecycle::{
    HoldingStore, ReplaceableHistoryStore, RepositoryLifecycle, Tombstones,
};
use ngit_grasp::nostr::SharedDatabase;
use ngit_grasp::purgatory::promotion_hooks::NostrPurgatoryPromotionHooks;
use ngit_grasp::purgatory::Purgatory;
use ngit_grasp::sync::rejected_index::RejectedEventsIndex;
use nostr_database::error::Error as DatabaseError;
use nostr_sdk::prelude::LocalRelayBuilder;
use nostr_sdk::prelude::*;
use tokio::sync::Semaphore;
use tokio::time::timeout;

static PATH_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
struct FailingSaveDatabase {
    inner: SharedDatabase,
    reported_status: Option<SaveEventStatus>,
}

impl FailingSaveDatabase {
    fn new() -> Self {
        Self {
            inner: Arc::new(nostr_memory::MemoryDatabase::unbounded()),
            reported_status: None,
        }
    }
}

impl NostrDatabase for FailingSaveDatabase {
    fn backend(&self) -> &'static str {
        "failing-save-test"
    }

    fn features(&self) -> Features {
        self.inner.features()
    }

    fn save_event<'a>(
        &'a self,
        _event: &'a Event,
    ) -> Pin<Box<dyn Future<Output = Result<SaveEventStatus, DatabaseError>> + Send + 'a>> {
        Box::pin(async move {
            match self.reported_status {
                Some(status) => Ok(status),
                None => Err(DatabaseError::other(std::io::Error::other(
                    "injected save failure",
                ))),
            }
        })
    }

    fn check_id<'a>(
        &'a self,
        event_id: &'a EventId,
    ) -> Pin<Box<dyn Future<Output = Result<DatabaseEventStatus, DatabaseError>> + Send + 'a>> {
        self.inner.check_id(event_id)
    }

    fn event_by_id<'a>(
        &'a self,
        event_id: &'a EventId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Event>, DatabaseError>> + Send + 'a>> {
        self.inner.event_by_id(event_id)
    }

    fn count(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<usize, DatabaseError>> + Send + '_>> {
        self.inner.count(filter)
    }

    fn query(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<Event>, DatabaseError>> + Send + '_>> {
        self.inner.query(filter)
    }

    fn delete(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<(), DatabaseError>> + Send + '_>> {
        self.inner.delete(filter)
    }

    fn wipe(&self) -> Pin<Box<dyn Future<Output = Result<(), DatabaseError>> + Send + '_>> {
        self.inner.wipe()
    }
}

struct PathOverride {
    original: Option<std::ffi::OsString>,
}

impl PathOverride {
    fn prepend(dir: &Path) -> Self {
        let original = std::env::var_os("PATH");
        let mut paths = vec![dir.to_path_buf()];
        if let Some(existing) = original.as_ref() {
            paths.extend(std::env::split_paths(existing));
        }
        let joined = std::env::join_paths(paths).expect("join PATH entries");
        std::env::set_var("PATH", joined);
        Self { original }
    }
}

impl Drop for PathOverride {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            std::env::set_var("PATH", original);
        } else {
            std::env::remove_var("PATH");
        }
    }
}

#[tokio::test]
async fn receive_pack_response_streams_stdout_before_subprocess_exit() {
    let _env_lock = PATH_ENV_LOCK.lock().await;

    let fake_bin = tempfile::tempdir().expect("fake git bin tempdir");
    write_fake_git(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());

    let repo = tempfile::tempdir().expect("repo tempdir");
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let relay = LocalRelayBuilder::default().build();
    let purgatory = Arc::new(Purgatory::new(git_data.path().to_path_buf()));
    let owner_pubkey = "0".repeat(64);
    let request_body = receive_pack_request_body();

    let response = handle_receive_pack(
        repo.path().to_path_buf(),
        request_body,
        database,
        relay,
        "streaming-test",
        &owner_pubkey,
        purgatory,
        git_data.path().to_str().expect("utf-8 temp path"),
        None,
        None,
        None,
        None,
    )
    .await
    .expect("receive-pack handler should start fake subprocess");

    let mut body = response.into_body();

    let first = timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("first stdout chunk should arrive before fake git exits")
        .expect("body should still be open")
        .expect("first frame should not be an HTTP body error");
    let first = frame_data(first);
    assert!(
        !first.is_empty(),
        "first progress frame should contain data"
    );

    let no_second_yet = timeout(Duration::from_millis(250), body.frame()).await;
    assert!(
        no_second_yet.is_err(),
        "body produced another frame while fake git was still sleeping; \
         this test needs the first frame to be observed before subprocess EOF"
    );

    let mut streamed = first.to_vec();
    loop {
        let frame = timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("remaining stdout should arrive after fake git wakes");
        let Some(frame) = frame else {
            break;
        };
        streamed.extend_from_slice(
            &frame
                .expect("remaining frame should not be an HTTP body error")
                .into_data()
                .expect("remaining frame should contain data"),
        );
    }
    assert_eq!(streamed, b"first-progress\nsecond-progress\n");
}

#[tokio::test]
async fn receive_pack_nonzero_exit_replaces_terminal_flush_with_error() {
    let _env_lock = PATH_ENV_LOCK.lock().await;
    let fake_bin = tempfile::tempdir().expect("fake git bin tempdir");
    write_fake_git_with_terminal_flush_failure(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());

    let keys = Keys::generate();
    let identifier = "failed-receive-pack";
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let repo_path = git_data
        .path()
        .join(keys.public_key().to_bech32().expect("encode owner npub"))
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).expect("create fake bare repo path");
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());

    let response = handle_receive_pack(
        repo_path,
        receive_pack_request_body(),
        database,
        LocalRelayBuilder::default().build(),
        identifier,
        &keys.public_key().to_hex(),
        Arc::new(Purgatory::new(git_data.path())),
        git_data.path().to_str().expect("utf-8 temp path"),
        None,
        None,
        None,
        None,
    )
    .await
    .expect("receive-pack handler should start fake subprocess");

    let streamed = response
        .into_body()
        .collect()
        .await
        .expect("collect failed receive-pack response")
        .to_bytes();
    assert!(!streamed.ends_with(b"0000"));
    assert!(streamed
        .windows(b"\x03ERR git receive-pack failed".len())
        .any(|window| window == b"\x03ERR git receive-pack failed"));
}

#[derive(Clone)]
struct BlockingAnnouncementPromotion {
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

#[async_trait]
impl PurgatoryPromotionHooks for BlockingAnnouncementPromotion {
    async fn before_announcement_promote(&self, _event: &Event, _identifier: &str) {
        self.entered.add_permits(1);
        self.release
            .acquire()
            .await
            .expect("promotion release semaphore should remain open")
            .forget();
    }
}

#[derive(Clone)]
struct ReplaceAnnouncementBeforeSave {
    database: SharedDatabase,
    replacement: Event,
}

#[derive(Clone)]
struct BlockAnnouncementPromotion;

#[async_trait]
impl PurgatoryPromotionHooks for BlockAnnouncementPromotion {
    async fn announcement_promotion_blocked(&self, _event: &Event) -> bool {
        true
    }
}

#[async_trait]
impl PurgatoryPromotionHooks for ReplaceAnnouncementBeforeSave {
    async fn before_event_saved(&self, _event: &Event, context: PurgatorySaveContext) {
        if context == PurgatorySaveContext::Announcement {
            self.database
                .save_event(&self.replacement)
                .await
                .expect("save preferred replacement before candidate");
        }
    }
}

#[tokio::test]
async fn receive_pack_terminal_flush_waits_for_purgatory_promotion() {
    let _env_lock = PATH_ENV_LOCK.lock().await;

    let fake_bin = tempfile::tempdir().expect("fake git bin tempdir");
    write_fake_git_with_terminal_flush(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());

    let keys = Keys::generate();
    let owner_npub = keys.public_key().to_bech32().expect("encode owner npub");
    let identifier = "push-readiness";
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let repo_path = git_data
        .path()
        .join(&owner_npub)
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).expect("create fake bare repo path");

    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let relay = LocalRelayBuilder::default().build();
    let purgatory = Arc::new(Purgatory::new(git_data.path().to_path_buf()));
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags(vec![Tag::identifier(identifier)])
        .finalize(&keys)
        .expect("build announcement");
    purgatory.add_announcement(
        announcement.clone(),
        identifier.to_string(),
        keys.public_key(),
        repo_path.clone(),
        HashSet::new(),
    );

    let entered = Arc::new(Semaphore::new(0));
    // This isolated protocol test starts at the persistence-retry boundary.
    // Real object-arrival eligibility is covered in promotion_durability.
    assert!(purgatory.mark_promotion_in_flight(announcement.id, identifier, &repo_path));
    let release = Arc::new(Semaphore::new(0));
    let hooks = BlockingAnnouncementPromotion {
        entered: entered.clone(),
        release: release.clone(),
    };

    let response = handle_receive_pack(
        repo_path,
        receive_pack_request_body(),
        database.clone(),
        relay,
        identifier,
        &keys.public_key().to_hex(),
        purgatory,
        git_data.path().to_str().expect("utf-8 temp path"),
        None,
        None,
        Some(Arc::new(hooks)),
        None,
    )
    .await
    .expect("receive-pack handler should start fake subprocess");

    let mut body = response.into_body();
    let first = timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("receive-pack progress should stream before promotion")
        .expect("body should contain progress")
        .expect("progress frame should not be an HTTP body error");
    let mut streamed = frame_data(first).to_vec();

    timeout(Duration::from_secs(3), entered.acquire())
        .await
        .expect("post-push promotion hook should run")
        .expect("promotion semaphore should remain open")
        .forget();

    let before_save = database
        .query(Filter::new().id(announcement.id))
        .await
        .expect("query announcement before promotion");
    assert!(
        before_save.is_empty(),
        "announcement must not be queryable while promotion is blocked"
    );

    while let Ok(Some(frame)) = timeout(Duration::from_millis(25), body.frame()).await {
        streamed.extend_from_slice(
            &frame
                .expect("progress frame should not be an HTTP body error")
                .into_data()
                .expect("progress frame should contain data"),
        );
    }
    assert!(
        !streamed.ends_with(b"0000"),
        "receive-pack terminal flush must remain hidden while promotion is blocked"
    );

    let keepalive = timeout(Duration::from_secs(6), body.frame())
        .await
        .expect("sideband keepalive should arrive during blocked promotion")
        .expect("body should remain open while promotion is blocked")
        .expect("keepalive should not be an HTTP body error");
    streamed.extend_from_slice(
        &keepalive
            .into_data()
            .expect("keepalive frame should contain data"),
    );
    assert!(
        streamed
            .windows(b"GRASP is finalizing the push\n".len())
            .any(|window| window == b"GRASP is finalizing the push\n"),
        "blocked post-push processing should emit sideband progress"
    );
    assert!(
        !streamed.ends_with(b"0000"),
        "keepalive must not expose the terminal flush"
    );

    release.add_permits(1);

    loop {
        let frame = timeout(Duration::from_secs(1), body.frame())
            .await
            .expect("response should finish after promotion is released");
        let Some(frame) = frame else {
            break;
        };
        streamed.extend_from_slice(
            &frame
                .expect("terminal frame should not be an HTTP body error")
                .into_data()
                .expect("terminal frame should contain data"),
        );
    }

    assert!(
        streamed.starts_with(b"first-progress\nsecond-progress\n"),
        "git progress should remain at the start of the response"
    );
    assert!(
        streamed.ends_with(b"0000"),
        "terminal flush should remain the final client-visible bytes"
    );
    let after_save = database
        .query(Filter::new().id(announcement.id))
        .await
        .expect("query announcement after promotion");
    assert_eq!(
        after_save.len(),
        1,
        "announcement must be queryable before push success is exposed"
    );
}

#[tokio::test]
async fn announcement_save_error_retains_event_for_retry() {
    let keys = Keys::generate();
    let owner_npub = keys.public_key().to_bech32().expect("encode owner npub");
    let identifier = "promotion-save-error";
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let repo_path = git_data
        .path()
        .join(owner_npub)
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).expect("create fake bare repo path");

    let database: SharedDatabase = Arc::new(FailingSaveDatabase::new());
    let purgatory = Purgatory::new(git_data.path().to_path_buf());
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags(vec![Tag::identifier(identifier)])
        .finalize(&keys)
        .expect("build announcement");
    purgatory.add_announcement(
        announcement.clone(),
        identifier.to_string(),
        keys.public_key(),
        repo_path.clone(),
        HashSet::new(),
    );

    assert!(purgatory.mark_promotion_in_flight(announcement.id, identifier, &repo_path));
    let result = process_newly_available_git_data(
        &repo_path,
        &HashSet::new(),
        &database,
        None,
        &purgatory,
        git_data.path(),
        None,
    )
    .await
    .expect("promotion processing should report save failure in its result");

    assert_eq!(result.announcements_released, 0);
    assert_eq!(result.errors.len(), 1);
    assert_eq!(
        purgatory
            .find_announcement(&keys.public_key(), identifier)
            .map(|entry| entry.event.id),
        Some(announcement.id)
    );
    assert!(purgatory.has_pending_events(identifier));
    assert_eq!(purgatory.sync_queue_size(), 1);
}

#[tokio::test]
async fn deletion_gate_recheck_blocks_stale_announcement_promotion() {
    let keys = Keys::generate();
    let owner_npub = keys.public_key().to_bech32().expect("encode owner npub");
    let identifier = "promotion-deletion-gate";
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let repo_path = git_data
        .path()
        .join(owner_npub)
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).expect("create fake bare repo path");

    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let purgatory = Purgatory::new(git_data.path().to_path_buf());
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags(vec![Tag::identifier(identifier)])
        .finalize(&keys)
        .expect("build announcement");
    purgatory.add_announcement(
        announcement.clone(),
        identifier.to_string(),
        keys.public_key(),
        repo_path.clone(),
        HashSet::new(),
    );

    let result = process_newly_available_git_data(
        &repo_path,
        &HashSet::new(),
        &database,
        None,
        &purgatory,
        git_data.path(),
        Some(&BlockAnnouncementPromotion),
    )
    .await
    .expect("promotion processing should report the deletion gate rejection");

    assert_eq!(result.announcements_released, 0);
    assert_eq!(result.errors.len(), 1);
    assert!(database
        .event_by_id(&announcement.id)
        .await
        .expect("query blocked announcement")
        .is_none());
    assert!(purgatory
        .find_announcement(&keys.public_key(), identifier)
        .is_none());
}

fn pending_announcement_fixture() -> (tempfile::TempDir, std::path::PathBuf, Purgatory, Event) {
    let git_data = tempfile::tempdir().unwrap();
    let keys = Keys::generate();
    let identifier = "exact-persistence";
    let repo_path = git_data
        .path()
        .join(keys.public_key().to_bech32().unwrap())
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).unwrap();
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags([Tag::identifier(identifier)])
        .finalize(&keys)
        .unwrap();
    let purgatory = Purgatory::new(git_data.path());
    purgatory.add_announcement(
        announcement.clone(),
        identifier.to_string(),
        keys.public_key(),
        repo_path.clone(),
        HashSet::new(),
    );
    assert!(purgatory.mark_promotion_in_flight(announcement.id, identifier, &repo_path));
    (git_data, repo_path, purgatory, announcement)
}

#[tokio::test]
async fn repeated_database_failures_preserve_generation_and_increase_retry_backoff() {
    let (git_data, repo_path, purgatory, announcement) = pending_announcement_fixture();
    let database: SharedDatabase = Arc::new(FailingSaveDatabase::new());
    let identifier = "exact-persistence";
    purgatory.enqueue_sync_immediate(identifier);
    for (attempt, seconds) in [20, 40, 80, 120, 120].into_iter().enumerate() {
        let generation = {
            let mut entry = purgatory.sync_queue().get_mut(identifier).unwrap();
            entry.next_attempt = std::time::Instant::now();
            entry.in_progress = true;
            entry.generation
        };
        let result = process_newly_available_git_data(
            &repo_path,
            &HashSet::new(),
            &database,
            None,
            &purgatory,
            git_data.path(),
            None,
        )
        .await
        .unwrap();
        assert!(!result.errors.is_empty());
        assert!(purgatory.contains_event(&announcement.id));
        let mut entry = purgatory.sync_queue().get_mut(identifier).unwrap();
        assert_eq!(
            entry.generation, generation,
            "a retry failure is not new work"
        );
        entry.on_sync_complete();
        assert_eq!(entry.attempt_count, attempt as u32 + 1);
        assert_eq!(entry.backoff(), Duration::from_secs(seconds));
        assert!(
            entry
                .next_attempt
                .saturating_duration_since(std::time::Instant::now())
                >= Duration::from_secs(seconds - 1)
        );
    }
}

#[tokio::test]
async fn reported_success_or_duplicate_cannot_release_an_absent_event() {
    use ngit_grasp::nostr::persistence::{EventPersistence, SaveContext};
    for status in [
        SaveEventStatus::Success,
        SaveEventStatus::Rejected(RejectedReason::Duplicate),
    ] {
        let (git_data, repo_path, purgatory, announcement) = pending_announcement_fixture();
        let database: SharedDatabase = Arc::new(FailingSaveDatabase {
            inner: Arc::new(nostr_memory::MemoryDatabase::unbounded()),
            reported_status: Some(status),
        });
        let result = process_newly_available_git_data(
            &repo_path,
            &HashSet::new(),
            &database,
            None,
            &purgatory,
            git_data.path(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.announcements_released, 0);
        assert!(!result.errors.is_empty());
        assert!(purgatory.contains_event(&announcement.id));
        assert!(purgatory.has_promotion_retry("exact-persistence"));
        assert!(
            EventPersistence::new(&database)
                .save_accepted_event(&announcement, SaveContext::HotCacheReprocess)
                .await
                .is_err(),
            "hot-cache persistence must verify the exact ID too"
        );
    }
}

#[tokio::test]
async fn exact_duplicate_is_released_once_without_losing_idempotence() {
    let (git_data, repo_path, purgatory, announcement) = pending_announcement_fixture();
    let inner: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    inner.save_event(&announcement).await.unwrap();
    let database: SharedDatabase = Arc::new(FailingSaveDatabase {
        inner,
        reported_status: Some(SaveEventStatus::Rejected(RejectedReason::Duplicate)),
    });
    for expected_releases in [1, 0] {
        let result = process_newly_available_git_data(
            &repo_path,
            &HashSet::new(),
            &database,
            None,
            &purgatory,
            git_data.path(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result.announcements_released, expected_releases);
        assert!(result.errors.is_empty());
    }
    assert!(!purgatory.contains_event(&announcement.id));
    assert!(!purgatory.has_promotion_retry("exact-persistence"));
}

#[tokio::test]
async fn replaced_event_is_not_a_successful_direct_finalization() {
    use ngit_grasp::nostr::persistence::{AcceptedEventSaveOutcome, EventPersistence, SaveContext};
    let (_git_data, _repo_path, _purgatory, announcement) = pending_announcement_fixture();
    let database: SharedDatabase = Arc::new(FailingSaveDatabase {
        inner: Arc::new(nostr_memory::MemoryDatabase::unbounded()),
        reported_status: Some(SaveEventStatus::Rejected(RejectedReason::Replaced)),
    });
    let persistence = EventPersistence::new(&database);
    assert_eq!(
        persistence
            .save_accepted_event(&announcement, SaveContext::RelaySync)
            .await
            .unwrap(),
        AcceptedEventSaveOutcome::Replaced
    );
    assert!(persistence
        .save_accepted_event(&announcement, SaveContext::DirectWritePolicyFinalization)
        .await
        .is_err());
}

#[tokio::test]
async fn receive_pack_reports_failure_when_exact_announcement_is_rejected() {
    let _env_lock = PATH_ENV_LOCK.lock().await;

    let fake_bin = tempfile::tempdir().expect("fake git bin tempdir");
    write_fake_git_with_terminal_flush(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());

    let keys = Keys::generate();
    let owner_npub = keys.public_key().to_bech32().expect("encode owner npub");
    let identifier = "push-promotion-rejected";
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let repo_path = git_data
        .path()
        .join(&owner_npub)
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(&repo_path).expect("create fake bare repo path");

    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let relay = LocalRelayBuilder::default().build();
    let purgatory = Arc::new(Purgatory::new(git_data.path().to_path_buf()));
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "candidate")
        .tags(vec![Tag::identifier(identifier)])
        .custom_created_at(Timestamp::from_secs(1_000))
        .finalize(&keys)
        .expect("build candidate announcement");
    let replacement = EventBuilder::new(Kind::GitRepoAnnouncement, "replacement")
        .tags(vec![Tag::identifier(identifier)])
        .custom_created_at(Timestamp::from_secs(1_001))
        .finalize(&keys)
        .expect("build preferred replacement announcement");
    purgatory.add_announcement(
        announcement.clone(),
        identifier.to_string(),
        keys.public_key(),
        repo_path.clone(),
        HashSet::new(),
    );

    let hooks = ReplaceAnnouncementBeforeSave {
        database: database.clone(),
        replacement: replacement.clone(),
    };
    // The fake subprocess has no object database. Start at the exact
    // persistence-retry boundary, as the other isolated promotion tests do.
    assert!(purgatory.mark_promotion_in_flight(announcement.id, identifier, &repo_path));
    let response = handle_receive_pack(
        repo_path,
        receive_pack_request_body(),
        database.clone(),
        relay,
        identifier,
        &keys.public_key().to_hex(),
        purgatory.clone(),
        git_data.path().to_str().expect("utf-8 temp path"),
        None,
        None,
        Some(Arc::new(hooks)),
        None,
    )
    .await
    .expect("receive-pack handler should start fake subprocess");

    let mut body = response.into_body();
    let mut streamed = Vec::new();
    while let Some(frame) = timeout(Duration::from_secs(4), body.frame())
        .await
        .expect("response should finish after rejected promotion")
    {
        streamed.extend_from_slice(
            &frame
                .expect("response frame should not be an HTTP body error")
                .into_data()
                .expect("response frame should contain data"),
        );
    }

    assert!(!streamed.ends_with(b"0000"));
    assert!(streamed
        .windows(b"\x03ERR GRASP finalization failed".len())
        .any(|window| window == b"\x03ERR GRASP finalization failed"));
    assert!(database
        .event_by_id(&announcement.id)
        .await
        .expect("query candidate")
        .is_none());
    assert_eq!(
        database
            .event_by_id(&replacement.id)
            .await
            .expect("query replacement"),
        Some(replacement)
    );
    assert!(purgatory
        .find_announcement(&keys.public_key(), identifier)
        .is_none());
}

#[tokio::test]
async fn prs_nonzero_exit_replaces_terminal_flush_with_error() {
    let _env_lock = PATH_ENV_LOCK.lock().await;
    let fake_bin = tempfile::tempdir().unwrap();
    write_fake_git_with_terminal_flush_failure(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());
    let keys = Keys::generate();
    let git_data = tempfile::tempdir().unwrap();
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let purgatory = Arc::new(Purgatory::new(git_data.path()));
    let repo_init_locks = new_repo_init_locks();
    let write_policy = Arc::new(test_write_policy(
        database.clone(),
        purgatory.clone(),
        repo_init_locks.clone(),
        git_data.path(),
    ));
    let prs = PrsUrl {
        submitter: keys.public_key(),
        identifier: "failed-prs".to_string(),
        subpath: "git-receive-pack".to_string(),
    };
    let response = handle_prs_receive_pack(
        &prs,
        receive_pack_request_body(),
        database,
        LocalRelayBuilder::default().build(),
        purgatory,
        write_policy,
        Arc::new(RejectedEventsIndex::new(
            Duration::from_secs(120),
            Duration::from_secs(7 * 24 * 60 * 60),
        )),
        git_data.path().to_str().unwrap(),
        None,
        repo_init_locks,
        "streaming-test.example",
        None,
    )
    .await
    .unwrap();
    let streamed = timeout(Duration::from_secs(5), response.into_body().collect())
        .await
        .expect("failed PR push must finish")
        .unwrap()
        .to_bytes();
    assert!(!streamed.ends_with(b"0000"));
    assert!(streamed
        .windows(b"\x03ERR git receive-pack failed".len())
        .any(|window| window == b"\x03ERR git receive-pack failed"));
}

#[tokio::test]
async fn prs_receive_pack_streams_stdout_before_cleanup_removes_empty_repo() {
    let _env_lock = PATH_ENV_LOCK.lock().await;

    let fake_bin = tempfile::tempdir().expect("fake git bin tempdir");
    write_fake_git_with_terminal_flush(fake_bin.path());
    let _path = PathOverride::prepend(fake_bin.path());

    let keys = Keys::generate();
    let git_data = tempfile::tempdir().expect("git data tempdir");
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let relay = LocalRelayBuilder::default().build();
    let purgatory = Arc::new(Purgatory::new(git_data.path().to_path_buf()));
    let repo_init_locks = new_repo_init_locks();
    let write_policy = Arc::new(test_write_policy(
        database.clone(),
        purgatory.clone(),
        repo_init_locks.clone(),
        git_data.path(),
    ));
    let rejected_events_index = Arc::new(RejectedEventsIndex::new(
        Duration::from_secs(120),
        Duration::from_secs(7 * 24 * 60 * 60),
    ));
    let prs = PrsUrl {
        submitter: keys.public_key(),
        identifier: "prs-streaming-cleanup".to_string(),
        subpath: "git-receive-pack".to_string(),
    };
    let repo_path = prs_repo_path(git_data.path(), &prs.submitter.to_hex(), &prs.identifier);

    let response = handle_prs_receive_pack(
        &prs,
        receive_pack_request_body(),
        database,
        relay,
        purgatory,
        write_policy,
        rejected_events_index,
        git_data.path().to_str().expect("utf-8 temp path"),
        None,
        repo_init_locks,
        "streaming-test.example",
        None,
    )
    .await
    .expect("/prs/ receive-pack handler should start fake subprocess");

    assert!(
        repo_path.exists(),
        "/prs/ repo should exist while fake receive-pack is in flight"
    );

    let mut body = response.into_body();

    let first = timeout(Duration::from_secs(1), body.frame())
        .await
        .expect("first /prs/ stdout chunk should arrive before fake git exits")
        .expect("/prs/ body should still be open")
        .expect("first /prs/ frame should not be an HTTP body error");
    let mut streamed = frame_data(first).to_vec();
    assert!(
        b"first-progress\n".starts_with(&streamed),
        "the four-byte terminal look-behind may split the first progress chunk"
    );

    assert!(
        repo_path.exists(),
        "/prs/ cleanup must not remove the repo before receive-pack exits"
    );

    let no_second_yet = timeout(Duration::from_millis(250), body.frame()).await;
    assert!(
        no_second_yet.is_err(),
        "/prs/ body produced another frame while fake git was still sleeping; \
         this test needs the first frame to be observed before subprocess EOF"
    );

    loop {
        let frame = timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("remaining /prs/ stdout should arrive after fake git wakes");
        let Some(frame) = frame else {
            break;
        };
        streamed.extend_from_slice(
            &frame
                .expect("remaining /prs/ frame should not be an HTTP body error")
                .into_data()
                .expect("remaining /prs/ frame should contain data"),
        );
    }
    assert!(streamed.starts_with(b"first-progress\nsecond-progress\n"));
    assert!(streamed
        .windows(b"\x03ERR GRASP finalization failed".len())
        .any(|window| window == b"\x03ERR GRASP finalization failed"));

    assert!(
        !repo_path.exists(),
        "/prs/ cleanup should remove zero-ref repo after receive-pack exits"
    );
}

/// A loopback-only transport around the production receive-pack handlers.
/// Unlike TestRelay, this fixture can inject main-database save failures without
/// exposing a fault-injection switch in the deployed binary.
struct ReceivePackServer {
    url: String,
    task: Option<tokio::task::JoinHandle<()>>,
}

struct ReceivePackContext {
    repo: PathBuf,
    root: PathBuf,
    owner: PublicKey,
    identifier: String,
    prs: bool,
    database: SharedDatabase,
    purgatory: Arc<Purgatory>,
}

impl ReceivePackServer {
    async fn start(ctx: ReceivePackContext) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/test.git", listener.local_addr().unwrap());
        let locks = new_repo_init_locks();
        let policy = Arc::new(test_write_policy(
            ctx.database.clone(),
            ctx.purgatory.clone(),
            locks.clone(),
            &ctx.root,
        ));
        let relay = LocalRelayBuilder::default().build();
        let rejected = Arc::new(RejectedEventsIndex::new(
            Duration::from_secs(120),
            Duration::from_secs(604800),
        ));
        let hooks = Arc::new(NostrPurgatoryPromotionHooks::git_push(
            policy.clone(),
            rejected.clone(),
            Some(relay.clone()),
        ));
        let ctx = Arc::new(ctx);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let ctx = ctx.clone();
                let policy = policy.clone();
                let locks = locks.clone();
                let relay = relay.clone();
                let rejected = rejected.clone();
                let hooks = hooks.clone();
                connections.spawn(async move {
                    let service = hyper::service::service_fn(
                        move |request: hyper::Request<hyper::body::Incoming>| {
                            let ctx = ctx.clone();
                            let policy = policy.clone();
                            let locks = locks.clone();
                            let relay = relay.clone();
                            let rejected = rejected.clone();
                            let hooks = hooks.clone();
                            async move {
                                let response = if request.method() == hyper::Method::GET {
                                    handle_info_refs(
                                        ctx.repo.clone(),
                                        GitService::ReceivePack,
                                        None,
                                    )
                                    .await
                                    .unwrap()
                                } else {
                                    let body =
                                        request.into_body().collect().await.unwrap().to_bytes();
                                    if ctx.prs {
                                        let prs = PrsUrl {
                                            submitter: ctx.owner,
                                            identifier: ctx.identifier.clone(),
                                            subpath: "git-receive-pack".into(),
                                        };
                                        handle_prs_receive_pack(
                                            &prs,
                                            body,
                                            ctx.database.clone(),
                                            relay,
                                            ctx.purgatory.clone(),
                                            policy,
                                            rejected,
                                            ctx.root.to_str().unwrap(),
                                            None,
                                            locks,
                                            "streaming-test.example",
                                            None,
                                        )
                                        .await
                                        .unwrap()
                                    } else {
                                        handle_receive_pack(
                                            ctx.repo.clone(),
                                            body,
                                            ctx.database.clone(),
                                            relay,
                                            &ctx.identifier,
                                            &ctx.owner.to_hex(),
                                            ctx.purgatory.clone(),
                                            ctx.root.to_str().unwrap(),
                                            None,
                                            None,
                                            Some(hooks),
                                            None,
                                        )
                                        .await
                                        .unwrap()
                                    }
                                };
                                Ok::<_, std::convert::Infallible>(response)
                            }
                        },
                    );
                    // Client disconnect is a valid outcome for the injected failure.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                        .await;
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            url,
            task: Some(task),
        }
    }

    async fn stop(mut self) {
        let task = self.task.take().unwrap();
        task.abort();
        let _ = task.await;
    }
}

impl Drop for ReceivePackServer {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

fn real_git(repo: &Path, args: &[&str]) -> String {
    let output = grasp_audit::git::git_command()
        .current_dir(repo)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}

#[tokio::test]
async fn real_git_reports_late_persistence_failure_and_lmdb_restart_recovers() {
    real_client_push(false, false).await;
}

#[tokio::test]
async fn real_git_prs_reports_late_persistence_failure_and_lmdb_restart_recovers() {
    real_client_push(true, false).await;
}

#[tokio::test]
async fn shutdown_drains_real_git_push_through_persistence_before_checkpoint() {
    real_client_push(false, true).await;
}

#[tokio::test]
async fn shutdown_drains_real_git_prs_push_through_persistence_before_checkpoint() {
    real_client_push(true, true).await;
}

async fn real_client_push(prs: bool, shutdown: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let _env_lock = PATH_ENV_LOCK.lock().await;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("git");
    let client_repo = directory.path().join("client");
    std::fs::create_dir(&client_repo).unwrap();
    real_git(&client_repo, &["init", "--bare", "--initial-branch=main"]);
    let tree = real_git(&client_repo, &["mktree"]);
    let commit = real_git(
        &client_repo,
        &["commit-tree", &tree, "-m", "real client push"],
    );
    real_git(&client_repo, &["update-ref", "refs/heads/main", &commit]);
    let keys = Keys::generate();
    let identifier = "real-client";
    let owner = keys.public_key();
    let repo = if prs {
        prs_repo_path(&root, &owner.to_hex(), identifier)
    } else {
        root.join(owner.to_bech32().unwrap())
            .join(format!("{identifier}.git"))
    };
    LocalGitStorage::new(&root)
        .create_thin_view(&FamilyKey::sha1(identifier).unwrap(), &repo)
        .unwrap();
    // Override hostile global hooks for the server's actual Git subprocesses.
    let hooks_dir = directory.path().join("hooks");
    std::fs::create_dir(&hooks_dir).unwrap();
    real_git(
        &repo,
        &["config", "core.hooksPath", hooks_dir.to_str().unwrap()],
    );
    let purgatory = Arc::new(Purgatory::new(&root));
    let (required, refspec) = if prs {
        let event = EventBuilder::new(Kind::GitPullRequest, "PR before push")
            .tags([
                Tag::custom("a", [format!("30617:{}:{identifier}", owner.to_hex())]),
                Tag::custom("c", [commit.clone()]),
                Tag::custom(
                    "clone",
                    [format!(
                        "https://streaming-test.example/prs/{}/{identifier}.git",
                        owner.to_bech32().unwrap()
                    )],
                ),
            ])
            .finalize(&keys)
            .unwrap();
        purgatory.add_pr(event.clone(), event.id.to_hex(), commit.clone(), false);
        let refspec = format!("refs/heads/main:refs/nostr/{}", event.id);
        (vec![event], refspec)
    } else {
        let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags([Tag::identifier(identifier)])
            .finalize(&keys)
            .unwrap();
        purgatory.add_announcement(
            announcement.clone(),
            identifier.into(),
            owner,
            repo.clone(),
            HashSet::new(),
        );
        let state = EventBuilder::new(Kind::RepoState, "")
            .tags([
                Tag::identifier(identifier),
                Tag::custom("refs/heads/main", [commit.clone()]),
            ])
            .finalize(&keys)
            .unwrap();
        purgatory.add_state(state.clone(), identifier.into(), owner, false);
        (
            vec![announcement, state],
            "refs/heads/main:refs/heads/main".into(),
        )
    };
    let db_path = directory.path().join("lmdb");
    let inner: SharedDatabase = Arc::new(nostr_lmdb::NostrLmdb::open(&db_path).await.unwrap());
    let database: SharedDatabase = if shutdown {
        inner.clone()
    } else {
        Arc::new(FailingSaveDatabase {
            inner: inner.clone(),
            reported_status: None,
        })
    };
    // The post-receive hook signals that refs are updated and blocks before
    // subprocess exit, using a socket barrier rather than timing/sleeps.
    let barrier = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    if shutdown {
        use std::os::unix::fs::PermissionsExt;
        let hook = hooks_dir.join("post-receive");
        std::fs::write(&hook, format!("#!/usr/bin/env bash\nset -euo pipefail\ncat >/dev/null\nexec 3<>/dev/tcp/127.0.0.1/{}\nprintf ready >&3\nIFS= read -r release <&3\n", barrier.local_addr().unwrap().port())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let server = ReceivePackServer::start(ReceivePackContext {
        repo: repo.clone(),
        root: root.clone(),
        owner,
        identifier: identifier.into(),
        prs,
        database: database.clone(),
        purgatory: purgatory.clone(),
    })
    .await;
    let mut command = tokio::process::Command::from(grasp_audit::git::git_command());
    command
        .current_dir(&client_repo)
        .args(["push", "--porcelain", &server.url, &refspec])
        .kill_on_drop(true);
    let client = tokio::spawn(async move { command.output().await.unwrap() });
    let checkpoint = directory.path().join("purgatory.json");
    let mut drain = None;
    if shutdown {
        let (mut socket, _) = timeout(Duration::from_secs(15), barrier.accept())
            .await
            .unwrap()
            .unwrap();
        let mut ready = [0; 5];
        socket.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"ready");
        let p = purgatory.clone();
        let path = checkpoint.clone();
        drain = Some(tokio::spawn(async move {
            p.finish_git_operations().await;
            p.save_to_disk(&path).unwrap();
        }));
        timeout(Duration::from_secs(5), async {
            while purgatory.track_git_operation().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown must close new admission");
        assert!(
            !drain.as_ref().unwrap().is_finished(),
            "drain must wait for the admitted push"
        );
        assert!(
            !checkpoint.exists(),
            "final checkpoint cannot precede persistence"
        );
        socket.write_all(b"continue\n").await.unwrap();
    }
    let output = timeout(Duration::from_secs(30), client)
        .await
        .expect("real Git client must finish")
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.success(),
        shutdown,
        "stdout: {}\nstderr: {stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    if !shutdown {
        assert!(
            stderr.contains("GRASP finalization failed"),
            "client must report late failure: {stderr}"
        );
    }
    let remote_ref = refspec.split_once(':').unwrap().1;
    assert_eq!(
        real_git(&repo, &["rev-parse", remote_ref]),
        commit,
        "late failure is not a Git rollback"
    );
    for event in &required {
        assert_eq!(
            database.event_by_id(&event.id).await.unwrap().is_some(),
            shutdown
        );
        assert_eq!(purgatory.contains_event(&event.id), !shutdown);
    }
    if let Some(drain) = drain {
        timeout(Duration::from_secs(10), drain)
            .await
            .unwrap()
            .unwrap();
    } else {
        purgatory.finish_git_operations().await;
        purgatory.save_to_disk(&checkpoint).unwrap();
    }
    server.stop().await;
    drop(database);
    drop(inner);
    drop(purgatory);
    let restored = Arc::new(Purgatory::new(&root));
    restored.restore_from_disk(&checkpoint).unwrap();
    let database: SharedDatabase = Arc::new(nostr_lmdb::NostrLmdb::open(&db_path).await.unwrap());
    if !shutdown {
        assert!(restored.has_promotion_retry(identifier));
        let naughty = Arc::new(ngit_grasp::sync::naughty_list::NaughtyListTracker::with_defaults());
        let ctx = ngit_grasp::purgatory::sync::RealSyncContext::new(
            restored.clone(),
            database.clone(),
            root.clone(),
            None,
            None,
            None,
            naughty.clone(),
            ngit_grasp::outbound::OutboundTargetPolicy {
                allow_non_global: false,
            },
            None,
            None,
        );
        assert!(
            ngit_grasp::purgatory::sync::sync_identifier(
                &ctx,
                identifier,
                &Arc::new(ngit_grasp::purgatory::sync::ThrottleManager::new(5, 100)),
                &naughty
            )
            .await,
            "checkpointed promotions must recover with no new push or remote"
        );
    }
    for event in &required {
        assert_eq!(
            database.event_by_id(&event.id).await.unwrap(),
            Some(event.clone())
        );
        assert!(!restored.contains_event(&event.id));
    }
    assert!(!restored.has_promotion_retry(identifier));
    drop(database);
    let database = nostr_lmdb::NostrLmdb::open(&db_path).await.unwrap();
    for event in &required {
        assert_eq!(
            database.event_by_id(&event.id).await.unwrap(),
            Some(event.clone())
        );
    }
}

fn frame_data(frame: Frame<Bytes>) -> Bytes {
    frame.into_data().expect("frame should contain data")
}

fn receive_pack_request_body() -> Bytes {
    let old_oid = "0".repeat(40);
    let new_oid = "1".repeat(40);
    let event_id = "a".repeat(64);
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("{old_oid} {new_oid} refs/nostr/{event_id}").as_bytes());
    payload.push(0);
    payload.extend_from_slice(b"report-status side-band-64k\n");

    let mut request = Vec::new();
    request.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
    request.extend_from_slice(&payload);
    request.extend_from_slice(b"0000");
    Bytes::from(request)
}

fn test_write_policy(
    database: SharedDatabase,
    purgatory: Arc<Purgatory>,
    repo_init_locks: ngit_grasp::grasp06::receive::RepoInitLocks,
    git_data_path: &Path,
) -> Nip34WritePolicy {
    let config = Config::parse_from([
        "ngit-grasp-test",
        "--domain",
        "streaming-test.example",
        "--grasp06-enable",
    ]);

    Nip34WritePolicy::new(
        database,
        Tombstones::in_memory(),
        HoldingStore::in_memory(),
        RepositoryLifecycle::in_memory(),
        ReplaceableHistoryStore::in_memory(),
        git_data_path.to_path_buf(),
        purgatory,
        config,
        repo_init_locks,
        None,
    )
}

fn write_fake_git(bin_dir: &Path) {
    write_fake_git_script(bin_dir, false, false);
}

fn write_fake_git_with_terminal_flush(bin_dir: &Path) {
    write_fake_git_script(bin_dir, true, false);
}

fn write_fake_git_with_terminal_flush_failure(bin_dir: &Path) {
    write_fake_git_script(bin_dir, true, true);
}

fn write_fake_git_script(bin_dir: &Path, terminal_flush: bool, fail: bool) {
    let git_path = bin_dir.join("git");
    let terminal_flush = if terminal_flush {
        "printf '0000'\n"
    } else {
        ""
    };
    let exit_status = if fail { 1 } else { 0 };
    std::fs::write(
        &git_path,
        r#"#!/usr/bin/env bash
set -euo pipefail

is_receive_pack=0
for arg in "$@"; do
  if [ "$arg" = "receive-pack" ]; then
    is_receive_pack=1
  fi
done

if [ "$is_receive_pack" = "1" ]; then
cat >/dev/null
printf 'first-progress\n'
sleep 2
printf 'second-progress\n'
__TERMINAL_FLUSH__exit __EXIT_STATUS__
fi

if [ "$1" = "init" ]; then
  repo="${@: -1}"
  mkdir -p "$repo/objects/info"
  exit 0
fi

if [ "$1" = "config" ]; then
  exit 0
fi

if [ "$1" = "rev-parse" ] && [ "${2:-}" = "--show-object-format" ]; then
  printf 'sha1\n'
  exit 0
fi

if [ "$1" = "cat-file" ]; then
  exit 1
fi

if [ "$1" = "for-each-ref" ]; then
  exit 0
fi

echo "unsupported fake git invocation: $*" >&2
exit 1
"#
        .replace("__TERMINAL_FLUSH__", terminal_flush)
        .replace("__EXIT_STATUS__", &exit_status.to_string()),
    )
    .expect("write fake git executable");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&git_path)
            .expect("fake git metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&git_path, perms).expect("chmod fake git");
    }
}
