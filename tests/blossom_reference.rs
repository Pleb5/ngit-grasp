//! Compatibility with the pinned hzrd149 reference server.
#![cfg(target_os = "linux")]
use ngit_grasp::blossom::{
    server::{http::HttpBlossomServer, BlossomServer, ClaimOutcome, ListPage, VerifiedBody},
    BlossomConfig, Sha256,
};
use nostr_sdk::prelude::*;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn reference_claim_retry_and_two_owner_release() {
    let binary = std::env::var("REFERENCE_BLOSSOM_BIN")
        .ok()
        .filter(|s| !s.is_empty());
    let Some(binary) = binary else {
        assert!(
            std::env::var_os("NGIT_REQUIRE_BLOSSOM_TEST_SERVERS").is_none()
                || !cfg!(target_arch = "x86_64"),
            "CI requires REFERENCE_BLOSSOM_BIN"
        );
        eprintln!("skipping reference server test: set REFERENCE_BLOSSOM_BIN");
        return;
    };
    let keeper = Keys::generate();
    let user = Keys::generate();
    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("config.yml");
    // JSON is valid YAML. The first rule protects keeper ownership; upstream
    // currently accepts durations only, so this is long-lived, not indefinite.
    std::fs::write(&config, serde_json::to_vec(&serde_json::json!({
        "host": "127.0.0.1", "port": 0,
        "database": {"path": directory.path().join("db.sqlite")},
        "storage": {"backend": "local", "local": {"dir": directory.path().join("blobs")},
            "removeWhenNoOwners": true,
            "rules": [
                {"type": "*", "expiration": "100 years", "pubkeys": [keeper.public_key().to_hex()]},
                {"type": "*", "expiration": "2 seconds"}
            ]},
        "upload": {"workers": 1},
        "list": {"enabled": true, "requireAuth": true},
        "prune": {"initialDelayMs": 1000, "intervalMs": 1000}
    })).unwrap()).unwrap();
    let mut child = tokio::process::Command::new(binary)
        .arg(config)
        .current_dir(directory.path())
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let url = tokio::time::timeout(Duration::from_secs(60), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(url) = line.strip_prefix("Blossom Server listening on ") {
                return Url::parse(url).unwrap();
            }
        }
        panic!("reference server exited before readiness");
    })
    .await
    .expect("reference server starts");
    let logs =
        tokio::spawn(async move { while lines.next_line().await.ok().flatten().is_some() {} });
    let cfg = BlossomConfig {
        enabled: true,
        server_url: Some(url),
        server_hash_short_circuit: true,
        server_list: true,
        allow_non_global_targets: true,
        ..BlossomConfig::default()
    };
    let k = HttpBlossomServer::new(&cfg, keeper).unwrap();
    let u = HttpBlossomServer::new(&cfg, user).unwrap();
    let bytes = b"reference ownership compatibility";
    let sha = Sha256::digest(bytes);
    k.upload(VerifiedBody::from_bytes(bytes, sha, 1024, Some("text/plain".into())).unwrap())
        .await
        .unwrap();
    u.upload(VerifiedBody::from_bytes(bytes, sha, 1024, Some("text/plain".into())).unwrap())
        .await
        .unwrap();
    for _ in 0..3 {
        assert!(matches!(
            k.claim(sha).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
    }
    assert_eq!(k.list(ListPage::first(10)).await.unwrap().blobs.len(), 1);
    let marker = b"unkept upload must expire";
    let marker_sha = Sha256::digest(marker);
    u.upload(
        VerifiedBody::from_bytes(marker, marker_sha, 1024, Some("text/plain".into())).unwrap(),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            // Listing does not refresh the blob's last-access expiry clock.
            if !u
                .list(ListPage::first(10))
                .await
                .unwrap()
                .blobs
                .iter()
                .any(|blob| blob.sha256 == marker_sha)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("general expiry rule prunes unkept uploads");
    assert!(
        k.head(sha).await.unwrap().is_some(),
        "keeper rule protects its blob through pruning"
    );
    u.release(sha).await.unwrap();
    assert_eq!(k.fetch(sha, 1024).await.unwrap().size, bytes.len() as u64);
    k.release(sha).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        while k.head(sha).await.unwrap().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("last ownership release removes bytes");
    child.kill().await.unwrap();
    child.wait().await.unwrap();
    logs.await.unwrap();
}
