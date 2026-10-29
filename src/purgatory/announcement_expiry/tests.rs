use super::*;
use futures_util::poll;
use nostr_database::{error::Error as DbError, Features};
use std::{
    collections::BTreeSet,
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
};
use tokio::sync::Notify;

const WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Database {
    inner: SharedDatabase,
    fail: AtomicBool,
    pause: AtomicBool,
    queried: Notify,
    resume: Notify,
}
impl Default for Database {
    fn default() -> Self {
        Self {
            inner: Arc::new(nostr_memory::MemoryDatabase::unbounded()),
            fail: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            queried: Notify::new(),
            resume: Notify::new(),
        }
    }
}
impl NostrDatabase for Database {
    fn backend(&self) -> &'static str {
        "expiry-test"
    }
    fn features(&self) -> Features {
        self.inner.features()
    }
    fn save_event<'a>(
        &'a self,
        event: &'a Event,
    ) -> Pin<Box<dyn Future<Output = Result<SaveEventStatus, DbError>> + Send + 'a>> {
        self.inner.save_event(event)
    }
    fn check_id<'a>(
        &'a self,
        id: &'a EventId,
    ) -> Pin<Box<dyn Future<Output = Result<DatabaseEventStatus, DbError>> + Send + 'a>> {
        self.inner.check_id(id)
    }
    fn event_by_id<'a>(
        &'a self,
        id: &'a EventId,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Event>, DbError>> + Send + 'a>> {
        self.inner.event_by_id(id)
    }
    fn count(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<usize, DbError>> + Send + '_>> {
        self.inner.count(filter)
    }
    fn query(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<Event>, DbError>> + Send + '_>> {
        Box::pin(async move {
            if self.pause.load(Ordering::SeqCst) {
                self.queried.notify_one();
                tokio::time::timeout(WAIT, self.resume.notified())
                    .await
                    .expect("release query");
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(DbError::io(std::io::Error::other("injected query failure")));
            }
            self.inner.query(filter).await
        })
    }
    fn delete(
        &self,
        filter: Filter,
    ) -> Pin<Box<dyn Future<Output = Result<(), DbError>> + Send + '_>> {
        self.inner.delete(filter)
    }
    fn wipe(&self) -> Pin<Box<dyn Future<Output = Result<(), DbError>> + Send + '_>> {
        self.inner.wipe()
    }
}

struct Fixture {
    root: tempfile::TempDir,
    purgatory: Purgatory,
    lifecycle: RepositoryLifecycle,
    db: Arc<Database>,
    keys: Keys,
    event: Event,
    repo: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let keys = Keys::generate();
        let event = announcement(&keys, 10);
        let repo = root
            .path()
            .join(keys.public_key().to_bech32().unwrap())
            .join("repo.git");
        let storage = crate::git::storage::LocalGitStorage::new(root.path());
        storage
            .create_thin_view(
                &crate::git::storage::FamilyKey::sha1("repo").unwrap(),
                &repo,
            )
            .unwrap();
        let purgatory = Purgatory::new(root.path());
        purgatory.add_announcement(
            event.clone(),
            "repo".into(),
            keys.public_key(),
            repo.clone(),
            HashSet::new(),
        );
        let fixture = Self {
            root,
            purgatory,
            lifecycle: RepositoryLifecycle::in_memory(),
            db: Arc::new(Database::default()),
            keys,
            event,
            repo,
        };
        fixture.expire();
        fixture
    }
    fn key(&self) -> (PublicKey, String) {
        (self.keys.public_key(), "repo".into())
    }
    fn expire(&self) {
        self.purgatory
            .announcement_purgatory
            .get_mut(&self.key())
            .unwrap()
            .expires_at = Instant::now() - Duration::from_secs(1);
    }
    async fn sweep(&self) -> usize {
        let db: SharedDatabase = self.db.clone();
        tokio::time::timeout(
            WAIT,
            self.purgatory.cleanup_announcements(&self.lifecycle, &db),
        )
        .await
        .expect("cleanup completes")
    }
    fn restore(&mut self, legacy_ownership: Option<bool>) {
        let path = self.root.path().join("purgatory-state.json");
        self.purgatory.save_to_disk(&path).unwrap();
        if let Some(ownership) = legacy_ownership {
            let mut value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for entry in value["announcement_purgatory"]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("owns_repository".into(), ownership.into());
            }
            std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        }
        self.purgatory = Purgatory::new(self.root.path());
        self.purgatory.restore_from_disk(&path).unwrap();
    }
    fn git(&self, args: &[&str]) -> String {
        let result = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&self.repo)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }
}
fn announcement(keys: &Keys, timestamp: u64) -> Event {
    EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tag(Tag::identifier("repo"))
        .custom_created_at(Timestamp::from_secs(timestamp))
        .finalize(keys)
        .unwrap()
}

#[tokio::test]
async fn unadmitted_view_is_deleted_after_restore_and_event_expires_later() {
    let mut f = Fixture::new();
    // Another owner's admitted coordinate must not prevent this cleanup.
    f.db.save_event(&announcement(&Keys::generate(), 10))
        .await
        .unwrap();
    f.restore(None);
    assert_eq!(f.sweep().await, 0);
    assert!(!f.repo.exists());
    assert!(
        f.purgatory
            .find_announcement(&f.keys.public_key(), "repo")
            .unwrap()
            .soft_expired
    );
    f.expire();
    assert_eq!(f.sweep().await, 1);
    assert!(f.purgatory.is_expired(&f.event.id));
}

#[tokio::test]
async fn stale_checkpoint_cannot_delete_a_promoted_view() {
    let mut f = Fixture::new();
    let oid = f.git(&["hash-object", "-w", "--stdin"]);
    f.git(&["update-ref", "refs/tags/keep", oid.trim()]);
    let refs = f.git(&["for-each-ref"]);
    let head = std::fs::read(f.repo.join("HEAD")).unwrap();
    f.restore(None);
    f.db.save_event(&f.event).await.unwrap();
    assert_eq!(f.sweep().await, 1);
    assert_eq!(f.git(&["for-each-ref"]), refs);
    assert_eq!(std::fs::read(f.repo.join("HEAD")).unwrap(), head);
    assert_eq!(f.git(&["cat-file", "-t", oid.trim()]).trim(), "blob");
    assert!(!f.purgatory.is_expired(&f.event.id));
}

#[tokio::test]
async fn pending_replacement_cannot_delete_an_older_admitted_view() {
    let f = Fixture::new();
    let old = announcement(&f.keys, 9);
    f.db.save_event(&old).await.unwrap();
    assert_eq!(f.sweep().await, 0);
    assert!(f.repo.exists());
    f.expire();
    assert_eq!(f.sweep().await, 1);
    assert!(f.repo.exists());
    assert!(f.db.event_by_id(&old.id).await.unwrap().is_some());
}

#[tokio::test]
async fn checkpoint_ownership_never_overrides_current_admission() {
    // Pre-change checkpoints omit the field; intermediate PR revisions wrote
    // either value. All formats must follow the current database state.
    for ownership in [None, Some(false), Some(true)] {
        for admitted in [false, true] {
            let mut f = Fixture::new();
            f.restore(ownership);
            if admitted {
                f.db.save_event(&announcement(&f.keys, 9)).await.unwrap();
            }
            assert_eq!(f.sweep().await, 0);
            assert_eq!(f.repo.exists(), admitted);
            f.expire();
            assert_eq!(f.sweep().await, 1);
            assert_eq!(f.repo.exists(), admitted);
        }
    }
}

#[tokio::test]
async fn final_expiry_removes_a_recreated_unadmitted_view() {
    let f = Fixture::new();
    f.sweep().await;
    assert!(!f.repo.exists());
    // Even a view appearing during the revival window must not be orphaned
    // when cleanup discards the final pending metadata.
    crate::git::storage::LocalGitStorage::new(f.root.path())
        .create_thin_view(
            &crate::git::storage::FamilyKey::sha1("repo").unwrap(),
            &f.repo,
        )
        .unwrap();
    f.expire();
    assert_eq!(f.sweep().await, 1);
    assert!(!f.repo.exists());
    assert!(f
        .purgatory
        .find_announcement(&f.keys.public_key(), "repo")
        .is_none());
}

#[tokio::test]
async fn final_expiry_rechecks_a_previously_admitted_view() {
    let f = Fixture::new();
    let old = announcement(&f.keys, 9);
    f.db.save_event(&old).await.unwrap();
    f.sweep().await;
    assert!(f.repo.exists());
    f.db.delete(Filter::new().id(old.id)).await.unwrap();
    f.expire();
    assert_eq!(f.sweep().await, 1);
    assert!(!f.repo.exists());
}

#[tokio::test]
async fn database_and_filesystem_failures_retry_without_expiring() {
    for soft_expired in [false, true] {
        let f = Fixture::new();
        if soft_expired {
            f.sweep().await;
            f.expire();
            std::fs::create_dir(&f.repo).unwrap();
        }
        f.db.fail.store(true, Ordering::SeqCst);
        assert_eq!(f.sweep().await, 0);
        assert!(f.repo.exists());
        assert_eq!(
            f.purgatory
                .find_announcement(&f.keys.public_key(), "repo")
                .unwrap()
                .soft_expired,
            soft_expired
        );
        f.db.fail.store(false, Ordering::SeqCst);
        // A regular file cannot be removed with remove_dir_all, even as root.
        std::fs::remove_dir_all(&f.repo).unwrap();
        std::fs::write(&f.repo, "injected failure").unwrap();
        assert_eq!(f.sweep().await, 0);
        assert_eq!(
            f.purgatory
                .find_announcement(&f.keys.public_key(), "repo")
                .unwrap()
                .soft_expired,
            soft_expired
        );
        std::fs::remove_file(&f.repo).unwrap();
        std::fs::create_dir(&f.repo).unwrap();
        f.sweep().await;
        assert!(!f.repo.exists());
    }
}

#[tokio::test]
async fn lifecycle_reader_blocks_expiry_until_push_finishes() {
    let f = Fixture::new();
    let reader = f
        .lifecycle
        .read_repository(&f.keys.public_key().to_hex(), "repo")
        .await;
    let db: SharedDatabase = f.db.clone();
    let mut sweep = Box::pin(f.purgatory.cleanup_announcements(&f.lifecycle, &db));
    assert!(poll!(&mut sweep).is_pending());
    assert!(f.repo.exists());
    // The push commits admission before yielding its lifecycle ownership.
    f.db.save_event(&f.event).await.unwrap();
    drop(reader);
    assert_eq!(tokio::time::timeout(WAIT, sweep).await.unwrap(), 1);
    assert!(f.repo.exists());
}

#[tokio::test]
async fn active_admission_defers_expiry_and_nested_activity_does_not_deadlock() {
    let f = Fixture::new();
    let admission = f.purgatory.announcement_activity("repo").await;
    assert_eq!(f.sweep().await, 0);
    assert!(f.repo.exists());
    let nested = tokio::time::timeout(WAIT, f.purgatory.announcement_activity("repo"))
        .await
        .unwrap();
    f.db.save_event(&f.event).await.unwrap();
    drop(nested);
    drop(admission);
    assert_eq!(f.sweep().await, 1);
    assert!(f.repo.exists());
}

#[tokio::test]
async fn replacement_extension_and_promotion_during_query_invalidate_snapshot() {
    for action in ["replace", "extend", "promote"] {
        let f = Fixture::new();
        f.db.pause.store(true, Ordering::SeqCst);
        let db: SharedDatabase = f.db.clone();
        let mut sweep = Box::pin(f.purgatory.cleanup_announcements(&f.lifecycle, &db));
        assert!(poll!(&mut sweep).is_pending());
        tokio::time::timeout(WAIT, f.db.queried.notified())
            .await
            .unwrap();
        match action {
            "replace" => f.purgatory.add_announcement(
                announcement(&f.keys, 11),
                "repo".into(),
                f.keys.public_key(),
                f.repo.clone(),
                HashSet::new(),
            ),
            "extend" => f.purgatory.extend_announcement_expiry(
                &f.keys.public_key(),
                "repo",
                Duration::from_secs(1800),
            ),
            _ => f.purgatory.finish_announcement_promotion(&f.event, "repo"),
        }
        f.db.resume.notify_one();
        assert_eq!(tokio::time::timeout(WAIT, sweep).await.unwrap(), 0);
        assert!(f.repo.exists());
    }
}

#[tokio::test]
async fn admission_reusing_an_existing_view_still_cleans_it_up() {
    use crate::nostr::policy::{AnnouncementPolicy, PolicyContext};
    let f = Fixture::new();
    let config = crate::config::Config::for_testing();
    let purgatory = Arc::new(f.purgatory.clone());
    let ctx = PolicyContext::new_for_test(
        config.domain.clone(),
        f.db.clone(),
        f.root.path(),
        purgatory.clone(),
        config.clone(),
    );
    let policy = AnnouncementPolicy::new(ctx, config, None);
    policy.add_to_purgatory(&announcement(&f.keys, 11)).unwrap();
    f.expire();
    assert_eq!(f.sweep().await, 0);
    assert!(!f.repo.exists());
}

#[tokio::test]
async fn actual_promotion_excludes_expiry_until_commit_finishes() {
    struct PausedPromotion {
        entered: Notify,
        resume: Notify,
    }
    #[async_trait::async_trait]
    impl crate::git::sync::PurgatoryPromotionHooks for PausedPromotion {
        async fn before_event_saved(&self, _: &Event, _: crate::git::sync::PurgatorySaveContext) {
            self.entered.notify_one();
            tokio::time::timeout(WAIT, self.resume.notified())
                .await
                .unwrap();
        }
    }
    let f = Fixture::new();
    let hooks = PausedPromotion {
        entered: Notify::new(),
        resume: Notify::new(),
    };
    let db: SharedDatabase = f.db.clone();
    let mut promotion = Box::pin(crate::git::sync::process_purgatory_announcements(
        "repo",
        &f.repo,
        &db,
        None,
        &f.purgatory,
        f.root.path(),
        Some(&hooks),
    ));
    assert!(poll!(&mut promotion).is_pending());
    tokio::time::timeout(WAIT, hooks.entered.notified())
        .await
        .unwrap();
    assert_eq!(f.sweep().await, 0);
    assert!(f.repo.exists());
    hooks.resume.notify_one();
    let result = tokio::time::timeout(WAIT, promotion).await.unwrap();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.announcements_released, 1);
    assert!(f.db.event_by_id(&f.event.id).await.unwrap().is_some());
    assert_eq!(f.sweep().await, 0);
    assert!(f.repo.exists());
}

#[tokio::test]
async fn promotion_waiting_behind_expiry_does_not_admit_a_deleted_view() {
    let f = Fixture::new();
    f.db.pause.store(true, Ordering::SeqCst);
    let db: SharedDatabase = f.db.clone();
    let mut sweep = Box::pin(f.purgatory.cleanup_announcements(&f.lifecycle, &db));
    assert!(poll!(&mut sweep).is_pending());
    tokio::time::timeout(WAIT, f.db.queried.notified())
        .await
        .unwrap();
    let mut promotion = Box::pin(crate::git::sync::process_purgatory_announcements(
        "repo",
        &f.repo,
        &db,
        None,
        &f.purgatory,
        f.root.path(),
        None,
    ));
    assert!(poll!(&mut promotion).is_pending());
    f.db.resume.notify_one();
    assert_eq!(tokio::time::timeout(WAIT, sweep).await.unwrap(), 0);
    assert!(!f.repo.exists());
    let result = tokio::time::timeout(WAIT, promotion).await.unwrap();
    assert_eq!(result.announcements_released, 0);
    assert!(f.db.event_by_id(&f.event.id).await.unwrap().is_none());
}

#[tokio::test]
async fn state_copy_does_not_promote_an_owner_view_removed_by_expiry() {
    let f = Fixture::new();
    let tree = f.git(&["mktree"]);
    let oid = f.git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.com",
        "commit-tree",
        tree.trim(),
        "-m",
        "available history",
    ]);
    let source_keys = Keys::generate();
    let source = f
        .root
        .path()
        .join(source_keys.public_key().to_bech32().unwrap())
        .join("repo.git");
    crate::git::storage::LocalGitStorage::new(f.root.path())
        .create_thin_view(
            &crate::git::storage::FamilyKey::sha1("repo").unwrap(),
            &source,
        )
        .unwrap();
    let copied = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(&source)
        .args(["fetch", "--no-tags"])
        .arg(&f.repo)
        .arg(oid.trim())
        .output()
        .unwrap();
    assert!(
        copied.status.success(),
        "{}",
        String::from_utf8_lossy(&copied.stderr)
    );
    f.db.save_event(&announcement(&source_keys, 10))
        .await
        .unwrap();
    let state = EventBuilder::new(Kind::RepoState, "")
        .tag(Tag::identifier("repo"))
        .tag(Tag::custom("refs/heads/main", [oid.trim()]))
        .finalize(&f.keys)
        .unwrap();
    f.purgatory
        .add_state(state, "repo".into(), f.keys.public_key(), true);
    f.sweep().await;
    assert!(!f.repo.exists());
    let db: SharedDatabase = f.db.clone();
    let result = tokio::time::timeout(
        WAIT,
        crate::git::sync::process_newly_available_git_data(
            &source,
            &HashSet::new(),
            &db,
            None,
            &f.purgatory,
            f.root.path(),
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(
        result.states_released, 1,
        "exercise the state-copy promotion path"
    );
    assert_eq!(result.announcements_released, 0);
    assert!(f.db.event_by_id(&f.event.id).await.unwrap().is_none());
}
