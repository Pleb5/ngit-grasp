mod common;

use common::{publish_served_audit_repo_with_state, wait_for_event_served, TestRelay};
use grasp_audit::{
    run_probe_with_options, AuditClient, AuditConfig, NetworkMode, ProbeOptions,
    DETERMINISTIC_COMMIT_HASH,
};
use nostr_sdk::prelude::*;
use std::time::Duration;

#[tokio::test]
async fn probe_scopes_same_identifier_states_and_reports_extra_refs() {
    let relay = TestRelay::start().await;
    let client = AuditClient::new(relay.url(), AuditConfig::shared())
        .await
        .unwrap();
    let (announcement, identifier, initial_state) =
        publish_served_audit_repo_with_state(&client, "probe-scope").await;
    let owner_path = relay.git_data_path().join(
        ngit_grasp::nostr::events::RepositoryAnnouncement::from_event(announcement.clone())
            .unwrap()
            .repo_path(),
    );
    let unrelated = Keys::generate();
    let foreign_announcement =
        common::create_repo_announcement(&unrelated, &[&relay.domain()], &identifier);
    // Ensure the probe selects the owner's announcement, while the unrelated
    // repository supplies the newest state for this identifier.
    let foreign_announcement = EventBuilder::new(foreign_announcement.kind, "")
        .tags(foreign_announcement.tags.iter().cloned())
        .custom_created_at(Timestamp::from_secs(announcement.created_at.as_secs() - 1))
        .finalize(&unrelated)
        .unwrap();
    let foreign_path = relay.git_data_path().join(
        ngit_grasp::nostr::events::RepositoryAnnouncement::from_event(foreign_announcement.clone())
            .unwrap()
            .repo_path(),
    );
    std::fs::create_dir_all(foreign_path.parent().unwrap()).unwrap();
    let cloned = grasp_audit::git_command()
        .args(["clone", "--bare"])
        .arg(&owner_path)
        .arg(&foreign_path)
        .output()
        .unwrap();
    assert!(
        cloned.status.success(),
        "{}",
        String::from_utf8_lossy(&cloned.stderr)
    );
    client
        .send_event(foreign_announcement.clone())
        .await
        .unwrap();
    let foreign_state = EventBuilder::new(Kind::RepoState, "")
        .tags([
            Tag::identifier(&identifier),
            Tag::custom("refs/heads/foreign", [DETERMINISTIC_COMMIT_HASH]),
            Tag::custom("HEAD", ["ref: refs/heads/foreign"]),
        ])
        .custom_created_at(Timestamp::from_secs(initial_state.created_at.as_secs() + 1))
        .finalize(&unrelated)
        .unwrap();
    client.send_event(foreign_state.clone()).await.unwrap();
    for event in [&foreign_announcement, &foreign_state, &initial_state] {
        wait_for_event_served(relay.url(), &event.id, Duration::from_secs(10))
            .await
            .unwrap();
    }

    let report = run_probe_with_options(
        relay.url(),
        None,
        true,
        10,
        30,
        ProbeOptions {
            network: NetworkMode::Local,
        },
    )
    .await;
    let selection = report
        .checks
        .iter()
        .find(|check| check.name == "serves_latest_announcement")
        .unwrap();
    assert_eq!(
        selection.detail.as_deref(),
        Some(
            format!(
                "{}/{}",
                client.public_key().to_bech32().unwrap(),
                identifier
            )
            .as_str()
        )
    );
    let check = report
        .checks
        .iter()
        .find(|check| check.name == "git_refs_match_state")
        .unwrap();
    assert!(check.passed, "{check:?}");

    for name in ["refs/heads/stale", "refs/tags/stale"] {
        let result = grasp_audit::git_command()
            .arg("--git-dir")
            .arg(&owner_path)
            .args(["update-ref", name, DETERMINISTIC_COMMIT_HASH])
            .output()
            .unwrap();
        assert!(result.status.success());
    }
    let report = run_probe_with_options(
        relay.url(),
        None,
        true,
        10,
        30,
        ProbeOptions {
            network: NetworkMode::Local,
        },
    )
    .await;
    let check = report
        .checks
        .iter()
        .find(|check| check.name == "git_refs_match_state")
        .unwrap();
    assert!(!check.passed);
    let error = check.error.as_deref().unwrap();
    assert!(
        error.contains("refs/heads/stale: unexpected ref"),
        "{error}"
    );
    assert!(error.contains("refs/tags/stale: unexpected ref"), "{error}");
    relay.stop().await;
}

/// The release job builds the audit CLI before running this binary-level check.
/// Both write paths run exclusively against this disposable service.
#[tokio::test]
#[ignore = "requires the separately built grasp-audit CLI"]
async fn audit_release_cli_on_local_service() {
    let relay = TestRelay::start_with_grasp_06_enabled().await;
    let binary = std::env::var_os("GRASP_AUDIT_TEST_BINARY")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .join("../grasp-audit")
        });
    for args in [
        &["probe", "--create-repo"][..],
        &["probe"],
        &["audit", "--spec", "all"],
    ] {
        let mut cmd = tokio::process::Command::new(&binary);
        cmd.args(args)
            .args(["--service", relay.url(), "--local", "--json"])
            .env_remove("GRASP_AUDIT_NSEC")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(300), cmd.output())
            .await
            .expect("local CLI exceeded deadline")
            .expect("build the grasp-audit CLI before running the release test");
        assert!(
            output.status.success(),
            "{args:?} failed\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        if args[0] == "probe" {
            assert_eq!(report["all_passed"], true);
            let checks = report["checks"].as_array().unwrap();
            assert!(checks
                .iter()
                .any(|check| check["name"] == "git_refs_match_state"));
            assert!(checks
                .iter()
                .all(|check| check["passed"] == true && check["skipped"] == false));
        } else {
            assert_eq!(report["outcome"], "pass");
            let specs = report["specs"].as_array().unwrap();
            for id in ["GRASP-01", "GRASP-06"] {
                let spec = specs.iter().find(|s| s["id"] == id).unwrap();
                assert!(spec["counts"]["passed"].as_u64().unwrap() > 0);
                assert_eq!(spec["counts"]["failed"], 0);
                let skipped: Vec<_> = spec["tests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|test| test["outcome"] == "skipped")
                    .map(|test| test["id"].as_str().unwrap())
                    .collect();
                if id == "GRASP-06" {
                    assert_eq!(skipped, ["prs_namespace_404_when_grasp06_not_advertised"]);
                } else {
                    assert!(skipped.is_empty(), "{skipped:?}");
                }
            }
        }
    }
    relay.stop().await;
}
