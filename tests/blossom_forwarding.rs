//! Public Blossom identity stays unchanged across a local forwarding hop.
#![cfg(unix)]
mod common;
#[path = "common/blossom.rs"]
mod keeper_fixture;

use common::{port, TestRelay};
use keeper_fixture::KeeperServer;
use ngit_grasp::blossom::{
    server::auth::{self, AuthAction},
    Sha256,
};
use nostr_sdk::prelude::*;
use std::time::Duration;

fn authorization(keys: &Keys, action: AuthAction, hash: Option<Sha256>, server: &str) -> String {
    auth::header_values(
        &auth::token(
            keys,
            action,
            hash,
            server,
            Duration::from_secs(300),
            Timestamp::now(),
        )
        .unwrap(),
    )
    .0
}

#[tokio::test]
async fn signed_upload_claim_list_range_and_delete_share_the_relay_endpoint() {
    let reservation = port::reserve_port();
    let public = format!("http://127.0.0.1:{}/", reservation.port());
    let keys = Keys::generate();
    let Some(backend) =
        KeeperServer::start_with_public_url(std::slice::from_ref(&keys), 3600, true, Some(&public))
            .await
    else {
        return;
    };
    let relay = TestRelay::start_with_blossom_proxy(reservation, backend.url.to_string()).await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let bytes = b"a forwarded repository attachment";
    let hash = Sha256::digest(bytes);
    let upload = format!("{public}upload");
    assert_eq!(
        client
            .put(&upload)
            .body(bytes.as_slice())
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .put(&upload)
            .header(
                "authorization",
                authorization(&keys, AuthAction::Upload, Some(hash), "elsewhere.example")
            )
            .header("x-sha-256", hash.to_hex())
            .body(bytes.as_slice())
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let response = client
        .put(&upload)
        .header(
            "authorization",
            authorization(&keys, AuthAction::Upload, Some(hash), "127.0.0.1"),
        )
        .header("x-sha-256", hash.to_hex())
        .header("content-type", "text/plain")
        .body(bytes.as_slice())
        .send()
        .await
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().await.unwrap()
    );
    let descriptor: serde_json::Value = response.json().await.unwrap();
    assert!(descriptor["url"].as_str().unwrap().starts_with(&public));
    assert_eq!(descriptor["sha256"], hash.to_hex());
    // A second owner claims the already stored bytes using a bodyless upload.
    let second_owner = Keys::generate();
    let claim = client
        .put(&upload)
        .header(
            "authorization",
            authorization(&second_owner, AuthAction::Upload, Some(hash), "127.0.0.1"),
        )
        .header("x-sha-256", hash.to_hex())
        .body("")
        .send()
        .await
        .unwrap();
    assert!(
        claim.status().is_success(),
        "claim failed: {} {}",
        claim.status(),
        claim.text().await.unwrap()
    );
    let second_list = client
        .get(format!("{public}list/{}", second_owner.public_key()))
        .header(
            "authorization",
            authorization(&second_owner, AuthAction::List, None, "127.0.0.1"),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(second_list.contains(&hash.to_hex()));
    let blob = format!("{public}{}.txt", hash.to_hex());
    let fetched = client
        .get(&blob)
        .header("accept", "application/nostr+json")
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.bytes().await.unwrap(), bytes.as_slice());
    let head = client.head(&blob).send().await.unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["content-length"], bytes.len().to_string());
    assert!(head.bytes().await.unwrap().is_empty());
    let range = client
        .get(&blob)
        .header("range", "bytes=2-10")
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), 206);
    assert_eq!(range.bytes().await.unwrap(), &bytes[2..11]);
    let preflight = client
        .request(reqwest::Method::OPTIONS, &upload)
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), 204);
    assert!(preflight.headers()["access-control-allow-headers"]
        .to_str()
        .unwrap()
        .contains("Authorization"));
    assert!(preflight.headers()["access-control-allow-methods"]
        .to_str()
        .unwrap()
        .contains("PUT"));
    let listed = client
        .get(format!("{public}list/{}", keys.public_key()))
        .header(
            "authorization",
            authorization(&keys, AuthAction::List, None, "127.0.0.1"),
        )
        .send()
        .await
        .unwrap();
    assert!(listed.status().is_success());
    assert!(listed.text().await.unwrap().contains(&hash.to_hex()));

    // The same listener still serves the original relay routes.
    let root = client
        .get(&public)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(root.to_lowercase().contains("<!doctype html>"));
    assert_eq!(
        client
            .get(format!("{public}icon.png"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let nip11: serde_json::Value = client
        .get(&public)
        .header("accept", "application/nostr+json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(nip11["blossom_servers"][0], public);
    let nip05: serde_json::Value = client
        .get(format!("{public}.well-known/nostr.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(nip05["names"]["_"].is_string());
    let ws = Client::new();
    ws.add_relay(relay.url()).await.unwrap();
    ws.connect().await;
    ws.fetch_events(Filter::new().kind(Kind::GitRepoAnnouncement).limit(1))
        .timeout(Duration::from_secs(5))
        .await
        .unwrap();
    ws.disconnect().await;
    let missing_repo = format!(
        "{public}{}/missing.git/info/refs?service=git-upload-pack",
        keys.public_key().to_bech32().unwrap()
    );
    let git = client.get(missing_repo).send().await.unwrap();
    assert_eq!(git.status(), 404);
    assert!(
        !git.headers().contains_key("x-reason"),
        "Git must not be routed to Blossom"
    );

    let deleted = client
        .delete(&blob)
        .header(
            "authorization",
            authorization(&keys, AuthAction::Delete, Some(hash), "127.0.0.1"),
        )
        .send()
        .await
        .unwrap();
    assert!(deleted.status().is_success());
    let listed = client
        .get(format!("{public}list/{}", keys.public_key()))
        .header(
            "authorization",
            authorization(&keys, AuthAction::List, None, "127.0.0.1"),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!listed.contains(&hash.to_hex()));
    relay.stop().await;
}

#[tokio::test]
async fn forwarding_disabled_keeps_the_existing_routes() {
    let relay = TestRelay::start().await;
    let client = reqwest::Client::new();
    let base = format!("http://{}/", relay.domain());
    let info: serde_json::Value = client
        .get(&base)
        .header("accept", "application/nostr+json")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(info
        .get("blossom_servers")
        .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)));
    let response = client.put(format!("{base}upload")).send().await.unwrap();
    assert!(!response.headers().contains_key("x-reason"));
    relay.stop().await;
}
