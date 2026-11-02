# Blossom Blob Retention: Module Design (Work Package 1)

Status: implemented in `src/blossom/` and integrated by
`src/nostr/blob_retention.rs` with repository opt-ins and operator configuration. This document was the build brief for work package 1 of
[Blossom Blob Retention: Design](blossom-retention-design.md). That document
is the authority on the model and the decisions; this one fixes names,
schemas, state machines, and sequencing. Where the two disagree, the parent
design wins and this document is wrong. Section 16 lists where the build
departed from the brief and why; the sections it names are already updated.

Scope of work package 1: everything under `src/blossom/`, declared as
`pub mod blossom;` in `src/lib.rs`, plus one additive variant in
`src/outbound.rs`. The write policy, server wiring, `config.rs`,
`nix/module.nix`, `.env.example`, and `docs/reference/configuration.md` are
work packages 3 and 4. Real Blossom server fixtures are work package 2.

Conventions observed throughout: nostr-sdk 0.45 field access (`event.id`,
`event.tags`), `nix develop` for every build and test command, no fixed sleeps
in tests, one coherent change per commit with an `Assisted-by:` trailer.

## 1. Module layout

```
src/blossom/
├── mod.rs            BlossomRetention facade (public API), BlossomConfig, re-exports
├── types.rs          Sha256, AuthorRole, Pool, RepoCoordinate, Reference, BlobRecord, states
├── extract/
│   ├── mod.rs        Extractor: event → Vec<ExtractedReference>
│   ├── rules.rs      ReferenceRule table, TOML schema, built-in defaults
│   ├── scan.rs       Generic URL / blossom: scan of tags and content
│   └── imeta.rs      NIP-92 imeta parsing
├── policy/
│   ├── mod.rs        ClassTable, ClassInput, class function
│   ├── plan.rs       Plan, PlanBook, PlanResolver, SinglePlanResolver
│   └── pools.rs      Pool selection, allowance check, charge migration
├── server/
│   ├── mod.rs        BlossomServer trait, ServerCapabilities, BlossomError, outcomes
│   ├── auth.rs       BUD-11 token construction and header encoding
│   ├── descriptor.rs BlobDescriptor parsing and validation
│   ├── http.rs       HttpBlossomServer: reqwest client implementing BlossomServer
│   ├── probe.rs      Startup capability probe
│   └── fake.rs       FakeBlossomServer: in-memory BlossomServer for tests
├── index/
│   ├── mod.rs        BlobIndex trait, IndexOp, IndexEffect, cursors
│   ├── codec.rs      Key and value encodings shared by both backends
│   ├── memory.rs     MemoryIndex
│   ├── lmdb.rs       LmdbIndex (heed) and its writer thread
│   └── invariants.rs Invariant checker (cfg(test)), shared by both backends
├── limiter.rs        Per-host and per keeper server admission, retry backoff schedule
├── retain.rs         Retain, release, and verify state machines
├── sweep.rs          tick(): deadline, work queue, refused retry, verify sample
├── reconcile.rs      List-diff, HEAD-only mode, backfill cursor
└── metrics.rs        Prometheus registrations
```

| Submodule | Owns | Depends on |
| --- | --- | --- |
| `types` | Plain data shared by every seam. Uses `nostr` types only. | `nostr` |
| `extract` | Turning one event into references. Pure, no I/O. | `types` |
| `policy` | Class function, plan terms, pools. Pure. | `types` |
| `server` | Everything that talks HTTP to a Blossom server, and the fake. | `types`, `outbound`, `reqwest` |
| `index` | Durable state and its invariants. No network. | `types`, `heed` |
| `limiter` | Admission and backoff arithmetic. Pure except clocks. | none |
| `retain` | One blob's retain, release, and verify attempts. | `server`, `index`, `limiter`, `policy` |
| `sweep` | Bounded periodic work and cursors. | `retain`, `index` |
| `reconcile` | Keeper-server-versus-index drift and backfill cursor. | `server`, `index`, `retain` |
| `metrics` | Registration and recording helpers. | `prometheus` |
| `mod` | Facade the integration calls; owns the keeper server, index, policy, and limiter handles. | all |

Relay types (`RelayServer`, write policy, holding, purgatory) never appear in
this module. The facade's inputs are `nostr::Event`, `EventId`, `PublicKey`,
`Timestamp`, `Url`, and the module's own types.

## 2. The `BlossomServer` trait

### 2.1 Types

```rust
/// Lowercase hex on the wire, 32 raw bytes in keys.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sha256(pub [u8; 32]);

pub struct BlobHead { pub size: u64, pub mime: Option<String> }

pub struct BlobDescriptor {
    pub url: Url, pub sha256: Sha256, pub size: u64,
    pub mime: Option<String>, pub uploaded: u64,
}

pub enum ClaimOutcome { Claimed(BlobDescriptor), NotPresent, Unsupported }
pub enum ReleaseOutcome { Released, NotOwned }
pub struct ListPage { pub until: Option<u64>, pub cursor: Option<Sha256>, pub limit: usize }
pub struct ListResult { pub blobs: Vec<BlobDescriptor>, pub next: Option<ListPage> }

/// Body for the re-upload fallback: a hashed, size-checked temporary file.
pub struct VerifiedBody { file: tempfile::NamedTempFile, pub sha256: Sha256, pub size: u64, pub mime: Option<String> }
```

### 2.2 Operations

```rust
#[async_trait]
pub trait BlossomServer: Send + Sync {
    fn keeper(&self) -> PublicKey;
    fn configured(&self) -> ServerCapabilities;
    /// Startup check. Never silently overrides configuration.
    async fn probe(&self) -> Result<ProbeReport, BlossomError>;
    /// BUD-01. Unauthenticated. `Ok(None)` on 404.
    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError>;
    /// BUD-02/06: `PUT /upload`, `X-SHA-256`, `Content-Length: 0`, keeper token.
    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError>;
    /// BUD-04: `PUT /mirror` with `{"url": source}`, keeper token naming `sha`.
    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError>;
    /// BUD-02: `PUT /upload` with body. Used only by the re-upload fallback.
    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError>;
    /// BUD-12: `DELETE /<sha>`. Idempotent: 404 maps to `NotOwned`.
    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError>;
    /// BUD-12: `GET /list/<keeper>`. `Err(Unsupported)` when the keeper server lacks it.
    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError>;
    /// Unauthenticated GET of the keeper server's own copy, for the claim fallback.
    async fn fetch(&self, sha: Sha256, max_bytes: u64) -> Result<VerifiedBody, BlossomError>;
    /// Base URL of the keeper server, for its own blob URLs.
    fn base_url(&self) -> &Url;
    /// GET an event-sourced URL for the re-upload fallback, under the outbound policy.
    async fn fetch_source(&self, sha: Sha256, url: &Url, max_bytes: u64) -> Result<VerifiedBody, BlossomError>;
    /// HEAD an event-sourced URL for its `Content-Length`; budget discovery and cautious mode.
    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError>;
}
```

Source fetches are trait methods rather than a free function in `http.rs` so
the fake can model the internet that sources live on.

### 2.3 Capabilities and probe

```rust
#[derive(Clone, Copy)]
pub struct ServerCapabilities {
    pub hash_short_circuit: bool, // body-less PUT /upload adds ownership
    pub mirror: bool,             // PUT /mirror exists
    pub list: bool,               // GET /list/<pubkey> exists for the keeper
}

pub enum Observation { Confirmed, Contradicted, Unverifiable(String) }
pub struct ProbeReport {
    pub auth_ok: bool,
    pub hash_short_circuit: Observation,
    pub mirror: Observation,
    pub list: Observation,
}
```

Configured capabilities drive behaviour. The probe compares them with what the
keeper server shows and logs one `warn!` per `Contradicted` observation and one
`info!` per `Unverifiable`. It never changes `configured()`.

The probe runs once per process start, before the first `tick`, and never
again. It is governed by `server_probe`: `auto` (default) runs it unless
`server_external` is set; `always` runs it regardless; `never` skips it. An
external paid provider bills uploads and deletes and may disable `DELETE`, so
the external preset declares its capabilities and skips the probe. When
skipped, `ProbeReport` is all `Unverifiable("probe disabled")` and one
`info!` says so.

| Probe step | Request | Reads as |
| --- | --- | --- |
| Auth and short-circuit | Upload a 32-byte probe blob (`sha256("ngit-grasp blossom probe" ‖ keeper pubkey)`) with body and keeper token; then `PUT /upload` body-less with `X-SHA-256` of it; then `DELETE` it. | 200 on the body-less PUT → `Confirmed`; 400/409/411/413 → `Contradicted`; anything else → `Unverifiable`. First upload failing with 401/403 → `auth_ok = false` and the probe stops. |
| Mirror | `PUT /mirror` with body `{}` and a keeper `upload` token with no `x` tag. | 400 → `Confirmed` (endpoint parsed the body); 404/405/501 → `Contradicted`; other → `Unverifiable`. Nothing is fetched. |
| List | `GET /list/<keeper>` with a keeper `list` token, `limit=1`. | 200 → `Confirmed`; 404/405/501 → `Contradicted`; other → `Unverifiable`. |

The probe blob is owned only by the keeper, so its `DELETE` removes it. A probe
that cannot delete logs a warning naming the hash.

### 2.4 Error taxonomy

```rust
pub struct BlossomError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
    /// The server may have stored or changed state before failing.
    pub uncertain: bool,
}

pub enum ErrorKind { Retryable(Retryable), Permanent(Permanent) }

pub enum Retryable { Transport, Timeout, RateLimited, ServerError, Unavailable }
pub enum Permanent {
    Unauthorized, Forbidden, Banned, PaymentRequired, NotFound, Conflict,
    PayloadTooLarge, Unsupported, BadDescriptor, BadRequest, TargetRefused,
    SourceTooLarge, HashMismatch,
}
```

| Signal | Classification |
| --- | --- |
| Connect error, DNS failure, TLS error, reset | `Retryable(Transport)`, `uncertain = false` for connect errors, `true` after the request was sent |
| Idle or total timeout | `Retryable(Timeout)`, `uncertain = true` |
| 408, 429 | `Retryable(RateLimited)` |
| 5xx | `Retryable(ServerError)`, `uncertain = true` |
| 502/503/504 on `mirror` | `Retryable(Unavailable)`; the source, not the keeper server, is probably down |
| 401 after both header encodings | `Permanent(Unauthorized)` |
| 403 with reason mentioning ban → `Banned`, otherwise `Forbidden` | permanent |
| 402 | `Permanent(PaymentRequired)` |
| 404 on `head` | not an error: `Ok(None)` |
| 404 on `release` | not an error: `NotOwned` |
| 404/405/501 on `mirror`, `list`, body-less `claim` | `Permanent(Unsupported)` |
| 409 | `Permanent(Conflict)` (hash mismatch on the server side) |
| 411/413 on body-less `claim` | `ClaimOutcome::Unsupported`, not an error |
| 413 elsewhere | `Permanent(PayloadTooLarge)` |
| Descriptor missing, over 64 KiB, wrong hash, wrong size, bad URL | `Permanent(BadDescriptor)` |
| Outbound policy refusal | `Permanent(TargetRefused)` |
| Source body exceeds the cap during the re-upload fetch | `Permanent(SourceTooLarge)` |
| Fetched bytes hash differently from the reference | `Permanent(HashMismatch)` |

Permanent errors stop retries for the current source and move the state
machine on; retryable errors schedule the next attempt under the backoff in
section 8.

### 2.5 BUD-11 token construction

One token per request, signed locally with the keeper `Keys`. No token cache:
tokens are hash-scoped so reuse is rare and signing is cheap.

| Field | Value |
| --- | --- |
| kind | 24242 (`Kind::BlossomAuth`) |
| content | `"ngit-grasp blob retention"` |
| created_at | now |
| `t` | `upload` for `claim`, `mirror`, `upload`, and the mirror probe; `delete` for `release`; `list` for `list` |
| `x` | exactly one tag with the blob hash for `claim`, `mirror`, `upload`, `release`; none for `list` and the mirror probe |
| `server` | `auth_server` from configuration, default the keeper server URL host lowercased without port |
| `expiration` | now + `auth_lifetime` (default 300 s) |

Header: `Authorization: Nostr <base64>`. First attempt uses URL-safe unpadded
base64 (current BUD-11). If that attempt returns 400, 401, or 404, the request
is retried once with standard padded base64, as ngit does. Other responses do
not trigger the fallback. ditto-blossom accepts both; hzrd149 accepts both.

`mirror` must carry the `x` tag: ditto-blossom refuses a mirror whose token
does not name the fetched hash, and BUD-04 requires it.

### 2.6 Request hardening lifted from ngit

| Rule | Where |
| --- | --- |
| Keeper server and source clients are built with `redirect(Policy::none())`. Authenticated requests never follow redirects. | `http.rs` |
| `head` follows at most 5 redirects manually, only for 307/308, only to absolute `http(s)` URLs without credentials whose path contains the requested hash. | `http.rs`, ported from `presence_redirect_url` |
| Descriptor bodies are capped at 64 KiB before and during read; error bodies are capped at 4 KiB and sanitised of control and bidi characters before logging. | `descriptor.rs` |
| A descriptor must commit to the requested hash and, when the size is known, the size. MIME is not compared. The descriptor URL must be absolute `http(s)`, credential-free, query-free, and name the hash in its last path segment. | `descriptor.rs`, ported from `validate_descriptor` and `validate_blob_url` |
| `head` with 200 must carry a parseable `Content-Length`; it becomes `BlobHead::size`. | `http.rs` |
| The keeper server URL must be absolute `http(s)`, credential-free, with an empty path, no query, no fragment. Validated once at construction. | `http.rs`, ported from `blossom_endpoint_url` |
| Timeouts: connect 10 s, idle 30 s, total transfer 30 min for `mirror`, `upload`, `fetch`; 15 s total for `head`, `claim`, `release`, `list`, probe. Constants, not configuration. | `http.rs` |

Left out deliberately: snapshotting local files, progress reporting,
multi-server batching, placement requirements, presence circuits.

### 2.7 Source fetching for the re-upload fallback

`fetch_source(url, max_bytes)` in `http.rs` is used by `retain` when mirror is
unavailable, and `fetch` on the keeper server is the same code pointed at the keeper server.

1. `OutboundTargetPolicy::authorize_resolved(OutboundTargetKind::EventBlob, url)`
   for event-sourced URLs. `EventBlob` is a new variant with the `http`/`https`
   allowlist, identical to `EventGit`; it exists so logs and tests name the
   purpose. The keeper server's own URL is operator-configured and skips reachability
   vetting, mirroring `RelayTargetSource::OperatorConfigured`.
2. The source client uses a custom `reqwest::dns::Resolve` that drops every
   address failing `outbound::is_globally_reachable`, so the connection cannot
   land on an address the policy did not see, even if DNS changes between
   vetting and connecting. Redirects are followed manually, at most 3, each
   re-authorized by step 1.
3. Refuse before reading when `Content-Length` exceeds `max_bytes`. Stream the
   body into a `NamedTempFile` while hashing with `bitcoin_hashes::sha256`;
   abort with `SourceTooLarge` the moment the running total exceeds
   `max_bytes`; finish with `HashMismatch` if the digest differs.
4. Return `VerifiedBody`. `upload` streams it with `Content-Length`,
   `X-SHA-256`, and `Content-Type` from the source response or the reference's
   declared MIME, falling back to `application/octet-stream`.

### 2.8 How the owned client maps each operation to each Blossom server implementation

| Operation | ditto-blossom | hzrd149/blossom-server | Provider lacking mirror or list |
| --- | --- | --- | --- |
| `head` | `HEAD /<sha>` → 200 with `Content-Length`, or 404. | Same. | Same. |
| `claim` | `PUT /upload`, `Content-Length: 0`, `X-SHA-256`, token. Blob present → 200 descriptor, owner added, body never read. Absent → the server tries to ingest the empty body and answers 409; the client returns `NotPresent` after a confirming `head`. | Requires a body; `Content-Length: 0` is rejected or produces a hash mismatch. Configured `hash_short_circuit = false`, so `claim` returns `Unsupported` without a request. | As configured. |
| Claim fallback when `hash_short_circuit = false` | not needed | First, self-mirror: `PUT /mirror` with `{"url": "<keeper-server>/<sha>"}`, the keeper server's own public blob URL, so the keeper server fetches its own copy, deduplicates on the hash, and adds keeper ownership without the relay moving bytes. hzrd149's mirror guard blocks only non-public addresses, so a public keeper server URL passes. On any permanent error (including `Unsupported` when `mirror = false`), fall back to `fetch` from `GET /<sha>` bounded by the class cap, then `upload` with body. | Same order. |
| `mirror` | `PUT /mirror` `{"url": ...}`, token with `x`. 201 new, 200 existed (owner added either way). 502 when the source fails. | Same endpoint and body. | `Unsupported` without a request when configured off. |
| Mirror fallback when `mirror = false` | not needed | not needed | `fetch_source` from the first policy-passing source, verify, `upload` with body. |
| `release` | `DELETE /<sha>`, token with `x`. 204 → `Released`; 404 → `NotOwned`. | Same. | Same. |
| `list` | `GET /list/<keeper>?limit=1000&until=&cursor=`, newest first, `list` token. Disabled by default in its config. | `GET /list/<keeper>`, `since`/`until` paging. Disabled by default (`list.enabled: false`). | `Unsupported`; reconciliation runs in HEAD-only mode. |
| Server keeper rule | None today (upstream issue `cca63c83`). Unkept uploads persist until the operator runs `remove`. | Two rules: keeper pubkey `*` with a very long expiration first, then `*` with the grace period. Expiry is last-access based. | None; the keeper only ever owns what it chose to retain. |

Paging on `list`: the client stops when a page is empty, shorter than `limit`,
or repeats a hash already seen (defensive against servers that ignore
`cursor`). Each page is bounded at 1000 descriptors and 64 KiB per descriptor
is not applied to list bodies; list bodies are capped at 4 MiB.

## 3. The fake Blossom server

`server::fake::FakeBlossomServer` is an in-memory `BlossomServer` compiled in every build
(it is small, and work package 3's integration tests need it).

```rust
pub struct FakeBlossomServer {
    keeper: Keys,
    caps: ServerCapabilities,                // the configurable gaps
    state: Mutex<FakeState>,
    sources: Mutex<HashMap<Url, Bytes>>,     // the fake "internet" mirror fetches from
    faults: Mutex<VecDeque<Fault>>,          // injected failures, consumed in order
    pub calls: Mutex<Vec<Call>>,             // every operation, for request-shape assertions
    grace: Duration,                         // unkept-expiry rule, applied by `sweep_unkept`
}
struct FakeBlob { bytes: Bytes, mime: Option<String>, owners: BTreeSet<PublicKey>, uploaded: Timestamp }
pub enum Fault { Fail { op: Op, error: BlossomError }, Hang { op: Op } }
```

Ownership rules, matching ditto-blossom's writer:

| Operation | Rule |
| --- | --- |
| `user_upload(bytes, user, mime, at)` (test helper) | Creates the blob if absent, adds `user` as owner. |
| `claim(sha)` | `caps.hash_short_circuit == false` → `Unsupported`. Present → add keeper owner, return descriptor. Absent → `NotPresent`. No bytes move. |
| `mirror(sha, url)` | `caps.mirror == false` → `Unsupported`. `url` absent from `sources` → `Retryable(Unavailable)`. Bytes hash ≠ `sha` → `Conflict`. Otherwise store (if absent) and add keeper owner. |
| `upload(body)` | Store if absent, add keeper owner. Always works regardless of gaps. |
| `release(sha)` | Keeper not an owner → `NotOwned`. Remove keeper; if no owners remain, drop the bytes. Other owners untouched. |
| `user_delete(sha, user)` (test helper) | Same rule for a user. |
| `list(page)` | `caps.list == false` → `Unsupported`. Else keeper-owned blobs newest first, honouring `limit`, `until`, `cursor`. |
| `head(sha)` | Present → size and mime; else `None`. |
| `fetch(sha, max)` | Present and `size <= max` → body; oversize → `SourceTooLarge`; absent → `NotFound`. |
| `sweep_unkept(now)` (test helper) | Drop blobs with no keeper owner whose `uploaded + grace <= now`. Emulates the server-side rule. |
| `owners(sha)`, `has(sha)` (test helpers) | Inspection. |

A second `FakeBlossomServer::with_shared_state(state, other_keeper)` shares `state`
between two keepers for the two-keepers lifecycle row. Faults apply to the
next matching call and are then consumed, so tests script exact failure
sequences.

## 4. Reference extraction

### 4.1 Rule table

Rules live in the policy TOML file (section 11) under `[[reference_rule]]`;
absent a file, the built-in defaults below apply. First match by kind wins for
the kind-specific part; the generic scan runs for every event unless the
matching rule sets `generic_scan = false`. A rule may keep tag scanning while
excluding event content with `scan_content = false`; CI log tails use this so
incidental build/cache URLs do not become retention requests.

```toml
[[reference_rule]]
id = "nip94-file"
kinds = [1063]
hash_tags = ["x"]                 # tag[1] is a 64-hex sha256
url_tags = ["url", "fallback"]    # tag[1] is a URL; its hash segment pairs with hash_tags
mime_tags = ["m"]
size_tags = ["size"]
imeta = false
generic_scan = true

[[reference_rule]]
id = "nip82-release"
kinds = [30063]
hash_tags = ["x"]
url_tags = ["url"]
imeta = false
generic_scan = true

[[reference_rule]]
id = "conversation"
kinds = [1, 11, 1111, 1617, 1618, 1619, 1621, 1622, 1630, 1631, 1632, 1633]
imeta = true                      # NIP-92 imeta: url, x, m, size, fallback
generic_scan = true

# ngit-ci Job Result and Job Progress; generic scan also keeps artifacts tag[2].
[[reference_rule]]
id = "ngit-ci"
kinds = [9841, 39846]
url_tags = ["artifact", "logs"]
imeta = true
generic_scan = true
scan_content = false
```

`ReferenceRule` fields: `id: String`, `kinds: Vec<u16>`, `hash_tags`,
`url_tags`, `mime_tags`, `size_tags: Vec<String>`, `imeta: bool`,
`generic_scan: bool` and `scan_content: bool` (both default true). Adding or changing a kind is a table
change only. Unknown kinds get the generic scan alone.

### 4.2 Pairing

Within one event, a hash and the URLs that carry it are joined:

1. Every `url_tags` value and every URL found by the generic scan whose last
   path segment, before an optional `.ext`, is 64 hex characters, yields
   `(sha, source = url)`.
2. Every `hash_tags` value and every `blossom:<sha>` URI yields `(sha, no
   source)`.
3. `imeta` tags yield `(x, [url, fallback...])` with `m` and `size`.
4. Candidates are merged by `sha`: sources are deduplicated and ordered as
   they appeared; `mime` and `size` come from the first candidate that states
   them.
5. A `sha` with no source at all is still a reference. Its retain path uses
   the author's BUD-03 servers, supplied by the integration in
   `EventContext::author_servers` (the module never fetches kind 10063), as
   `<server>/<sha>`.

Generic scan rules: tokens in content are split on whitespace and angle
brackets, trimmed of trailing `.,;:)]}>"'`; URL schemes accepted are `http`
and `https`; hex is case-insensitive on input and normalised to lowercase;
`blossom:` URIs accept exactly 64 hex characters. Non-URL tags are scanned
only at `tag[1]` and `tag[2]` to keep the cost linear in tag count.

### 4.3 Records

```rust
/// Resolved by the integration, never by this module.
pub enum AuthorRole {
    /// Confirmed maintainer of a repository the event relates to (maintainer
    /// protocol roster). Repository-scoped. The only role the class function
    /// reads, so only maintainers publish release artifacts.
    Maintainer,
    /// An author the service vouches for regardless of repository, such as a
    /// future paid subscriber. Service-scoped. Empty set in the first version.
    /// Read only by pool selection.
    Member,
    /// Everyone else, including invitees and former maintainers.
    Other,
}

pub struct RepoCoordinate {
    pub kind: u16, pub owner: PublicKey, pub identifier: String,
    /// Hosted by this relay. Recorded for every coordinate; charged only when true.
    pub hosted: bool,
}

/// What `extract` produces. No policy applied yet.
pub struct ExtractedReference {
    pub sha256: Sha256,
    pub sources: Vec<Url>,
    pub mime: Option<String>,
    pub declared_size: Option<u64>,
    pub rule_id: String,
}

pub enum ReferenceState {
    Served,
    Provisional,
    History { superseded_at: Timestamp },
    Held { since: Timestamp },
}

pub enum Outcome {
    Pending,
    Retained,
    Refused { reason: RefusalReason, at: Timestamp },
}
pub enum RefusalReason { Allowance(Pool), SizeCap, NoSource, Permanent(String), Parked }

/// One row per (sha256, event_id). Stored in `refs`.
pub struct Reference {
    pub sha256: Sha256,
    pub event_id: EventId,
    pub event_kind: u16,
    pub author: PublicKey,
    pub author_role: AuthorRole,
    pub repositories: Vec<RepoCoordinate>,     // hosted and unhosted
    pub sources: Vec<Url>,
    pub fallback_servers: Vec<Url>,            // author's BUD-03 list at record time
    pub mime: Option<String>,
    pub declared_size: Option<u64>,
    pub class: String,                         // ClassId, remembered across states
    pub plan: String,                          // PlanId from the resolver at record time
    pub event_created_at: Option<Timestamp>,   // signed time; absent on legacy rows
    pub accepted_at: Timestamp,                // first-seen; never reset
    pub state: ReferenceState,
    pub state_changed_at: Timestamp,
    pub outcome: Outcome,                      // cached copy of the blob's outcome
    pub rule_id: String,
}

/// Accounting scopes derived from a reference; stored inline for work package 7.
pub enum Scope { Repository(RepoCoordinate), Author(PublicKey), Total(Pool) }
impl Reference {
    pub fn scopes(&self) -> Vec<Scope> // hosted repositories, author, Total(pool from role)
}
```

Unhosted coordinates are kept in `repositories` with `hosted = false`,
appear in no `Scope`, and are never read by charging. The integration decides
`hosted`; the module trusts the flag.

## 5. Policy

### 5.1 Class function

```rust
pub struct ClassInput<'a> {
    pub event_kind: u16,
    pub author_role: AuthorRole,
    pub mime: Option<&'a str>,
    pub size: Option<u64>,          // declared size at extraction; keeper server size at retain time
    pub any_hosted_repository: bool,
    pub rule_id: &'a str,
}
pub struct ClassTable { rules: Vec<ClassRule> }
impl ClassTable {
    /// First matching rule's id; the table must end with a catch-all.
    pub fn classify(&self, input: &ClassInput) -> &str;
}
```

Class rule TOML, evaluated in order; every listed condition must hold:

```toml
[[class]]
id = "release-artifact"
kinds = [1063, 30063]
roles = ["maintainer"]

[[class]]
id = "ci-log"
rule_ids = ["ngit-ci"]
mime = ["text/*", "application/json"]

[[class]]
id = "ci-artifact"
rule_ids = ["ngit-ci"]

[[class]]
id = "image"
mime = ["image/*"]
max_size = 10485760                # 10 MiB; larger images fall through

[[class]]
id = "large-media"
mime = ["video/*", "audio/*"]

[[class]]
id = "other"                       # catch-all, required last
```

The default table uses `roles` once, for release artifacts. Conversation
attachments are kept for as long as the referencing event is served, whoever
posted them: a drive-by screenshot of a bug is part of the repository's
record. Role decides which pool pays (section 5.3), never how long a blob
lives. With refuse-never-evict this means a full non-member pool stays full
until events are deleted or the planned maintainer storage API disassociates
blobs; the operator's lever until then is the pool size, and the member pool
is unaffected. Per-author allowances are work package 7.

`ClassRule` fields: `id`, `kinds: Vec<u16>`, `rule_ids: Vec<String>`,
`roles: Vec<AuthorRole>`, `mime: Vec<String>` (glob on the first `/`),
`max_size: Option<u64>`, `min_size: Option<u64>`, `hosted_only: bool`. Missing
fields match anything. `size = None` matches `max_size` rules (the cap is
re-checked at retain time with the keeper server's size, when the class is
recomputed if the size was unknown at extraction).

### 5.2 Plans

```rust
pub struct ClassTerms { pub retention: Option<Duration>, pub max_blob_bytes: u64 }
pub struct Plan {
    pub id: String,
    pub classes: BTreeMap<String, ClassTerms>,
    pub total_member_bytes: Option<u64>,       // None = unlimited
    pub total_non_member_bytes: Option<u64>,
    pub history_retention: Duration,
}
pub struct PlanBook { plans: BTreeMap<String, Plan> }

pub trait PlanResolver: Send + Sync {
    fn resolve(&self, repositories: &[RepoCoordinate], author: &PublicKey) -> &str;
}
pub struct SinglePlanResolver;      // always "default"
```

Default plan, from the parent design's starting defaults:

| Class | Retention | Size cap |
| --- | --- | --- |
| `release-artifact` | indefinite | 2 GiB |
| `ci-log` | 14 days | 64 MiB |
| `ci-artifact` | 60 days | 1 GiB |
| `image` | indefinite | 10 MiB |
| `large-media` | indefinite | 256 MiB |
| `other` | indefinite | 64 MiB |

History retention default 24 hours. Pools default to 50 GiB member and
10 GiB non-member; `0` in configuration means unlimited.

CI log/artifact deadlines use the signed event's `created_at`, capped at
`accepted_at` so future timestamps cannot extend the window. This applies to
live ingestion, historical sync, backfill, provisional references and expanded
manifest children. History can shorten the deadline, never restart it. Expired
CI references are recorded but are not reasons to fetch or retain a blob.
Other served references use `accepted_at + class retention`; `None` is indefinite.
History also has `superseded_at + history_retention`. Non-CI provisional and held
references have no deadline; held references never justify retention.

`event_created_at` is optional on persisted legacy rows. Missing values use the
original first-seen time (never a new startup time); replay upgrades the row when
the signed event is available. The policy fingerprint versions these semantics
so opening an existing index rebuilds its derived deadlines. Existing manifest
children preserve their prior lifetime until individually upgraded or removed;
new children inherit the parent's event timestamp.

### 5.3 Pools

```rust
#[derive(Clone, Copy)] pub enum Pool { Member, NonMember }
impl From<AuthorRole> for Pool { Maintainer | Member → Member, Other → NonMember }

pub struct PoolUsage { pub bytes: u64, pub blobs: u64 }

/// Which pool a blob draws on: Member if any live reason has a member role.
pub fn pool_for(reasons: impl Iterator<Item = AuthorRole>) -> Pool;

pub enum Admission { Admit, Refuse(Pool) }
pub fn admit(usage: &PoolUsage, allowance: Option<u64>, size: u64) -> Admission;
```

Rules:

- A blob is charged once, to one pool, for its keeper-server-reported size, from
  the moment ownership becomes `Owned` until it becomes `NotOwned`.
- With fair budgets enabled, pending admission discovers size from keeper HEAD,
  verified index state, the event declaration, then bounded source HEAD probes
  (at most three candidates within five seconds). Rate-limited or timed-out
  probes defer admission. Absent usable hints, the class-cap fallback remains.
  The admitted estimate is used by reservation as well; a smaller-than-cap
  reservation forces bounded, hash-verified re-upload rather than mirror.
- Admission checks the keeper's `HEAD` size, otherwise the declaration, otherwise
  the class cap, and atomically reserves capacity against live charges plus
  other attempts. Absent blobs reserve up to the class cap or available pool
  capacity, whichever is smaller. If that reservation is below the class cap,
  the source must be fetched with a strict reserved-byte limit before upload;
  a declaration alone never authorizes an unbounded mirror. Exceeding that
  limit refuses for allowance, with the next byte as the minimum retry estimate.
  Reservations and their per-pool totals are persisted transactionally in the
  index, shared by all coordinators using that database. Before any ownership
  mutation the row is marked uncertain; cancellation and restart leave it intact.
  Successful descriptors raise its budget to at least the reported actual size,
  even if the following HEAD fails. Verified ownership converts the reservation
  to a charge atomically. Only an attempt that never started a mutation may
  discard its reservation on an ordinary return.
  Provider-side mirrors exceeding the class cap are still charged for their
  actual bytes until their compensating release succeeds; those oversize bytes
  and pool migrations can exceed an allowance.
- Refused retries use a persistent cyclic walk across both pools, examining at
  most `sweep_batch` rows per tick and advancing past entries that cannot fit.
  A blob is examined no more often than `refused_retry_min_secs` (default 3600).
  It is requeued if usage has dropped by its estimate or it now fits. Refusing
  again preserves the original key and therefore its order within a traversal.
- When the set of live reasons changes so that `pool_for` changes, the charge
  moves between pools in the same transaction. Migration never refuses and may
  push a pool over its allowance; new admissions into that pool are refused
  until usage drops. Already retained blobs are never released to make room.
- Usage is a cache rebuilt from `blobs` by a bounded sweep when
  `meta.usage_dirty` is set (set on any write failure between the two
  updates, which cannot happen inside one LMDB transaction but can in the
  memory backend's error paths; the rebuild path also serves work package 7).

## 6. The index

### 6.1 Backend choice

The tombstone, holding, and history stores keep relay-private metadata as
events in a `NostrLmdb`. That fits them: one payload, one metadata row, no
cross-row invariant. This index has invariants spanning five tables (section
6.7) that must hold after every write, so it uses LMDB directly through
`heed 0.20`, the binding `nostr-lmdb` already pins (one native build, no new
hash: `flake.nix` and `nix/module.nix` read `Cargo.lock` as a lock file).
Everything else follows the sibling stores' conventions: a directory under
`relay_data_path`, `open_lmdb(relay_data_path)` and `in_memory()`
constructors, a `Clone` handle over an `Arc`, idempotent deletes, malformed
rows skipped with a warning rather than failing the sweep, and one write path
serialised behind a single writer.

Directory: `<relay_data_path>/blossom-index`. Map size 64 GiB of address
space, 16 named databases, durable commits (default `heed` sync).

Opening the facade checks the keeper identity and initializes it together with
index version metadata in one write transaction. Concurrent first opens with
different identities cannot both succeed; matching identities may reopen the
same index without replacing its metadata.

### 6.2 Tables and key encodings

All keys are fixed-width big-endian byte strings so range scans mean the same
thing in LMDB and in the memory backend's `BTreeMap<Vec<u8>, Vec<u8>>`. Values
are `serde_json` objects `{"v": 1, "value": ...}`, so scalar meta values
encode too; versions are bumped on incompatible change and old versions
decoded by `codec.rs` until removed.

| Table | Key | Value | Purpose |
| --- | --- | --- | --- |
| `meta` | UTF-8 name | JSON | `version`, `keeper`, `plan_fingerprint`, `usage_dirty`, `reservation_totals`, `reservation_id`, cursors (section 6.8) |
| `blobs` | `sha256` (32) | `BlobRecord` | One row per blob ever referenced and not yet forgotten |
| `refs` | `sha256 ‖ event_id` (64) | `Reference` | Source of truth |
| `event_refs` | `event_id ‖ sha256` (64) | empty | Reverse index for event-keyed operations |
| `author_refs` | `pubkey ‖ event_id ‖ sha256` (96) | empty | Reverse index for vanish |
| `deadlines` | `deadline_secs u64 ‖ sha256 ‖ event_id` (72) | empty | Derived view; one row per live reference with a finite deadline |
| `work` | `due_secs u64 ‖ kind u8 ‖ sha256` (41) | `WorkItem { attempts, last_error, source_index, origin }` | Retain, release, verify queue; `origin` is `Live`, `Backfill`, or `Reconcile` |
| `refused` | `pool u8 ‖ refused_secs u64 ‖ sha256` (41) | `RefusedEntry { usage_at_refusal, estimate, examined_at }` | Refused-for-allowance retry order and pacing |
| `pools` | `pool u8` | `PoolUsage` | Cache of charged bytes and blob count |
| `reservations` | `sha256` (32) | `{ id, pool, budget, recover_after, uncertain }` | Capacity and recovery fencing for an unfinished retain; may outlive the blob/reference rows |
| `recon_seen` | `sha256` | `{ uploaded, size }` | Scratch set of keeper-server-listed hashes during one reconciliation |

```rust
pub enum Ownership { Unknown, NotOwned, Owned { since: Timestamp }, Releasing, Lost { at: Timestamp } }

pub struct BlobRecord {
    pub sha256: Sha256,
    pub size: Option<u64>,            // keeper-server-reported; authoritative for charging
    pub mime: Option<String>,
    pub first_seen: Timestamp,
    pub ownership: Ownership,
    pub charged: Option<(Pool, u64)>, // pool and bytes currently charged
    pub outcome: Outcome,             // authoritative; mirrored onto refs
    pub work: Option<(WorkKind, Timestamp)>, // the one queued item, for replacement
    pub last_verified_at: Option<Timestamp>,
    pub stray_since: Option<Timestamp>, // keeper server lists it, index has no reference
}
pub enum WorkKind { Retain = 1, Release = 2, Verify = 3 }
```

### 6.3 Reasons and the derived views

A reference is a **reason** at time `now` when
`state ∈ {Served, Provisional, History}` and `deadline(reference, plan) ∈ {None, > now}`.
Held references are never reasons. The reason set of a blob is computed by a
prefix scan of `refs` under its `sha256`; blobs with hundreds of references
are rare and the scan is bounded by `sweep_batch`.

`deadlines` holds exactly the live references with a finite deadline. When a
deadline passes, the sweep deletes the row, re-evaluates the blob, and leaves
the `Reference` row in place with its state unchanged: expiry is a property of
`(event_created_at, accepted_at, class, plan)`, not a stored state, so a later plan with a
longer duration makes the reference a reason again when the deadline view is
rebuilt.

`plan_fingerprint` in `meta` is the hash of the plan book's durations. On
open, a differing fingerprint sets `meta.deadline_rebuild = first key`, and
the sweep rebuilds `deadlines` from `refs` in bounded batches, re-enqueuing
retain for blobs that became wanted and release for those that stopped.

### 6.4 Ownership state

| Ownership | Meaning | Set by |
| --- | --- | --- |
| `Unknown` | Never checked | new blob row |
| `NotOwned` | Keeper server does not list the keeper | `head`/`claim` outcome, `release` success, reconcile |
| `Owned { since }` | Keeper ownership confirmed by a descriptor or `list` | retain success, reconcile |
| `Releasing` | `DELETE` sent, result uncertain | release attempt with uncertain error |
| `Lost { at }` | Index said owned, keeper server disagrees | reconcile, verify |

Except for strays, `charged` is `Some` while ownership is `Owned` or
`Releasing`. Failed or uncertain deletion keeps the charge until ownership
is confirmed absent.

### 6.5 Public operations and their transitions

Every operation is one atomic index transaction and returns `Vec<IndexEffect>`
so the facade can schedule promptly; the `work` table also persists the
effect, so a crash between the two loses nothing.

```rust
pub enum IndexEffect { Retain(Sha256), Release(Sha256), Nothing }
```

| Operation | Reference transition | Blob and pool effect |
| --- | --- | --- |
| `record(refs, state ∈ {Served, Provisional}, ctx)` | `∅ → state` with `accepted_at = ctx.accepted_at`; `Provisional → Served` keeps `accepted_at`; `Held → Served`, `History → Served` keep `accepted_at`, `class`, `plan`; `Served → Served` is a no-op (replay never resets `accepted_at`) | Upsert `blobs`; insert `event_refs`, `author_refs`; upsert `deadlines`; recompute reasons and pool; if wanted and not `Owned` → enqueue `Retain`, effect `Retain` |
| `hold(event_id, since)` | `Served\|Provisional\|History → Held`; `Held → Held` no-op; unknown event → no-op | Delete `deadlines` row; recompute; if no reasons and `Owned` → enqueue `Release` |
| `hold_author(pubkey, since)` | `hold` for every `author_refs` entry, in bounded batches with the `vanish_cursor` | as `hold` |
| `supersede(event_id, superseded_at, kept_in_history)` | `Served → History { superseded_at }` when kept; `Served → ∅` otherwise | Replace `deadlines` row with `superseded_at + history_retention`; recompute |
| `end(event_id, cause)` | any → `∅` (row, `event_refs`, `author_refs`, `deadlines` removed) | Recompute; `Release` if no reasons remain and `Owned`; if no references remain and ownership is `NotOwned`, delete the `blobs` row |
| `expire_deadlines(now, batch)` | none (rows stay) | Delete passed `deadlines` rows; recompute each blob; `Release` where no reasons remain |
| `set_ownership(sha, Ownership, size, pool_decision)` | none | Charge or uncharge `pools` in the same write; update `outcome` on blob and prefix-scanned `refs` |
| `set_outcome(sha, Outcome)` | none | Mirror onto `refs`; insert or delete `refused` row |
| `enqueue(sha, kind, due, item)` / `dequeue_due(now, batch)` / `requeue(...)` | none | `work` and `blobs.work` |

`EndCause` is `PurgatoryExpired | HoldingCleanup | ManualEject | HistoryDropped
| ReplacedWithoutHistory`, kept on the log line only.

### 6.6 Transactional pool updates

Charge and uncharge are performed by the same closure that writes the blob
row, inside the same `heed` write transaction. The memory backend holds one
`Mutex<Tables>` across the whole operation and applies the closure under it.
No public operation can observe a blob `Owned` without its charge, or a
charge without an `Owned` blob.

### 6.7 Invariants

Checked by `invariants::check(&dyn BlobIndex)` in tests after every scripted
operation, against both backends:

1. `refs ⇔ event_refs ⇔ author_refs`: the three key sets agree.
2. `deadlines` contains a row for every reference with
   `state ∈ {Served, History}` and a finite deadline under the current plan,
   and no other rows.
3. For every blob that is not a stray: `ownership ∈ {Owned, Releasing} ⇔
   charged.is_some()`. Strays are owned and uncharged.
4. `pools[p].bytes == Σ charged bytes of blobs charged to p` and
   `pools[p].blobs == count`.
5. For every wanted blob (at least one reason and outcome not
   `Refused(SizeCap)`) with ownership `NotOwned | Unknown | Lost | Releasing`
   and outcome not `Refused`: a `Retain` work item exists.
6. For every unwanted blob that is `Owned` and not a stray, or `Releasing`: a
   `Release` work item exists. An owned blob over its class cap is unwanted
   even while it has reasons, which is how the after-transfer release runs.
7. `blobs.work` names the one `work` row for that blob, and no `work` row lacks
   its blob.
8. `refused` rows name blobs whose outcome is `Refused(Allowance(_))`, and
   every such blob has one row.
9. `refs.outcome == blobs.outcome` for every reference of a blob.
10. No `blobs` row exists without references unless ownership is `Owned`,
    `Releasing`, or `stray_since.is_some()`.

### 6.8 Cursors

All in `meta`, each a JSON object with the last processed key and a
`started_at`; absent means idle. Key-based walks resume strictly after the
last complete key by appending a zero byte to the inclusive lower bound. This
also advances past an all-`ff` maximum key; an empty next batch completes or
wraps the walk. Prefix bounds remain separate from cursor advancement.

| Cursor | Walks | Used by |
| --- | --- | --- |
| `deadline_rebuild` | `refs` by key | plan change |
| `usage_rebuild` | `blobs` by key | `usage_dirty` |
| `reservation_walk` | `reservations` by key, wrapping | abandoned transfer recovery |
| `vanish` | `author_refs` under one pubkey | `hold_author` over many references |
| `verify` | `blobs` by key, wrapping | daily verification sample |
| `recon` | `{ phase: Listing{page} \| Diffing{sha} \| HeadOnly{sha}, started_at }` | reconciliation |
| `backfill` | `{ started_at, last: (created_at, event_id) }` | startup backfill |

### 6.9 In-memory variant

`MemoryIndex` keeps the same eleven tables as `BTreeMap<Vec<u8>, Vec<u8>>` behind
one `std::sync::Mutex`, encoding keys and values with `codec.rs`. It is used
with the memory relay backend and in tests. It is not persisted: the memory
relay backend loses its main database on restart, so persisted references
would point at nothing. This matches `Tombstones::in_memory()`.

### 6.10 Writer and checkpoint integration

`LmdbIndex` owns one writer thread fed by an `mpsc` channel of operations with
`oneshot` replies, after the pattern of ditto-blossom's writer and
`nostr-lmdb`'s ingester. The thread drains whatever is queued, up to 256
operations, into one write transaction and replies after the commit, so a
caller's `await` returns only once its change is durable, while bursts share
one fsync. Reads use their own read transactions on the calling task via
`spawn_blocking`.

Commits are durable, so the periodic checkpoint does not create durability.
The facade exposes `checkpoint()`, which drains the writer queue and returns
when it is empty. Work package 3 registers it with
`CheckpointTask::start(interval, ...)` beside the purgatory checkpoint and
calls it once more during shutdown after the hooks stop, so shutdown never
races an in-flight batch. Limiter windows and backoff timers are in memory and
rebuilt from `work` on start.

## 7. The public API

```rust
pub struct EventContext {
    pub author_role: AuthorRole,
    pub repositories: Vec<RepoCoordinate>,
    pub author_servers: Vec<Url>,       // BUD-03 list, may be empty
    pub accepted_at: Timestamp,         // relay-observed, not event.created_at
}

pub struct BlossomRetention { /* server, index, policy, limiter, config */ }

impl BlossomRetention {
    pub async fn open(cfg: BlossomConfig, server: Arc<dyn BlossomServer>, index: Arc<dyn BlobIndex>,
                      resolver: Arc<dyn PlanResolver>) -> anyhow::Result<Self>;
    pub async fn probe(&self) -> anyhow::Result<ProbeReport>;

    pub async fn event_served(&self, event: &Event, ctx: &EventContext) -> anyhow::Result<Vec<Sha256>>;
    pub async fn event_provisional(&self, event: &Event, ctx: &EventContext) -> anyhow::Result<Vec<Sha256>>;
    pub async fn event_held(&self, event_id: EventId, since: Timestamp) -> anyhow::Result<()>;
    pub async fn author_held(&self, author: PublicKey, since: Timestamp) -> anyhow::Result<()>;
    pub async fn event_restored(&self, event: &Event, ctx: &EventContext) -> anyhow::Result<Vec<Sha256>>;
    pub async fn event_superseded(&self, event_id: EventId, superseded_at: Timestamp, kept_in_history: bool) -> anyhow::Result<()>;
    pub async fn reference_ended(&self, event_id: EventId, cause: EndCause) -> anyhow::Result<()>;

    pub async fn tick(&self, now: Timestamp) -> anyhow::Result<TickReport>;
    pub async fn checkpoint(&self) -> anyhow::Result<()>;

    pub async fn backfill_cursor(&self) -> anyhow::Result<Option<BackfillCursor>>;
    pub async fn backfill_begin(&self, now: Timestamp) -> anyhow::Result<()>;
    pub async fn backfill_apply(&self, page: Vec<BackfillItem>, next: Option<BackfillCursor>) -> anyhow::Result<usize>;

    pub fn extractor(&self) -> &Extractor;   // for tests and operator tooling
}
```

Guarantees:

| Call | Guarantees on return |
| --- | --- |
| `event_served` | Every reference extracted from `event` is recorded `Served` and durable. Replays are no-ops. Blobs that became wanted have a `Retain` item due now; the first attempt is also spawned immediately subject to the limiter. Returns the hashes referenced. Events with no references touch nothing and return empty. |
| `event_provisional` | Same with state `Provisional`. A later `event_served` for the same event promotes without resetting `accepted_at`. |
| `event_held` | Every reference of the event is `Held`. Blobs left without reasons have a `Release` item due now. Unknown events are no-ops. |
| `author_held` | As `event_held` for every reference authored by `author`, processed in bounded batches; returns after all batches. |
| `event_restored` | As `event_served`; class and `accepted_at` come from the existing rows. Blobs re-enter the retain path: claimed if present, mirrored from recorded sources, else `Outcome::Refused(NoSource)`. Logged and counted as a restoration. |
| `event_superseded` | Old references are `History` with a deadline, or removed when `kept_in_history = false`. The new version's references are recorded by the integration's separate `event_served` call. |
| `reference_ended` | The event's references are gone from every table; blobs without reasons have a `Release` item. Idempotent. |
| `tick` | Runs each sweep phase once, bounded by `sweep_batch` and the limiters, and returns counts. Safe to call concurrently with the hooks; a second `tick` while one runs returns `TickReport::busy()` immediately. |
| `checkpoint` | The writer queue is empty. |
| `backfill_*` | Section 9.3. |

Call order: the integration calls the hook after its own store transition
succeeds (after the holding archive, after the purgatory insert, after the
main-DB save). A hook failure is logged and does not fail the relay
operation; backfill and reconciliation are the repair paths.

Events that arrive through GRASP-02 proactive sync take the same
accepted-event path as client writes, so they reach `event_served` live. The
module does not distinguish sync-delivered events from client writes. Backfill
exists only for events stored before the feature was enabled or while its
hooks were failing. Startup order in work package 3: open the index, run the
probe, start the `tick` timer, then begin or resume backfill alongside the
sync subsystem's own startup. Live hooks are never held back behind backfill.

Hooks for one event must be called in the order the relay's stores changed.
A deletion processed concurrently with a sync insert could otherwise call
`event_held` before `event_served`, and since `event_held` on an unknown
event is a no-op, the blob would be retained for a deleted event until
reconciliation. The relay adapter serializes context reads and index changes,
re-reads authoritative stores for each notification, and repairs missed changes
with its census. It does not hold the deletion service's repository locks across
separate databases; notifications can therefore lag the store change. Read
errors preserve existing reasons and retry rather than implying deletion.

## 8. Retain, release, and verify state machines

### 8.1 Retain

Input: a `Retain` work item for `sha`. Precondition re-checked on entry: the
blob still has reasons; otherwise the item is dropped.

```
Start
 ├─ limiter.keeper.acquire()                      → defer if saturated
 ├─ head(sha)
 │    ├─ Err retryable → Backoff
 │    ├─ Ok(Some(head)) → size = head.size → Admission
 │    └─ Ok(None)        → size = declared size or class cap → Admission
 ├─ Admission: class cap check, then reserve pool capacity(size)
 │    ├─ size > cap       → Refused(SizeCap), stop
 │    └─ Refuse(pool)     → Refused(Allowance(pool)), refused row, stop
 ├─ Present on keeper server
 │    ├─ caps.hash_short_circuit → claim(sha)
 │    │     ├─ Claimed(d)  → verify_head → Owned, charge d.size, Retained
 │    │     ├─ NotPresent  → treat as absent (race)
 │    │     └─ Unsupported → ClaimFallback
 │    └─ ClaimFallback:
 │          ├─ caps.mirror → mirror(sha, <keeper-server>/<sha>)      self-mirror
 │          │     ├─ Ok(d)          → verify_head → Owned
 │          │     ├─ Err retryable  → Backoff
 │          │     └─ Err permanent  → next line
 │          └─ server.fetch(sha, cap) → upload(body) → Owned
 ├─ Absent on keeper server: candidate sources = reference sources (policy-authorized, in order)
 │                    then fallback_servers/<sha>, deduplicated, skipping TargetRefused
 │    ├─ no candidates   → Refused(NoSource), stop
 │    ├─ caps.mirror     → mirror(sha, source[i])
 │    │     ├─ Ok(d)             → verify_head → Owned, charge, Retained
 │    │     ├─ Err permanent     → next source
 │    │     └─ Err retryable     → Backoff with source_index = i
 │    └─ !caps.mirror    → fetch_source(source[i], cap) → upload(body) → Owned
 │          same error handling per source
 └─ All sources exhausted with permanent errors → Refused(Permanent(last)), parked
```

`verify_head`: a `head` after any successful claim, mirror, or upload; 404
or size mismatch is an uncertain failure that goes to Backoff. On success the
index transition `set_ownership(Owned, size, pool)` charges the pool; if the
keeper server size now exceeds the class cap, the blob is released immediately and
marked `Refused(SizeCap)`.

Uncertain errors (`uncertain = true`) on `mirror` or `upload` run `head`
before backing off: a 200 means the keeper server stored it and the attempt
continues to the claim step.

### 8.1.1 Uncertain transfer recovery

A reservation's 30-minute lease is a recovery deadline, not an expiration of its
accounting. Each work attempt has a single 25-minute monotonic deadline covering
all requests, legacy-auth retries, source fallbacks, and final verification.
Expiry cancels the attempt and schedules backoff without freeing its reservation;
uncertain capacity remains protected until recovery confirms ownership or release.
The five-minute margin keeps recovery from racing an active client attempt.

Active attempts renew the lease before each ownership mutation, using monotonic
elapsed time so multi-source attempts do not retain their initial
deadline throughout. Every tick walks at most `sweep_batch` reservation rows, including
ones with no remaining references or work item. Candidates acquire a keeper
permit and a new durable generation token before recovery; other coordinators
and delayed old workers cannot complete or mutate that reservation with an old
token. The recovery requests run concurrently under the keeper limiter rather
than waiting through a serial batch with aging leases.

For a blob with live reasons that is not refused for its size cap, recovery
retries retention using the existing reservation and its new generation token.
It runs the normal HEAD, claim or fallback, and verification path under the same
25-minute attempt deadline. It does not DELETE a wanted blob: an uncertain
operation may already have succeeded, and the keeper may hold the only copy.
Capacity stays reserved through failed or cancelled retries; confirmed ownership
converts the reservation directly to a charge. Public HEAD alone does not prove
keeper ownership.

For an unwanted blob, recovery can discard a reservation safely if no ownership
mutation started. Otherwise it performs a compensating keeper DELETE, even if
public HEAD is absent. A failed or cancelled DELETE keeps the reservation and
retries after its new lease. Confirmed release removes both any old charge and
the reservation transactionally, and settles remaining references.

Reservation totals count only budget not already covered by a charge in the
same pool. Every charge change updates that overlap in the same transaction,
so releasing or migrating a charge cannot expose reserved capacity to another
admission. Rebuilding usage counts ownership charges only and leaves reservation
accounting intact. LMDB creates the new table on open; it needs no migration of
old blob rows.

As with ordinary release recovery, cleanup relies on the keeper's DELETE
semantics. Index tokens fence local workers, not remote requests already sent;
the Blossom API has no remote operation-generation fence. The overall attempt
budget is shorter than the recovery lease, but providers must not apply an
abandoned mutation after confirming its cleanup.

### 8.2 Release

```
Start (Release item for sha)
 ├─ blob has reasons again → drop item (a hook won the race)
 ├─ ownership NotOwned → uncharge if charged, done
 ├─ set ownership Releasing
 ├─ release(sha)
 │    ├─ Released | NotOwned → NotOwned, uncharge, Outcome::Pending, log
 │    ├─ Err retryable       → Backoff (ownership stays Releasing)
 │    └─ Err permanent       → NotOwned if NotFound, else log error and park
 └─ if no references remain → delete the blobs row
```

The keeper never deletes other owners. `Unauthorized` on release is an
operator-level fault: logged at error level once per hour. A release is
never dropped: permanent errors, and retryable errors past the last backoff
step, re-queue it a day later.

### 8.3 Verify

A `Verify` item does `head(sha)`: 200 with matching size → `last_verified_at =
now`; 404 → `Lost`, and if the blob has reasons enqueue `Retain`; retryable
error → backoff; other → log. Reconciliation (section 9) also enqueues
`Verify` for blobs it could not settle. `head` does not reveal keeper
ownership, only presence, which is why the list-diff is preferred where
available.

### 8.4 Backoff

Attempt `n` (1-based) of the same work item after a retryable error:

| n | delay |
| --- | --- |
| 1–4 | `min(20 s × 2^(n−1), 120 s)`, the purgatory sync schedule |
| 5 | 10 min |
| 6 | 1 h |
| 7 | 6 h |
| 8 | 24 h |
| > 8 | parked: outcome `Refused(Parked)`, no item; the daily verify sample and reconciliation re-enqueue parked blobs that still have reasons |

A hook that adds a reason to a parked blob re-enqueues it at attempt 1. A
successful attempt resets the count.

### 8.5 Rate limits

`limiter::HostLimiter` keeps, per host, a `Semaphore(concurrency)` and a
sliding one-minute window counter, in a `DashMap` keyed by lowercased host.
The keeper server is one entry with its own limits; source hosts share the source
limits. Acquisition is non-blocking: a saturated host defers the item by
re-queuing it at `now + time until the window frees`, so one slow host does
not stall the queue. Defaults: keeper server 4 concurrent and 120 per minute; source
hosts 2 concurrent and 30 per minute, in the spirit of the purgatory fetch
throttle (5 and 30).

**Adaptive keeper server concurrency.** The keeper server entry's concurrency is a floor and
a ceiling, not a constant. It starts at `server_concurrency`, grows by
`max(1, current / 5)` after each healthy one-minute window up to
`server_concurrency_max` (default 16), and halves, not below 1, on any 429,
503, or timeout from the keeper server or on a cgroup pressure signal, reusing the
`ResourceSnapshot` probe from the purgatory throttle. Source hosts are not
adaptive: a 429 from a source host parks that host for the window remainder.

The shared resource probe discounts clean inactive file cache when comparing
memory occupancy with 90% of `memory.high`. A warm cache alone must not keep
keeper concurrency reduced indefinitely after a scan. Dirty/writeback pages
remain counted. New memory-high events signal pressure when memory PSI's `some`
count increases by at least 1% of the monotonic observation interval. This is a
conservative background-work policy threshold: brief cache reclaim can generate
hundreds of high events while stalling tasks for less than 0.1% of the interval.
The cumulative counter avoids losing brief stalls in rounded averages. Missing
or reset PSI counters, missing timestamps, or a nonpositive interval fall back
to treating every new high event as pressure. CPU throttling still signals
pressure; unavailable cache counters retain the conservative occupancy check.
These distinctions use the kernel's
[`memory.stat` counters](https://docs.kernel.org/admin-guide/cgroup-v2.html) and
[pressure stall information](https://docs.kernel.org/accounting/psi.html).
Set `server_concurrency_max = server_concurrency` to disable adaptation.

**Total source concurrency.** Per-host limits do not bound an attacker with
many hostnames, so all source fetches, whether by `fetch_source` or by the
keeper server on our behalf through `mirror`, also pass one global
`Semaphore(source_concurrency_total)` (default 8). A fetch that the relay
streams itself is additionally cut off with `Retryable(Timeout)` when fewer
than `source_min_kib_per_minute` KiB (default 64) arrive in any one-minute
window, so a dripping source cannot hold a slot for the 30 minute total
timeout. Two such cut-offs from one host within an hour park that host for
the rest of the hour.

Completing a minute with enough bytes starts a fresh rate window, even if
the next chunk has not arrived yet. The window timer is not a transfer
deadline: a healthy large download can span many windows. Bytes from an
earlier window cannot excuse a later window with insufficient progress.

**Work queue priority.** `work` items carry an `origin: Live | Backfill |
Reconcile` byte in their value. `dequeue_due` serves `Live` items first and
admits `Backfill` and `Reconcile` items only from their own budgets (section
9.3), so a backfill of a large relay never delays a newly accepted event's
retain.

### 8.6 Daily re-verification sample

Once per `verify_interval` (default 24 h), `tick` walks `blobs` from the
`verify` cursor, enqueues `Verify` for up to `verify_sample` (default 200)
`Owned` blobs, advances the cursor, and wraps at the end. Parked blobs with
reasons are re-enqueued as `Retain` by the same walk.

### 8.7 Oversize sources and cautious mode

A mirror asks the keeper server to download before anyone has seen the
bytes. The sizes available beforehand are the event's declared size, which
the author controls, and the source's `Content-Length`, which the source
controls, so neither is a control; the keeper server's own maximum upload
size bounds a single mirror, and the class cap is enforced afterwards by
releasing the blob (`server_size_over_cap_releases_after_transfer`). Checking
the source with a `HEAD` on every mirror would cost one request per retain
under the source limiter for no gain against a lying server, so it is not
the default.

Instead the module watches for the symptom and changes mode:

| Mode | Entered when | Behaviour |
| --- | --- | --- |
| Normal (default) | start, or 24 h after the last oversize outcome | reserve capacity, then `mirror`; bounded re-upload if less than the class cap fits |
| Cautious | three `Refused(SizeCap)` outcomes after transfer within one hour | Before any `mirror`, `HEAD` the source. `Content-Length` within the cap → `mirror`. Over the cap → `Refused(SizeCap)` without transfer. Missing → use the re-upload path, which enforces the cap while streaming. |
| Liar host (per host, permanent until restart) | a source host whose `HEAD` or `Content-Length` claimed a size within the cap and whose body then exceeded it, in either mode | Every source on that host uses the re-upload path, where the relay sees the bytes and stops at the cap; the host can no longer make the keeper server download anything. |

Thresholds are constants, not configuration: three outcomes, one hour, 24 h
back to normal. In both the cautious and liar paths the attacker must serve
the bytes the relay reads, so the cost falls on them as much as on the relay,
and the global source concurrency and minimum throughput rule bound the
relay's side. Mode changes are logged once and exposed as
`ngit_blossom_source_mode` (gauge, `mode` ∈ normal, cautious) and
`ngit_blossom_liar_hosts` (gauge, no labels).

## 9. Reconciliation

### 9.1 List-diff (keeper server offers `list`)

Phases are resumable through the `recon` cursor; each `tick` advances at most
`sweep_batch` list entries or blob rows.

1. **Listing.** Page `list` newest-first. Each descriptor's hash goes into
   `recon_seen` with its `uploaded`. Stop on an empty or short page. Any
   retryable error pauses the phase until the next tick; a permanent error
   abandons the run, clears `recon_seen`, and logs. Invalid descriptors reject
   the page rather than being filtered out; repeated entries also abandon the
   run. Neither case provides a complete listing, so existing ownership and
   quota charges remain unchanged instead of entering the diff phase.
2. **Diffing.** Walk `blobs` in key order.
   - Blob `Owned` and absent from `recon_seen` → `Lost`; if it has reasons,
     enqueue `Retain`; else `NotOwned` and uncharge. Finding `lost`.
   - Blob present in both → `last_verified_at = now`, fill `size` if missing.
     Finding `verified`.
   - Remove each visited hash from `recon_seen`.
3. **Strays.** What remains in `recon_seen` is owned by the keeper but unknown
   to the index. Each gets a `blobs` row with `ownership = Owned`,
   `stray_since = uploaded.max(run started_at − stray_grace)`, no charge, and
   finding `stray`. On a later run, a stray older than `stray_grace` (default
   7 days) with still no references is released (finding `released_stray`)
   when `release_strays` is on. The grace covers hooks that were lost to a
   crash and will be repaired by backfill. Stray release is only safe because
   the keeper key is dedicated to this relay and owns nothing else; two relays
   sharing one key, or a keeper that is also someone's general account, would
   see each other's blobs as strays. Operators who cannot guarantee that turn
   `release_strays` off and strays are only counted.
4. Clear `recon_seen`, set `last_completed_at`.

### 9.2 HEAD-only degraded mode (no `list`)

Walk `blobs` where `ownership = Owned` from the `recon` cursor, `head` each
under the keeper server limiter: 404 → as `lost` above; 200 → `verified`. Strays
cannot be detected; the log says so once per run. This mode and the daily
verify sample are the same walk with different budgets, so when `list` is
absent the sample budget is raised to `sweep_batch` per tick until the walk
completes.

### 9.3 Resumable backfill over stored events

The module cannot read the relay database, so backfill is a cursor the
integration drives:

1. `backfill_begin(now)` stores `{ started_at: now, last: None }` unless a
   cursor exists.
2. The integration pages the main database ordered by `(created_at, id)`
   descending from `last`, newest first, so that with refuse-never-evict the
   most recent material claims the pools before old material does. It builds
   `EventContext` for each event and calls
   `backfill_apply(page, next)`. The module records references with
   `accepted_at = started_at` (the generous choice, as the tombstone migration
   does with its migration timestamp; see open question 1), state `Served`,
   and advances `last` in the same transaction. Events already indexed are
   replays and no-ops.
3. `next = None` clears the cursor. Restart resumes from `last`.
4. Events in holding, purgatory, and history are fed the same way: each
   `BackfillItem { event, ctx, state }` names the store it came from
   (`Served`, `Provisional`, `Held { since }`, `History { superseded_at }`).

Backfill admits blobs through the normal retain path, so pools bound it.

**Drip feed.** Backfill is paced in three places so an existing relay is not
flooded with outbound work when the feature is first enabled:

| Stage | Budget | Default |
| --- | --- | --- |
| Paging stored events | `backfill_events_per_tick` events passed to `backfill_apply` per tick; the integration pages exactly that many | 500 |
| Retain items with `origin = Backfill` | at most `backfill_retains_per_minute` dequeued per minute, after every due `Live` item | 20 |
| Bytes mirrored or re-uploaded for backfill | `backfill_bytes_per_hour`; when the hour's budget is spent, backfill items are deferred to the next hour | 2 GiB |

All three are configuration (section 11) and `0` means unlimited. Backfill
items share the keeper server and source limiters with live work and are the first
to be deferred when the adaptive keeper server concurrency shrinks. A long backfill
is expected and harmless: the cursor persists, and nothing is released while
it runs.

## 10. Metrics

All names start with `ngit_blossom_`. Registered in `metrics.rs` on the shared
`REGISTRY` with the `lazy_static` pattern of `src/metrics/mod.rs`.

| Name | Type | Labels |
| --- | --- | --- |
| `ngit_blossom_retained_blobs` | gauge | `class` |
| `ngit_blossom_retained_bytes` | gauge | `class` |
| `ngit_blossom_pool_bytes` | gauge | `pool` |
| `ngit_blossom_pool_allowance_bytes` | gauge | `pool` |
| `ngit_blossom_references` | gauge | `state` |
| `ngit_blossom_retain_total` | counter | `result` ∈ claimed, mirrored, reuploaded, refused_allowance, refused_size, no_source, failed_permanent, parked |
| `ngit_blossom_retain_pending` | gauge | none |
| `ngit_blossom_release_total` | counter | `result` ∈ released, not_owned, failed |
| `ngit_blossom_restore_total` | counter | `result` ∈ claimed, mirrored, lost |
| `ngit_blossom_server_requests_total` | counter | `operation` ∈ head, claim, mirror, upload, delete, list, fetch, probe; `result` ∈ ok, retryable, permanent |
| `ngit_blossom_server_request_seconds` | histogram | `operation` |
| `ngit_blossom_source_fetch_total` | counter | `result` ∈ ok, refused_policy, too_large, hash_mismatch, failed |
| `ngit_blossom_reconcile_total` | counter | `finding` ∈ lost, verified, stray, released_stray |
| `ngit_blossom_reconcile_runs_total` | counter | `mode` ∈ list, head_only; `result` ∈ completed, abandoned |
| `ngit_blossom_backfill_events_total` | counter | none |
| `ngit_blossom_sweep_seconds` | histogram | `phase` |
| `ngit_blossom_probe_mismatch` | gauge | `capability` |
| `ngit_blossom_source_mode` | gauge | `mode` ∈ normal, cautious |
| `ngit_blossom_liar_hosts` | gauge | none |

Cardinality rule: a label value must come from a closed enum in this module
or from the class table ids. Never a hash, pubkey, repository coordinate,
host, URL, or error message. Per-repository and per-author usage is not a
metric; work package 7 exposes it through an operator command.

## 11. Configuration the module needs

`BlossomConfig` is a plain struct in `src/blossom/mod.rs`. Work package 4
maps these names into `src/config.rs`, the NixOS module, `.env.example`, and
the reference documentation.

| Field | Env var | Type | Default |
| --- | --- | --- | --- |
| `enabled` | `NGIT_BLOSSOM_ENABLED` | bool | `false` |
| `server_url` | `NGIT_BLOSSOM_SERVER_URL` | URL | none; required when enabled |
| `keeper_nsec` | `NGIT_BLOSSOM_KEEPER_NSEC`, systemd credential `blossom_keeper_nsec`, else the file `blossom-keeper.nsec` beside the relay owner key file | nsec | generated on first start and written to that file; never the relay owner key |
| `release_strays` | `NGIT_BLOSSOM_RELEASE_STRAYS` | bool | `true`; set `false` when the keeper key cannot be guaranteed to own nothing else |
| `auth_server` | `NGIT_BLOSSOM_AUTH_SERVER` | hostname | keeper server URL host |
| `server_hash_short_circuit` | `NGIT_BLOSSOM_SERVER_HASH_SHORT_CIRCUIT` | bool | `false` |
| `server_mirror` | `NGIT_BLOSSOM_SERVER_MIRROR` | bool | `true` |
| `server_list` | `NGIT_BLOSSOM_SERVER_LIST` | bool | `false` |
| `policy_file` | `NGIT_BLOSSOM_POLICY_FILE` | path | none; built-in tables |
| `total_member_bytes` | `NGIT_BLOSSOM_TOTAL_MEMBER_BYTES` | u64, 0 = unlimited | 53687091200 (50 GiB) |
| `total_non_member_bytes` | `NGIT_BLOSSOM_TOTAL_NON_MEMBER_BYTES` | u64, 0 = unlimited | 10737418240 (10 GiB) |
| `history_retention_secs` | `NGIT_BLOSSOM_HISTORY_RETENTION_SECS` | u64 | 86400 |
| `server_concurrency` | `NGIT_BLOSSOM_SERVER_CONCURRENCY` | usize | 4 |
| `server_per_minute` | `NGIT_BLOSSOM_SERVER_PER_MINUTE` | u32 | 120 |
| `source_host_concurrency` | `NGIT_BLOSSOM_SOURCE_HOST_CONCURRENCY` | usize | 2 |
| `source_host_per_minute` | `NGIT_BLOSSOM_SOURCE_HOST_PER_MINUTE` | u32 | 30 |
| `source_concurrency_total` | `NGIT_BLOSSOM_SOURCE_CONCURRENCY_TOTAL` | usize | 8 |
| `source_min_kib_per_minute` | `NGIT_BLOSSOM_SOURCE_MIN_KIB_PER_MINUTE` | u64, 0 = disabled | 64 |
| `tick_interval_secs` | `NGIT_BLOSSOM_TICK_INTERVAL_SECS` | u64 | 30 |
| `sweep_batch` | `NGIT_BLOSSOM_SWEEP_BATCH` | usize | 256 |
| `reconcile_interval_secs` | `NGIT_BLOSSOM_RECONCILE_INTERVAL_SECS` | u64 | 86400 |
| `verify_interval_secs` | `NGIT_BLOSSOM_VERIFY_INTERVAL_SECS` | u64 | 86400 |
| `verify_sample` | `NGIT_BLOSSOM_VERIFY_SAMPLE` | usize | 200 |
| `stray_grace_secs` | `NGIT_BLOSSOM_STRAY_GRACE_SECS` | u64 | 604800 |
| `auth_lifetime_secs` | `NGIT_BLOSSOM_AUTH_LIFETIME_SECS` | u64 | 300 |
| `retain_max_attempts` | `NGIT_BLOSSOM_RETAIN_MAX_ATTEMPTS` | u32 | 8 |
| `server_probe` | `NGIT_BLOSSOM_SERVER_PROBE` | `auto` / `always` / `never` | `auto` |
| `server_external` | `NGIT_BLOSSOM_SERVER_EXTERNAL` | bool | `false` |
| `server_concurrency_max` | `NGIT_BLOSSOM_SERVER_CONCURRENCY_MAX` | usize | 16 |
| `refused_retry_min_secs` | `NGIT_BLOSSOM_REFUSED_RETRY_MIN_SECS` | u64 | 3600 |
| `backfill_events_per_tick` | `NGIT_BLOSSOM_BACKFILL_EVENTS_PER_TICK` | usize, 0 = unlimited | 500 |
| `backfill_retains_per_minute` | `NGIT_BLOSSOM_BACKFILL_RETAINS_PER_MINUTE` | u32, 0 = unlimited | 20 |
| `backfill_bytes_per_hour` | `NGIT_BLOSSOM_BACKFILL_BYTES_PER_HOUR` | u64, 0 = unlimited | 2147483648 (2 GiB) |

Server presets for the documentation: ditto-blossom `true/true/false` (list
is off by default in its config; `true` when the operator enables it);
hzrd149 `false/true/false`; nak `false/false/false`; external provider: the
provider's documented capabilities, `server_external = true`, and therefore
no probe. The outbound policy's
`allow_non_global` is shared with `NGIT_SYNC_ALLOW_NON_GLOBAL_TARGETS`.

Validation for work package 4: `enabled = true` together with GRASP-08
private service authentication is a startup error, because Blossom `GET` is
unauthenticated on every server and a private relay's attachments would
leak. `enabled = true` without `server_url` is also a startup error.

Policy file schema (`policy_file`): `[[reference_rule]]` (section 4.1),
`[[class]]` (section 5.1), and `[plan.default]` with
`history_retention_secs` and `[plan.default.classes.<id>]` entries holding
`retention_secs` (absent = indefinite) and `max_blob_bytes`. Parsing errors
fail startup. A file that omits a section keeps that section's built-in
default.

## 12. Test plan

All tests use `#[tokio::test(start_paused = true)]` where time matters and
advance the clock with `tokio::time::advance`; waits are
`tokio::time::timeout(deadline, condition)` over `Notify` or a fake-server
state poll, never a fixed sleep. Lifecycle tests run against `FakeBlossomServer` and
`MemoryIndex`; the index suite runs against both backends through one
`fn suite(open: impl Fn() -> Arc<dyn BlobIndex>)`.

### 12.1 Lifecycle table, one test per row

| Row | Test | Asserts |
| --- | --- | --- |
| Unreferenced upload | `unreferenced_upload_is_swept_by_server_only` | After `sweep_unkept` past grace the blob is gone; the index has no row; no keeper server call was made. |
| Referenced blob already on keeper server | `served_reference_claims_in_place` | Owners `{user, keeper}`; the call log has `claim` and no `upload`/`mirror`; pool charged once with the keeper server size. |
| Referenced blob elsewhere | `served_reference_mirrors_from_source` | `mirror` called with the first policy-passing source; owners `{keeper}`. |
| User deletes while referenced | `user_delete_keeps_keeper_copy` | After `user_delete` the blob persists with owners `{keeper}`; reconciliation reports `verified`. |
| Event to holding | `held_reference_releases_last_reason` | After `event_held` a `Release` runs; owners lose the keeper; bytes gone when the keeper was last; the `Held` row remains. |
| Restoration | `restored_reference_claims_or_mirrors` and `restored_reference_lost_when_no_source` | Present on keeper server → claimed; absent → mirrored from recorded sources; no source → `Refused(NoSource)` and `restore_total{lost}`; `accepted_at` unchanged. |
| Last reason ends | four tests: `class_expiry_releases`, `history_deadline_releases`, `purgatory_expiry_releases`, `holding_cleanup_removes_row` | Each path leaves the blob `NotOwned`, uncharged, and the fake shows the keeper gone. |
| Two keepers | `two_keepers_share_one_blob` | Two facades on `with_shared_state`; releasing one leaves the blob owned by the other. |

### 12.2 Fallbacks, one test per missing capability

| Gap | Test | Asserts |
| --- | --- | --- |
| No hash short-circuit | `claim_fallback_self_mirrors_first` and `claim_fallback_reuploads_when_self_mirror_fails` | First test: `mirror` called with `<keeper-server>/<sha>`, no `fetch` or `upload`, owner added. Second test: a permanent mirror fault leads to `fetch` then `upload` on the keeper server; no source host contacted; charge equals keeper server size. |
| Probe skipped | `probe_skipped_for_external_server` | With `server_external = true` and `server_probe = auto`, no probe call reaches the fake; the report is all `Unverifiable`. |
| Backfill pacing | `backfill_items_yield_to_live_work` | With a queue of backfill retains, a live `event_served` retain is dequeued first and backfill dequeues stay within `backfill_retains_per_minute`. |
| No mirror | `mirror_fallback_fetches_and_uploads` | `fetch_source` then `upload`; `SourceTooLarge` when the body exceeds the cap; `HashMismatch` when bytes differ. |
| No list | `reconcile_head_only_detects_lost` | A blob removed from the fake behind the index's back is `Lost` and re-retained; strays are not detected and the run logs it. |
| None of the three | `provider_without_any_optional_capability` | Full lifecycle row 2 and 3 still complete via fallbacks. |

### 12.3 State machines

- `replay_never_resets_accepted_at`, `provisional_promotion_keeps_accepted_at`,
  `held_then_served_resumes_original_class`.
- `superseded_kept_in_history_gets_history_deadline`,
  `superseded_without_history_ends_reference`.
- `refused_for_allowance_retries_when_usage_drops`: fill the non-member pool,
  refuse, release another blob, assert the refused blob is retained on the
  next tick.
- `member_reference_migrates_charge_to_member_pool` and the reverse.
- `size_cap_refuses_before_transfer` and `server_size_over_cap_releases_after_transfer`.
- `backoff_schedule_and_parking`: inject retryable faults, assert due times
  follow section 8.4 and the ninth failure parks.
- `uncertain_mirror_error_checks_head_before_backoff`.
- `three_oversize_outcomes_enter_cautious_mode`: the fourth mirror is preceded
  by a source `HEAD`; a missing `Content-Length` routes to the re-upload path;
  normal mode returns after 24 h without oversize outcomes.
- `lying_host_is_routed_to_reupload_permanently`: a host whose `HEAD` claimed
  a size within the cap and whose body exceeded it never gets another
  `mirror`.
- `total_source_concurrency_bounds_many_hosts`: nine hosts, eight slots, the
  ninth fetch is deferred, not started.
- `dripping_source_is_cut_off`: a fake source delivering under the minimum
  throughput is aborted within two minutes of simulated time and the host is
  parked after the second cut-off.
- `role_affects_pool_not_class`: the same image from an `Other`, a `Member`,
  and a `Maintainer` author classifies as `image` every time; the first is
  charged to the non-member pool and the other two to the member pool. A
  `Member` author's file metadata does not classify as `release-artifact`.
- `limiter_defers_saturated_host_without_blocking_queue`.
- `release_races_with_new_reason_drops_item`.

### 12.4 Index invariants

- The scripted-operation suite: a fixed sequence of 40 operations covering
  every transition in section 6.5, with `invariants::check` after each, on
  both backends.
- `lmdb_restart_preserves_rows_cursors_and_pools`.
- `plan_change_rebuilds_deadlines_in_batches` and re-enqueues retain for
  lengthened and release for shortened references.
- `usage_rebuild_matches_charges`.
- `malformed_value_is_skipped_with_warning`.
- Codec: key order equals numeric order for deadlines and work due times.

### 12.5 Reconciliation drift

- `list_diff_repairs_lost_ownership`, `list_diff_records_and_later_releases_stray`,
  `stray_with_new_reason_is_kept`, `reconcile_resumes_after_restart_mid_listing`,
  `backfill_resumes_from_cursor_and_ignores_replays`.

### 12.6 Request shape against `nak serve --blossom`

Guarded by `which nak`; skipped with a log line otherwise. Assert the
`Authorization` header decodes to kind 24242 with the right `t`, one `x`,
`server`, and a future `expiration`; the body-less claim sends
`Content-Length: 0` and `X-SHA-256`; `release` sends `DELETE /<sha>`; the
URL-safe-then-standard fallback occurs only on 400/401/404. Ownership is not
asserted against nak.

### 12.7 Extraction and policy

- Rule table: each default row, imeta pairing, generic URL scan with
  extensions and trailing punctuation, `blossom:` URIs, case normalisation,
  deduplication of sources, unhosted coordinates produce no scope.
- Class table: first match, catch-all required, mime globs, role gating,
  size bands with unknown size.
- Policy file round-trip and partial files.

## 13. Implementation sequencing

Each commit builds, passes `nix develop -c cargo test blossom::` and
`nix develop -c cargo clippy --all-targets -- -D warnings`, and is reviewable
alone. Message bodies state motivation, approach, assumptions, excluded scope,
and validation, and end with the `Assisted-by:` trailer.

| # | Commit | Contains | Validated by |
| --- | --- | --- | --- |
| 1 | `blossom: add module skeleton, core types, and reference extraction` | `lib.rs` declaration, `types.rs`, `extract/` with rule table, TOML parsing, built-in defaults | 12.7 extraction tests |
| 2 | `blossom: add class table, plans, resolver, and pools` | `policy/` | 12.7 policy tests, pool unit tests |
| 3 | `blossom: define the BlossomServer trait, errors, and BUD-11 tokens` | `server/mod.rs`, `auth.rs`, `descriptor.rs` | Token and descriptor unit tests |
| 4 | `blossom: add the fake Blossom server` | `server/fake.rs` | Ownership-rule tests of the fake itself |
| 5 | `blossom: add the index trait, codec, and memory backend` | `index/{mod,codec,memory,invariants}.rs` | 12.4 suite on memory |
| 6 | `blossom: add the LMDB index backend` | `index/lmdb.rs`, `heed` dependency | 12.4 suite on LMDB, restart test |
| 7 | `blossom: add limiter and the retain, release, and verify state machines` | `limiter.rs`, `retain.rs`, `outbound::EventBlob` | 12.3 |
| 8 | `blossom: add the retention facade and bounded sweep` | `mod.rs` facade, `sweep.rs` | 12.1, remaining 12.3 |
| 9 | `blossom: add reconciliation and the backfill cursor` | `reconcile.rs` | 12.5, 12.2 no-list |
| 10 | `blossom: add the owned HTTP Blossom server client and probe` | `server/http.rs`, `probe.rs` | 12.6 when nak is present; unit tests with a local hyper stub for status mapping |
| 11 | `blossom: register metrics` | `metrics.rs`, recording calls | Registry snapshot test |

Commit 6 adds `heed = "0.20"` to `Cargo.toml`; the lock already resolves it,
so no Nix hash changes. Commit 7's `EventBlob` variant comes with a test in
`outbound.rs`. Work package 2 owns real Blossom server fixtures; work package 3 owns
hooks, scheduling, checkpoint registration, and `TestRelay` integration.

## 14. Open questions

1. **Backfill age (resolved).** Keep first-seen accounting at the backfill
   start, but use signed event creation time for CI retention. Old CI data
   must not gain a fresh lifetime merely because sync is enabled. Indefinite
   classes retain their existing lifecycle policy. See section 5.2.
2. **`NO_META_SYNC` on the index environment.** It would save one fsync per
   commit while keeping integrity, with the checkpoint task issuing
   `force_sync`. Recommendation: not now; commits are already batched by the
   writer thread, and the hot path only touches the index for events with
   references.
3. **Self-mirror on a private keeper server URL.** Self-mirror is now the first
   claim fallback (section 2.8). It assumes the keeper server can fetch its own
   public URL. A keeper server configured with a private or loopback URL fails the
   self-mirror with a permanent error and falls through to download-then-upload
   on every claim. Recommendation: work package 2 confirms against real
   hzrd149, and work package 4 documents that `server_url` should be the
   public URL when `hash_short_circuit = false`.
4. **Refused references and work package 7 allowances.** Refused attempts
   already count against outbound request limits and are paced (section 5.3).
   The separate question is whether a refused reference should count toward
   the per-author rate allowance of work package 7. Recommendation: record
   only; charge nothing until retained, so a user refused for lack of pool
   space is not also penalised on their own allowance.
5. **ngit-ci rule rows.** Job Result (9841) and Job Progress (39846) use
   the CI class rules. `logs` and `artifact` URLs are extracted explicitly;
   generic scanning keeps both manifest and archive URLs in `artifacts`.
   Unknown MIME uses the finite CI artifact policy. With fair CI budgets enabled,
   an owned individual-file manifest from a verified run is expanded into child
   references sharing the signed event's lifecycle and repository scope. Each
   child must pass ordinary budget admission. Expansion is not recursive and
   does not unpack archives. Local bounds are 1 MiB, 4096 entries, and 64 entries
   per sweep; manifests exceeding these bounds remain retained without their
   contents. The durable cursor resumes after restart, and hold/delete races
   cannot insert children from a stale parent. Restoring a held event replays
   its pages to restore child references. These are retention bounds, narrower
   than the CI protocol's manifest transport limits. Fresh live references and
   manifest children have bounded durable admission hints (1024 references),
   giving them up to four of each tick's eight admission slots without waiting
   for the historical cursor. A separate 1024-reference queue tracks recent
   incomplete manifests through admission and transfer. It receives three of
   every four expansion turns; the historical cursor receives the fourth and
   any unused turns. Live parents and their children take precedence over
   historical manifest children, including during retry rotation and overflow.
   Queues rotate failed attempts, survive restart, and fall
   back to full-index scanning on overflow. These hints do not grant retention:
   the adapter still refreshes the selected event's authority, and expansion
   and admission still require current lifecycle and authorization checks.

## 15. Concerns about the parent design

- Restoration fidelity for blobs uploaded straight to the relay's Blossom server is
  nil once the unkept grace passes, as the parent design states. Operators
  who care should set the keeper server grace above the holding retention; the
  how-to in work package 4 should say so plainly.
- hzrd149's last-access expiry means a stray the keeper never released can
  live indefinitely if anything fetches it. The stray grace and release in
  section 9.1 cover the keeper's side; nothing covers other owners, by design.

## 16. As built

Where the implementation departs from this brief. Each item is reflected in
the section it names.

- **Index layers (6).** `BlobIndex` is a storage trait: ten tables of byte
  keys and values written in atomic transactions. `Index` is the retention
  logic over any backend, so both backends share one implementation of
  every transition through a single `settle` step per blob. LMDB runs each
  batched operation in a nested transaction, so a failing operation aborts
  alone instead of forcing a replay of its batch.
- **Leased work.** Items handed out by `dequeue_due` or an immediate attempt
  are moved to `now + 30 min` rather than removed, so a crash mid-attempt
  re-runs them and a racing tick cannot take them twice. Due `Backfill` and
  `Reconcile` items beyond their budgets are re-keyed a minute later, so a
  backlog cannot bury live work.
- **Trait (2.2).** `base_url`, `fetch_source`, and `head_source` are trait
  methods.
- **Value encoding, refused rows, `recon_seen` (6.2).** As in the table.
- **Strays and wanted (6.7).** Strays are owned and uncharged; a blob refused
  for its size cap is unwanted while owned.
- **Release never parks (8.2).** As in the section.
- **Lying hosts (8.7).** `SourceTooLarge` errors say whether the body
  exceeded a `Content-Length` that fit the cap, which is the liar mark for
  the re-upload path; for mirrors it is a cautious-mode `HEAD` that fit.
- **Pressure signal (8.5).** The limiter halves keeper concurrency through
  `Limiter::keeper_pressure`. Reading the purgatory throttle's cgroup
  snapshot is now connected by the relay adapter on each periodic tick.
- **Admission (5.3).** `admit` takes the pool so a refusal can name it.
  Attempts reserve capacity atomically. When less than the class cap fits,
  a declared size can admit a bounded fetch and upload, but never an unbounded
  mirror. Actual uploaded bytes cannot exceed the reservation.
- **Refused retries (5.3).** A refused blob is re-examined when its pool
  dropped by its estimate since the refusal or it now fits the allowance.
- **Reconciliation (9.1).** A blob retained after the listing was taken is
  not counted lost, and a listed blob the index thought unowned is repaired
  to owned and charged. HEAD-only mode (9.2) shares the verification walk's
  cursor.
- **Backfill (7, 9.3).** Items carry their store; the cursor landed with the
  facade (commit 8), not with reconciliation.
- **Metrics (10).** Request metrics come from a `Metered` wrapper the facade
  puts around its server. Class, state, and pending gauges are published
  when an in-memory census walk over `blobs` wraps.
- **Fake (3).** `Fault::FailAfter` applies an operation and then fails, to
  model uncertain outcomes.
- **Request shape against nak (12.6).** Header decoding is asserted against
  a loopback stub; against `nak serve --blossom` the test asserts that nak
  accepts the keeper's upload and delete tokens.

Usage rebuilding applies charge deltas to its partial totals whenever a row
at or behind the cursor changes, in the same transaction as the live charge.
Rows ahead of the cursor are counted when reached. The cursor keeps advancing
under concurrent accounting changes, and the final totals reflect both the walk
and all changes to rows already scanned.

Overlapping author holds append durable jobs behind the active VANISH cursor.
Completing a batch promotes the next job atomically, so callers and the sweep
can share progress without overwriting another author or losing work on restart.

Allowance retries persist a cyclic cursor over both pools, advancing past every
examined refusal, including entries that cannot fit. Each step examines at most
the batch limit; wrapping preserves eventual access to later, smaller blobs.

## Related documentation

- [Blossom Blob Retention: Design](blossom-retention-design.md)
- [Repository Lifecycle](repository-lifecycle.md)
- [Purgatory Design](purgatory-design.md)
- [Architecture](architecture.md)

- **Operator configuration.** The module settings are now mapped into code,
  environment/CLI, NixOS and the configuration reference. Repository eligibility
  is an integration concern with an explicit, default-empty coordinate list.
  The dedicated keeper key loader accepts a systemd credential, environment,
  a private key file or a durable generated key, and rejects the relay owner
  key. The relay adapter now connects lifecycle hooks and periodic scheduling.

### Relay integration implementation

The adapter serializes its context reads and index updates. Lifecycle stores
remain authoritative; durable store writes notify the adapter, and a bounded
index census repairs missed notifications or hook failures. It does not share a
cross-database transaction with relay writes. Transient read failures retain
existing reasons and retry, rather than treating an unavailable store as empty.
Repository changes can therefore take a background census cycle to release old
reasons. Startup first registers observers, then backfills and runs scheduling.

The database exposes an ID/timestamp inventory rather than a composite seek
cursor. Backfill snapshots that metadata in memory, sorts by `(created_at,id)`,
and loads bounded payload pages. A durable cursor preserves same-second events
on restart. This bounds payload work but not the initial metadata inventory;
operators should account for memory proportional to their event count.

Opt-in eligibility follows accepted event references and confirmed repository
membership, with a 256-event graph bound. Exceeding that bound refuses a new
unresolved reference and preserves an existing recorded scope only while it
remains opted in and hosted. Holding and supersession still update lifecycle
state when the graph is unresolved. Exact
owner/identifier matching prevents unrelated repositories with the same name
from acquiring retention. Source-store errors stop progress without advancing
past unreadable data. The dedicated keeper identity is never the relay owner.
