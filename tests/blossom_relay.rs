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
