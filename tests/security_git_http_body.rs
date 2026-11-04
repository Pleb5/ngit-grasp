//! Regression test: git smart-HTTP request bodies must be size-capped.
//!
//! Before, both the standard `/<npub>/<identifier>.git/git-*-pack` endpoints
//! endpoints and the `/prs/` endpoints read the entire request body with
//! `req.collect()` (unbounded) and then gzip-decompressed it into an
//! unbounded `Vec`, so an anonymous client could send a small, highly
//! compressed body whose ~1000x expansion exhausted relay memory.
//!
//! The fix caps BOTH the raw (compressed) body and the decompressed body at
//! `NGIT_GIT_HTTP_MAX_BODY_BYTES`, rejecting oversize with HTTP 413 before
//! the memory is committed. These tests run the relay with a small cap so the
//! rejection can be observed without allocating the ~512 MiB default.

mod common;

use std::io::Write;

use common::TestRelay;
use flate2::write::GzEncoder;
use flate2::Compression;
use nostr_sdk::prelude::{Keys, ToBech32};

/// Smallest body cap we exercise: large enough for a trivial receive-pack
/// POST, tiny enough that a bomb of highly compressible bytes trips it.
const CAP: usize = 64 * 1024;

/// Build a gzip body whose compressed size is small but whose decompressed
/// size is `decompressed_size` bytes (uniform data compresses extremely well).
fn gzip_bomb(decompressed_size: usize) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(&vec![0u8; decompressed_size])
        .expect("write bomb payload");
    encoder.finish().expect("finish gzip bomb")
}

fn repo_url(relay: &TestRelay, identifier: &str) -> String {
    let npub = Keys::generate().public_key().to_bech32().unwrap();
    format!(
        "http://{}/{}/{}.git/git-receive-pack",
        relay.domain(),
        npub,
        identifier
    )
}

#[tokio::test]
async fn git_push_oversized_plain_body_is_rejected_with_413() {
    let relay = TestRelay::start_with_git_http_max_body_bytes(CAP).await;
    let client = reqwest::Client::new();

    // A plain (non-gzip) body larger than the cap must be rejected before it
    // is buffered, regardless of whether the repository exists.
    let oversized = vec![0xAB; CAP + 1];
    let response = client
        .post(repo_url(&relay, "some-repo"))
        .body(oversized)
        .send()
        .await
        .expect("send oversized plain body");

    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    relay.stop().await;
}

#[tokio::test]
async fn git_push_gzip_bomb_is_rejected_with_413() {
    let relay = TestRelay::start_with_git_http_max_body_bytes(CAP).await;
    let client = reqwest::Client::new();

    // Compress CAP*4 bytes of zeros: the compressed form is a few hundred
    // bytes (well under the cap) but the decompressed form exceeds it. This is
    // the anonymous memory-exhaustion primitive; the relay must reject it on
    // the DECOMPRESSED measurement, not just the compressed one.
    let bomb = gzip_bomb(CAP * 4);
    assert!(
        bomb.len() < CAP,
        "fixture bomb must be small on the wire (got {} bytes)",
        bomb.len()
    );

    let response = client
        .post(repo_url(&relay, "some-repo"))
        .header("content-encoding", "gzip")
        .body(bomb)
        .send()
        .await
        .expect("send gzip bomb");

    assert_eq!(response.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    relay.stop().await;
}

#[tokio::test]
async fn git_push_gzip_body_within_cap_is_not_413() {
    let relay = TestRelay::start_with_git_http_max_body_bytes(CAP).await;
    let client = reqwest::Client::new();

    // A gzip body that decompresses to under the cap must NOT be rejected for
    // size. The repository does not exist, so the relay answers with a
    // non-413 (repo-not-found) response; the assertion is only that the size
    // gate let it through.
    let body = gzip_bomb(CAP / 8);
    let response = client
        .post(repo_url(&relay, "some-repo"))
        .header("content-encoding", "gzip")
        .body(body)
        .send()
        .await
        .expect("send in-budget gzip body");

    assert_ne!(
        response.status(),
        reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        "in-budget body must not be rejected by the size gate"
    );
    relay.stop().await;
}
