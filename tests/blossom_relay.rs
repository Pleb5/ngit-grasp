//! Exercise relay acceptance and restart against the real keeper server.
#![cfg(unix)]
mod common;
#[path = "common/blossom.rs"]
mod keeper_fixture;

use common::{relay::BlossomOptions, setup_announcement_on_relay, TestRelay};
use keeper_fixture::KeeperServer;
use ngit_grasp::blossom::{
    server::{BlossomServer, ListPage, VerifiedBody},
    Sha256,
};
use nostr_sdk::prelude::*;
use std::time::Duration;

#[tokio::test]
async fn opted_in_issue_survives_restart_and_releases_its_deleted_attachment() {
    let keeper = Keys::generate();
    let owner = Keys::generate();
    let Some(server) = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true).await else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let relay = TestRelay::start_with_blossom(BlossomOptions {
        data_path: data.path().to_path_buf(),
        server_url: server.url.to_string(),
        keeper_keys: keeper.clone(),
        budget_file: None,
        repositories: vec![format!("30617:{}:repo", owner.public_key())],
    })
    .await;
    let (_announcement, _repository) =
        setup_announcement_on_relay(&relay, &owner, &[&relay.domain()], "repo").await;
    let bytes = b"image attached to an opted-in repository issue";
    let sha = Sha256::digest(bytes);
    let uploaded = server
        .client(&owner)
        .upload(VerifiedBody::from_bytes(bytes, sha, 1024, Some("image/png".into())).unwrap())
        .await
        .unwrap();
    let client = Client::new();
    client.add_relay(relay.url()).await.unwrap();
    client.connect().await;
    let event = EventBuilder::new(Kind::GitIssue, uploaded.url.to_string())
        .tags([Tag::custom(
            "a",
            [format!("30617:{}:repo", owner.public_key())],
        )])
        .finalize(&owner)
        .unwrap();
    client.send_event(&event).await.unwrap();
    let k = server.client(&keeper);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if k.list(ListPage::first(10))
                .await
                .unwrap()
                .blobs
                .iter()
                .any(|blob| blob.sha256 == sha)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("accepted issue becomes keeper owned");
    server.client(&owner).release(sha).await.unwrap();
    client.disconnect().await;
    let relay = relay.restart().await;
    assert_eq!(k.fetch(sha, 1024).await.unwrap().size, bytes.len() as u64);
    let nip11: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{}/", relay.domain()))
        .header("Accept", "application/nostr+json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(nip11["blossom_servers"][0], server.url.as_str());
    let client = Client::new();
    client.add_relay(relay.url()).await.unwrap();
    client.connect().await;
    let deletion = EventBuilder::new(Kind::EventDeletion, "delete issue")
        .tags([Tag::event(event.id)])
        .custom_created_at(Timestamp::from_secs(event.created_at.as_secs() + 1))
        .finalize(&owner)
        .unwrap();
    client.send_event(&deletion).await.unwrap();
    let http = reqwest::Client::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let metrics = http
                .get(format!("http://{}/metrics", relay.domain()))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            if metrics
                .lines()
                .any(|line| line == "ngit_blossom_references{state=\"held\"} 1")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("deleted issue moves its retained blob into held state");
    tokio::time::timeout(Duration::from_secs(15), async {
        while k.head(sha).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a held event no longer protects keeper ownership");
    client.disconnect().await;
    relay.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn hosted_repository_with_empty_opt_in_list_does_not_claim_attachments() {
    let keeper = Keys::generate();
    let owner = Keys::generate();
    let Some(server) = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true).await else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let relay = TestRelay::start_with_blossom(BlossomOptions {
        data_path: data.path().to_path_buf(),
        server_url: server.url.to_string(),
        keeper_keys: keeper.clone(),
        budget_file: None,
        repositories: Vec::new(),
    })
    .await;
    let (_announcement, _repository) =
        setup_announcement_on_relay(&relay, &owner, &[&relay.domain()], "not-opted-in").await;
    let bytes = b"hosted does not imply retained";
    let sha = Sha256::digest(bytes);
    let uploaded = server
        .client(&owner)
        .upload(VerifiedBody::from_bytes(bytes, sha, 1024, None).unwrap())
        .await
        .unwrap();
    let client = Client::new();
    client.add_relay(relay.url()).await.unwrap();
    client.connect().await;
    let event = EventBuilder::new(Kind::GitIssue, uploaded.url.to_string())
        .tags([Tag::custom(
            "a",
            [format!("30617:{}:not-opted-in", owner.public_key())],
        )])
        .finalize(&owner)
        .unwrap();
    client.send_event(&event).await.unwrap();
    assert!(server
        .client(&keeper)
        .list(ListPage::first(10))
        .await
        .unwrap()
        .blobs
        .is_empty());
    client.disconnect().await;
    relay.stop().await;
    server.stop().await;
}

#[tokio::test]
async fn fair_ci_budgets_verify_provenance_evict_old_borrowing_and_survive_restart() {
    let keeper = Keys::generate();
    let owner = Keys::generate();
    let coordinator = Keys::generate();
    let provider = Keys::generate();
    let Some(server) = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true).await else {
        return;
    };
    let data = tempfile::tempdir().unwrap();
    let budget = data.path().join("budget.toml");
    std::fs::write(&budget, "total_bytes=100\nmember_bytes=0\nnon_member_bytes=0\nlog_bytes=100\nartifact_bytes=0\n[default_share]\nlogs=40\nartifacts=0\n").unwrap();
    let address = |repo: &str| format!("30617:{}:{repo}", owner.public_key());
    let relay = TestRelay::start_with_blossom(BlossomOptions {
        data_path: data.path().to_path_buf(),
        server_url: server.url.to_string(),
        keeper_keys: keeper.clone(),
        repositories: vec![address("a"), address("b")],
        budget_file: Some(budget),
    })
    .await;
    for repo in ["a", "b"] {
        setup_announcement_on_relay(&relay, &owner, &[&relay.domain()], repo).await;
    }
    let client = Client::new();
    client.add_relay(relay.url()).await.unwrap();
    client.connect().await;
    let base = Timestamp::now().as_secs() - 100;
    let mut grants = std::collections::BTreeMap::new();
    for repo in ["a", "b"] {
        let grant = EventBuilder::new(Kind::from(9843), "")
            .tags([
                Tag::custom("a", [address(repo)]),
                Tag::public_key(coordinator.public_key()),
            ])
            .custom_created_at(Timestamp::from(base))
            .finalize(&owner)
            .unwrap();
        client.send_event(&grant).await.unwrap();
        grants.insert(repo, grant);
    }
    let k = server.client(&keeper);
    let mut hashes = Vec::new();
    let mut events = Vec::new();
    for (n, size, repo) in [
        (1_u8, 40, "a"),
        (2, 10, "a"),
        (3, 20, "a"),
        (4, 10, "b"),
        (5, 30, "b"),
    ] {
        let bytes = vec![n; size];
        let sha = Sha256::digest(&bytes);
        let uploaded = server
            .client(&owner)
            .upload(VerifiedBody::from_bytes(&bytes, sha, 1024, Some("text/plain".into())).unwrap())
            .await
            .unwrap();
        let bindings = vec![
            Tag::custom("a", [address(repo)]),
            Tag::custom("c", ["0123456789012345678901234567890123456789"]),
            Tag::custom("w", [".ngit/test.yaml", "hash"]),
            Tag::custom("o", ["push"]),
        ];
        let run = format!("budget-run-{n}");
        let mut tags = bindings.clone();
        tags.extend([
            Tag::custom("q", [format!("39842:{}:{run}", coordinator.public_key())]),
            Tag::custom("job", ["build"]),
            Tag::custom("logs", [uploaded.url.to_string()]),
        ]);
        let event = EventBuilder::new(Kind::from(9841), "")
            .tags(tags)
            .finalize(&provider)
            .unwrap();
        client.send_event(&event).await.unwrap();
        let grant = &grants[repo];
        let mut tags = bindings;
        tags.extend([
            Tag::custom("r", [run]),
            Tag::custom("queued_at", [(base + 1 + u64::from(n)).to_string()]),
            Tag::custom(
                "q",
                [
                    grant.id.to_hex(),
                    String::new(),
                    owner.public_key().to_hex(),
                    "service-request".into(),
                ],
            ),
            Tag::custom(
                "q",
                [
                    event.id.to_hex(),
                    String::new(),
                    provider.public_key().to_hex(),
                    "build".into(),
                    "success".into(),
                ],
            ),
        ]);
        let proof = EventBuilder::new(Kind::from(9842), "")
            .tags(tags)
            .finalize(&coordinator)
            .unwrap();
        client.send_event(&proof).await.unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if k.list(ListPage::first(20))
                    .await
                    .unwrap()
                    .blobs
                    .iter()
                    .any(|b| b.sha256 == sha)
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("authorized CI result becomes retained");
        hashes.push(sha);
        events.push(event);
    }
    let owned: Vec<_> = k
        .list(ListPage::first(20))
        .await
        .unwrap()
        .blobs
        .into_iter()
        .map(|b| b.sha256)
        .collect();
    assert!(!owned.contains(&hashes[1]));
    for n in [0, 2, 3, 4] {
        assert!(owned.contains(&hashes[n]));
    }
    client.disconnect().await;
    let relay = relay.restart().await;
    let client = Client::new();
    client.add_relay(relay.url()).await.unwrap();
    client.connect().await;
    client.send_event(&events[1]).await.unwrap();
    // Observe the post-restart accounting census, rather than sleeping and
    // assuming replay/rebuild has finished.
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let metrics = reqwest::get(format!("http://{}/metrics", relay.domain()))
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            if metrics
                .lines()
                .any(|line| line == "ngit_blossom_budget_bytes{category=\"physical\"} 100")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("budget accounting rebuilt after restart");
    assert!(!k
        .list(ListPage::first(20))
        .await
        .unwrap()
        .blobs
        .iter()
        .any(|b| b.sha256 == hashes[1]));
    client.disconnect().await;
    relay.stop().await;
    server.stop().await;
}
