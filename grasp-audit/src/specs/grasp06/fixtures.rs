//! GRASP-06 test fixtures (non-Event)
//!
//! Reusable, cached prerequisites for the GRASP-06 audit suite. Each fixture
//! here implements the generic [`crate::Fixture`] trait and is fetched via
//! `TestContext::get(&FixtureType)`.
//!
//! See [`crate::Fixture`] for the caching model.

use crate::probe::{read_limited_body, MAX_NIP11_BODY_BYTES};
use crate::{AuditClient, Fixture, TestContext};
use anyhow::{anyhow, Result};
use serde_json::Value;

/// Fixture: the relay's NIP-11 relay-information document, parsed as JSON.
///
/// Cached once per audit run (in Shared mode) or per `TestContext`
/// (in Isolated mode) so every GRASP-06 test that needs to inspect the
/// document — capability discovery, curation flags, software/version, etc. —
/// pays for the HTTP fetch at most once.
///
/// # Cache key
///
/// `"grasp06.nip11_document"` — `Output` type `serde_json::Value`.
pub struct Nip11DocFixture;

impl Fixture for Nip11DocFixture {
    type Output = Value;

    fn cache_key(&self) -> &'static str {
        "grasp06.nip11_document"
    }

    async fn build(&self, ctx: &TestContext<'_>) -> Result<Value> {
        let client = ctx.client();
        let ws_url = client.relay_url().await?;
        let http_url = AuditClient::ws_to_http_url(&ws_url)
            .map_err(|e| anyhow!("Failed to convert WebSocket URL to HTTP: {}", e))?;

        let http_client = crate::network::http_client();
        let response = http_client
            .get(&http_url)
            .header("Accept", "application/nostr+json")
            .send()
            .await
            .map_err(|e| anyhow!("Failed to fetch NIP-11 document: {}", e))?;

        if !response.status().is_success() {
            return Err(anyhow!(
                "NIP-11 fetch returned non-success status: {}",
                response.status()
            ));
        }

        let body = read_limited_body(response, MAX_NIP11_BODY_BYTES)
            .await
            .map_err(anyhow::Error::msg)?;
        let json = serde_json::from_slice(&body)
            .map_err(|e| anyhow!("NIP-11 response is not valid JSON: {}", e))?;

        Ok(json)
    }
}

/// Convenience: does the relay's NIP-11 `supported_grasps` array include the
/// given GRASP identifier (e.g. `"GRASP-06"`)?
///
/// Uses [`Nip11DocFixture`] under the hood, so subsequent calls in the same
/// audit run / `TestContext` hit cache.
pub async fn advertises_grasp(ctx: &TestContext<'_>, grasp: &str) -> Result<bool> {
    let doc = ctx.get(&Nip11DocFixture).await?;
    let entries = doc
        .get("supported_grasps")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("NIP-11 supported_grasps must be a string array"))?;
    let mut advertised = false;
    for entry in entries {
        let name = entry
            .as_str()
            .ok_or_else(|| anyhow!("NIP-11 supported_grasps entries must be strings"))?;
        advertised |= name == grasp;
    }
    Ok(advertised)
}
