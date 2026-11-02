# Sync, retain and serve repository blobs with Blossom

ngit-grasp can sync, retain and serve Blossom blobs referenced by repository
events, including release assets, CI logs and artifacts, and images and videos
attached to issues and pull requests. It discovers eligible references, copies
available blobs to a configured Blossom server, and claims ownership with a
dedicated signing key (called the keeper key in ngit-grasp). Its retention policy
controls when to release those claims. The Blossom server stores and serves the
bytes; ngit-grasp manages their repository lifecycle.

ngit-grasp is designed to work with any Blossom implementation that provides the
upload, download and ownership/deletion behavior needed for retention. Check the
server's expiry policy and configure optional capabilities to match what it
supports; the [compatibility guidance](#use-an-external-provider) applies to both
self-hosted servers and external providers.

Choose either deployment:

1. **Run a Blossom service at your GRASP endpoint.** Run a separate backend
   alongside ngit-grasp, which forwards Blossom requests from the relay's public
   URL. Clients use the same endpoint for the relay and its blobs. Follow the
   shared-endpoint setup below. The [Ditto configuration](#deploy-ditto-blossom)
   provides one example; another compatible Blossom backend can serve this role.
2. **Use an existing Blossom service.** Configure its public URL in ngit-grasp.
   Clients download blobs directly from that service. Depending on its policies,
   the operator may need to whitelist ngit-grasp's signing public key for uploads,
   protect its ownership claims from expiry, and exempt it from upload rate limits.
   These are separate permissions: an upload whitelist alone does not guarantee
   retention. See [external providers](#use-an-external-provider).

Sync and retention are optional. Select individual repositories, repository owners,
or explicitly opt in all hosted repositories. Forwarding can be enabled independently. Downloads are public, so
private relays cannot enable these features. Retaining a blob does not rewrite
its original event URL; clients can fetch its hash from the configured Blossom
endpoint while its retention claim remains active.

## Choose the public endpoint

Use the relay's public URL for Blossom too. For an HTTPS deployment with a
reverse proxy, the request path is:

```text
Client --HTTPS--> TLS reverse proxy ------HTTP--> ngit-grasp
                                                   | relay, website, Git
                                                   +--HTTP--> Blossom backend
```

ngit-grasp listens on HTTP and does not terminate TLS. If your deployment already
uses a reverse proxy or hosting platform for HTTPS, keep its route to ngit-grasp,
including WebSocket support; no Blossom-specific proxy routes or additional
certificates are needed. If you do not already have TLS termination, provide it
to expose an HTTPS endpoint, for example with nginx, Caddy or Traefik. Direct
HTTP deployments can forward to the backend too.

Run a separate Blossom server with durable storage. For a local Ditto backend,
set its `listen` to `127.0.0.1:8091` and `public_url` to
`https://relay.example.com`. Then add to the **ngit-grasp service environment**:

```sh
NGIT_DOMAIN=relay.example.com
NGIT_BLOSSOM_PROXY_URL=http://127.0.0.1:8091/
# Optional: defaults to https://NGIT_DOMAIN/ when forwarding is enabled.
NGIT_BLOSSOM_PUBLIC_URL=https://relay.example.com/
```

Restart ngit-grasp after the backend is ready. This enables forwarding and
advertises the public URL in NIP-11, but does not enable repository retention.
Continue with the repository opt-in below, **omitting `NGIT_BLOSSOM_SERVER_URL`**:
retention uses the configured backend directly and signs for the public hostname.

Blossom authorization is domain-scoped. The backend must validate tokens for
`relay.example.com` and return that public origin in upload descriptors, even
though ngit-grasp connects over localhost. ngit-grasp preserves client signatures;
it cannot translate them for an unrelated server. Configure the identity explicitly
on both services rather than trusting `Host` or forwarded headers from clients.

For containers, use a private container-network address such as
`http://blossom:8091/` instead of localhost, which names the ngit-grasp container
itself. The backend must listen on its container interface (e.g. `0.0.0.0:8091`),
with no published host port. Its public URL remains `https://relay.example.com`.
In a Compose override, pass the options explicitly under the relay's environment:

```yaml
services:
  ngit-grasp:
    environment:
      NGIT_BLOSSOM_PROXY_URL: http://blossom:8091/
      NGIT_BLOSSOM_PUBLIC_URL: https://relay.example.com/
```

Here `blossom` is your separately configured backend service on the same private
network; this snippet does not create it. A Compose `.env` file alone does not
pass new variables into the container. For systemd, put the same settings in the
service's `EnvironmentFile`. Use a build containing these forwarding options;
older releases will not recognize them.

### Separate public Blossom service

To use `https://blossom.example.com/` instead, leave `NGIT_BLOSSOM_PROXY_URL` and
`NGIT_BLOSSOM_PUBLIC_URL` unset and set `NGIT_BLOSSOM_SERVER_URL` to that URL.
Clients connect and sign directly for `blossom.example.com`; ngit-grasp does not
forward their uploads. This also supports a remote service you do not operate,
provided its ownership and deletion behavior meets the requirements below.

### Forwarding limits and routing

Forwarding reserves `/upload`, `/mirror`, `/media`, `/report`, `/list/<hex-pubkey>`
and `/<sha256>[.<extension>]` at the domain root. The backend determines which
operations it supports. Root HTML, NIP-11, WebSocket, NIP-05, Git and metrics routes
stay with ngit-grasp. Forwarding is unavailable on private relays or path-mounted
relays (`NGIT_BASE_PATH` must be `/`).

Bodies stream with backpressure. The default request limit is 2 GiB, with 32
concurrent requests and a 300-second total request/response deadline. Adjust
`NGIT_BLOSSOM_PROXY_MAX_BODY_BYTES`, `NGIT_BLOSSOM_PROXY_CONCURRENCY` and
`NGIT_BLOSSOM_PROXY_TIMEOUT_SECS` if needed, and align the outer proxy and backend
limits. Excess concurrency returns 503, oversized uploads return 413, and backend
connection/deadline failures return 502/504. A failure after response headers
terminates the response stream; a partially streamed oversized upload is aborted.
The backend must discard incomplete uploads.

Only the fixed configured backend is contacted; redirects are returned to the
client without forwarding authorization to their destination. Forwarding headers
are removed, so the backend sees ngit-grasp's network address. Use backend
pubkey-based upload policies and outer-proxy IP limits where needed. No backend
credentials, retention keys, or client tokens are added or replaced by forwarding.

## Start with one repository

Keep retention disabled until the keeper server is ready. Select exact repository
coordinates, including the owner's **hex** public key:

```sh
NGIT_BLOSSOM_ENABLED=true
NGIT_BLOSSOM_SERVER_URL=https://blossom.example.com/
NGIT_BLOSSOM_REPOSITORIES=30617:<owner-hex>:<repository-identifier>
NGIT_BLOSSOM_TOTAL_MEMBER_BYTES=1073741824
NGIT_BLOSSOM_TOTAL_NON_MEMBER_BYTES=268435456
NGIT_BLOSSOM_KEEPER_NSEC_FILE=/run/credentials/ngit-grasp/keeper.nsec
```

You can instead select all repositories by an owner, or one repository using the
same `npub/identifier` notation as the relay's repository whitelist:

```sh
NGIT_BLOSSOM_WHITELIST=npub1<owner>,npub1<another-owner>/project
```

To explicitly opt in every hosted repository, use `NGIT_BLOSSOM_ALL=true`.
It defaults to `false`. NixOS exposes `blossomWhitelist = [ "npub1<owner>" ];`
and `blossomAll = true;` respectively. The existing `blossomRepositories` /
`NGIT_BLOSSOM_REPOSITORIES` coordinate list remains supported and combines with
the whitelist. Empty lists with `blossomAll = false` retain nothing. Bare
identifiers are rejected; owner selection refers to the repository owner, not
the author of each attachment or CI event.

An eligible repository must also list
this service in both its clone URLs and relay URLs. Confirmed maintainer aliases
of the same repository resolve to its opted-in coordinate; an unrelated owner's
repository with the same name does not qualify. Removing an opt-in or ending
hosting ends its retention reasons during the background census. Other eligible
references to the same blob continue protecting it. Newly hosted repositories
matching an owner or all-repositories selection become eligible automatically.
Scope changes on restart trigger a complete historical scan; accepted repository
announcements also trigger scanning to pick up hosting and membership changes.
Existing age limits and budgets apply during these scans.

The example limits retained bytes to 1 GiB for members and 256 MiB for other
authors. These are relay-wide admission budgets, not filesystem quotas. Allow
additional disk space for temporary uploads, unclaimed blobs awaiting expiry,
server indexes, and blobs owned by other users. A value of zero means unlimited.
Unknown-size blobs reserve their class cap, so a nearly full pool can refuse a
small blob until its size becomes known. With fair budgets enabled, admission
first checks verified sizes and event declarations, then makes bounded source
HEAD probes before falling back to the class cap. Transfers remain bounded by
the admitted size and hash-verified. Per-repository paid tiers and billing
are separate future work.

Supply a dedicated nsec through a systemd credential named `blossom_keeper_nsec`,
`NGIT_BLOSSOM_KEEPER_NSEC`, or the key file above, in that precedence order. With
none supplied, the relay creates `blossom-keeper.nsec` under its relay data
path with mode 0600. Back up this key with the retention index: ownership belongs
to that public key. The relay rejects its owner identity as the keeper key.
Keep secrets out of Nix expressions and the Nix store.

## Deploy ditto-blossom

We have proposed additions to ditto-blossom to make it work particularly well
with ngit-grasp: NixOS integration, storage-pressure handling, configurable
ownership-based expiry and upload rate-limit exemptions. Ditto is an example
backend, not a requirement for this feature.

The configuration below uses those additions from our pending upstream PR. This
repository's `flake.lock` pins an exact revision containing those changes, which NixOS deployments can build reproducibly. These additions
are not yet an upstream release, and a separately maintained fork has not been
established as the supported distribution.

For non-NixOS deployments, this currently means building that revision yourself;
there is not yet a released installation path for these additions. If you need
a released server instead, assess the [reference server](#use-the-reference-server)
or an [external provider](#use-an-external-provider) against your retention needs.

The settings below protect ngit-grasp's ownership claims from automatic expiry,
then allow cleanup after ngit-grasp releases them. This connects the server's
storage lifecycle to ngit-grasp's repository retention policy. Import the pinned
revision's `nixosModules.default` and add a service alongside ngit-grasp:

```nix
services.ditto-blossom.repository-keeper = {
  enable = true;
  socketActivation = true;
  dataDir = "/persistent/repository-blobs";
  settings = {
    listen = "127.0.0.1:8090";
    public_url = "https://blossom.example.com";
    upload = {
      allowed_pubkeys = [ keeperHex ];
      rate_limit_exempt_pubkeys = [ keeperHex ];
    };
    list = { enabled = true; require_auth = true; };
    retention = {
      enabled = true;
      keepers = [ keeperHex ];
      grace_seconds = 86400;
      sweep_seconds = 60;
    };
  };
};
services.ngit-grasp.my-relay = {
  blossomEnabled = true;
  blossomServerUrl = "https://blossom.example.com/";
  blossomRepositories = [ "30617:${repositoryOwnerHex}:my-repo" ];
  blossomKeeperNsecFile = "/persistent/secrets/blossom-keeper.nsec";
  blossomServerHashShortCircuit = true;
  blossomServerList = true;
  blossomTotalMemberBytes = 1073741824;
  blossomTotalNonMemberBytes = 268435456;
};
```

This example uses a separate public Blossom hostname. For a shared relay
endpoint, change Ditto's `public_url` to `https://relay.example.com`, replace
`blossomServerUrl` with `blossomProxyUrl = "http://127.0.0.1:8090/"`, and ensure
ngit-grasp's `domain = "relay.example.com"`. Optionally set
`blossomPublicUrl = "https://relay.example.com/"`; it defaults from `domain`.
The existing reverse proxy can continue sending all requests to ngit-grasp.

For a separate hostname, configure a TLS reverse proxy for that Blossom hostname
and a suitable upload body limit. The ditto module does not create DNS or proxy routes. The module
loads the keeper key as a credential; the public hex key is safe in server
settings. Restrict uploads to the keeper initially. Add approved CI uploader
keys explicitly if using this server as their fast upload store.

Keeper ownership protects a blob indefinitely. Once no configured keeper owns
it, ditto expires it after the grace period measured from its original upload,
even when ordinary uploader ownership remains. Reads and repeated claims do not
renew that clock. A blob already older than the grace period can therefore
expire on the next sweep after keeper release. Last-owner deletion can remove
it immediately. Authentication, signer restrictions, bans, size limits and hash
verification still apply to rate-exempt keepers.

## Use the reference server

The pinned hzrd149 server is exercised by the compatibility fixture. Enable
its authenticated ownership list and put the keeper rule **before** the general
rule in its YAML configuration:

```yaml
list:
  enabled: true
  requireAuth: true
storage:
  backend: local
  local:
    dir: /persistent/blossom/blobs
  removeWhenNoOwners: true
  rules:
    - type: "*"
      pubkeys: ["<keeper-hex>"]
      expiration: "100 years"
    - type: "*"
      expiration: "1 day"
```

This revision accepts finite expiry durations, not an indefinite value. The
first rule is long-lived protection, not a promise to retain forever. Use ditto's
keeper rule when indefinite protection while owned is required. Enable the relay's
hash short-circuit and list capabilities after verifying them with the startup
probe. The test fixture alone permits port zero for race-free kernel allocation;
the production reference package keeps its normal port validation.

## Use an external provider

Use its normal Blossom base URL and a dedicated keeper account. Confirm that
ownership prevents expiry for the required retention period and that deletion
removes only your ownership when others still own the blob. Keep
`NGIT_BLOSSOM_SERVER_HASH_SHORT_CIRCUIT=false` unless bodyless upload claims are
supported. Leave `NGIT_BLOSSOM_SERVER_LIST=false` when authenticated listing is
unavailable. Set `NGIT_BLOSSOM_SERVER_MIRROR=false` if it lacks BUD-04. The relay
can fetch, hash-verify and upload bytes itself and verify retained hashes with
HEAD. Without listing it cannot discover unknown keeper-owned strays.

The startup probe checks configured capabilities; monitor mismatch metrics and
logs rather than assuming that an HTTP endpoint implements the ownership model.
Choose request rates and byte budgets compatible with the provider plan. Ask the
provider whether the keeper public key needs upload permission, a retention
exception, or rate-limit exemption; configure each separately as needed. Signing
an upload establishes ownership but does not by itself promise indefinite storage.

## Verify the rollout

Publish an issue in the opted-in repository containing a hash-addressed attachment
URL. Wait for `ngit_blossom_retained_blobs` and the keeper's authenticated list to
show it, then verify a download from the keeper URL. Repeat with an unrelated
repository to confirm the opt-in boundary. Restart the relay and verify ownership
and download again. Do not delete the source's only copy as a rollout test until
keeper ownership and bytes are independently confirmed.

The relay advertises the server in NIP-11 and prepares an owner-signed kind-10063
server list. Identity publication preserves any existing operator-published list;
update that list explicitly if changing servers. The keeper key never signs the
relay's public identity.

Startup backfill covers served, provisional, held, and superseded events. Payloads
are processed in bounded pages with a durable cursor; its initial ID/timestamp
inventory uses memory proportional to the event count. A bounded census repairs
missed lifecycle notifications. Indexing failures retry without rejecting accepted
repository events. Disk and database failures are errors, not evidence that a
reference should be released.

For all defaults and tuning knobs, see [configuration](../reference/configuration.md)
and the [retention design](../explanation/blossom-retention-design.md).

## Drain retained blobs before disabling

Set `NGIT_BLOSSOM_ALL=false` and clear both repository selection lists while
leaving retention enabled. Wait for the
census and release queue to drain, then disable the module if desired. Disabling
retention immediately stops lifecycle processing; it does not release keeper
ownership already stored on the server. Preserve the keeper key and index during
rollback so a later restart can reconcile them. NIP-09 holding preserves event
metadata but is not a reason to keep its blobs: restoration may need another
owner or source from which to fetch them again.

## Diagnose budget refusals

Budget admission diagnostics are emitted at `info` level by
`ngit_grasp::blossom::retain` and `ngit_grasp::blossom::index::budget`.
Search the service journal for `Blossom budget admission` and correlate entries
by `sha`. Each completed admission attempt reports its result, admission bytes,
class cap, and whether size came from `keeper_head`, `verified_index`,
`event_declared`, `source_head`, or `class_cap_estimate`.
The latter reserves the class maximum when the keeper has no copy; it is not
the measured size of the source file.

An evaluation requiring refusal or reclamation also reports current physical
and category charges, limits, affected repository shares and usage, incoming
run groups, and proposed eviction hashes. Refusal reasons distinguish
`incoming_exceeds_limit`, `no_safe_victim` (protected, pinned or otherwise
ineligible space cannot be reclaimed), and `victim_limit_reached` (64 victims).
The evaluation is a proposal, not confirmation that its evictions committed.
Separate deferral entries identify rebuilding, missing eligible scopes,
pending releases, changed snapshots, failed keeper HEAD requests, or deferred
source-size probes. External HEAD discovery tries at most three candidate URLs
within five seconds per admission attempt.

These logs describe each attempt and can repeat while work is retried. Likewise,
`ngit_blossom_budget_admissions_total` counts decisions, not distinct blobs.
Logs contain hashes, repository coordinates and run IDs, but omit source URLs
and credentials. Size discovery and admission policy are unchanged by logging.

## Run compatibility tests

The development shell pins ditto-blossom and, on x86_64 Linux, hzrd149's reference
server. Run `nix develop -c cargo test --test blossom_keeper --test blossom_reference --test blossom_relay`. CI supplies the same executables and requires them;
a direct Cargo invocation without the executable environment variables skips
those process fixtures. To use existing builds, set `DITTO_BLOSSOM_BIN` and
`REFERENCE_BLOSSOM_BIN`. Set `NGIT_REQUIRE_BLOSSOM_TEST_SERVERS=1` to reject missing
fixtures. Ditto uses an inherited listener; the reference fixture requests port
zero and reads the bound address from its readiness output.

## Individual-file CI artifacts

With fair CI budgets enabled, verified CI results using `storage: individual`
retain the manifest and its hash-addressed files. Each file consumes the ordinary
CI artifact allowance; keeping a manifest does not guarantee that every file
fits. Expansion is limited locally to 1 MiB and 4096 manifest entries, with 64
entries processed per sweep. Larger or invalid manifests remain available as
blobs but their files are not expanded. Archives are retained as single blobs.

To check this path, run a workflow publishing at least two individual files,
then check the manifest and both file hashes on each configured keeper. Check
retained-blob metrics before restarting the relay: a successful upload can
precede the durable ownership receipt. After restart, removing the event's
retention reason should release all three keeper claims. Other uploaders' claims
and the server's unkept grace can keep the bytes available after that release.

### CI log tails and cache URLs

The built-in CI rule retains blob references in event tags, including logs,
artifact manifests and archives. It does not scan the log-tail text in result
or progress events: URLs printed by build tools can identify private caches
rather than published artifacts. Conversation attachments still use content
scanning. Custom reference rules may set `scan_content = false` independently
of `generic_scan`; omitted fields preserve content scanning for custom rules.
Existing indexed references retain their original deadlines; this change does
not retroactively delete ownership or reset capacity-eviction history.

## Check the shared endpoint

After enabling forwarding, verify the original relay routes as well as Blossom:

```sh
curl --fail https://relay.example.com/
curl --fail -H 'Accept: application/nostr+json' https://relay.example.com/
# Expect 401 from a backend requiring signed uploads, not a relay HTML page:
curl -i -X PUT --data-binary 'unsigned test' https://relay.example.com/upload
curl -i -X OPTIONS https://relay.example.com/upload
```

Confirm NIP-11 advertises `https://relay.example.com/`, then use a Blossom client
to upload a small file with a signed authorization scoped to `relay.example.com`.
Check the descriptor URL uses that origin, download the file and verify its hash.
Exercise HEAD and Range requests, and reject a token signed for another domain.
Also reconnect a Nostr client and clone a hosted repository. A successful upload
proves only the uploader's claim: repository retention additionally needs an
eligible event, a matching repository selection and available budget.
