//! Negentropy Concurrency Bound Tests
//!
//! Regression coverage for a production failure observed on gitnostr.com
//! (2026-08-04): startup historic sync opened one NIP-77 negentropy round per
//! filter with no bound (146 filters in one batch on the bootstrap relay),
//! exceeding relay per-connection subscription budgets. nos.lol — a strfry
//! relay advertising `max_subscriptions: 20`, a budget shared between
//! ordinary subscriptions and negentropy views — answered with 34
//! "ERROR: too many concurrent NEG requests" NOTICEs, and the burst produced
//! 61 per-filter timeouts and 21 failed fallback-subscription creations in
//! the first two minutes after startup.
//!
//! The scenario drives the real sync path end to end: a genuine ngit-grasp
//! source relay (real NIP-77) sits behind a proxy that mimics the strfry
//! limit, rejecting NEG-OPEN frames beyond 4 concurrent rounds. The watched
//! set is sized so that one historic batch needs more negentropy rounds than
//! the limit (520 root events → two byte-budgeted chunks × three tag variants
//! = six filters). The target starts from that persisted inventory. It must
//! fetch source-only replies, complete historic coverage, and stay within the
//! proxy limit throughout.
//!
//! See docs/explanation/sync-scaling-constraints.md for the budget model.

use std::time::Duration;

use nostr_sdk::prelude::*;

use super::startup_fixture::{seed_startup_repository, wait_for_historic_completion};
use crate::common::neg_limiting_proxy::NegLimitingProxy;
use crate::common::purgatory_helpers::{
    create_state_event, create_test_repo_with_commit, push_to_relay, CommitVariant,
};
use crate::common::sync_helpers::{
    build_layer2_issue_event, build_layer3_reply_with_e_tag, repo_coord, send_to_relay,
    wait_for_event_on_relay,
};
use crate::common::{port, TestRelay};

/// Concurrency limit enforced by the proxy.
///
/// Matches `MAX_CONCURRENT_NEG_DIFFS` in `sync::relay_connection`: the test
/// relay must stay within its own advertised bound, so a relay enforcing
/// exactly that bound must never reject a round.
const PROXY_NEG_LIMIT: usize = 4;

/// Root events to seed. Byte-budgeted chunking fits ~489 hex event IDs per
/// filter (32 KB of serialized tag values), so 520 IDs split into two chunks;
/// two chunks × three tag variants (e/E/q) give six negentropy filters in a
/// single historic batch — more rounds than the bound, so bounded scheduling
/// is required to avoid rejections.
const ISSUE_COUNT: usize = 520;

#[tokio::test]
async fn startup_historic_sync_stays_within_relay_neg_concurrency_limit() {
    // 1. Pre-allocate the syncing relay port for announcement tags.
    let syncing_reservation = port::reserve_port();
    let syncing_domain = format!("127.0.0.1:{}", syncing_reservation.port());

    // 2. Source relay with the strfry-style limiting proxy in front. The
    //    announcement's relays tag lists the proxy (so the syncing relay
    //    targets the proxied connection), not the source itself, so the
    //    source runs in archive-all mode to accept it.
    // The source applies the production outbound target policy so it does
    // not itself sync through the proxy: the proxy's NEG measurements belong
    // to the syncing relay under test.
    let source = TestRelay::start_archive_source_behind_proxy().await;
    let proxy = NegLimitingProxy::start(source.url(), PROXY_NEG_LIMIT).await;

    // 3. One hosted repository: announcement + state event + git data. The
    //    relays tag lists the proxy so the syncing relay targets the proxied
    //    connection for this repository's sync work.
    let git_temp_dir = tempfile::tempdir().expect("create temp dir for git repo");
    let commit_hash = create_test_repo_with_commit(git_temp_dir.path(), CommitVariant::StateTest)
        .expect("create test git repo");

    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().expect("npub");
    let clone_urls = vec![
        format!("http://{}/{}/neg-repo.git", source.domain(), npub),
        format!("http://{}/{}/neg-repo.git", syncing_domain, npub),
    ];
    let relay_urls = vec![proxy.url().to_string(), format!("ws://{}", syncing_domain)];

    let announcement = EventBuilder::new(Kind::GitRepoAnnouncement, "Repository state")
        .tags(vec![
            Tag::identifier("neg-repo"),
            Tag::custom("clone", clone_urls.clone()),
            Tag::custom("relays", relay_urls.clone()),
        ])
        .finalize(&keys)
        .expect("sign repo announcement");
    let state_event = create_state_event(
        &keys,
        "neg-repo",
        &[("main", &commit_hash)],
        &[],
        &clone_urls.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        &relay_urls.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
    )
    .expect("create state event");

    send_to_relay(&source, &announcement)
        .await
        .expect("send announcement to source");
    send_to_relay(&source, &state_event)
        .await
        .expect("send state event to source");
    push_to_relay(git_temp_dir.path(), &source.domain(), &npub, "neg-repo")
        .expect("push git data to source relay");

    // The push releases the announcement from purgatory; wait until the
    // source actually serves it before seeding dependent events.
    assert!(
        wait_for_event_on_relay(
            source.url(),
            Filter::new().id(announcement.id),
            Duration::from_secs(15),
        )
        .await,
        "announcement should be released from purgatory on the source"
    );

    // 4. Seed historic issues; each becomes a tracked root event once synced.
    let coordinate = repo_coord(&keys, "neg-repo");
    let mut issues = Vec::with_capacity(ISSUE_COUNT);
    for index in 0..ISSUE_COUNT {
        let issue = build_layer2_issue_event(&keys, &coordinate, &format!("Issue {index}"))
            .expect("build issue event");
        send_to_relay(&source, &issue)
            .await
            .expect("send issue to source");
        issues.push(issue);
    }

    // Reconstruct both root chunks at startup. Incremental discovery can split the
    // issues into small batches or satisfy them before the proxy sees the work.
    let (syncing_git_dir, syncing_data_dir) =
        seed_startup_repository(git_temp_dir.path(), &announcement, &state_event, &issues).await;
    issues.sort_unstable_by_key(|issue| issue.id);
    let mut reply_ids = Vec::new();
    for index in [0, ISSUE_COUNT / 2, ISSUE_COUNT - 1] {
        let reply = build_layer3_reply_with_e_tag(
            &keys,
            &issues[index].id,
            &format!("Startup descendant {index}"),
        )
        .expect("build source-only reply");
        send_to_relay(&source, &reply)
            .await
            .expect("seed source-only reply");
        reply_ids.push(reply.id);
    }

    let syncing = TestRelay::start_on_reservation_persistent_sync(
        syncing_reservation,
        Some(proxy.url().to_string()),
        false,
        syncing_git_dir.path().to_path_buf(),
        syncing_data_dir.path().to_path_buf(),
    )
    .await;
    for id in reply_ids {
        assert!(
            wait_for_event_on_relay(syncing.url(), Filter::new().id(id), Duration::from_secs(90))
                .await,
            "source-only descendant must arrive through startup historic sync"
        );
    }
    let (opened, rejected) = wait_for_historic_completion(
        &syncing,
        proxy.url(),
        || (proxy.opened_count(), proxy.rejected_count()),
        8,
        Duration::from_secs(60),
    )
    .await
    .unwrap_or_else(|| {
        panic!(
            "startup historic coverage incomplete: {} NEG rounds opened, {} rejected",
            proxy.opened_count(),
            proxy.rejected_count()
        )
    });

    assert_eq!(
        rejected,
        0,
        "relay exceeded the per-connection NEG concurrency limit \
         (opened: {opened}, peak: {})",
        proxy.peak_concurrent()
    );
    assert!(
        proxy.peak_concurrent() <= PROXY_NEG_LIMIT,
        "peak concurrent NEG rounds {} exceeded the bound {PROXY_NEG_LIMIT}",
        proxy.peak_concurrent()
    );
    assert!(
        opened > PROXY_NEG_LIMIT,
        "scenario must run more rounds than the bound to exercise queueing, opened: {opened}"
    );

    syncing.stop().await;
    proxy.stop().await;
    source.stop().await;
}
