# Retain repository attachments with Blossom

Enable this on a public relay to back up images attached to issues, release assets,
and CI logs and artifacts. The relay uses a dedicated keeper key to claim blobs on
one Blossom server. Its policy decides when to release that ownership. Private
relays cannot enable this feature because Blossom downloads are public.

## Start with one repository

Keep retention disabled until the keeper server is ready. Select exact repository
coordinates, including the owner's **hex** public key:

```sh
NGIT_BLOSSOM_ENABLED=true
NGIT_BLOSSOM_SERVER_URL=https://blossom.example.com/
NGIT_BLOSSOM_REPOSITORIES=30617:<owner-hex>:<repository-identifier>
NGIT_BLOSSOM_TOTAL_MEMBER_BYTES=1073741824
NGIT_BLOSSOM_TOTAL_NON_MEMBER_BYTES=268435456
NGIT_BLOSSOM_KEEPER_KEY_FILE=/run/credentials/ngit-grasp/keeper.nsec
```

The empty repository list retains nothing. An eligible repository must also list
this service in both its clone URLs and relay URLs. Confirmed maintainer aliases
of the same repository resolve to its opted-in coordinate; an unrelated owner's
repository with the same name does not qualify. Removing an opt-in or ending
hosting ends its retention reasons during the background census. Other eligible
references to the same blob continue protecting it.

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

Use the pinned keeper-retention revision from this repository's `flake.lock`
until the upstream feature PR lands. Import its `nixosModules.default` and add a
service alongside ngit-grasp:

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

Configure a TLS reverse proxy for the Blossom hostname and a suitable upload
body limit. The ditto module does not create DNS or proxy routes. The module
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
Choose request rates and byte budgets compatible with the provider plan.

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

Remove the repository opt-ins while leaving retention enabled. Wait for the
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
