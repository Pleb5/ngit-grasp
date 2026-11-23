use grasp_audit::{run_probe_with_options, NetworkMode, ProbeOptions};
use nostr_sdk::local_relay::{LocalRelay, QueryPolicy, QueryPolicyResult};
use nostr_sdk::prelude::{Filter, MachineReadablePrefix};
use std::{future::Future, net::SocketAddr, pin::Pin};

#[derive(Debug)]
struct DenyQueries;

impl QueryPolicy for DenyQueries {
    fn admit_query<'a>(
        &'a self,
        _filter: &'a mut Filter,
        _address: &'a SocketAddr,
    ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
        Box::pin(async {
            QueryPolicyResult::reject(MachineReadablePrefix::Blocked, "probe query denied")
        })
    }
}

#[tokio::test]
async fn probe_distinguishes_rejected_and_empty_announcement_queries() {
    for (relay, reason) in [
        (
            LocalRelay::builder().query_policy(DenyQueries).build(),
            "probe query denied",
        ),
        (LocalRelay::new(), "no kind:30617 announcements"),
    ] {
        relay.run().await.unwrap();
        let report = run_probe_with_options(
            relay.url().await.as_str(),
            None,
            true,
            3,
            10,
            ProbeOptions {
                network: NetworkMode::Local,
            },
        )
        .await;
        relay.shutdown();
        let latest = report
            .checks
            .iter()
            .find(|c| c.name == "serves_latest_announcement")
            .unwrap();
        assert!(!latest.passed && !latest.skipped, "{latest:?}");
        assert!(
            latest.error.as_deref().unwrap().contains(reason),
            "{latest:?}"
        );
        for name in ["git_fetch_refs", "git_refs_match_state"] {
            let check = report.checks.iter().find(|c| c.name == name).unwrap();
            assert!(check.skipped, "{check:?}");
            assert_eq!(
                check.error.as_deref(),
                Some("serves_latest_announcement failed")
            );
        }
    }
}
