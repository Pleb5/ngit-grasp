//! Cross-path durability regressions using real Git storage and LMDB.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ngit_grasp::git::storage::{FamilyKey, LocalGitStorage};
use ngit_grasp::git::sync::process_newly_available_git_data;
use ngit_grasp::nostr::SharedDatabase;
use ngit_grasp::outbound::OutboundTargetPolicy;
use ngit_grasp::purgatory::sync::{RealSyncContext, ThrottleManager};
use ngit_grasp::purgatory::{PrsPlaceholderScope, Purgatory};
use ngit_grasp::sync::naughty_list::NaughtyListTracker;
use nostr_sdk::prelude::*;

fn git(repo: &Path, args: &[&str]) -> String {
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

fn commit(repo: &Path) -> String {
    let tree = git(repo, &["mktree"]);
    git(repo, &["commit-tree", &tree, "-m", "durability fixture"])
}

fn view(root: &Path, keys: &Keys, identifier: &str) -> PathBuf {
    let path = root
        .join(keys.public_key().to_bech32().unwrap())
        .join(format!("{identifier}.git"));
    LocalGitStorage::new(root)
        .create_thin_view(&FamilyKey::sha1(identifier).unwrap(), &path)
        .unwrap();
    path
}

#[tokio::test]
async fn empty_provisional_repository_is_not_promoted_by_failed_background_sync() {
    let directory = tempfile::tempdir().unwrap();
    let keys = Keys::generate();
    let id = "empty-provisional";
    let repo = view(directory.path(), &keys, id);
    let purgatory = Arc::new(Purgatory::new(directory.path()));
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags([
            Tag::identifier(id),
            // Rejected by the production outbound policy before any dial.
            Tag::custom("clone", ["http://127.0.0.1:1/unavailable.git"]),
        ])
        .finalize(&keys)
        .unwrap();
    purgatory.add_announcement(
        announcement.clone(),
        id.into(),
        keys.public_key(),
        repo.clone(),
        HashSet::new(),
    );
    let state = EventBuilder::new(Kind::RepoState, "")
        .tags([
            Tag::identifier(id),
            Tag::custom("refs/heads/main", ["a".repeat(40)]),
        ])
        .finalize(&keys)
        .unwrap();
    purgatory.add_state(state.clone(), id.into(), keys.public_key(), false);
    let naughty = Arc::new(NaughtyListTracker::with_defaults());
    let context = RealSyncContext::new(
        purgatory.clone(),
        database.clone(),
        directory.path().into(),
        None,
        None,
        None,
        naughty.clone(),
        OutboundTargetPolicy {
            allow_non_global: false,
        },
        None,
        None,
    );
    let manager = Arc::new(ThrottleManager::new(5, 100));
    let complete = tokio::time::timeout(
        Duration::from_secs(5),
        ngit_grasp::purgatory::sync::sync_identifier(&context, id, &manager, &naughty),
    )
    .await
    .unwrap();
    assert!(!complete);
    assert!(purgatory.contains_event(&announcement.id));
    assert!(purgatory.contains_event(&state.id));
    assert!(!purgatory.has_promotion_retry(id));
    assert!(database
        .event_by_id(&announcement.id)
        .await
        .unwrap()
        .is_none());

    // Defense in depth: even a direct empty-data call is not proof of arrival.
    let result = process_newly_available_git_data(
        &repo,
        &HashSet::new(),
        &database,
        None,
        &purgatory,
        directory.path(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.announcements_released, 0);
    assert!(purgatory.contains_event(&announcement.id));
}

#[tokio::test]
async fn unvalidated_claim_cannot_promote_live_or_after_checkpoint_and_lmdb_restart() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("git");
    let keys = Keys::generate();
    let id = "mismatched-claim";
    let repo = view(&root, &keys, id);
    let pushed = commit(&repo);
    let signed = "b".repeat(40);
    let event = EventBuilder::new(Kind::GitPullRequest, "mismatched commit")
        .tags([
            Tag::custom("a", [format!("30617:{}:{id}", keys.public_key().to_hex())]),
            Tag::custom("c", [signed]),
        ])
        .finalize(&keys)
        .unwrap();
    git(
        &repo,
        &["update-ref", &format!("refs/nostr/{}", event.id), &pushed],
    );
    let purgatory = Purgatory::new(&root);
    purgatory.add_pr_placeholder(event.id.to_hex(), pushed.clone());
    let claim = purgatory
        .claim_pr_placeholder(&event.id.to_hex(), &pushed, None, &event)
        .unwrap();
    assert!(purgatory
        .claim_pr_placeholder(&event.id.to_hex(), &pushed, None, &event)
        .is_none());
    assert_eq!(
        purgatory.events_for_author(&event.pubkey),
        vec![event.clone()],
        "deletion discovery must still see the unvalidated claim"
    );
    let db_path = directory.path().join("lmdb");
    let database: SharedDatabase = Arc::new(nostr_lmdb::NostrLmdb::open(&db_path).await.unwrap());
    // The claim is paused before validation. A competing promotion worker runs
    // to completion while the reservation is still held.
    let result = process_newly_available_git_data(
        &repo,
        &HashSet::new(),
        &database,
        None,
        &purgatory,
        &root,
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.prs_released, 0);
    assert!(database.event_by_id(&event.id).await.unwrap().is_none());
    assert!(purgatory.find_prs_for_identifier(id).is_empty());
    let checkpoint = directory.path().join("purgatory.json");
    purgatory.save_to_disk(&checkpoint).unwrap();
    let restored = Purgatory::new(&root);
    restored.restore_from_disk(&checkpoint).unwrap();
    assert!(restored.find_prs_for_identifier(id).is_empty());
    assert_eq!(
        restored.find_pr_placeholder(&event.id.to_hex()),
        Some(pushed)
    );
    assert!(!restored.is_pr_placeholder_claimed(&event.id.to_hex()));
    drop(database);
    let database: SharedDatabase = Arc::new(nostr_lmdb::NostrLmdb::open(&db_path).await.unwrap());
    let result = process_newly_available_git_data(
        &repo,
        &HashSet::new(),
        &database,
        None,
        &restored,
        &root,
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.prs_released, 0);
    assert!(database.event_by_id(&event.id).await.unwrap().is_none());
    drop(claim);
}

#[tokio::test]
async fn ordinary_pending_state_with_local_objects_promotes_without_remotes_or_retry_marker() {
    let directory = tempfile::tempdir().unwrap();
    let keys = Keys::generate();
    let id = "object-only";
    let repo = view(directory.path(), &keys, id);
    let oid = commit(&repo);
    let purgatory = Arc::new(Purgatory::new(directory.path()));
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
        .tags([Tag::identifier(id)])
        .finalize(&keys)
        .unwrap();
    purgatory.add_announcement(
        announcement.clone(),
        id.into(),
        keys.public_key(),
        repo.clone(),
        HashSet::new(),
    );
    let state = EventBuilder::new(Kind::RepoState, "")
        .tags([
            Tag::identifier(id),
            Tag::custom("refs/heads/main", [oid.clone()]),
        ])
        .finalize(&keys)
        .unwrap();
    purgatory.add_state(state.clone(), id.into(), keys.public_key(), false);
    let naughty = Arc::new(NaughtyListTracker::with_defaults());
    let context = RealSyncContext::new(
        purgatory.clone(),
        database.clone(),
        directory.path().into(),
        None,
        None,
        None,
        naughty.clone(),
        OutboundTargetPolicy {
            allow_non_global: false,
        },
        None,
        None,
    );
    assert!(ngit_grasp::git::list_refs(&repo).unwrap().is_empty());
    assert!(!purgatory.has_promotion_retry(id));
    assert!(
        ngit_grasp::purgatory::sync::sync_identifier(
            &context,
            id,
            &Arc::new(ThrottleManager::new(5, 100)),
            &naughty
        )
        .await
    );
    assert_eq!(
        database.event_by_id(&announcement.id).await.unwrap(),
        Some(announcement)
    );
    assert_eq!(database.event_by_id(&state.id).await.unwrap(), Some(state));
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/main"]), oid);
}

#[tokio::test]
async fn retry_for_another_event_cannot_establish_an_unrelated_empty_owner_view() {
    let directory = tempfile::tempdir().unwrap();
    let owner = Keys::generate();
    let unrelated = Keys::generate();
    let id = "shared-identifier";
    let source = view(directory.path(), &owner, id);
    let empty = view(directory.path(), &unrelated, id);
    let oid = commit(&source);
    git(
        &empty,
        &[
            "fetch",
            "--no-write-fetch-head",
            "--no-tags",
            source.to_str().unwrap(),
            &oid,
        ],
    );
    let purgatory = Purgatory::new(directory.path());
    let database: SharedDatabase = Arc::new(nostr_memory::MemoryDatabase::unbounded());
    for (keys, repo) in [(&owner, &source), (&unrelated, &empty)] {
        let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "")
            .tags([Tag::identifier(id)])
            .finalize(keys)
            .unwrap();
        purgatory.add_announcement(
            announcement,
            id.into(),
            keys.public_key(),
            repo.clone(),
            HashSet::new(),
        );
    }
    let state = EventBuilder::new(Kind::RepoState, "")
        .tags([Tag::identifier(id), Tag::custom("refs/heads/main", [oid])])
        .finalize(&owner)
        .unwrap();
    purgatory.add_state(state.clone(), id.into(), owner.public_key(), false);
    // Retry from a view that can read this family's objects, but whose owner
    // does not authorize the pending state. Its announcement is not eligible.
    purgatory.enqueue_promotion_retry(state.id, id, &empty);
    process_newly_available_git_data(
        &empty,
        &HashSet::new(),
        &database,
        None,
        &purgatory,
        directory.path(),
        None,
    )
    .await
    .unwrap();
    let pending = purgatory
        .find_announcement(&unrelated.public_key(), id)
        .expect("unrelated owner stays provisional");
    assert!(database
        .event_by_id(&pending.event.id)
        .await
        .unwrap()
        .is_none());
    assert!(ngit_grasp::git::list_refs(&empty).unwrap().is_empty());
    assert!(!purgatory.has_promotion_retry(id));
}

#[test]
fn scoped_claim_checkpoint_retains_only_the_original_binding() {
    let directory = tempfile::tempdir().unwrap();
    let submitter = Keys::generate();
    let other = Keys::generate();
    let purgatory = Purgatory::new(directory.path());
    let event = EventBuilder::new(Kind::GitPullRequest, "wrong signer and identifier")
        .tags([Tag::custom(
            "a",
            [format!("30617:{}:other", other.public_key().to_hex())],
        )])
        .finalize(&other)
        .unwrap();
    let scope = PrsPlaceholderScope {
        submitter: submitter.public_key(),
        identifier: "original".into(),
    };
    purgatory.add_prs_pr_placeholder(
        event.id.to_hex(),
        "a".repeat(40),
        scope.submitter,
        scope.identifier.clone(),
    );
    let _claim = purgatory
        .claim_pr_placeholder(&event.id.to_hex(), &"a".repeat(40), Some(&scope), &event)
        .unwrap();
    let checkpoint = directory.path().join("checkpoint.json");
    purgatory.save_to_disk(&checkpoint).unwrap();
    let restored = Purgatory::new(directory.path());
    restored.restore_from_disk(&checkpoint).unwrap();
    let entry = restored.find_pr(&event.id.to_hex()).unwrap();
    assert!(entry.event.is_none());
    assert_eq!(entry.prs_scope, Some(scope));
    assert_eq!(entry.commit, "a".repeat(40));
}
