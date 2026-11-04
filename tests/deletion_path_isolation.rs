//! Regression tests: untrusted Nostr event content must never select
//! filesystem paths.
//!
//! These tests guard the boundary between Nostr-derived identifiers and the
//! filesystem. The scenario exercised here is the PR-event deletion path:
//! `DeletionService::delete_pr_event_git_refs` resolves repository paths from
//! the deleted event's `a`-tag coordinates. Those coordinates are
//! attacker-authored content — a signed event says nothing about the safety
//! of the identifier inside its `a` tags — so a coordinate such as
//! `30617:<pubkey>:../../victim` must never be joined into a filesystem path.

#[path = "common/mod.rs"]
mod common;

use common::{build_deletion, publish_served_repo, wait_until_not_served, TestRelay};
use grasp_audit::{git_command, AuditClient, AuditConfig, DETERMINISTIC_COMMIT_HASH};
use nostr_sdk::prelude::*;
use std::path::Path;
use std::process::Output;

/// Run git hermetically, failing loudly on error.
fn git(dir: Option<&Path>, args: &[&str]) -> Output {
    let mut command = git_command();
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    let output = command.args(args).output().expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// Whether `ref_name` resolves in the bare repository at `repo`.
fn bare_ref_exists(repo: &Path, ref_name: &str) -> bool {
    std::process::Command::new("git")
        .args(["rev-parse", "--verify", "--quiet", ref_name])
        .current_dir(repo)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Write a blob into `repo` and return its object id, so planted refs point
/// at a real object without needing a commit graph.
fn plant_blob(repo: &Path, contents: &str) -> String {
    use std::io::Write;
    use std::process::Stdio;
    let mut child = git_command()
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn git hash-object");
    child
        .stdin
        .take()
        .expect("hash-object stdin")
        .write_all(contents.as_bytes())
        .expect("write blob");
    let output = child.wait_with_output().expect("finish hash-object");
    assert!(output.status.success(), "hash-object failed");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A PR-event deletion must only touch repositories inside the configured
/// Git data root.
///
/// Setup plants the PR ref `refs/nostr/<event-id>` in two bare repositories:
/// the attacker's own hosted repository (inside the data root — the
/// legitimate deletion target) and a decoy "victim" repository placed
/// *outside* the data root, exactly where the traversal identifier
/// `../../victim` resolves when joined behind the attacker's owner
/// directory. Deleting the attacker's own PR event must remove the ref from
/// the hosted repository and must leave the decoy untouched.
#[tokio::test]
async fn pr_event_deletion_cannot_touch_repositories_outside_git_data_root() {
    let root = tempfile::tempdir().expect("create test root");
    let git_data_path = root.path().join("git-data");
    let relay_data_path = root.path().join("relay-data");
    std::fs::create_dir_all(&git_data_path).expect("create git data dir");
    std::fs::create_dir_all(&relay_data_path).expect("create relay data dir");

    // Decoy repository outside the Git data root. The unvalidated join
    // `<git-data>/<npub>/../../victim.git` resolves to this directory.
    let victim_repo = root.path().join("victim.git");
    git(
        None,
        &[
            "init",
            "--bare",
            "--quiet",
            victim_repo.to_str().expect("victim path is UTF-8"),
        ],
    );

    let relay = TestRelay::start_with_grasp_06_paths(git_data_path.clone(), relay_data_path).await;
    let client = AuditClient::new(relay.url(), AuditConfig::isolated())
        .await
        .expect("create audit client");

    // A fully served repository for the attacker: announcement promoted out
    // of purgatory by a state event plus a pushed commit.
    let (_announcement, repo_id) = publish_served_repo(&client, "pr-a-tag-traversal").await;

    // The attacker's own hosted repository inside the data root.
    let own_repo = git_data_path
        .join(client.public_key().to_bech32().expect("npub"))
        .join(format!("{repo_id}.git"));

    // PR event carrying two `a` tags: the legitimate coordinate first
    // (admission resolves repositories from it) and a traversal coordinate
    // naming the decoy. Admission must not constrain extra `a` tags for this
    // to reproduce; the point of the test is that later path resolution must
    // never trust them regardless.
    let attacker_hex = client.public_key().to_hex();
    let pr_event = nostr_sdk::prelude::EventBuilder::new(Kind::GitPullRequest, "traversal probe")
        .tag(Tag::custom(
            "a",
            vec![format!("30617:{attacker_hex}:{repo_id}")],
        ))
        .tag(Tag::custom(
            "a",
            vec![format!("30617:{attacker_hex}:../../victim")],
        ))
        .tag(Tag::custom(
            "c",
            vec![DETERMINISTIC_COMMIT_HASH.to_string()],
        ))
        .finalize(client.keys())
        .expect("build PR event");
    client
        .send_event(pr_event.clone())
        .await
        .expect("relay accepts PR event with available git data");

    let ref_name = format!("refs/nostr/{}", pr_event.id.to_hex());
    let victim_oid = plant_blob(&victim_repo, "decoy object\n");
    let own_oid = plant_blob(&own_repo, "hosted object\n");
    git(Some(&own_repo), &["update-ref", &ref_name, &own_oid]);
    git(Some(&victim_repo), &["update-ref", &ref_name, &victim_oid]);

    // Delete the attacker's own PR event. Deletion lifecycle effects are
    // applied before the relay replies OK; the wait makes the test robust to
    // a future asynchronous implementation.
    let deletion = build_deletion(&client, &[pr_event.id], &[]);
    client
        .send_event(deletion)
        .await
        .expect("relay accepts deletion request");
    wait_until_not_served(&client, pr_event.id).await;

    // Control: the PR ref inside the data root was removed, proving the
    // deletion machinery ran over the event's coordinates.
    assert!(
        !bare_ref_exists(&own_repo, &ref_name),
        "control failed: the PR ref inside the Git data root was not removed"
    );

    // Security assertion: the deletion must not have escaped the data root.
    assert!(
        bare_ref_exists(&victim_repo, &ref_name),
        "SECURITY: deleting a PR event removed a ref from a repository \
         outside the Git data root — the unvalidated `a`-tag coordinate \
         `30617:<pubkey>:../../victim` was joined into a filesystem path"
    );
}

/// A PR-event deletion must not remove directories outside the Git data
/// root through the GRASP-06 clone-tag identifier mapping.
///
/// `prs_identifiers_named_by_event_clone_tags` percent-decodes the clone
/// URL's repository segment *after* splitting the URL path on `/`, so a
/// segment like `..%2F..%2F..%2Fvictim` survives segment counting and
/// decodes to a traversal identifier. The deletion-time collector
/// (`collect_grasp06_repo_paths_for_pr_event`) — unlike the admission-time
/// check in `PrEventPolicy::git_data_check` — performs no
/// `validate_repository_identifier` call, so the decoded identifier is
/// joined into `prs_repo_path`, and `remove_prs_repo_if_empty`'s
/// `is_prs_repo_path` prefix check is lexical: `prs/<hex>/../../..` still
/// starts with `prs/`. If the referenced directory is an empty git
/// repository, `remove_dir_all` deletes it.
///
/// This test plants an empty bare repository exactly where the decoded
/// traversal resolves and asserts it survives the deletion of the
/// attacker's own PR event.
#[tokio::test]
async fn pr_event_deletion_cannot_remove_directories_outside_git_data_root() {
    let root = tempfile::tempdir().expect("create test root");
    let git_data_path = root.path().join("git-data");
    let relay_data_path = root.path().join("relay-data");
    std::fs::create_dir_all(&git_data_path).expect("create git data dir");
    std::fs::create_dir_all(&relay_data_path).expect("create relay data dir");

    // Decoy: an empty bare repository OUTSIDE the Git data root. The
    // traversal identifier `../../../victim` joined as
    // `prs/<submitter-hex>/../../../victim.git` climbs out of the
    // git-data tree and lands here.
    //
    // Kernel path resolution requires every prefix of a `..`-containing
    // path to exist, so the attack only resolves once the relay has
    // created the attacker's `/prs/` owner directory — which any attacker
    // achieves by pushing anything to `/prs/<their-npub>/<name>.git`
    // first. The directory is planted directly here; the relay behaviour
    // under test (untrusted identifier → path join) is identical.
    let victim_repo = root.path().join("victim.git");
    git(
        None,
        &[
            "init",
            "--bare",
            "--quiet",
            victim_repo.to_str().expect("victim path is UTF-8"),
        ],
    );

    let relay = TestRelay::start_with_grasp_06_paths(git_data_path.clone(), relay_data_path).await;
    let client = AuditClient::new(relay.url(), AuditConfig::isolated())
        .await
        .expect("create audit client");

    let (_announcement, repo_id) = publish_served_repo(&client, "prs-clone-traversal").await;

    let attacker_hex = client.public_key().to_hex();
    let relay_domain = relay
        .url()
        .trim_start_matches("ws://")
        .trim_start_matches("wss://")
        .to_string();

    std::fs::create_dir_all(git_data_path.join("prs").join(&attacker_hex))
        .expect("create attacker /prs/ owner directory prefix");

    // PR event with:
    // - a first, legitimate `a` tag so admission resolves the hosted repo,
    // - an extra `a` tag whose identifier is the traversal string,
    // - a clone tag naming this relay's /prs/ endpoint with the traversal
    //   percent-encoded into a single URL segment.
    let pr_event = nostr_sdk::prelude::EventBuilder::new(Kind::GitPullRequest, "prs traversal")
        .tag(Tag::custom(
            "a",
            vec![format!("30617:{attacker_hex}:{repo_id}")],
        ))
        .tag(Tag::custom(
            "a",
            vec![format!("30617:{attacker_hex}:../../../victim")],
        ))
        .tag(Tag::custom(
            "c",
            vec![DETERMINISTIC_COMMIT_HASH.to_string()],
        ))
        .tag(Tag::custom(
            "clone",
            vec![format!(
                "http://{relay_domain}/prs/{}/..%2F..%2F..%2Fvictim.git",
                client.public_key().to_bech32().expect("npub")
            )],
        ))
        .finalize(client.keys())
        .expect("build PR event");

    client
        .send_event(pr_event.clone())
        .await
        .expect("relay accepts PR event with available git data");

    let deletion = build_deletion(&client, &[pr_event.id], &[]);
    client
        .send_event(deletion)
        .await
        .expect("relay accepts deletion request");
    wait_until_not_served(&client, pr_event.id).await;

    // Security assertion: the decoy repository outside the data root must
    // still exist. `remove_prs_repo_if_empty` deletes zero-ref repositories
    // wholesale, so a traversal here means arbitrary directory deletion.
    assert!(
        victim_repo.is_dir(),
        "SECURITY: deleting a PR event removed a repository directory \
         outside the Git data root — the percent-decoded clone-tag \
         identifier `../../../victim` was joined into a /prs/ path whose \
         lexical prefix check does not resolve `..` components"
    );
}
