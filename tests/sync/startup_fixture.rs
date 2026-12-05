//! Persistent repository and completion checks for startup concurrency tests.

use std::{path::Path, time::Duration};

use nostr_lmdb::NostrLmdb;
use nostr_sdk::prelude::*;
use tempfile::TempDir;

use crate::common::{fetch_metrics, TestRelay};

/// Seed the stopped target so its first historic batch includes the full inventory.
pub(super) async fn seed_startup_repository(
    git_source: &Path,
    announcement: &Event,
    state_event: &Event,
    issues: &[Event],
) -> (TempDir, TempDir) {
    let syncing_git_dir = tempfile::tempdir().expect("create syncing git dir");
    let syncing_data_dir = tempfile::tempdir().expect("create syncing relay data dir");
    let owner = announcement
        .pubkey
        .to_bech32()
        .expect("encode repository owner");
    let identifier = announcement
        .tags
        .identifier()
        .expect("repository identifier");
    let repository_path = syncing_git_dir
        .path()
        .join(owner)
        .join(format!("{identifier}.git"));
    std::fs::create_dir_all(repository_path.parent().unwrap()).expect("create repository owner");
    let clone = grasp_audit::git_command()
        .arg("clone")
        .arg("--bare")
        .arg(git_source)
        .arg(&repository_path)
        .output()
        .expect("clone persisted repository");
    assert!(
        clone.status.success(),
        "{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    {
        let database = NostrLmdb::builder(syncing_data_dir.path())
            .process_nip09(false)
            .process_nip62(false)
            .build()
            .await
            .expect("open fixture database");
        for event in [announcement, state_event].into_iter().chain(issues.iter()) {
            database
                .save_event(event)
                .await
                .expect("seed persisted event");
        }
        let persisted = database
            .query(Filter::new().ids(issues.iter().map(|issue| issue.id)))
            .await
            .expect("query persisted roots");
        assert_eq!(
            persisted.len(),
            issues.len(),
            "every root must be persisted before startup"
        );
    }
    (syncing_git_dir, syncing_data_dir)
}

/// Wait for confirmed historic coverage and the expected work on the measured relay.
pub(super) async fn wait_for_historic_completion(
    syncing: &TestRelay,
    proxy_url: &str,
    counts: impl Fn() -> (usize, usize),
    min_total: usize,
    deadline: Duration,
) -> Option<(usize, usize)> {
    let status_prefix = format!("ngit_sync_relay_connected{{relay=\"{proxy_url}\"}} ");
    tokio::time::timeout(deadline, async {
        loop {
            let (opened, rejected) = counts();
            let confirmed = fetch_metrics(syncing.url())
                .await
                .ok()
                .is_some_and(|metrics| {
                    metrics
                        .lines()
                        .any(|line| line.strip_prefix(&status_prefix) == Some("3"))
                });
            if confirmed && opened + rejected >= min_total {
                return (opened, rejected);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .ok()
}
