//! Probe/smoke-test logic for GRASP relay health checks
//!
//! The probe runs a series of checks against a relay and reports results in
//! human-readable or JSON format. It is designed to be fast and non-destructive
//! when run in read-only mode.

pub(crate) mod response;
mod state;

use crate::audit::AuditConfig;
use crate::client::AuditClient;
use crate::fixtures::{create_commit, init_local_repo};
use crate::network::{http_client, NetworkMode, ServiceNetwork};
use nostr_sdk::prelude::*;
use std::time::{Duration, Instant};

/// Derive refs from one complete state snapshot: newest timestamp, then lowest ID.
/// The caller supplies the states fetched for the probed repository.
fn expected_state_refs<'a>(
    state_events: impl IntoIterator<Item = &'a Event>,
) -> std::collections::HashMap<String, String> {
    let winner = state_events.into_iter().max_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    let Some(winner) = winner else {
        return std::collections::HashMap::new();
    };
    winner
        .tags
        .iter()
        .filter_map(|tag| {
            let name = tag.kind().to_string();
            if state::is_state_ref(&name) {
                tag.content().map(|hash| (name, hash.to_string()))
            } else {
                None
            }
        })
        .collect()
}

pub(crate) const MAX_NIP11_BODY_BYTES: usize = 256 * 1024;
pub(crate) const MAX_GIT_ADVERTISEMENT_BYTES: usize = 1024 * 1024;

/// Stable identifiers for probe checks, in execution order.
///
/// The enum is the only catalog of check names. Probe JSON retains its
/// existing string-valued `name` field for compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeCheckName {
    Prepare,
    ConnectWebsocket,
    Nip11Fetch,
    PublishEvents,
    GitRepoInitialised,
    GitPush,
    ServesLatestAnnouncement,
    GitFetchRefs,
    GitRefsMatchState,
}

impl ProbeCheckName {
    /// Checks that make up an operational probe, excluding offline setup.
    pub fn operational() -> impl Iterator<Item = Self> {
        std::iter::successors(Some(Self::ConnectWebsocket), |name| name.next())
    }

    fn write_only(self) -> bool {
        matches!(
            self,
            Self::PublishEvents | Self::GitRepoInitialised | Self::GitPush
        )
    }

    const fn next(self) -> Option<Self> {
        match self {
            Self::Prepare => Some(Self::ConnectWebsocket),
            Self::ConnectWebsocket => Some(Self::Nip11Fetch),
            Self::Nip11Fetch => Some(Self::PublishEvents),
            Self::PublishEvents => Some(Self::GitRepoInitialised),
            Self::GitRepoInitialised => Some(Self::GitPush),
            Self::GitPush => Some(Self::ServesLatestAnnouncement),
            Self::ServesLatestAnnouncement => Some(Self::GitFetchRefs),
            Self::GitFetchRefs => Some(Self::GitRefsMatchState),
            Self::GitRefsMatchState => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Prepare => "prepare",
            Self::ConnectWebsocket => "connect_websocket",
            Self::Nip11Fetch => "nip11_fetch",
            Self::PublishEvents => "publish_events",
            Self::GitRepoInitialised => "git_repo_initialised",
            Self::GitPush => "git_push",
            Self::ServesLatestAnnouncement => "serves_latest_announcement",
            Self::GitFetchRefs => "git_fetch_refs",
            Self::GitRefsMatchState => "git_refs_match_state",
        }
    }
}

// ============================================================
// Result types
// ============================================================

/// Result of a single probe check
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProbeCheck {
    pub name: &'static str,
    pub passed: bool,
    pub skipped: bool,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Full probe report containing all check results
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProbeReport {
    pub relay_url: String,
    pub timestamp: String,
    pub all_passed: bool,
    pub total_duration_ms: u64,
    pub checks: Vec<ProbeCheck>,
}

impl ProbeReport {
    /// Print a human-readable report with ANSI colours
    pub fn print_human(&self) {
        use crate::result::terminal_text;
        let green = "\x1b[1;92m";
        let red = "\x1b[1;91m";
        let yellow = "\x1b[33m";
        let bold = "\x1b[1m";
        let reset = "\x1b[0m";
        let sep = "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━";

        println!(
            "{}GRASP Probe{} — {}  [{}]",
            bold,
            reset,
            terminal_text(&self.relay_url, 512),
            self.timestamp
        );
        println!("{}", sep);

        for check in &self.checks {
            if check.skipped {
                // Don't list checks skipped due to read-only mode — they are
                // not applicable, not failures.  Only show skips caused by
                // earlier check failures so the user can see the causal chain.
                if check.error.as_deref() == Some("read-only mode") {
                    continue;
                }
                let reason = check.error.as_deref().unwrap_or("skipped");
                println!(
                    "{}→{}  {:<28} skipped  {}({}){} ",
                    yellow,
                    reset,
                    check.name,
                    yellow,
                    terminal_text(reason, 512),
                    reset
                );
            } else if check.passed {
                let detail_str = check
                    .detail
                    .as_deref()
                    .map(|d| format!("  {}", terminal_text(d, 512)))
                    .unwrap_or_default();
                println!(
                    "{}✓{}  {:<28} {}ms{}",
                    green, reset, check.name, check.duration_ms, detail_str
                );
            } else {
                let detail_str = check
                    .detail
                    .as_deref()
                    .map(|d| format!("  {}", terminal_text(d, 512)))
                    .unwrap_or_default();
                println!(
                    "{}✗{}  {:<28} {}ms{}",
                    red, reset, check.name, check.duration_ms, detail_str
                );
                if let Some(ref err) = check.error {
                    println!("     {}↳ {}{}", red, terminal_text(err, 512), reset);
                }
            }
        }

        println!("{}", sep);

        if self.all_passed {
            println!(
                "{}All checks passed{}  total: {}ms",
                green, reset, self.total_duration_ms
            );
        } else {
            println!(
                "{}Some checks failed{}  total: {}ms",
                red, reset, self.total_duration_ms
            );
        }
    }

    /// Print machine-readable JSON
    pub fn print_json(&self) {
        // Exclude checks skipped due to read-only mode — they are not
        // applicable and would clutter automated consumers.
        let filtered = ProbeReport {
            checks: self
                .checks
                .iter()
                .filter(|c| !(c.skipped && c.error.as_deref() == Some("read-only mode")))
                .cloned()
                .collect(),
            ..self.clone()
        };
        println!("{}", serde_json::to_string(&filtered).unwrap());
    }
}

// ============================================================
// Helpers
// ============================================================

/// Build a skipped ProbeCheck
fn skipped(name: ProbeCheckName, reason: &str) -> ProbeCheck {
    ProbeCheck {
        name: name.as_str(),
        passed: false,
        skipped: true,
        duration_ms: 0,
        detail: None,
        error: Some(reason.to_string()),
    }
}

/// Format current time as ISO 8601 UTC (YYYY-MM-DDTHH:MM:SSZ)
fn now_iso8601() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Integer arithmetic to decompose Unix timestamp into date/time components
    let s = secs % 60;
    let m = (secs / 60) % 60;
    let h = (secs / 3600) % 24;
    let days = secs / 86400; // days since 1970-01-01

    // Compute year, month, day from days since epoch
    // Using the algorithm from https://howardhinnant.github.io/date_algorithms.html
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // year of era [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153; // month of year [0, 11] (March=0)
    let d = doy - (153 * mp + 2) / 5 + 1; // day [1, 31]
    let mo = if mp < 10 { mp + 3 } else { mp - 9 }; // month [1, 12]
    let yr = if mo <= 2 { y + 1 } else { y };

    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", yr, mo, d, h, m, s)
}

/// The network policy for one probe run.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProbeOptions {
    pub network: NetworkMode,
}

/// GRASP-01 defines this route for every accepted repository, including
/// GRASP-05 mirrors. Clone tags may name other mounts on the same origin.
fn local_clone_url(mut origin: reqwest::Url, npub: &str, identifier: &str) -> String {
    origin
        .path_segments_mut()
        .expect("validated HTTPS service URL")
        .pop_if_empty()
        .push(npub)
        .push(&format!("{identifier}.git"));
    origin.to_string()
}

fn repository_identifier(event: &Event) -> Result<String, String> {
    let id = event
        .tags
        .identifier()
        .ok_or("announcement has no repository identifier")?;
    if id.is_empty()
        || matches!(id.as_str(), "." | "..")
        || id.contains(['/', '\\'])
        || id.chars().any(char::is_control)
    {
        return Err("announcement identifier is not a single repository path component".into());
    }
    Ok(id)
}

pub(crate) async fn read_limited_body(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(format!("response exceeds {max_bytes} byte limit"));
    }

    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response exceeds {max_bytes} byte limit"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_probe_body(
    response: reqwest::Response,
    max_bytes: Option<usize>,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    tokio::time::timeout(timeout, async {
        match max_bytes {
            Some(max_bytes) => read_limited_body(response, max_bytes).await,
            None => response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .map_err(|error| error.to_string()),
        }
    })
    .await
    .map_err(|_| "timeout reading response body".to_string())?
}

/// Owned by a write-mode run so cancellation and early returns clean up the repo.
struct WriteFixture {
    repo: tempfile::TempDir,
    clone_url: String,
    announcement: Event,
    state: Event,
}

impl WriteFixture {
    fn prepare(
        keys: &Keys,
        config: &AuditConfig,
        service: &str,
        http: &str,
    ) -> anyhow::Result<Self> {
        let repo = tempfile::Builder::new().prefix("grasp-probe-").tempdir()?;
        let identifier = format!("probe-{}", uuid::Uuid::new_v4());
        let clone_url = format!("{http}/{}/{identifier}.git", keys.public_key().to_bech32()?);
        init_local_repo(repo.path(), &clone_url).map_err(anyhow::Error::msg)?;
        let hash = create_commit(repo.path(), "GRASP probe commit").map_err(anyhow::Error::msg)?;
        let announcement = crate::audit::AuditEventBuilder::new(
            Kind::GitRepoAnnouncement,
            "GRASP probe repository",
            config.clone(),
        )
        .tag(Tag::identifier(&identifier))
        .tag(Tag::custom("name", ["GRASP Probe Repository"]))
        .tag(Tag::custom("clone", [&clone_url]))
        .tag(Tag::custom("relays", [service]))
        .build(keys)?;
        let state = crate::audit::AuditEventBuilder::new(Kind::RepoState, "", config.clone())
            .tag(Tag::identifier(&identifier))
            .tag(Tag::custom("refs/heads/main", [hash]))
            .tag(Tag::custom("HEAD", ["ref: refs/heads/main"]))
            .build(keys)?;
        Ok(Self {
            repo,
            clone_url,
            announcement,
            state,
        })
    }
}

/// A service can take a moment to create the Git repository after accepting
/// the announcement. Only a valid upload-pack response establishes readiness.
async fn wait_for_repository(clone_url: &str, budget: Duration) -> Result<(), String> {
    let http = http_client();
    let url = format!("{clone_url}/info/refs?service=git-upload-pack");
    tokio::time::timeout(budget, async {
        loop {
            let response = http
                .get(&url)
                .send()
                .await
                .map_err(|error| error.to_string())?;
            if response.status() == reqwest::StatusCode::NOT_FOUND {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            if !response.status().is_success() {
                return Err(format!("HTTP {}", response.status()));
            }
            let body = read_limited_body(response, MAX_GIT_ADVERTISEMENT_BYTES).await?;
            return response::advertised_refs(&body).map(|_| ());
        }
    })
    .await
    .map_err(|_| "timeout waiting for Git repository initialization".to_string())?
}

/// Client-level fetches intentionally suppress per-relay errors. This probe
/// needs the selected service's own subscription outcome, including timeouts.
async fn fetch_service_events(
    client: &AuditClient,
    service: &str,
    filter: Filter,
    max_events: usize,
    timeout: Duration,
) -> Result<std::collections::BTreeSet<Event>, String> {
    let relay = client
        .client()
        .relay(service)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("service connection is missing")?;
    tokio::time::timeout(timeout, relay.fetch_events(filter).max_events(max_events))
        .await
        .map_err(|_| "timeout waiting for repository events".to_string())?
        .map_err(|error| error.to_string())
}

/// A successful publication acknowledges receipt. Query the service again after
/// Git push to verify that its readers can see the signed state and announcement.
async fn fetch_written_state(
    client: &AuditClient,
    service: &str,
    announcement_id: EventId,
    state_id: EventId,
    budget: Duration,
) -> Result<Event, String> {
    let filter = Filter::new().ids([announcement_id, state_id]);
    let wait = async {
        loop {
            let events = fetch_service_events(client, service, filter.clone(), 2, budget).await?;
            let verified = |event: &Event, id| event.id == id && event.verify().is_ok();
            if events.iter().any(|event| verified(event, announcement_id)) {
                if let Some(state) = events.into_iter().find(|event| verified(event, state_id)) {
                    return Ok(state);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(budget, wait).await.map_err(|_| {
        format!("service did not serve written announcement {announcement_id} and state {state_id} before the deadline")
    })?
}

/// Both probe modes require an intact Git advertisement before comparing refs.
async fn git_fetch_check<E: std::fmt::Display>(
    result: Result<Result<reqwest::Response, E>, tokio::time::error::Elapsed>,
    start: Instant,
    deadline: Instant,
    timeout_secs: u64,
    endpoint: Option<String>,
) -> (ProbeCheck, Option<Vec<(String, String)>>) {
    let refs = match result {
        Ok(Ok(response)) if response.status().is_success() => read_probe_body(
            response,
            Some(MAX_GIT_ADVERTISEMENT_BYTES),
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs).saturating_sub(start.elapsed())),
        )
        .await
        .and_then(|body| response::advertised_refs(&body)),
        Ok(Ok(response)) => Err(format!("HTTP {}", response.status())),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("timeout".into()),
    };
    let (refs, error) = match refs {
        Ok(refs) => (Some(refs), None),
        Err(error) => (None, Some(error)),
    };
    (
        ProbeCheck {
            name: ProbeCheckName::GitFetchRefs.as_str(),
            passed: error.is_none(),
            skipped: false,
            duration_ms: start.elapsed().as_millis() as u64,
            detail: endpoint,
            error,
        },
        refs,
    )
}

// ============================================================
// Main probe function
// ============================================================

/// Run a probe against a GRASP relay and return a full report.
///
/// # Arguments
/// * `relay_url` - WebSocket URL of the relay (e.g. `ws://localhost:7000`)
/// * `keys` - Optional keypair to use; `None` generates fresh keys
/// * `read_only` - When `true`, skip write steps and only check existing repos
/// * `timeout_secs` - Per-step timeout in seconds
/// * `overall_secs` - Hard cap on total probe duration; remaining checks are
///   marked skipped with reason "overall timeout" if the deadline fires
pub async fn run_probe(
    relay_url: &str,
    keys: Option<Keys>,
    read_only: bool,
    timeout_secs: u64,
    overall_secs: u64,
) -> ProbeReport {
    run_probe_with_options(
        relay_url,
        keys,
        read_only,
        timeout_secs,
        overall_secs,
        ProbeOptions::default(),
    )
    .await
}

/// Run a probe with an explicit network policy.
pub async fn run_probe_with_options(
    relay_url: &str,
    keys: Option<Keys>,
    read_only: bool,
    timeout_secs: u64,
    overall_secs: u64,
    options: ProbeOptions,
) -> ProbeReport {
    let total_start = Instant::now();
    let deadline = total_start + Duration::from_secs(overall_secs);
    let network =
        match ServiceNetwork::prepare_transport(relay_url, options.network, deadline, !read_only)
            .await
        {
            Ok(network) => network,
            Err(error) => {
                return ProbeReport {
                    relay_url: relay_url.to_string(),
                    timestamp: now_iso8601(),
                    all_passed: false,
                    total_duration_ms: total_start.elapsed().as_millis() as u64,
                    checks: vec![ProbeCheck {
                        name: ProbeCheckName::Prepare.as_str(),
                        passed: false,
                        skipped: false,
                        duration_ms: total_start.elapsed().as_millis() as u64,
                        detail: None,
                        error: Some(error.to_string()),
                    }],
                }
            }
        };
    network
        .run(probe_service(
            relay_url,
            keys,
            read_only,
            timeout_secs,
            overall_secs,
            total_start,
            deadline,
        ))
        .await
}

async fn probe_service(
    relay_url: &str,
    keys: Option<Keys>,
    read_only: bool,
    timeout_secs: u64,
    overall_secs: u64,
    total_start: Instant,
    deadline: Instant,
) -> ProbeReport {
    let timestamp = now_iso8601();
    let mut checks: Vec<ProbeCheck> = Vec::new();

    /// Fill all check names not yet present in `checks` as skipped with the
    /// given reason, then return a finished ProbeReport.
    ///
    /// The deadline fired before `$timed_out_name` could start.  Diagnose
    /// whether a single prior check dominated the budget (>50%) or whether
    /// the relay was generally slow across multiple steps.
    macro_rules! deadline_return {
        ($relay_url:expr, $timestamp:expr, $total_start:expr, $overall_secs:expr, $checks:expr, $timed_out_name:expr) => {{
            let timed_out_name = $timed_out_name;
            let total_ms = $total_start.elapsed().as_millis() as u64;
            let budget_ms = ($overall_secs as u64) * 1000;

            // Find the single check that consumed the most time, if it took
            // more than half the overall budget it is the likely culprit.
            let slowest = $checks
                .iter()
                .filter(|c| !c.skipped)
                .max_by_key(|c| c.duration_ms);

            let error_msg = match slowest {
                Some(c) if c.duration_ms > budget_ms / 2 => {
                    format!("overall timeout (likely caused by slow {})", c.name)
                }
                _ => "overall timeout (cumulative slowness across checks)".to_string(),
            };

            // The step that couldn't start due to the deadline
            $checks.push(ProbeCheck {
                name: timed_out_name.as_str(),
                passed: false,
                skipped: false,
                duration_ms: 0,
                detail: None,
                error: Some(error_msg),
            });
            // Skip all subsequent checks
            let already: std::collections::HashSet<&str> = $checks.iter().map(|c| c.name).collect();
            for name in ProbeCheckName::operational() {
                if !already.contains(name.as_str()) {
                    $checks.push(skipped(
                        name,
                        if read_only && name.write_only() {
                            "read-only mode"
                        } else {
                            "overall timeout"
                        },
                    ));
                }
            }
            let all_passed = $checks.iter().all(|c| c.passed || c.skipped);
            return ProbeReport {
                relay_url: $relay_url.to_string(),
                timestamp: $timestamp,
                all_passed,
                total_duration_ms: total_ms,
                checks: $checks,
            };
        }};
    }

    // ============================================================
    // PREPARE (offline)
    // ============================================================
    let keys = keys.unwrap_or_else(Keys::generate);
    let http_base = relay_url
        .replace("ws://", "http://")
        .replace("wss://", "https://")
        .trim_end_matches('/')
        .to_string();
    let config = AuditConfig::probe();

    // ============================================================
    // Step 1: connect_websocket
    // ============================================================
    if Instant::now() >= deadline {
        deadline_return!(
            relay_url,
            timestamp,
            total_start,
            overall_secs,
            checks,
            ProbeCheckName::ConnectWebsocket
        );
    }
    let step1_start = Instant::now();
    let connect = AuditClient::new_with_keys(relay_url, config.clone(), keys.clone());
    let client_result = tokio::time::timeout(
        deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(timeout_secs)),
        connect,
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("overall timeout")));
    let step1_ms = step1_start.elapsed().as_millis() as u64;

    let client = match client_result {
        Ok(c) => {
            checks.push(ProbeCheck {
                name: ProbeCheckName::ConnectWebsocket.as_str(),
                passed: true,
                skipped: false,
                duration_ms: step1_ms,
                detail: None,
                error: None,
            });
            c
        }
        Err(e) => {
            checks.push(ProbeCheck {
                name: ProbeCheckName::ConnectWebsocket.as_str(),
                passed: false,
                skipped: false,
                duration_ms: step1_ms,
                detail: None,
                error: Some(e.to_string()),
            });
            // Skip all remaining steps
            for name in ProbeCheckName::operational().skip(1) {
                let reason = if read_only && name.write_only() {
                    "read-only mode"
                } else {
                    "connect_websocket failed"
                };
                checks.push(skipped(name, reason));
            }
            return ProbeReport {
                relay_url: relay_url.to_string(),
                timestamp,
                all_passed: false,
                total_duration_ms: total_start.elapsed().as_millis() as u64,
                checks,
            };
        }
    };

    // ============================================================
    // Step 2: nip11_fetch (independent — always runs if step 1 passed)
    // ============================================================
    {
        if Instant::now() >= deadline {
            deadline_return!(
                relay_url,
                timestamp,
                total_start,
                overall_secs,
                checks,
                ProbeCheckName::Nip11Fetch
            );
        }
        let step2_start = Instant::now();
        let http_client = http_client();
        let nip11_result = tokio::time::timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs)),
            async {
                http_client
                    .get(&http_base)
                    .header("Accept", "application/nostr+json")
                    .send()
                    .await
                    .map_err(|error| error.to_string())
            },
        )
        .await;

        let step2_ms = step2_start.elapsed().as_millis() as u64;

        match nip11_result {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let body = read_probe_body(
                    resp,
                    Some(MAX_NIP11_BODY_BYTES),
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(timeout_secs)),
                )
                .await;
                let result = body.and_then(|body| response::nip11_detail(&body));
                let (detail, error) = match result {
                    Ok(detail) => (Some(detail), None),
                    Err(error) => (None, Some(error)),
                };
                checks.push(ProbeCheck {
                    name: ProbeCheckName::Nip11Fetch.as_str(),
                    passed: error.is_none(),
                    skipped: false,
                    duration_ms: step2_start.elapsed().as_millis() as u64,
                    detail,
                    error,
                });
            }
            Ok(Ok(resp)) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::Nip11Fetch.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: step2_ms,
                    detail: None,
                    error: Some(format!("HTTP {}", resp.status())),
                });
            }
            Ok(Err(e)) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::Nip11Fetch.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: step2_ms,
                    detail: None,
                    error: Some(e.to_string()),
                });
            }
            Err(_) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::Nip11Fetch.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: step2_ms,
                    detail: None,
                    error: Some("timeout".to_string()),
                });
            }
        }
    }

    // ============================================================
    // Step 3: publish_events (requires step 1; skipped in read_only)
    // ============================================================
    let mut written = None;

    if Instant::now() >= deadline {
        deadline_return!(
            relay_url,
            timestamp,
            total_start,
            overall_secs,
            checks,
            ProbeCheckName::PublishEvents
        );
    }

    if read_only {
        checks.push(skipped(ProbeCheckName::PublishEvents, "read-only mode"));
        checks.push(skipped(
            ProbeCheckName::GitRepoInitialised,
            "read-only mode",
        ));
        checks.push(skipped(ProbeCheckName::GitPush, "read-only mode"));
    } else {
        let step3_start = Instant::now();

        let send = async {
            let fixture = WriteFixture::prepare(&keys, &config, relay_url, &http_base)?;
            client.send_event(fixture.announcement.clone()).await?;
            client.send_event(fixture.state.clone()).await?;
            anyhow::Ok(fixture)
        };
        let send_result = tokio::time::timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs)),
            send,
        )
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("timeout publishing probe events")));

        let step3_ms = step3_start.elapsed().as_millis() as u64;

        match send_result {
            Ok(fixture) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::PublishEvents.as_str(),
                    passed: true,
                    skipped: false,
                    duration_ms: step3_ms,
                    detail: None,
                    error: None,
                });
                written = Some(fixture);
            }
            Err(e) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::PublishEvents.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: step3_ms,
                    detail: None,
                    error: Some(e.to_string()),
                });
                // Skip steps 4 and 5; step 6 will use fallback
                checks.push(skipped(
                    ProbeCheckName::GitRepoInitialised,
                    "publish_events failed",
                ));
                checks.push(skipped(ProbeCheckName::GitPush, "publish_events failed"));
            }
        }

        // ============================================================
        // Step 4: git_repo_initialised (requires step 3)
        // ============================================================
        if let Some(fixture) = &written {
            if Instant::now() >= deadline {
                deadline_return!(
                    relay_url,
                    timestamp,
                    total_start,
                    overall_secs,
                    checks,
                    ProbeCheckName::GitRepoInitialised
                );
            }
            let step4_start = Instant::now();
            let poll_timeout = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs.min(15)));
            let initialized = wait_for_repository(&fixture.clone_url, poll_timeout).await;
            let step4_ms = step4_start.elapsed().as_millis() as u64;

            if initialized.is_ok() {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::GitRepoInitialised.as_str(),
                    passed: true,
                    skipped: false,
                    duration_ms: step4_ms,
                    detail: None,
                    error: None,
                });
            } else {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::GitRepoInitialised.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: step4_ms,
                    detail: None,
                    error: initialized.err(),
                });
                written = None;
                checks.push(skipped(
                    ProbeCheckName::GitPush,
                    "git_repo_initialised failed",
                ));
            }
        }

        // ============================================================
        // Step 5: git_push (requires step 4)
        // ============================================================
        if let Some(fixture) = &written {
            if Instant::now() >= deadline {
                deadline_return!(
                    relay_url,
                    timestamp,
                    total_start,
                    overall_secs,
                    checks,
                    ProbeCheckName::GitPush
                );
            }
            let step5_start = Instant::now();
            let budget = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs));
            // Configure transport while the service network scope is active.
            let mut command = crate::git_command();
            command
                .args(["push", "origin", "main"])
                .current_dir(fixture.repo.path());
            let push_result = tokio::task::spawn_blocking(move || {
                crate::git_output::run_bounded(&mut command, budget, 1024 * 1024)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| {
                result
                    .map(|output| output.status.success())
                    .map_err(|error| error.to_string())
            });
            let step5_ms = step5_start.elapsed().as_millis() as u64;

            match push_result {
                Ok(true) => {
                    checks.push(ProbeCheck {
                        name: ProbeCheckName::GitPush.as_str(),
                        passed: true,
                        skipped: false,
                        duration_ms: step5_ms,
                        detail: None,
                        error: None,
                    });
                }
                Ok(false) => {
                    checks.push(ProbeCheck {
                        name: ProbeCheckName::GitPush.as_str(),
                        passed: false,
                        skipped: false,
                        duration_ms: step5_ms,
                        detail: None,
                        error: Some("push rejected by relay".to_string()),
                    });
                    written = None;
                }
                Err(e) => {
                    checks.push(ProbeCheck {
                        name: ProbeCheckName::GitPush.as_str(),
                        passed: false,
                        skipped: false,
                        duration_ms: step5_ms,
                        detail: None,
                        error: Some(e),
                    });
                    written = None;
                }
            }
        }
    }

    // ============================================================
    // Step 6: git_fetch_refs
    // ============================================================
    // Two paths:
    //   write_succeeded=true  → check our own repo; compare refs against our state event
    //   write_succeeded=false → find any existing kind 30617; just verify refs are readable
    //
    // In read-only mode we also run a find_announcement check first.

    if let Some(fixture) = &written {
        // ---- Write path ----
        // Step 6a: git_fetch_refs — just verify the endpoint returns 200
        if Instant::now() >= deadline {
            deadline_return!(
                relay_url,
                timestamp,
                total_start,
                overall_secs,
                checks,
                ProbeCheckName::GitFetchRefs
            );
        }
        let refs_url = format!("{}/info/refs?service=git-upload-pack", fixture.clone_url);
        let http_client = http_client();

        let step6_start = Instant::now();
        let refs_result = tokio::time::timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(timeout_secs)),
            http_client.get(&refs_url).send(),
        )
        .await;
        let (check, fetched_refs) = git_fetch_check(
            refs_result,
            step6_start,
            deadline,
            timeout_secs,
            Some(fixture.clone_url.clone()),
        )
        .await;
        checks.push(check);

        match fetched_refs {
            None => checks.push(skipped(
                ProbeCheckName::GitRefsMatchState,
                "git_fetch_refs failed",
            )),
            Some(fetched_refs) => {
                let start = Instant::now();
                let budget = deadline
                    .saturating_duration_since(start)
                    .min(Duration::from_secs(timeout_secs));
                let error = match fetch_written_state(
                    &client,
                    relay_url,
                    fixture.announcement.id,
                    fixture.state.id,
                    budget,
                )
                .await
                {
                    Ok(state) => {
                        let mismatches =
                            state::ref_mismatches(&expected_state_refs([&state]), &fetched_refs);
                        (!mismatches.is_empty()).then(|| mismatches.join("; "))
                    }
                    Err(error) => Some(error),
                };
                checks.push(ProbeCheck {
                    name: ProbeCheckName::GitRefsMatchState.as_str(),
                    passed: error.is_none(),
                    skipped: false,
                    duration_ms: start.elapsed().as_millis() as u64,
                    detail: None,
                    error,
                });
            }
        }
    } else {
        // ---- Fallback path: find any existing kind 30617, check refs readable ----

        // In read-only mode: first check that at least one announcement exists
        if Instant::now() >= deadline {
            deadline_return!(
                relay_url,
                timestamp,
                total_start,
                overall_secs,
                checks,
                ProbeCheckName::ServesLatestAnnouncement
            );
        }
        let selection_start = Instant::now();
        let filter = Filter::new().kind(Kind::GitRepoAnnouncement).limit(1);
        let query_timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(timeout_secs.min(5)));
        let selected = fetch_service_events(&client, relay_url, filter, 1, query_timeout)
            .await
            .and_then(|events| {
                events
                    .into_iter()
                    .next()
                    .ok_or("no kind:30617 announcements found on service".to_string())
            })
            .and_then(|event| {
                let identifier = repository_identifier(&event)?;
                Ok((event, identifier))
            });

        match selected {
            Ok((ev, ann_id)) => {
                let ann_npub = ev.pubkey.to_bech32().unwrap_or_else(|_| ev.pubkey.to_hex());
                checks.push(ProbeCheck {
                    name: ProbeCheckName::ServesLatestAnnouncement.as_str(),
                    passed: true,
                    skipped: false,
                    duration_ms: selection_start.elapsed().as_millis() as u64,
                    detail: Some(format!("{ann_npub}/{ann_id}")),
                    error: None,
                });
                let fetch_url = local_clone_url(
                    reqwest::Url::parse(&http_base).expect("validated service URL"),
                    &ann_npub,
                    &ann_id,
                );

                if Instant::now() >= deadline {
                    deadline_return!(
                        relay_url,
                        timestamp,
                        total_start,
                        overall_secs,
                        checks,
                        ProbeCheckName::GitFetchRefs
                    );
                }
                let step6_start = Instant::now();
                let refs_url = format!("{}/info/refs?service=git-upload-pack", fetch_url);
                let http_client = http_client();
                let refs_result = tokio::time::timeout(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_secs(timeout_secs)),
                    async {
                        http_client
                            .get(&refs_url)
                            .send()
                            .await
                            .map_err(|error| error.to_string())
                    },
                )
                .await;
                let (check, fetched_refs) = git_fetch_check(
                    refs_result,
                    step6_start,
                    deadline,
                    timeout_secs,
                    Some(fetch_url),
                )
                .await;
                checks.push(check);
                match fetched_refs {
                    None => checks.push(skipped(
                        ProbeCheckName::GitRefsMatchState,
                        "git_fetch_refs failed",
                    )),
                    Some(fetched_refs) => {
                        // Resolve authority and state from the same repository-scoped fetch.
                        let filter = Filter::new()
                            .kinds([Kind::GitRepoAnnouncement, Kind::RepoState])
                            .custom_tag(SingleLetterTag::LOWERCASE_D, ann_id.clone());
                        let state_start = Instant::now();
                        let query_timeout = deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_secs(timeout_secs.min(5)));
                        let expected =
                            fetch_service_events(&client, relay_url, filter, 1024, query_timeout)
                                .await
                                .map_err(|error| {
                                    format!(
                                        "failed to fetch repository authority and state: {error}"
                                    )
                                })
                                .and_then(|events| {
                                    state::scoped_state_refs(events.iter(), ev.pubkey, &ann_id)
                                });
                        let error = match expected {
                            Ok(expected) => {
                                let mismatches = state::ref_mismatches(&expected, &fetched_refs);
                                (!mismatches.is_empty()).then(|| mismatches.join("; "))
                            }
                            Err(error) => Some(error),
                        };
                        checks.push(ProbeCheck {
                            name: ProbeCheckName::GitRefsMatchState.as_str(),
                            passed: error.is_none(),
                            skipped: false,
                            duration_ms: state_start.elapsed().as_millis() as u64,
                            detail: None,
                            error,
                        });
                    }
                }
            }
            Err(error) => {
                checks.push(ProbeCheck {
                    name: ProbeCheckName::ServesLatestAnnouncement.as_str(),
                    passed: false,
                    skipped: false,
                    duration_ms: selection_start.elapsed().as_millis() as u64,
                    detail: None,
                    error: Some(error),
                });
                for name in [
                    ProbeCheckName::GitFetchRefs,
                    ProbeCheckName::GitRefsMatchState,
                ] {
                    checks.push(skipped(name, "serves_latest_announcement failed"));
                }
            }
        }
    }

    let all_passed = checks.iter().all(|c| c.passed || c.skipped);
    ProbeReport {
        relay_url: relay_url.to_string(),
        timestamp,
        all_passed,
        total_duration_ms: total_start.elapsed().as_millis() as u64,
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_endpoint_is_the_selected_coordinate_under_the_service_mount() {
        let origin = reqwest::Url::parse("https://local.example/grasp/").unwrap();
        let keys = Keys::generate();
        let npub = keys.public_key().to_bech32().unwrap();
        for names in [
            vec!["https://external.example/repo.git"],
            vec![
                "https://external.example/repo.git",
                "https://local.example/second-service/repo.git",
            ],
            vec!["https://local.example/grasp/someone-else/repo.git"],
        ] {
            let event = EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags([Tag::identifier("one repo%2F"), Tag::custom("clone", names)])
                .finalize(&keys)
                .unwrap();
            assert_eq!(
                local_clone_url(
                    origin.clone(),
                    &npub,
                    &repository_identifier(&event).unwrap()
                ),
                format!("https://local.example/grasp/{npub}/one%20repo%252F.git")
            );
        }
        for id in ["", ".", "..", "a/b", "a\\b", "a\0b", "\n"] {
            let event = EventBuilder::new(Kind::GitRepoAnnouncement, "")
                .tags([Tag::identifier(id)])
                .finalize(&keys)
                .unwrap();
            assert!(repository_identifier(&event).is_err());
        }
    }

    #[tokio::test]
    async fn readiness_requires_an_upload_pack_advertisement() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let empty = "001e# service=git-upload-pack\n00000000";
        for (responses, expected_error) in [
            (vec![("404 Not Found", ""), ("200 OK", empty)], None),
            (vec![("503 Service Unavailable", "")], Some("HTTP 503")),
            (vec![("200 OK", "<html>ok</html>")], Some("Git packet")),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let clone_url = format!("http://{}/repo.git", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                for (status, body) in responses {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = [0; 1024];
                    assert!(stream.read(&mut request).await.unwrap() > 0);
                    let response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    stream.write_all(response.as_bytes()).await.unwrap();
                    stream.shutdown().await.unwrap();
                }
            });
            let result = wait_for_repository(&clone_url, Duration::from_secs(3)).await;
            match expected_error {
                None => result.unwrap(),
                Some(error) => assert!(result.unwrap_err().contains(error)),
            }
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn write_check_requires_the_service_to_serve_both_signed_events() {
        let service = nostr_sdk::local_relay::LocalRelay::new();
        service.run().await.unwrap();
        let url = service.url().await.to_string();
        let client = AuditClient::new(&url, AuditConfig::shared()).await.unwrap();
        let keys = Keys::generate();
        let make = |kind| {
            EventBuilder::new(kind, "")
                .tag(Tag::identifier("probe"))
                .finalize(&keys)
                .unwrap()
        };
        let announcement = make(Kind::GitRepoAnnouncement);
        let state = make(Kind::RepoState);
        client.send_event(announcement.clone()).await.unwrap();
        let missing = fetch_written_state(
            &client,
            &url,
            announcement.id,
            state.id,
            Duration::from_millis(350),
        )
        .await
        .unwrap_err();
        assert!(missing.contains(&state.id.to_hex()), "{missing}");
        client.send_event(state.clone()).await.unwrap();
        let served = fetch_written_state(
            &client,
            &url,
            announcement.id,
            state.id,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(served, state);
        service.shutdown();
    }

    #[test]
    fn write_fixture_publishes_the_commit_it_will_push_and_cleans_up_on_drop() {
        let fixture = WriteFixture::prepare(
            &Keys::generate(),
            &AuditConfig::probe(),
            "ws://localhost:7000",
            "http://localhost:7000",
        )
        .unwrap();
        let path = fixture.repo.path().to_owned();
        let head = crate::git_command()
            .args(["rev-parse", "HEAD"])
            .current_dir(&path)
            .output()
            .unwrap();
        assert!(head.status.success());
        let refs = expected_state_refs([&fixture.state]);
        assert_eq!(
            refs["refs/heads/main"],
            String::from_utf8(head.stdout).unwrap().trim()
        );
        assert_eq!(
            fixture.state.tags.identifier(),
            fixture.announcement.tags.identifier()
        );
        drop(fixture);
        assert!(!path.exists());
    }

    fn ref_state(keys: &Keys, timestamp: u64, branch: &str) -> Event {
        EventBuilder::new(Kind::RepoState, "")
            .tags([
                Tag::identifier("test-repo"),
                Tag::custom("refs/heads/main", ["a".repeat(40)]),
                Tag::custom(format!("refs/heads/{branch}"), ["b".repeat(40)]),
                Tag::custom(format!("refs/tags/{branch}"), ["c".repeat(40)]),
                Tag::custom("HEAD", ["ref: refs/heads/main"]),
                Tag::custom("refs/nostr/private", ["d".repeat(40)]),
            ])
            .custom_created_at(Timestamp::from_secs(timestamp))
            .finalize(keys)
            .unwrap()
    }

    #[test]
    fn expected_refs_choose_lower_id_snapshot_on_timestamp_tie() {
        // Different maintainers can both have a served state at the same timestamp.
        let mut states = [
            ref_state(&Keys::generate(), 100, "first"),
            ref_state(&Keys::generate(), 100, "second"),
        ];
        states.sort_by_key(|event| event.id);
        let [winner, loser] = states;
        let expected = expected_state_refs([&winner]);
        assert_eq!(expected.len(), 3);
        for order in [[&winner, &loser], [&loser, &winner]] {
            assert_eq!(expected_state_refs(order), expected);
        }
    }

    #[test]
    fn expected_refs_drop_branches_and_tags_absent_from_newest_state() {
        let keys = Keys::generate();
        let older = ref_state(&keys, 100, "removed");
        let newer = ref_state(&keys, 101, "current");
        let expected = expected_state_refs([&newer]);
        assert!(!expected.contains_key("refs/heads/removed"));
        assert!(!expected.contains_key("refs/tags/removed"));
        for order in [[&older, &newer], [&newer, &older]] {
            assert_eq!(expected_state_refs(order), expected);
        }
        assert!(expected_state_refs([]).is_empty());
        let empty = EventBuilder::new(Kind::RepoState, "")
            .tags([Tag::identifier("test-repo")])
            .custom_created_at(Timestamp::from_secs(102))
            .finalize(&keys)
            .unwrap();
        assert!(expected_state_refs([&older, &newer, &empty]).is_empty());
    }

    #[test]
    fn probe_check_catalog_preserves_public_names_and_order() {
        let names: Vec<_> = ProbeCheckName::operational()
            .map(ProbeCheckName::as_str)
            .collect();

        assert_eq!(
            names,
            [
                "connect_websocket",
                "nip11_fetch",
                "publish_events",
                "git_repo_initialised",
                "git_push",
                "serves_latest_announcement",
                "git_fetch_refs",
                "git_refs_match_state",
            ]
        );
        assert_eq!(
            serde_json::to_string(&ProbeCheckName::GitRepoInitialised).unwrap(),
            "\"git_repo_initialised\""
        );
    }
}
