# Blossom Blob Retention: Design

Status: the retention module is integrated through `src/nostr/blob_retention.rs`,
with repository/owner/all-hosted opt-ins, lifecycle repair, keeper scheduling, and operator
configuration. See [deployment instructions](../how-to/retain-repository-blobs.md). This document is the
hand-off brief for
the agents and people who flesh out and build the feature. It fixes the
model, the boundaries, and the decisions already taken. It leaves naming,
exact schemas, and sequencing to the implementation work packages at the end.

## Problem

ngit-grasp syncs and stores every Nostr event related to the repositories it
hosts, and it mirrors their Git data. Event storage alone does not preserve the
Blossom blobs those events point at: release binaries, CI logs and artifacts, and the
images, videos, and files attached to issues, pull requests, and comments.
Those blobs live on whichever Blossom server the author happened to use. When
that server prunes them, the repository's history is silently damaged even
though every event survives.

The GRASP specification originally included a Blossom document (GRASP-03,
later GRASP-04) that described exactly this: serve blobs referenced by relay
events, hold unreferenced uploads for about thirty minutes, and proactively
fetch referenced blobs within an hour and then daily. It was removed in June
2025 as orthogonal to the core protocol. This design revives the behaviour
as an optional ngit-grasp extra.

## Goals

- Retain every blob referenced by an event this relay serves, for as long as
  a per-class policy says, and release it afterwards.
- Back up referenced blobs that currently live only on other servers.
- Require no custom Blossom implementation. Use standard BUDs only, so an
  operator can self-host any Blossom server or pay an external provider.
- Keep the lifecycle authority in ngit-grasp, which already knows when an
  event starts and stops being served.
- Give ngit-ci coordinators and compute providers an optional fast place to
  upload logs and artifacts, with retention decided by the relays that
  accept their result events, and no retention code of their own.

## Non-goals for the first version

- Media optimisation, payments, or content moderation. These belong to the
  keeper server and its operator.
- Paid tiers. The first version has one plan; the plan resolver and
  accounting scopes described under policy are where tiers attach later.
- Per-repository and per-author allowances. The design is described under
  plans and allowances; the first version records the data they need and
  enforces only the relay total.
- Private instances (GRASP-08). Blossom `GET` is unauthenticated on every
  Blossom server, so a private relay's attachments would leak. Public instances only.
- Proxying user uploads through ngit-grasp. See the speculative section.
- Multiple keeper servers for redundancy. Design for one, keep the fan-out
  trivial.

## The model

### One keeper pubkey, standard ownership semantics

Blossom tracks owners per blob. A blob uploaded by two pubkeys has two
owners. A BUD-12 `DELETE` removes only the caller's ownership. Servers remove
the bytes when the last owner leaves. This design uses nothing else.

ngit-grasp holds a **keeper key**. Every blob the relay wants kept is owned by
the keeper. Retention is expressed by adding keeper ownership. Release is
expressed by removing it with an ordinary `DELETE`. No admin API, no force
delete, no plugin inside the keeper server.

The keeper server is configured with one rule, where the server supports it:
*blobs owned by the keeper are kept indefinitely; blobs with no keeper owner
are removed a fixed period after upload.* That period is the grace window
in which a user may upload first and publish the referencing event later.

### Lifecycle

| Situation | Owners | Outcome |
| --- | --- | --- |
| User uploads, nothing references it yet | user | The keeper server removes it after the grace period. ngit-grasp never needs to know. |
| Accepted event references a blob the keeper server already has | user, keeper | Kept. ngit-grasp adds ownership without transferring bytes. |
| Accepted event references a blob on another server | keeper | ngit-grasp asks the keeper server to mirror it. Kept. |
| User deletes their own upload while it is still referenced | keeper | Kept until the event goes. |
| Event deleted, vanished, or blacklisted, and no other reason keeps the blob | user or nobody | Released, like any blob whose last reason ends. The index keeps the reference while the event is in holding. |
| Event restored from holding | user, keeper | Retained again by the normal retain path: claimed in place if the keeper server still has it, otherwise mirrored from the recorded sources. Lost if no source still has it. |
| Last reason ends: the class expires, a superseded version leaves rollback history, purgatory expires, or the event moves to holding | user or nobody | ngit-grasp deletes its ownership. Bytes go now if it was the last owner, or on the keeper server's next sweep because the blob is unkept and past grace. |
| Abuse or illegal content | any | Not ngit-grasp's job. The keeper server operator bans it with the server's own tooling. |
| Two keepers on one Blossom server, such as two relays sharing it, each with its own keeper key | both | Each manages its own ownership. The blob stays while any keeper owns it. No coordination needed. Two relays must never share one keeper key: each would treat the other's blobs as strays and release them. |

### Server operations used

All standard. The implementation sits behind a small `BlossomServer` trait
covering exactly these operations, so nothing above it depends on a
particular Blossom client.

The first implementation is a thin client owned by ngit-grasp, built on
`nostr` types and `reqwest`. It is not built on `nostr-blossom` from
rust-nostr. That crate has stable releases, but they are buggy and lag the
Blossom specification: the current 0.45 releases predate the BUD-11
authorization, `201 Created`, `X-SHA-256`, mirror, and list fixes. Those
fixes are merged upstream but held back as breaking changes until the next
minor release, and the upload hardening is still under review. ngit
maintains its own client for the same reason. A git dependency is not an
option because ngit-grasp publishes to crates.io. The client lifts
the hardened request code from ngit's `src/lib/blossom.rs`: scoped BUD-11
tokens with the legacy-encoding fallback, refusing redirects on
authenticated requests, checking that response descriptors commit to the
requested hash, and capping buffered descriptors. It leaves out ngit's
CLI-specific snapshot, progress, and multi-server batching code.

The retention code lives in a module inside ngit-grasp, not a separate
crate. With ngit-ci needing only a Blossom server, there is no second consumer, and
a workspace crate that ngit-grasp depends on would itself have to be
published to crates.io. The module keeps its seams (`BlossomServer`, the plan
resolver, the charging rule, and the index trait) free of relay types where
practical, so it can be extracted into a crate if another consumer
appears.

Once a `nostr-blossom` release contains these fixes, it can become an
alternative `BlossomServer` implementation behind a feature flag. It can also
replace the owned client if it covers the same behaviour. Callers do not
change either way.

| Operation | BUD | Purpose |
| --- | --- | --- |
| `HEAD /<sha256>` | 01 | Is the blob already on the keeper server? |
| `PUT /upload` with `X-SHA-256` and keeper auth, no body | 02, 06 | Add keeper ownership to a blob the keeper server already has. ditto-blossom short-circuits this path without reading a body. hzrd149 requires the body; see fallbacks. |
| `PUT /mirror` with keeper auth | 04 | Fetch a blob from a source URL. The keeper server streams, hashes, and applies its own SSRF guard. |
| `DELETE /<sha256>` with keeper auth | 12 | Drop keeper ownership. |
| `GET /list/<keeper>` with keeper auth | 12 | The keeper server's view of what the keeper owns, for reconciliation. |
| `PUT /upload` with body | 02 | Fallback when neither the hash short-circuit nor mirror is available: fetch from a source, verify the hash, re-upload. Bounded by the class size cap. |

### Server compatibility

| Server | Keeper rule today | Notes |
| --- | --- | --- |
| hzrd149/blossom-server (Deno) | Yes, unmodified. Rules are pubkey-scoped and first-match on owners. Rule one: `type "*"`, keeper pubkey, very long expiration. Rule two: `type "*"`, grace period. | Expiry is last-access based, so a hot unreferenced blob can linger. Acceptable. Nix flake and NixOS module exist. S3 backend. |
| soapbox.pub/ditto-blossom (Rust, LMDB, sendfile) | Not yet. It never deletes on its own, so keeper lifecycle works but unkept uploads persist until the operator runs `remove`. | Proposed upstream, as issue `cca63c83` on the ditto-blossom repository: a keeper pubkey list with an upload-relative expiry for unkept blobs, and a keeper exemption from the upload rate limit, which is currently per client address. Both are small and generic. AGPL, which is fine across HTTP; never link or vendor it. Linux, ext4 or xfs, no S3. |
| v0l/route96 (Rust, MySQL) | Global age and inactivity limits only, not per pubkey. Keeper lifecycle works; the global limits must be set long enough not to pre-empt the keeper. | Has Lightning payments and quotas, so it is the natural keeper server if a paid tier is ever hosted locally. |
| External paid provider | The relay's dedicated keeper key, authorised on the operator's account. If the provider can only bill one pubkey and that pubkey must be the keeper, that account must own nothing else there, because reconciliation releases blobs the index does not know about. No keeper rule, but none is needed: users upload to their own servers, and the keeper only ever owns what it chose to retain. | Features that may be missing: list (reconciliation degrades to index-only), mirror (use the re-upload fallback), rate-limit exemption, large size caps. The benefit is that storage and serving of large blobs are outsourced entirely. |

### Advertisement

Clients and `ngit` need to know where to upload. Two mechanisms, both
cheap:

- A field in the NIP-11 document alongside the existing GRASP extensions
  listing the blob server URLs the relay keeps blobs on.
- A BUD-03 kind 10063 server list published by the relay identity, so any
  Blossom-aware client can resolve it the standard way.

Reviving the GRASP Blossom document to say "a service that advertises a blob
server retains blobs referenced by events it serves" is a separate, small
protocol task.

## ngit-grasp responsibilities

### Reference extraction

Run on every event that reaches the accepted-event persistence path, in all
three save contexts, and on events entering purgatory. Extract:

- NIP-92 `imeta` tags: `url` and `x`.
- NIP-94 file metadata and NIP-82 release events as published by
  `ngit release`: `x` and `url` tags.
- ngit-ci job and workflow result events: artifact and log URLs.
- `blossom:` URIs (BUD-10).
- Any URL in tags or content whose last path segment, before an optional
  extension, is 64 hex characters.

Record per reference: sha256, source URLs, author pubkey (for BUD-03 server
list fallback and author accounting), every repository coordinate the event
relates to, event id and kind, first-seen time, and mime and size when the
event states them. Key everything by sha256. Events can carry `a` tags for
repositories this relay does not host; those coordinates are recorded but
never charged.

A blob is therefore not attributed to one repository or user. Its record
starts with the first referencing event and gains a reference, with that
event's author and repositories, each time another event references it. The
original uploader is not known to the relay and is not recorded; Blossom
does not disclose other owners.

### Lifecycle hooks

These are the places where ngit-grasp already knows an event moves between
its stores. A move does not delete a reference; it changes the reference's
state, and with it whether the reference is a reason to keep the blob and
the clock that reason follows:

| Event is | Reference state | Keeps the blob until |
| --- | --- | --- |
| Served from the main database | served | Its retention class expires |
| In purgatory waiting for Git data | provisional | Purgatory expires without promotion |
| A superseded version kept in replaceable history for rollback | history | 24 hours after it was superseded |
| In holding after NIP-09 deletion, NIP-62 vanish, or blacklist or whitelist removal | held | Never; a held reference is not a reason. It is kept in the index until holding cleanup removes the entry, so restoration knows what to retain. |

The hooks:

- Accepted-event persistence and promotion out of purgatory: served.
- Purgatory entry for announcements, state, and PR events: provisional, so
  attachments do not expire while the event waits for Git data. Purgatory
  expiry without promotion ends the reference.
- Moves into holding by the deletion service, vanish processing, and blacklist
  or whitelist parity: held. Vanish moves every reference from that author.
  The relay stops serving the event, so it stops keeping its blobs too; a
  blob with no other reason is released at once.
- Restoration from holding, by re-publication, rollback, or blacklist or
  whitelist restore: served again, through the normal retain operation. If
  the uploader still owns the blob on the keeper server it is claimed without
  transfer; otherwise it is mirrored from the recorded sources. If no source
  still has it, the restored event's blob is lost. For a blob uploaded
  straight to the relay's Blossom server this is the normal case: once the keeper
  releases it, the uploader's copy is already past the upload-relative
  grace and goes on the next sweep, and the recorded source is that same
  keeper server. Restoration fidelity is therefore real only for blobs that also
  live on other servers. Exact restoration would need the relay to keep a
  private copy outside the public keeper server, which this design does not do.
- Holding cleanup and manual ejection: delete the held reference. The index
  follows the holding store's clock rather than keeping a second one, so the
  two cannot drift.
- Replaceable and addressable event replacement: the new version's references
  are served. The old version's become history when the replaceable-history
  store keeps it, and end otherwise. History references end 24 hours after
  the version was superseded, configurable. This is the one state with its
  own clock: the history store captures only repository announcements and
  state, and keeps them without expiry, so following it would retain their
  blobs forever. Rollback after deleting the active version normally follows
  the replacement closely, and a later rollback can still re-fetch from the
  original sources.
- Disrespector archive mode, where deletions are not honoured: references stay
  served.

### Policy

Retention mirrors Blossom ownership one level down. The keeper server records one
owner per keeper; the index records every reason this keeper has, one per live
reference. A blob is released only when its last reason ends, just as the
keeper server removes bytes only when its last owner leaves.

A served reference maps to a retention class from a function of repository
coordinate, event kind, mime, size, and author role. The role has three
values, resolved by the relay and passed to the retention code as an input:

- **Maintainer:** a confirmed maintainer of a repository the event relates
  to, under the maintainer protocol. Repository-scoped. The only role the
  class function distinguishes, so that only maintainers publish release
  artifacts.
- **Member:** an author the service vouches for regardless of repository.
  Service-scoped. The set is empty in the first version; the planned paid
  subscription to the GRASP service is what populates it. Affects only which
  pool a blob is charged to.
- **Other:** everyone else, including invitees and former maintainers.

Its reason ends when its class duration passes. CI logs and artifacts measure
that duration from signed event creation, capped at first acceptance; other
classes measure from acceptance. CI expiry also bounds provisional and history
references. Store lifecycle can shorten retention, and held references never
justify retention. Restore and backfill do not restart a CI lifetime.

Classes are configuration. Starting defaults for the implementers to refine:

| Class | Matches | Retention |
| --- | --- | --- |
| Release artifact | NIP-82 release and file metadata from a maintainer | Years, or indefinite |
| CI log | ngit-ci job and workflow logs | 10 to 30 days |
| CI artifact | ngit-ci artifacts | 30 to 90 days |
| Image on issue, PR, or comment | `image/*` under a size cap | As long as the referencing event is served |
| Video or large file on issue, PR, or comment | `video/*` or over the image cap | As long as the referencing event is served, size-capped |
| Anything else referenced | fallthrough | As long as the referencing event is served |

Every class has a per-blob size cap. Attachments to a repository's
conversation are kept for as long as the repository is: a drive-by
screenshot or screencast of a bug is part of the record. Only CI output has
its own lifecycle. Retention is never shortened by who the author is; the
author's role decides which pool pays, not how long the blob lives. A later
API will let maintainers see their repositories' usage and disassociate
blobs or categories of blobs; until then the pools and size caps are the
bound.

### Plans and allowances

The implemented first version uses shared member/non-member pools and refuses
new retention when they are full. It has no per-repository fairness, paid-tier
assignment, or capacity-driven eviction. The agreed next increment is
[fair CI budgets with borrowed capacity](#follow-up-fair-ci-budgets-with-borrowed-capacity),
which supersedes the refuse-never-evict proposal below for CI logs and artifacts.

The first version ships one plan for everyone. The design must let a free and
a paid tier, and per-user and per-repository allowances, be added later
without changing the mechanism. Four decisions keep that open.

This section is the intended design, not the first version's scope. The
first version implements only what is needed to keep the later work a
matter of adding code rather than migrating data:

- the relay total allowance, split by author role into a member pool and a
  non-member pool, and per-class blob size caps;
- recording every reference's accounting scopes, size, and first-seen time;
- the plan resolver seam, returning the single configured plan.

Per-scope usage, refusal over allowance and its retries, the repository
non-member pool and the rate allowance, re-evaluation on plan change,
charging rules, and any billing-account scope are deferred to a later work
package. It should land when the first per-repository or per-author
allowance is actually needed. Until then nothing reads the recorded scopes,
which costs only index space.

**A plan supplies the numbers.** Classes say what a blob is; a plan says how
long each class is kept, its size cap, and the allowances that apply. A plan
resolver maps a reference's repository coordinate and author to a plan. The
first implementation returns the configured default plan for every input. A
paid tier is a second plan, such as CI logs kept for 90 days instead of 14,
and a resolver that knows which repositories pay. How payment is taken and
recorded is out of scope; the resolver is the only seam it needs.

**Store inputs, not deadlines.** Each reference records its class, acceptance
time, signed event creation time, size, and accounting scopes. CI log/artifact
retention starts at the earlier of event creation and acceptance, so historical
sync cannot restart an expired CI lifetime. Its deadline is computed from the current
plan, so an upgrade lengthens retention and a downgrade shortens it without
rewriting references. Sweeps still need deadline order, so the index keeps a
derived deadline view. When a scope's plan changes, its references are
re-evaluated in bounded batches, like any other sweep.

**Every reference is charged to accounting scopes.** Three scopes, each with
an allowance in bytes taken from the plan:

| Scope | Charged for | Prevents |
| --- | --- | --- |
| Repository coordinate, for repositories this relay hosts | Every reference from events related to that repository | One repository filling the relay |
| Author pubkey | Every reference from events they authored, across repositories | One user filling one or many repositories, including repositories they do not maintain |
| Relay total | Each retained blob once, against the member pool or the non-member pool by author role | Exceeding the operator's storage |

How a blob's size is divided among the scopes that reference it is a
charging rule: a function from a blob's live references to a charge per
scope. The first rule charges the full size to every distinct scope, so a
blob referenced twice from one repository is charged to it once, and a user
who references the same blob from two repositories is charged once against
their author allowance while each repository is charged once against its
own. Splitting the cost would make one scope's usage change when an
unrelated user deletes their event, and would let a user shrink their own
charge by getting others to reference the same blob. Later rules can be more
nuanced, for example charging only the first referencing repository,
splitting between repositories but charging authors in full, or exempting a
repository's maintainers when they reference their own release artifacts.
Because every reference keeps its scopes and first-seen time, a new rule
needs no new data: per-scope usage is rebuilt from the references by a
bounded sweep.

New scopes can be added the same way. A paid tier that bills a person or
organisation across several repositories needs a billing-account scope that
groups those repositories; summing each repository's usage instead would
count a blob shared between them more than once. The plan resolver would map
repositories to their account, the charging rule would charge each account
once per blob, and existing references already hold the repository
coordinates needed to rebuild its usage.

**Non-members cannot spend the maintainers' allowance.** Because over
allowance refuses and never evicts, a single repository allowance would let
anyone with an accepted comment fill it with large attachments and lock the
maintainers out of retaining their next release. The plan therefore splits
a repository's allowance by author role. References authored by maintainers
and members, meaning authors the service vouches for such as future paid
subscribers, draw on the main pool; references from everyone else draw on a
separate, smaller non-member pool, which they can exhaust without touching
the main one. A plan can also give non-members a rate allowance, bytes per
author per period, so one author cannot drain the non-member pool at once.
Because references expire with their class, a rate allowance also bounds
what one author can hold at steady state: roughly the rate multiplied by
the class duration. The pool is what bounds many keys acting together. Both
are fields on the plan, not a new mechanism.

The same split applies to the relay total, and that part is in the first
version. With only an undivided total and refuse-never-evict, the lockout
would simply move up a level: attachments from anyone with an accepted
comment could fill the relay, and every maintainer on it would be refused
their next release until an allowance landed. The first version therefore
has two totals, a member pool and a non-member pool, resolved from the
author role the class function already computes. No new data is needed.

Provisional and history references are charged like served ones. Held
references are not charged, because they retain nothing. The write policy,
which accepts only events related to hosted repositories, remains the first
line of the bound.

**Over allowance refuses new retention and never evicts.** When retaining a
reference would push any of its scopes over allowance, the event is still
accepted but the reference is recorded as not retained. If no other reason
keeps the blob, it lives only as long as its source server keeps it. Already
retained blobs are never released to make room, so publishing new events
cannot push out older ones. Refused references are retried when their
scopes' usage drops or their plan grows, and the backfill path covers them
the same way. A plan can set any allowance to unlimited. The first version
enforces only the relay total, split by author role; its repository and
author scopes are recorded but not read.

### Retain operation

1. Apply the outbound target policy to every source URL before anything
   touches the network. The keeper server's own SSRF guard is defence in depth, not
   the control.
2. `HEAD` the keeper server. If present, add ownership with the body-less
   hash-header upload. Verify with `HEAD`.
3. If absent, `PUT /mirror` from the first source URL that passes policy.
   On failure, try the next source, then servers from the author's BUD-03
   list.
4. If mirror is unavailable or the keeper server lacks the hash short-circuit, use
   the re-upload fallback, bounded by the class size cap.
5. Schedule: first attempt promptly after acceptance, retry with the existing
   backoff pattern, and re-verify ownership daily for a bounded sample. The
   old GRASP draft said within one hour and then every twenty-four hours.
6. Rate limit outbound work per source host and per keeper server, in the same
   spirit as the Git fetch admission limits.

### Release operation

When a blob's last reason ends, `DELETE /<sha256>` with a keeper token
carrying the `x` tag. Mark it released in the index. Do not try to remove
other owners' ownership; the keeper server's unkept-expiry rule handles that where
it exists.

### Index

ngit-grasp needs a persistent index: blob to references, each with its state,
class, acceptance time, size, accounting scopes, and whether it is retained or
refused; blob to keeper server ownership state; the derived deadline view; usage per
accounting scope; and a sweep cursor. The references are the source of
truth; per-scope usage is a cache under the current charging rule, updated
in the same transaction as the reference that changes it, and rebuildable
from the references. The first version stores references with their scopes
and a relay total; the usage cache arrives with the allowances work
package. Put it in LMDB under the relay data path next to the
tombstone store, following that module's conventions, with an in-memory
variant for the memory backend and tests. Sweeps run in bounded batches with
a persisted cursor so cost is set by configuration, not by index size.
Checkpoint with the existing periodic checkpoint.

### Reconciliation

The relay is the only thing that deletes keeper ownership, so the main risk
is drift after crashes or server-side changes. Periodically fetch
`GET /list/<keeper>` and diff against the index: re-add ownership the keeper server
lost, and release ownership the index has no record of after a grace period.
That release is only safe because the keeper key owns nothing but what this
relay retained, which is why the key is dedicated and unique per relay.
When the keeper server does not offer list, reconcile from the index alone by
`HEAD`. On startup, and when the feature is first enabled on an existing
relay, run a resumable backfill over the stored events.

### Configuration

New options must land in all four places: `src/config.rs`,
`docs/reference/configuration.md`, `nix/module.nix`, and `.env.example`. The
set is roughly: enable flag, keeper server URL, the keeper nsec, class
definitions, the default plan's class durations and size caps, the total
allowance as a member pool and a non-member pool, history retention, fetch
concurrency, reconcile interval. The repository (main and non-member),
author, and non-member rate allowances are added with the allowances work
package. The keeper is a dedicated key, never the relay owner identity: it is
generated on first start and stored beside the relay owner key file, and is
loaded through the same credential, environment, and file chain. Its
compromise lets an attacker release everything retained, so a separate key
limits the blast radius; and reconciliation releases anything the keeper owns
that the index does not know about, so the key must own nothing else and must
not be shared between relays.

### Metrics

Retained blobs and bytes by class, pending and failed retains, releases,
reconciliation drift found and repaired, references refused for allowance by
scope type once per-scope allowances exist, and keeper server request outcomes,
through the existing metrics module. Usage per repository or author is not
a metric label, to keep cardinality bounded; expose it through an operator
command instead.

## Known weakness

ngit-grasp must act for anything to be retained. If it is down or the feature
is misconfigured, nothing new is kept and unkept uploads can expire before the
relay claims them. The failure direction for already-retained blobs is safe:
nothing is released while the relay is down. Mitigations: set the keeper server's
grace period well above expected downtime, run the startup backfill, and let
retain attempts re-fetch from original sources when the local copy is gone.
The benefit purchased with this weakness is that no Blossom server needs to be forked
or taught anything about repositories.

## Security considerations

- Source URLs come from untrusted events. The outbound target policy is
  mandatory before mirror or fetch.
- Anyone who can get an event accepted can make the relay retain bytes. The
  write policy, class size caps, and repository, author, and total allowances
  bound this. An author allowance does not stop one person using many keys;
  the non-member pools do, on the relay total from the first version and per
  repository later, without letting those keys exhaust what maintainers and
  members need.
- The keeper key can release every retained blob. It is a dedicated key,
  unique to this relay, and owns nothing else.
  Releases are recoverable while sources still exist; retain will re-fetch.
  The same holds for blobs released when their event moved to holding and
  was later restored.
- The keeper never removes another pubkey's ownership, so a hostile relay
  cannot delete a user's blob from a shared Blossom server.
- Public `GET` means private repositories must not enable this feature until
  the server side supports authenticated reads.
- When an event moves to holding, through deletion, vanish, or operator
  blacklist, the keeper releases its blobs, so the relay does not keep
  serving bytes for words it has stopped serving. Copies owned by other
  pubkeys, including the uploader, are outside the relay's control.

## ngit-ci

Coordinators and compute providers need somewhere close and not rate
limited to upload job logs and artifacts. They do not need retention logic.
How long a log or artifact is kept is decided by the relays that accept the
result event referencing it, through the CI log and CI artifact classes and,
later, the repository's plan. ngit-ci runs no keeper, index, or policy code.

By default ngit-ci uploads to a generic public Blossom server such as
`blossom.ditto.pub`, and publishes result events to the repository's relays.
Grasp relays among them that run this feature mirror the referenced blobs
and retain them under their classes. This needs no setup from the CI
operator and works today, but uploads are subject to the public server's
rate limits and retention.

Retention only happens where a result event reaches a relay running this
feature. A coordinator whose results reach only ordinary relays gets
whatever the upload server keeps, and with a short-lived fast store that is
24 hours and then nothing. Repository-related result events normally go to
the repository's grasp relays, so this is usually satisfied, but it is an
assumption, not a guarantee.

CI operators who want faster, unthrottled uploads opt into a fast store.
The relay's own keeper server already fits: its unkept-expiry rule is the grace
window, and set to 24 hours it is a short-lived fast store. CI uploads are
ordinary unkept blobs. When the relay accepts a result event, the keeper
claims the referenced blobs on the same keeper server, without transferring bytes
where the keeper server short-circuits hash-only uploads. Blobs no accepted event
references expire after 24 hours. CI provider pubkeys should be exempt from
the keeper server's upload rate limit. No Blossom server offers that per pubkey today:
ditto-blossom limits uploads per client address, and a per-pubkey
exemption is part of the upstream proposal, not an existing setting.

Uploads can stay open to anyone at first. The exposure is unkept storage
filled within one grace window, bounded by the keeper server's size limits. If that
is abused, the keeper server is given an upload allowlist of provider pubkeys.
Claimed blobs stay bounded by the relay's allowances either way.

When runners are far from the relay, a separate Blossom server beside them with the
same 24-hour expiry and no keeper serves the same purpose. The relay's keeper
mirrors referenced blobs from it like any other source. Either fast-store
pattern assumes the result event reaches the relay well inside the grace
window.

## Speculative: proxying uploads to an external provider

Not for now. Recorded so the idea is not lost.

An operator who pays an external provider could expose a Blossom endpoint on
the relay that forwards user uploads to the provider, re-signing them with a
secondary upload key so users never need an account there. The main keeper
key would then only ever own blobs that appear in accepted events.

Obvious problems to solve before attempting it: every proxied upload is
owned by one key at the provider, so BUD-12 deletes from different users
collapse onto the same ownership and anyone could mirror then delete another
user's blob; the relay would have to keep its own per-user ownership map and
enforce it; abuse of the provider account becomes the operator's bill; and
the thirty-minute-style grace window would be enforced by the relay, not the
Blossom server. The keeper-only retention above does not depend on any of this.

## Work packages

Each is independently reviewable and should land with its tests and
documentation.

Repository selection is an additional deployment control. The original
`NGIT_BLOSSOM_REPOSITORIES` exact-coordinate list remains supported. Since
2026-11-02, `NGIT_BLOSSOM_WHITELIST` also accepts `npub` and `npub/identifier`,
and `NGIT_BLOSSOM_ALL=true` explicitly selects all hosted repositories, including
future ones. All mode defaults to false; empty lists otherwise retain nothing.
Every mode retains hosting and confirmed-maintainer checks. Removing selection
or ending hosting ends that repository's retention reasons; another eligible
reference continues protecting a shared blob. Selection changes restart historical
scanning. This controls rollout without introducing per-repository billing.

1. **Retention module.** `BlossomServer` trait and an owned keeper server client
   implementing the operations table above and the fallbacks, with the
   hardened request handling lifted from ngit; policy trait with the
   config-driven class implementation; plan resolver trait with a
   single-plan implementation; reference extraction; index trait with LMDB
   and memory implementations, tracking per-reference reasons and state
   transitions with release on the last reason, and recording accounting
   scopes; the relay total allowance split into member and non-member pools
   by author role; bounded sweep. Ownership semantics need a fake Blossom server
   inside the module: an in-memory `BlossomServer` that tracks owners per
   blob, drops bytes with the last owner, and can be configured to lack
   the hash short-circuit, mirror, or list, so the lifecycle table and the
   fallbacks are unit-tested without a server. `nak serve --blossom`, which
   ngit-ci uses for its fixtures, is an in-memory map whose delete removes
   the blob outright and which has no list or mirror; use it only for
   request-shape and auth-header tests. Real Blossom servers are work package 2.
2. **Server fixtures and compatibility tests.** hzrd149 from its flake with
   the two-rule config; ditto-blossom built from source; a provider stub that
   omits list and mirror. Assert the lifecycle table row by row.
3. **ngit-grasp integration.** Hooks listed above, keeper key loading,
   retain and release scheduling, reconciliation, metrics, NIP-11 field, kind
   10063 publication. Integration tests with the `TestRelay` fixture.
4. **Configuration and documentation.** All four configuration sources, a
   how-to for self-hosting each Blossom server and for using a paid provider,
   architecture document updates, and an entry in the explanation index.
5. **Upstream proposals.** The ditto-blossom keeper expiry and rate-limit
   exemption are filed as issue `cca63c83` on its repository
   (`nostr://soapbox.pub/ditto-blossom`); follow it up with a PR if the
   maintainers are open to one. Still to do: a revived GRASP Blossom
   document stating the advertisement and retention expectations.
6. **ngit-ci adoption.** Default ngit-ci uploads to a generic public Blossom
   server, add an opt-in for uploading to a relay's Blossom server as a fast store,
   and document the separate fast-store pattern for distant runners. The
   rate-limit exemption follows the upstream proposal.
7. **Fair CI budgets, separate follow-up PR.** Implement the soft repository
   allowances, hard overall budget, and capacity-driven CI eviction described
   below, with configuration, accounting, metrics, and tests. Keep repository
   opt-in as the eligibility control; paid tiers and per-author allowances are
   outside this increment.

## Follow-up: fair CI budgets with borrowed capacity

The [implementation design draft](blossom-ci-budget-design.md) develops the
accounting, eviction, authorization, recovery and rollout rules below. It records
the remaining protocol decisions explicitly; no budget behavior changes here.

Agreed scope (2026-10-29): keep the explicit repository allowlist instead of
introducing free/paid tiers. Add a hard service-wide retained-byte budget,
soft per-repository allowances, and separate budgets for CI logs and CI
artifacts. A large artifact must not consume the capacity reserved for logs.
This is follow-up work, not behavior provided by the current retention PR.

A repository may exceed its allowance while unused overall and class capacity
remains. Its allowance is a protected share; excess usage borrows spare space.
If shares are described as guaranteed, their sum must fit the corresponding
service and class budgets. These budgets govern retained blobs, not a filesystem
quota covering unclaimed uploads, temporary transfers, or unrelated data.

When admitting new CI data requires reclaiming capacity:

1. Select repositories above their applicable allowance, starting with the
   greatest proportional excess (usage relative to allowance).
2. Within the selected repository and affected CI budget, release its oldest
   eligible logs or artifacts first. Use the run's timestamp, so retries and
   re-publication do not make old data look new.
3. Stop reclaiming from that repository when it reaches its protected share;
   continue with other borrowers only while more space is needed.
4. If no reclaimable excess remains, refuse new retention. Do not evict another
   repository's protected allocation to admit the new blob.

Normal age-based expiry still applies: CI retention is bounded by both age and
available capacity. Reject an individually inadmissible blob before evicting
anything. Capacity eviction must durably retire the affected CI retention
reason, so reconciliation does not immediately acquire the same blob again.
Other valid reasons, including release references and other repositories,
continue protecting shared bytes. Reclamation must use bytes actually freed;
removing one reason is not necessarily a physical storage saving.

CI eligibility needs an authorization decision tied to the repository and run,
not merely a CI event kind. Resolve the maintainer/coordinator/provider trust
relationship once and reuse a cached decision for that run's logs and artifacts.
Define revocation and cache invalidation before implementation. Also specify
shared-blob charging, deterministic eviction ties, zero-allowance behavior,
reservation accounting during concurrent admissions, and how existing
member/non-member pools fit within the hard overall cap.

Acceptance coverage must demonstrate borrowing spare capacity, reclaiming from
borrowers before protected shares, oldest-first selection, separation of logs
and artifacts, refusal when no excess is reclaimable, shared-blob protection,
and stable eviction across restart and reconciliation. Include concurrent
admissions and authorization invalidation. Configuration and metrics must make
protected shares, borrowed bytes, refusals, and eviction reasons visible.

## Related documentation

- [Architecture](architecture.md)
- [Repository Lifecycle](repository-lifecycle.md)
- [Purgatory Design](purgatory-design.md)
- [Defensive Measures](defensive-measures.md)
- [GRASP-02 Proactive Sync](grasp-02-proactive-sync.md)
