//! GRASP-01 NIP-11 Document Integration Tests
//!
//! Tests ngit-grasp relay's implementation of GRASP-01 NIP-11 relay information requirements.
//! Uses grasp-audit library to avoid code duplication.
//!
//! # Test Strategy
//!
//! - Each test runs in complete isolation with its own fresh relay instance
//! - Uses macro to eliminate boilerplate while maintaining test isolation
//! - Calls individual test methods from grasp-audit for minimal duplication
//!
//! # Running Tests
//!
//! ```bash
//! # Run all GRASP-01 NIP-11 tests
//! cargo test --test nip11_document
//!
//! # Run specific test
//! cargo test --test nip11_document test_nip11_document_exists
//!
//! # With output
//! cargo test --test nip11_document -- --nocapture
//! ```

mod common;

use common::TestRelay;
use grasp_audit::*;

/// Macro to generate isolated integration tests
///
/// Each test runs with its own fresh relay instance to ensure complete isolation.
/// This eliminates rate-limiting issues and ensures tests don't interfere with each other.
macro_rules! isolated_test {
    ($test_name:ident) => {
        #[tokio::test]
        async fn $test_name() {
            let relay = TestRelay::start().await;
            let config = AuditConfig::isolated();
            let client = AuditClient::new(relay.url(), config)
                .await
                .expect("Failed to create audit client");

            let result = specs::Nip11DocumentTests::$test_name(&client).await;

            relay.stop().await;

            assert!(
                result.passed,
                "{} failed: {}",
                stringify!($test_name),
                result.error.as_deref().unwrap_or("unknown error")
            );
        }
    };
}

// Generate isolated tests for all GRASP-01 NIP-11 document tests
isolated_test!(test_nip11_document_exists);
isolated_test!(test_nip11_supported_grasps_field);
isolated_test!(test_nip11_repo_acceptance_criteria_field);
isolated_test!(test_nip11_curation_field);

#[tokio::test]
async fn audit_rejects_oversized_nip11_before_scoring_fields() {
    let relay = common::mock_relay::MockRelay::start_with_nip11_document(serde_json::json!({
        "name": "fixture",
        "description": "x".repeat(256 * 1024),
        "version": "1",
        "software": "fixture",
        "supported_grasps": ["GRASP-01", "GRASP-06"]
    }))
    .await;
    let client = AuditClient::new(&relay.url(), AuditConfig::isolated())
        .await
        .unwrap();
    let document = specs::Nip11DocumentTests::test_nip11_document_exists(&client).await;
    assert!(document.error.unwrap().contains("byte limit"));
    let discovery =
        specs::grasp06::fixtures::advertises_grasp(&TestContext::new(&client), "GRASP-06").await;
    assert!(discovery.unwrap_err().to_string().contains("byte limit"));
}

#[tokio::test]
async fn audit_accepts_a_minimal_grasp_nip11_document() {
    let relay = common::MockRelay::start_with_nip11_document(serde_json::json!({
        "supported_grasps": ["GRASP-01"],
        "repo_acceptance_criteria": "Open"
    }))
    .await;
    let client = AuditClient::new(relay.url(), AuditConfig::shared())
        .await
        .unwrap();
    let results = specs::Nip11DocumentTests::run_all(&client).await;
    assert!(results.all_passed(), "{:#?}", results.results);
}

#[tokio::test]
async fn audit_rejects_mixed_supported_grasp_types() {
    let relay = common::MockRelay::start_with_nip11_document(serde_json::json!({
        "supported_grasps": ["GRASP-01", 6]
    }))
    .await;
    let client = AuditClient::new(relay.url(), AuditConfig::shared())
        .await
        .unwrap();
    let result = specs::Nip11DocumentTests::test_nip11_supported_grasps_field(&client).await;
    assert!(result.error.unwrap().contains("must be strings"));
}
