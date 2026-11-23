//! GRASP-01 Git Filter Capability Tests
//!
//! Tests that verify uploadpack.allowFilter support for partial clone operations.
//!
//! ## Test Coverage
//!
//! - Filter capability advertisement in info/refs
//! - Filtered clone with blob:none works correctly  
//! - Filtered fetch with tree:0 works correctly
//!
//! ## Specification Reference
//!
//! Per GRASP-01 line 40, implementations MUST:
//! - Include `allow-reachable-sha1-in-want` in advertisement
//! - Include `allow-tip-sha1-in-want` in advertisement  
//! - Include uploadpack.allowFilter in advertisement
//! - Serve available oids and filtered requests
//!
//! ## Running Tests
//!
//! ```bash
//! cd grasp-audit && nix develop -c bash test-ngit-relay.sh --mode test
//! ```

use crate::git_command;
use crate::git_output::AuditGitOutput;
use crate::probe::{read_limited_body, MAX_GIT_ADVERTISEMENT_BYTES};
use crate::specs::grasp01::SpecRef;
use crate::{AuditClient, FixtureKind, TestContext, TestResult};
use nostr_sdk::prelude::*;
use std::path::Path;

/// Test suite for Git filter capability operations
pub struct GitFilterTests;

impl GitFilterTests {
    /// Run all Git filter tests
    pub async fn run_all(client: &AuditClient, relay_domain: &str) -> crate::AuditResult {
        let mut results = crate::AuditResult::new("GRASP-01 Git Filter Tests");

        results.add(Self::test_filter_capability_advertised(client, relay_domain).await);
        results.add(Self::test_filtered_clone_succeeds(client, relay_domain).await);
        results.add(Self::test_filtered_fetch_succeeds(client, relay_domain).await);

        results
    }

    /// Test that filter capability is advertised in git-upload-pack
    ///
    /// Spec: Line 40 of ../grasp/01.md
    /// GRASP-01 requires:
    /// "MUST include `allow-reachable-sha1-in-want`, `allow-tip-sha1-in-want`,
    /// and uploadpack.allowFilter in advertisement and serve available oids and
    /// filtered requests."
    ///
    /// This test verifies:
    /// 1. The info/refs endpoint returns the filter capability
    /// 2. The capability appears in the advertisement
    pub async fn test_filter_capability_advertised(
        client: &AuditClient,
        relay_domain: &str,
    ) -> TestResult {
        let test_name = "test_filter_capability_advertised";
        let ctx = TestContext::new(client);

        // Create repository announcement
        let repo = match ctx.get_fixture(FixtureKind::ValidRepoSent).await {
            Ok(r) => r,
            Err(e) => {
                return TestResult::new(
                    test_name,
                    SpecRef::GitIncludeAllowSha1InWant,
                    "MUST include uploadpack.allowFilter in advertisement",
                )
                .fail(format!("Failed to create repo fixture: {}", e))
            }
        };

        // Wait for repository creation
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Extract repo identifier and npub
        let repo_id = match repo
            .tags
            .iter()
            .find(|t| t.kind() == "d")
            .and_then(|t| t.content())
        {
            Some(id) => id.to_string(),
            None => {
                return TestResult::new(
                    test_name,
                    SpecRef::GitIncludeAllowSha1InWant,
                    "MUST include uploadpack.allowFilter in advertisement",
                )
                .fail("Repository announcement missing d tag")
            }
        };

        let npub = match repo.pubkey.to_bech32() {
            Ok(n) => n,
            Err(e) => {
                return TestResult::new(
                    test_name,
                    SpecRef::GitIncludeAllowSha1InWant,
                    "MUST include uploadpack.allowFilter in advertisement",
                )
                .fail(format!("Failed to convert pubkey to npub: {}", e))
            }
        };

        // Build info/refs URL for git-upload-pack service
        let info_refs_url = format!(
            "{}/{}/{}.git/info/refs?service=git-upload-pack",
            crate::client::http_base(relay_domain),
            npub,
            repo_id
        );

        // Make HTTP request to get the advertisement
        let http_client = crate::network::http_client();
        let response = match http_client.get(&info_refs_url).send().await {
            Ok(r) => r,
            Err(e) => {
                return TestResult::new(
                    test_name,
                    SpecRef::GitIncludeAllowSha1InWant,
                    "MUST include uploadpack.allowFilter in advertisement",
                )
                .fail(format!("HTTP request failed: {}", e))
            }
        };

        if !response.status().is_success() {
            return TestResult::new(
                test_name,
                SpecRef::GitIncludeAllowSha1InWant,
                "MUST include uploadpack.allowFilter in advertisement",
            )
            .fail(format!(
                "info/refs request failed with status: {}",
                response.status()
            ));
        }

        // Get response body
        let body = match read_limited_body(response, MAX_GIT_ADVERTISEMENT_BYTES).await {
            Ok(b) => b,
            Err(e) => {
                return TestResult::new(
                    test_name,
                    SpecRef::GitIncludeAllowSha1InWant,
                    "MUST include uploadpack.allowFilter in advertisement",
                )
                .fail(format!("Failed to read response body: {}", e))
            }
        };

        let body = String::from_utf8_lossy(&body);
        // Check for filter capability
        if !body.contains("filter") {
            return TestResult::new(
                test_name,
                SpecRef::GitIncludeAllowSha1InWant,
                "MUST include uploadpack.allowFilter in advertisement",
            )
            .fail("Missing capability: filter");
        }

        TestResult::new(
            test_name,
            SpecRef::GitIncludeAllowSha1InWant,
            "MUST include uploadpack.allowFilter in advertisement",
        )
        .pass()
    }

    /// Verify that a filtered clone retains its tree but leaves file blobs on the server.
    pub async fn test_filtered_clone_succeeds(
        client: &AuditClient,
        relay_domain: &str,
    ) -> TestResult {
        TestResult::new(
            "test_filtered_clone_succeeds",
            SpecRef::GitIncludeAllowSha1InWant,
            "MUST serve filtered clone requests",
        )
        .run(|| async {
            let url = Self::populated_repo_url(client, relay_domain).await?;
            let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            run_git(
                temp.path(),
                &["clone", "--no-checkout", "--filter=blob:none", &url, "."],
            )?;
            let tree = run_git(temp.path(), &["ls-tree", "HEAD", "test.txt"])?;
            let blob = tree
                .split_whitespace()
                .nth(2)
                .ok_or("Fixture tree omitted test.txt")?;
            require_omitted(temp.path(), "HEAD", blob)
        })
        .await
    }

    /// Fetch a populated branch into a fresh repository, requesting commit objects only.
    pub async fn test_filtered_fetch_succeeds(
        client: &AuditClient,
        relay_domain: &str,
    ) -> TestResult {
        TestResult::new(
            "test_filtered_fetch_succeeds",
            SpecRef::GitIncludeAllowSha1InWant,
            "MUST serve filtered fetch requests",
        )
        .run(|| async {
            let url = Self::populated_repo_url(client, relay_domain).await?;
            let temp = tempfile::tempdir().map_err(|e| e.to_string())?;
            run_git(temp.path(), &["init", "--bare"])?;
            run_git(
                temp.path(),
                &["fetch", "--filter=tree:0", &url, "refs/heads/main"],
            )?;
            let commit = run_git(temp.path(), &["cat-file", "commit", "FETCH_HEAD"])?;
            let tree = commit
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("tree "))
                .ok_or("Fetched commit omitted its tree")?;
            require_omitted(temp.path(), "FETCH_HEAD", tree)
        })
        .await
    }

    async fn populated_repo_url(client: &AuditClient, service: &str) -> Result<String, String> {
        let announcement = TestContext::new(client)
            .get_fixture(FixtureKind::ValidRepoServed)
            .await
            .map_err(|e| e.to_string())?;
        let identifier = announcement
            .tags
            .identifier()
            .ok_or("Fixture announcement missing identifier")?;
        let owner = announcement.pubkey.to_bech32().map_err(|e| e.to_string())?;
        Ok(format!(
            "{}/{owner}/{identifier}.git",
            crate::client::http_base(service)
        ))
    }
}

fn run_git(path: &Path, args: &[&str]) -> Result<String, String> {
    let output = git_command()
        .current_dir(path)
        .args(args)
        .audit_output()
        .map_err(|e| format!("git {}: {e}", args[0]))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args[0],
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn require_omitted(path: &Path, revision: &str, expected: &str) -> Result<(), String> {
    // --missing=print lists missing objects without implicitly fetching them
    // from a promisor remote, which would mask a server ignoring the filter.
    let objects = run_git(
        path,
        &["rev-list", "--objects", "--missing=print", revision],
    )?;
    if objects
        .lines()
        .any(|line| line.strip_prefix('?') == Some(expected))
    {
        Ok(())
    } else {
        Err(format!(
            "Git filter did not omit expected object {expected}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_transfer_cannot_pass_filter_checks() {
        let temp = tempfile::tempdir().unwrap();
        run_git(temp.path(), &["init"]).unwrap();
        run_git(temp.path(), &["config", "user.name", "audit"]).unwrap();
        run_git(
            temp.path(),
            &["config", "user.email", "audit@example.invalid"],
        )
        .unwrap();
        std::fs::write(temp.path().join("test.txt"), "fixture").unwrap();
        run_git(temp.path(), &["add", "test.txt"]).unwrap();
        run_git(temp.path(), &["commit", "-m", "fixture"]).unwrap();
        for object in ["HEAD:test.txt", "HEAD^{tree}"] {
            let oid = run_git(temp.path(), &["rev-parse", object]).unwrap();
            assert!(require_omitted(temp.path(), "HEAD", oid.trim()).is_err());
        }
    }
}
