//! Retry failed persistence independently of remote Git activity.
use super::*;
use crate::purgatory::pending_saves::PendingSaveGuard;
use std::time::SystemTime;

impl Nip34WritePolicy {
    pub(crate) fn begin_pending_promotion(&self, event: &Event) -> Result<PendingSaveGuard> {
        event.verify()?;
        self.pending_saves.begin(event)
    }

    pub(super) fn finish_rejected_intent(&self, event: &Event, rejection: &WritePolicyResult) {
        if matches!(
            rejection,
            WritePolicyResult::Reject {
                prefix: MachineReadablePrefix::Error,
                ..
            }
        ) {
            return;
        }
        // Normal policy rejection or handoff to Git-waiting purgatory needs no
        // retry journal. Only a prior failed write owns pending save recovery.
        if self
            .pending_saves
            .read(event.id)
            .ok()
            .flatten()
            .is_some_and(|record| !record.save_failed)
        {
            if let Err(error) = self.pending_saves.finish(event.id) {
                tracing::warn!(event_id = %event.id, %error, "Could not clear admission intent");
            }
        }
    }

    /// Move only this payload out of ordinary Git-waiting purgatory. A newer
    /// replaceable announcement or state must remain untouched.
    pub(super) fn detach_pending_event(&self, event: &Event) {
        match event.kind {
            Kind::GitPullRequest | Kind::GitPullRequestUpdate => {
                self.ctx.purgatory.remove_pr(&event.id.to_hex())
            }
            Kind::RepoState => {
                if let Some(identifier) = event.tags.identifier() {
                    self.ctx
                        .purgatory
                        .remove_state_event(&identifier, &event.id);
                }
            }
            Kind::GitRepoAnnouncement => {
                if let Some(identifier) = event.tags.identifier() {
                    if self
                        .ctx
                        .purgatory
                        .find_announcement(&event.pubkey, &identifier)
                        .is_some_and(|entry| entry.event.id == event.id)
                    {
                        self.ctx
                            .purgatory
                            .remove_announcement(&event.pubkey, &identifier);
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn restore_pending_save_ownership(&self) -> Result<()> {
        for event in self.pending_saves.restored_events()? {
            self.detach_pending_event(&event);
        }
        Ok(())
    }

    pub(crate) fn spawn_pending_save_worker(&self) -> tokio::task::JoinHandle<()> {
        let policy = self.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(1));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticks.tick().await;
                if let Err(error) = policy.retry_pending_saves(SystemTime::now()).await {
                    tracing::warn!(%error, "Pending event persistence retry failed");
                }
            }
        })
    }

    pub(crate) async fn retry_pending_saves(&self, now: SystemTime) -> Result<()> {
        for pending in self.pending_saves.due(now)? {
            let event = &pending.event;
            // Resolve success first, even after the deadline. A crash after the
            // database commit must never turn a stored event into expiry cleanup.
            if self.ctx.database.event_by_id(&event.id).await?.is_some() {
                if let Some(relay) = self.local_relay() {
                    relay.notify_event(event.clone());
                }
                self.pending_saves.finish(event.id)?;
                continue;
            }
            if pending.expires_at <= now {
                let Some(_guard) = self.pending_saves.reserve_expiry(event.id) else {
                    continue;
                };
                if self
                    .pending_saves
                    .read(event.id)?
                    .is_none_or(|record| record.expires_at > now)
                {
                    continue;
                }
                // Recheck after reserving expiry; admission might have completed
                // between the first lookup and acquiring this reservation.
                if self.ctx.database.event_by_id(&event.id).await?.is_some() {
                    self.pending_saves.finish(event.id)?;
                    continue;
                }
                let tombstones = self.tombstones();
                let _lifecycle = tombstones.lock_lifecycle().await;
                if self.ctx.database.event_by_id(&event.id).await?.is_some()
                    || self.holding().archived_event(&event.id).await?.is_some()
                    || self.history().event_by_id(&event.id).await?.is_some()
                {
                    self.pending_saves.finish(event.id)?;
                    continue;
                }
                self.deletion.cleanup_unsaved_pr_refs(event).await?;
                self.detach_pending_event(event);
                self.ctx.purgatory.mark_expired(event.id);
                self.pending_saves.finish(event.id)?;
                tracing::warn!(event_id = %event.id, attempts = pending.attempts,
                    "Expired unsaved event after persistence retry deadline");
                continue;
            }
            let _guard = self.pending_saves.begin(event)?;
            self.detach_pending_event(event);
            if let (Some(relay), Some(index)) = (self.local_relay(), self.rejected_events_index()) {
                crate::sync::SyncManager::process_event_static(
                    event,
                    "local:pending-save",
                    &self.ctx.database,
                    self,
                    &relay,
                    &index,
                    SaveContext::HotCacheReprocess,
                )
                .await;
            } else {
                // Library users can drive retries before installing sync hooks.
                let addr = "127.0.0.1:0".parse().expect("literal address");
                self.admit_event(event, &addr).await;
            }
            // An announcement whose Git-ready promotion failed must retry
            // locally, without requiring another push or a successful fetch.
            if pending.save_failed && event.kind == Kind::GitRepoAnnouncement {
                if let Ok(announcement) = RepositoryAnnouncement::from_event(event.clone()) {
                    let repo = self.ctx.git_data_path.join(announcement.repo_path());
                    if self
                        .ctx
                        .purgatory
                        .find_announcement(&event.pubkey, &announcement.identifier)
                        .is_some_and(|entry| entry.event.id == event.id)
                        && crate::git::list_refs(&repo).is_ok_and(|refs| !refs.is_empty())
                    {
                        let hooks = NostrPurgatoryPromotionHooks::recovery_only(self);
                        crate::git::sync::process_purgatory_announcements(
                            &announcement.identifier,
                            &repo,
                            &self.ctx.database,
                            self.local_relay().as_ref(),
                            &self.ctx.purgatory,
                            &self.ctx.git_data_path,
                            Some(&hooks),
                        )
                        .await;
                    }
                }
            }
            if self.pending_saves.read(event.id)?.is_some_and(|record| {
                record.attempts == pending.attempts && record.expires_at > SystemTime::now()
            }) {
                self.pending_saves.defer(event)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_database::{error::Error as DbError, Features};
    use std::{
        collections::BTreeSet,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct FailingDatabase {
        inner: SharedDatabase,
        fail: AtomicBool,
        saves: AtomicUsize,
    }
    impl NostrDatabase for FailingDatabase {
        fn backend(&self) -> &'static str {
            "failure-injection"
        }
        fn features(&self) -> Features {
            self.inner.features()
        }
        fn save_event<'a>(
            &'a self,
            event: &'a Event,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<SaveEventStatus, DbError>> + Send + 'a>>
        {
            Box::pin(async move {
                self.saves.fetch_add(1, Ordering::SeqCst);
                if self.fail.load(Ordering::SeqCst) {
                    Err(DbError::io(std::io::Error::other("injected write failure")))
                } else {
                    self.inner.save_event(event).await
                }
            })
        }
        fn check_id<'a>(
            &'a self,
            id: &'a EventId,
        ) -> Pin<
            Box<dyn Future<Output = std::result::Result<DatabaseEventStatus, DbError>> + Send + 'a>,
        > {
            self.inner.check_id(id)
        }
        fn event_by_id<'a>(
            &'a self,
            id: &'a EventId,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<Option<Event>, DbError>> + Send + 'a>>
        {
            self.inner.event_by_id(id)
        }
        fn count(
            &self,
            filter: Filter,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<usize, DbError>> + Send + '_>>
        {
            self.inner.count(filter)
        }
        fn query(
            &self,
            filter: Filter,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<BTreeSet<Event>, DbError>> + Send + '_>>
        {
            self.inner.query(filter)
        }
        fn delete(
            &self,
            filter: Filter,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<(), DbError>> + Send + '_>> {
            self.inner.delete(filter)
        }
        fn wipe(
            &self,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<(), DbError>> + Send + '_>> {
            self.inner.wipe()
        }
    }

    async fn policy(root: &Path) -> Nip34WritePolicy {
        let mut config = crate::config::Config::for_testing();
        config.git_data_path = root.join("git").to_string_lossy().into_owned();
        config.relay_data_path = root.join("relay").to_string_lossy().into_owned();
        let purgatory = Arc::new(crate::purgatory::Purgatory::new(root.join("git")));
        let runtime = create_relay(
            &config,
            purgatory,
            crate::grasp06::receive::RepoInitLocks::default(),
            None,
        )
        .await
        .unwrap();
        runtime.write_policy.set_local_relay(runtime.relay);
        runtime.write_policy
    }

    #[tokio::test]
    async fn failed_direct_save_retries_after_restart_and_never_claims_success_early() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let failing = Arc::new(FailingDatabase {
            inner: policy.ctx.database.clone(),
            fail: AtomicBool::new(true),
            saves: AtomicUsize::new(0),
        });
        policy.ctx.database = failing.clone();
        let event = EventBuilder::new(Kind::GitUserGraspList, "pending")
            .finalize(&Keys::generate())
            .unwrap();
        let addr = "127.0.0.1:1234".parse().unwrap();
        assert!(matches!(
            policy.admit_event(&event, &addr).await,
            WritePolicyResult::Reject { status: false, .. }
        ));
        assert!(failing.event_by_id(&event.id).await.unwrap().is_none());
        let pending = policy.pending_saves.read(event.id).unwrap().unwrap();
        assert_eq!(pending.attempts, 1);
        assert!(policy
            .pending_saves
            .due(SystemTime::now())
            .unwrap()
            .is_empty());
        // A fresh journal object reloads the same payload/deadline from disk.
        policy.pending_saves =
            crate::purgatory::pending_saves::PendingSaves::new(policy.ctx.git_data_path.clone());
        policy.restore_pending_save_ownership().unwrap();
        policy
            .retry_pending_saves(pending.next_attempt)
            .await
            .unwrap();
        let retried = policy.pending_saves.read(event.id).unwrap().unwrap();
        assert_eq!(retried.expires_at, pending.expires_at);
        assert!(retried.attempts > pending.attempts);
        failing.fail.store(false, Ordering::SeqCst);
        policy
            .retry_pending_saves(retried.next_attempt)
            .await
            .unwrap();
        assert_eq!(
            failing.event_by_id(&event.id).await.unwrap(),
            Some(event.clone())
        );
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn retry_rechecks_policy_instead_of_saving_an_obsolete_admission() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy(dir.path()).await;
        let keys = Keys::generate();
        let event = EventBuilder::new(Kind::Metadata, "{}")
            .finalize(&keys)
            .unwrap();
        drop(policy.pending_saves.begin(&event).unwrap());
        policy.pending_saves.failed(&event).unwrap();
        let pending = policy.pending_saves.read(event.id).unwrap().unwrap();
        // The author is no longer a participant: do not blindly persist.
        policy
            .retry_pending_saves(pending.next_attempt)
            .await
            .unwrap();
        assert!(policy
            .ctx
            .database
            .event_by_id(&event.id)
            .await
            .unwrap()
            .is_none());
        policy
            .retry_pending_saves(pending.expires_at)
            .await
            .unwrap();
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
        assert!(policy.ctx.purgatory.is_expired(&event.id));
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.test")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.test")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    #[tokio::test]
    async fn expiry_releases_only_unsaved_pr_roots_and_preserves_committed_events() {
        use crate::git::storage::{FamilyKey, LocalGitStorage};
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let keys = Keys::generate();
        let storage = LocalGitStorage::new(policy.ctx.git_data_path.clone());
        let key = FamilyKey::sha1("pending-test").unwrap();
        let family = storage.ensure_family(&key).unwrap();
        let view = policy
            .ctx
            .git_data_path
            .join(keys.public_key().to_bech32().unwrap())
            .join("pending-test.git");
        std::fs::create_dir_all(view.parent().unwrap()).unwrap();
        storage.create_thin_view(&key, &view).unwrap();
        let tree = git(&family, &["mktree"]);
        let oid = git(&family, &["commit-tree", &tree, "-m", "pending"]);
        let event = EventBuilder::new(Kind::GitPullRequest, "pending")
            .tags([
                Tag::custom("a", [format!("30617:{}:pending-test", keys.public_key())]),
                Tag::custom("c", [&oid]),
            ])
            .finalize(&keys)
            .unwrap();
        let reference = format!("refs/nostr/{}", event.id);
        git(&view, &["update-ref", &reference, &oid]);
        let retained = storage.retain_tip(&key, &reference, &oid).unwrap();
        let shared = storage
            .retain_tip(&key, "refs/nostr/another-event", &oid)
            .unwrap();
        storage.advertise_base_tip(&key, &reference, &oid).unwrap();
        let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags([
                Tag::identifier("pending-test"),
                Tag::custom(
                    "clone",
                    [format!(
                        "https://{}/{}/pending-test.git",
                        policy.ctx.config.service_address(),
                        keys.public_key().to_bech32().unwrap()
                    )],
                ),
                Tag::custom(
                    "relays",
                    [format!("wss://{}", policy.ctx.config.service_address())],
                ),
            ])
            .finalize(&keys)
            .unwrap();
        policy.ctx.database.save_event(&announcement).await.unwrap();
        let failing = Arc::new(FailingDatabase {
            inner: policy.ctx.database.clone(),
            fail: AtomicBool::new(true),
            saves: AtomicUsize::new(0),
        });
        policy.ctx.database = failing.clone();
        assert!(matches!(
            policy
                .admit_event(&event, &"127.0.0.1:1234".parse().unwrap())
                .await,
            WritePolicyResult::Reject { status: false, .. }
        ));
        assert!(
            policy
                .pending_saves
                .read(event.id)
                .unwrap()
                .unwrap()
                .save_failed
        );
        let deadline = policy
            .pending_saves
            .read(event.id)
            .unwrap()
            .unwrap()
            .expires_at;
        policy.retry_pending_saves(deadline).await.unwrap();
        assert!(crate::git::get_ref_commit(&view, &reference).is_none());
        assert!(crate::git::get_ref_commit(&family, &retained).is_none());
        assert_eq!(
            crate::git::get_ref_commit(&family, &shared),
            Some(oid.clone())
        );

        // Simulate a crash after the database committed but before intent removal.
        git(&view, &["update-ref", &reference, &oid]);
        storage.retain_tip(&key, &reference, &oid).unwrap();
        drop(policy.pending_saves.begin(&event).unwrap());
        failing.fail.store(false, Ordering::SeqCst);
        policy.ctx.database.save_event(&event).await.unwrap();
        let deadline = policy
            .pending_saves
            .read(event.id)
            .unwrap()
            .unwrap()
            .expires_at;
        policy.retry_pending_saves(deadline).await.unwrap();
        assert_eq!(
            crate::git::get_ref_commit(&view, &reference),
            Some(oid.clone())
        );
        assert_eq!(crate::git::get_ref_commit(&family, &retained), Some(oid));
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
    }
    #[tokio::test]
    async fn failed_announcement_promotion_retries_existing_git_without_a_push() {
        use crate::git::storage::{FamilyKey, LocalGitStorage};
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let keys = Keys::generate();
        let identifier = "pending-announcement";
        let event = EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags([
                Tag::identifier(identifier),
                Tag::custom(
                    "clone",
                    [format!(
                        "https://{}/{}/{identifier}.git",
                        policy.ctx.config.service_address(),
                        keys.public_key().to_bech32().unwrap()
                    )],
                ),
                Tag::custom(
                    "relays",
                    [format!("wss://{}", policy.ctx.config.service_address())],
                ),
            ])
            .finalize(&keys)
            .unwrap();
        let addr = "127.0.0.1:1234".parse().unwrap();
        assert!(matches!(
            policy.admit_event(&event, &addr).await,
            WritePolicyResult::Reject { status: true, .. }
        ));
        let storage = LocalGitStorage::new(policy.ctx.git_data_path.clone());
        let key = FamilyKey::sha1(identifier).unwrap();
        let family = storage.ensure_family(&key).unwrap();
        let view = policy.ctx.git_data_path.join(
            RepositoryAnnouncement::from_event(event.clone())
                .unwrap()
                .repo_path(),
        );
        let tree = git(&family, &["mktree"]);
        let oid = git(&family, &["commit-tree", &tree, "-m", "ready"]);
        git(&view, &["update-ref", "refs/heads/main", &oid]);
        let failing = Arc::new(FailingDatabase {
            inner: policy.ctx.database.clone(),
            fail: AtomicBool::new(true),
            saves: AtomicUsize::new(0),
        });
        policy.ctx.database = failing.clone();
        let hooks = NostrPurgatoryPromotionHooks::recovery_only(&policy);
        crate::git::sync::process_purgatory_announcements(
            identifier,
            &view,
            &policy.ctx.database,
            None,
            &policy.ctx.purgatory,
            &policy.ctx.git_data_path,
            Some(&hooks),
        )
        .await;
        assert!(policy
            .ctx
            .database
            .event_by_id(&event.id)
            .await
            .unwrap()
            .is_none());
        let pending = policy.pending_saves.read(event.id).unwrap().unwrap();
        assert!(pending.save_failed);
        failing.fail.store(false, Ordering::SeqCst);
        policy
            .retry_pending_saves(pending.next_attempt)
            .await
            .unwrap();
        assert_eq!(
            policy.ctx.database.event_by_id(&event.id).await.unwrap(),
            Some(event.clone())
        );
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn ephemeral_direct_events_do_not_become_pending_database_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let keys = Keys::generate();
        policy.relay_owner_pubkey = Some(keys.public_key());
        let event = EventBuilder::new(Kind::from(20001), "ephemeral")
            .finalize(&keys)
            .unwrap();
        assert!(matches!(
            policy
                .admit_event(&event, &"127.0.0.1:1234".parse().unwrap())
                .await,
            WritePolicyResult::Accept
        ));
        assert!(policy
            .ctx
            .database
            .event_by_id(&event.id)
            .await
            .unwrap()
            .is_none());
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
    }
    #[tokio::test]
    async fn admission_is_the_only_save_and_failed_sync_is_not_rejection_cached() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let failing = Arc::new(FailingDatabase {
            inner: policy.ctx.database.clone(),
            fail: AtomicBool::new(false),
            saves: AtomicUsize::new(0),
        });
        policy.ctx.database = failing.clone();
        let keys = Keys::generate();
        let direct = EventBuilder::new(Kind::GitUserGraspList, "direct")
            .finalize(&keys)
            .unwrap();
        // A successful direct result must stop the framework before its own
        // save path, even if a deletion removes the payload before the ACK.
        assert!(matches!(
            policy
                .admit_event(&direct, &"127.0.0.1:1234".parse().unwrap())
                .await,
            WritePolicyResult::Reject { status: true, .. }
        ));
        assert_eq!(failing.saves.load(Ordering::SeqCst), 1);
        failing
            .inner
            .delete(Filter::new().id(direct.id))
            .await
            .unwrap();
        let index = Arc::new(crate::sync::rejected_index::RejectedEventsIndex::new(
            Duration::from_secs(120),
            Duration::from_secs(3600),
        ));
        let relay = policy.local_relay().unwrap();
        let synced = EventBuilder::new(Kind::GitUserGraspList, "sync")
            .finalize(&keys)
            .unwrap();
        assert_eq!(
            crate::sync::SyncManager::process_event_static(
                &synced,
                "wss://source.example",
                &policy.ctx.database,
                &policy,
                &relay,
                &index,
                SaveContext::RelaySync
            )
            .await,
            crate::sync::ProcessResult::Saved
        );
        assert_eq!(failing.saves.load(Ordering::SeqCst), 2);
        failing.fail.store(true, Ordering::SeqCst);
        let pending = EventBuilder::new(Kind::GitUserGraspList, "failed")
            .finalize(&keys)
            .unwrap();
        assert_eq!(
            crate::sync::SyncManager::process_event_static(
                &pending,
                "wss://source.example",
                &policy.ctx.database,
                &policy,
                &relay,
                &index,
                SaveContext::RelaySync
            )
            .await,
            crate::sync::ProcessResult::PersistenceError
        );
        assert!(policy.pending_saves.read(pending.id).unwrap().is_some());
        assert!(!index.contains(&pending.id));
    }
    #[tokio::test]
    async fn maintainer_presave_failure_does_not_reconcile_or_write_twice() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy(dir.path()).await;
        let owner = Keys::generate();
        let maintainer = Keys::generate();
        let identifier = "pending-membership";
        let invitation = EventBuilder::new(Kind::GitRepoAnnouncement, "owner")
            .tags([
                Tag::identifier(identifier),
                Tag::custom(
                    "clone",
                    [format!(
                        "https://{}/{}/{identifier}.git",
                        policy.ctx.config.service_address(),
                        owner.public_key().to_bech32().unwrap()
                    )],
                ),
                Tag::custom(
                    "relays",
                    [format!("wss://{}", policy.ctx.config.service_address())],
                ),
                Tag::custom("maintainers", [maintainer.public_key().to_hex()]),
            ])
            .finalize(&owner)
            .unwrap();
        policy.ctx.database.save_event(&invitation).await.unwrap();
        let event = EventBuilder::new(Kind::GitRepoAnnouncement, "accept invitation")
            .tags([
                Tag::identifier(identifier),
                Tag::custom("clone", ["https://elsewhere.example/repo.git"]),
                Tag::custom("relays", ["wss://elsewhere.example"]),
            ])
            .finalize(&maintainer)
            .unwrap();
        let failing = Arc::new(FailingDatabase {
            inner: policy.ctx.database.clone(),
            fail: AtomicBool::new(true),
            saves: AtomicUsize::new(0),
        });
        policy.ctx.database = failing.clone();
        assert!(matches!(
            policy
                .admit_event(&event, &"127.0.0.1:1234".parse().unwrap())
                .await,
            WritePolicyResult::Reject { status: false, .. }
        ));
        assert_eq!(failing.saves.load(Ordering::SeqCst), 1);
        assert!(policy
            .ctx
            .database
            .event_by_id(&event.id)
            .await
            .unwrap()
            .is_none());
        let pending = policy.pending_saves.read(event.id).unwrap().unwrap();
        failing.fail.store(false, Ordering::SeqCst);
        policy
            .retry_pending_saves(pending.next_attempt)
            .await
            .unwrap();
        assert_eq!(failing.saves.load(Ordering::SeqCst), 2);
        assert_eq!(
            policy.ctx.database.event_by_id(&event.id).await.unwrap(),
            Some(event.clone())
        );
        assert!(policy.pending_saves.read(event.id).unwrap().is_none());
    }
}
