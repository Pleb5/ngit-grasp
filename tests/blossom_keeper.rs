//! Compatibility with the actual keeper process, not an ownership simulation.
#![cfg(unix)]
#[path = "common/blossom.rs"]
mod fixture;

use fixture::KeeperServer;
use ngit_grasp::blossom::{
    server::{BlossomServer, ClaimOutcome, ListPage, ReleaseOutcome, VerifiedBody},
    Sha256,
};
use nostr_sdk::prelude::Keys;
use std::time::Duration;

fn body(bytes: &[u8]) -> VerifiedBody {
    VerifiedBody::from_bytes(
        bytes,
        Sha256::digest(bytes),
        1024,
        Some("text/plain".into()),
    )
    .unwrap()
}

#[tokio::test]
async fn ditto_claim_retries_and_owner_deletion_preserve_the_only_copy() {
    let keeper = Keys::generate();
    let user = Keys::generate();
    let Some(server) = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true).await else {
        return;
    };
    let k = server.client(&keeper);
    let u = server.client(&user);
    let bytes = b"only copy, owned by uploader and keeper";
    let sha = Sha256::digest(bytes);
    u.upload(body(bytes)).await.unwrap();
    for _ in 0..3 {
        assert!(matches!(
            k.claim(sha).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
    assert_eq!(k.list(ListPage::first(10)).await.unwrap().blobs.len(), 1);
    u.release(sha).await.unwrap();
    assert_eq!(k.fetch(sha, 1024).await.unwrap().size, bytes.len() as u64);
    assert_eq!(k.release(sha).await.unwrap(), ReleaseOutcome::Released);
    assert!(k.head(sha).await.unwrap().is_none());
    assert_eq!(k.release(sha).await.unwrap(), ReleaseOutcome::NotOwned);
    server.stop().await;
}

#[tokio::test]
async fn ditto_expiry_protects_keepers_and_expires_released_user_uploads() {
    let keeper = Keys::generate();
    let user = Keys::generate();
    let Some(server) = KeeperServer::start(std::slice::from_ref(&keeper), 2, true).await else {
        return;
    };
    let k = server.client(&keeper);
    let u = server.client(&user);
    let kept = b"keeper protected";
    let unkept = b"unreferenced uploader blob";
    let sha = Sha256::digest(kept);
    // Keeper uploads first: it is protected from creation, even on slow CI.
    k.upload(body(kept)).await.unwrap();
    u.upload(body(kept)).await.unwrap();
    let marker = u.upload(body(unkept)).await.unwrap().sha256;
    tokio::time::timeout(Duration::from_secs(15), async {
        while k.head(marker).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("an actual sweep expires the unkept marker");
    assert!(k.head(sha).await.unwrap().is_some());
    k.release(sha).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while k.head(sha).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("released blob expires despite its ordinary owner");
    assert!(u.list(ListPage::first(10)).await.unwrap().blobs.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn ditto_mirror_and_verified_upload_fallback_preserve_hash_and_ownership() {
    let keeper = Keys::generate();
    let Some(source) = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true).await else {
        return;
    };
    let destination = KeeperServer::start(std::slice::from_ref(&keeper), 3600, true)
        .await
        .unwrap();
    let degraded = KeeperServer::start(std::slice::from_ref(&keeper), 3600, false)
        .await
        .unwrap();
    let bytes = b"remote source for mirror and fallback";
    let descriptor = source.client(&keeper).upload(body(bytes)).await.unwrap();
    let client = destination.client(&keeper);
    let mirrored = client
        .mirror(descriptor.sha256, &descriptor.url)
        .await
        .unwrap();
    assert_eq!(mirrored.sha256, descriptor.sha256);
    let fallback = degraded.client(&keeper);
    assert!(fallback
        .mirror(descriptor.sha256, &descriptor.url)
        .await
        .is_err());
    let verified = fallback
        .fetch_source(descriptor.sha256, &descriptor.url, 1024)
        .await
        .unwrap();
    fallback.upload(verified).await.unwrap();
    assert!(fallback.head(descriptor.sha256).await.unwrap().is_some());
    assert!(fallback.list(ListPage::first(10)).await.is_err());
    fallback.release(descriptor.sha256).await.unwrap();
    assert!(fallback.head(descriptor.sha256).await.unwrap().is_none());
    degraded.stop().await;
    destination.stop().await;
    source.stop().await;
}
