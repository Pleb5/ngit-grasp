# Fair CI retention budgets

Status: implemented and production-canary tested, following the agreed
[budget scope](blossom-retention-design.md#follow-up-fair-ci-budgets-with-borrowed-capacity).
The original merged retention implementation supplies the lifecycle and keeper machinery.

Implementation: the pure planner, durable admission and eviction records,
relay configuration, CI authorization and periodic admission are implemented.
Memory, LMDB and fake-server tests cover shared charges, protected shares,
release uncertainty, replay, restart and concurrent admission. The [production rehearsal](../how-to/test-blossom-budgets.md) passed on
2026-10-30, including cleanup.

### Implementation decisions

- `NGIT_BLOSSOM_BUDGET_FILE` opts in to finite physical, member, non-member,
  log and artifact caps. The two ordinary categories directly partition the
  non-CI allowance; no redundant `N` setting is needed. Exact-coordinate
  defaults and overrides are validated against the repository allowlist.
- Admission first uses keeper HEAD, previously verified index size, or the
  event's declared size. Otherwise it probes at most three authorized source
  URLs for Content-Length, with a five-second total deadline and the normal
  source rate limits. Timeout/rate contention defers the attempt. If no source
  supplies a size, the existing class-cap fallback remains. Source/event sizes
  are hints, not verified blob sizes: the durable admission estimate also bounds
  the transfer reservation, and a reservation below the class cap forces a
  bounded, hash-verified download before upload. A false small hint cannot
  make the keeper download an unbounded mirror. This avoids reserving 64 MiB
  for tiny logs or 1 GiB for tiny manifests merely because the local keeper
  does not yet have them. It does not clear prior capacity-eviction records.
- Planning runs on a read snapshot, outside the serialized writer. A generation
  check validates it before the writer commits admitted scopes or victim groups.
  Physical capacity is not credited until release confirmation. Pending releases
  prevent an admission from retiring additional batches to replace promised space.
- Selection scans at most 8,192 actively charged hashes and plans at most 64
  victims. A tick performs at most eight sequential admission attempts. Larger
  snapshots defer new admission; infeasible/oversized plans refuse atomically.
  Lifecycle work continues. This conservative first implementation uses bounded
  snapshots rather than a resumable ordered victim index; larger installations
  need that follow-up before enabling budgets. Refusal is retried through the
  persisted pending-reference scan, not a permanent event rejection.
- Explicit `logs` tags determine log classification, including extensionless
  URLs. Artifacts/manifests use the artifact category regardless of MIME. A hash
  tagged both ways in one event uses the artifact category. Size verification
  preserves this classification.
- Live provider output needs a coordinator allocation with matching provider,
  repository, commit, workflow, job and run, plus a maintainer's manual trigger
  or the workflow's frozen standing-service request. A signed final workflow
  result can instead vouch for its exact quoted provider job result. This is
  necessary because ngit-ci does not require expired allocation/progress events
  to remain available for completed results. Automatic runs without a maintainer
  grant remain ineligible for CI retention.
- Positive delegation and per-event negative/positive caches each have at most
  4,096 entries, expire after 60 seconds, and invalidate on accepted membership
  or CI control events. Database evidence queries are limited to 64 candidates.
  Every incoming signed event still has its binding checked. Persisted proof
  identity permits recovery; a short-lived authorization timestamp gates new
  admission. A stop blocks new admissions under the closed request, including
  late results, while already admitted history keeps its finite lifecycle.
- The first verified coordinator run age (`queued_at`, otherwise proof creation)
  is persisted and cannot be refreshed by later progress or final results.
  Capacity tombstones use repository/category/run/hash. They and run identities
  currently have no garbage collection: source-event replay can otherwise
  resurrect evictions. Their permanent retention is an explicit metadata cost;
  a future historical admission cutoff is required before safe compaction.
- Category/physical usage and admission decisions have fixed-label metrics.
  Detailed charges and provenance remain in the durable index; a user-facing
  repository diagnostic command and richer release/borrow counters remain a
  follow-up. Lowered caps block new admission and pressure-driven reclamation
  proceeds when admission is requested; this version does not proactively delete
  history solely because the operator lowered a cap.

The sections below preserve the policy and acceptance rationale. These decisions
supersede proposed mechanisms where explicitly noted. See the
[configuration reference](../reference/configuration.md#fair-ci-budgets) for the
supported configuration and operational limits.

## Objective and boundaries

Repositories explicitly opted into Blossom retention may borrow unused storage
for CI history. When capacity is scarce, reclaim borrowers' oldest eligible CI
data before refusing a new retention request. A busy repository must not consume
another repository's protected share. Logs and artifacts have separate budgets.

Keep the existing repository allowlist. Do not introduce subscriptions, billing,
per-author rate allowances, or a new upload service. Keep existing class age
limits and per-blob caps. Capacity eviction applies only to authorized CI reasons;
release assets and ordinary attachments are not eviction candidates.

## Budget hierarchy

Proposed configuration has a hard overall retained-byte cap `H`, hard CI log and
artifact caps `L` and `A`, and a non-CI cap `N`, with `L + A + N <= H`.
The existing member/non-member limits become subdivisions of `N`; CI authorization
selects the CI budget independently of the provider's maintainer status. Require
the member and non-member limits to sum to at most `N`. No borrowing between these
three categories in this increment: artifacts cannot consume log capacity, and
ordinary attachments cannot consume the CI reservation.

Each opted-in repository has log and artifact protected shares `s[r,log]` and
`s[r,artifact]`. Their sum is its CI allowance; these are soft limits, not hard
admission ceilings. Require each category's repository shares to sum to at most
its hard category cap. Configuration rejects overcommitted shares. Repository
addition or budget reduction must pass the same validation.

Use default shares plus exact-coordinate overrides, without deriving eligibility
from the presence of an override. Zero means no protected capacity in that
category, but permits borrowing if the repository remains opted in. Finite caps
are mandatory when this policy is enabled; zero must not silently mean unlimited.
Precise option names and defaults must be finalized before implementation and
updated together in code, configuration reference, NixOS module and env example.

These are keeper-retention budgets, not filesystem quotas. Unowned uploads,
temporary transfer files and other applications require separate disk headroom.

## Accounting and shared bytes

Maintain distinct counters; do not derive physical usage by summing repository
usage:

| Counter | Charge |
| --- | --- |
| Overall physical bytes | Each keeper-owned hash once, including uncertain releases and discovered strays |
| Category logical bytes | Each hash once per category with an admitted reason |
| Repository/category logical bytes | Full hash size once per distinct repository/category with an admitted reason |
| Reserved bytes | Additional worst-case charge needed by an in-flight admission, deduplicated per hash and scope |

Logical double charging across categories is deliberate and conservative. It
prevents a CI artifact from becoming exempt from CI limits merely because a
release also references it. Actual disk usage can be lower than the sum of
category charges. Repeated events within one repository/category do not charge
the same hash repeatedly. Other repositories cannot dilute a repository's charge
by adding references to its blob.

Use verified keeper size when available. Otherwise reserve the applicable
per-blob cap, as current admission does. Unknown size is not zero. A discovered
stray counts against `H` even when it cannot be assigned to a category. Failed
releases retain physical charges until ownership is confirmed absent.

## Eviction selection

Admission checks the affected category and `H`, including outstanding
reservations. Existing expiry and unwanted-ownership cleanup run before capacity
eviction. Reject an individually impossible admission before changing any reasons.

When a category needs space, consider only borrowers in that category. Under
overall physical pressure, consider both CI categories. Rank borrowers by
`usage / share`, highest first, using checked integer comparisons rather than
floating point. Nonzero usage with zero share ranks first. Break equal ratios by
repository coordinate, then category. Recompute ranking after each planned victim.

For the selected borrower, order candidate groups by immutable run creation time,
then run identifier, then hash. A candidate group contains the repository/category
reasons for a hash. Multiple references must be evaluated together: removing one
event while a sibling still protects the same hash does not reduce its charge.
For a hash shared by several runs, use the newest remaining run time so an older
run cannot cause fresh history to be selected as old. Retries of one run reuse its
original time. Event arrival order and replay must not refresh it.

Retire a group only if its removal leaves that repository at or above its share.
Blob indivisibility can leave some excess unreclaimable; protected shares are not
permission to evict a large blob that crosses below the share. Skip such a group
and continue searching. Limit selection work per scheduler tick and resume using
a durable cursor; event acceptance never performs this scan or network I/O.

Logical reclamation and physical reclamation differ. For category pressure, a
plan must remove every admitted reason in that category for a hash before counting
category space as reclaimed. For physical pressure, all remaining reasons must
be eligible victims, with no protected repository, release, or ordinary attachment
reason. Do not retire unrelated reasons when no feasible plan can free the needed
capacity. If shared references require several borrowers to release a hash, plan
and validate that group atomically against every affected share.

If no feasible excess remains, refuse the new retention request. The event itself
remains accepted. In particular, this increment does not evict protected history
merely to replace it with a newer run. Existing age-based expiry still frees it.

## Admission transaction and recovery

Extend the index's serialized writer and durable reservation mechanism; do not
implement independent check-then-increment counters around network requests.

1. Resolve eligibility, category, size estimate and immutable run identity.
2. Under the writer, calculate additional charges and either reserve immediately,
   record a refusal, or persist a feasible reclamation plan plus admission intent.
3. Mark victim reasons capacity-evicted and enqueue releases. This removes their
   logical eligibility, but does not credit physical bytes before release succeeds.
4. Run server operations outside the writer. Recheck current reasons and ownership
   generation before release; a new valid reason must cancel an unsafe deletion.
5. Once sufficient space is confirmed, atomically reserve it for the pending
   admission, then retain. Pending admissions cannot all spend promised space.
6. On restart, replay intents, release work and reservations idempotently. A failed
   release leaves admission pending or refused; it never creates fictional space.

Store capacity eviction separately from authoritative event lifecycle state.
Persist an eviction record keyed by repository, category, run and hash, including
reason and policy generation. Replaying an event, re-signing the same run result,
backfill, reconciliation, or a larger budget must not silently resurrect evicted
history. A genuinely new authorized run can create a new reason for the same hash.
Do not prune these records while source events can reconstruct the retired reason;
retention and compaction of this metadata need an explicit bounded strategy.

## Cached CI authorization

The current extractor recognizes CI event shapes; that is not proof that an author
may spend a repository's CI budget. Admission needs a separate authorization
resolver. Its positive result is scoped to repository, coordinator, run identity,
allocation and provider where applicable, plus the validated evidence and authority
generation. Verify each incoming event's signature and binding to this scope even
when the expensive authorization decision is cached.

For provider-authored results and progress, validate the coordinator's signed
allocation and its selected provider, repository, commit, workflow and run links.
For coordinator-authored output, validate the coordinator's authority for that run.
A standing Service Request and a one-shot Manual Trigger are different proofs;
neither a provider advertisement nor a self-asserted repository tag grants access.
Use ngit-ci's existing protocol semantics and fixtures, not a second interpretation
of the same event graph. Unsupported or incomplete proof stays pending/refused for
retention; it must not fall back to an ordinary attachment pool to bypass CI checks.

Proposed revocation rule: explicit repository opt-out or loss of hosting ends
reasons immediately through the existing lifecycle path. A Service Stop prevents
new runs under that standing authorization, but does not retroactively invalidate
already admitted runs or their finite history. In-flight late results must remain
bound to their original allocation. Maintainer/coordinator authority changes
invalidate admission cache entries and require revalidation before admitting more
bytes. Historical admitted reasons retain their original finite deadlines unless
an explicit revocation rule applies; a transient evidence-fetch error is not proof
of revocation and must not trigger mass deletion.

Bound resolver concurrency, evidence size, cache entries and negative-cache retry
frequency. Persist positive evidence identities for restart recovery; live authority
freshness must be re-established before new admissions. Finalize the exact accepted
proof paths, freshness limits, and explicit revocation behavior against ngit-ci
before writing the resolver. The implemented proof paths and freshness limits are recorded above.

Before each admission tick, the relay peeks at the next bounded admission page
and the next owned, incomplete manifest, then refreshes those events' scope and
CI authorization. Discovery includes expired
authorization leases, but admission still requires a current lease. The ordinary
lifecycle census uses event-ID order while admission uses blob-hash order; relying
on their independent walks to overlap within a 60-second lease can indefinitely
delay eligible blobs. The peek does not advance the admission cursor, and retains
the existing scan-page and eight-hash admission bounds, plus at most one manifest
parent. Manifest selection and child insertion still require fresh authority;
retaining a parent must not leave its children waiting for unrelated census order.
Deleted, ineligible or revoked
references remain subject to the normal lifecycle and authorization checks.

## Migration, visibility and delivery

Roll out behind explicit budget-policy enablement. Build a versioned derived
accounting view from existing references while retention admissions are gated;
continue recording lifecycle changes and apply them before activating the view.
Do not treat every previously recognized CI event as authorized during migration.
Retain existing bytes conservatively while proof is unresolved, count them against
the hard physical cap, and deny additional admissions when necessary. A lowered
cap may start over budget: reclaim eligible excess in bounded work, then report
unreclaimable excess without deleting protected reasons. Rollback to a binary that
does not understand eviction records must be disallowed or have retention disabled.

Expose physical usage, category usage, pending-release bytes, reservations,
borrowed bytes, refused admissions and eviction counts/reasons. Avoid unbounded
per-repository Prometheus labels; provide bounded diagnostic output for individual
repository shares, charges, selected victims and authorization state.

Deliver independently reviewable changes in this order:

1. Finalize authorization semantics and configuration, with concrete examples.
2. Versioned accounting, rebuild/migration and invariant tests on both backends.
3. Cached CI authorization and extraction bindings with real signed fixtures.
4. Deterministic eviction planning, durable records and reservation/release recovery.
5. Relay integration, all four configuration sources, diagnostics and rollout docs.
6. Production canary with two opted-in repositories and deliberately small budgets.

## Acceptance examples

With a 100 MiB log cap and two 40 MiB repository shares, A may use 70 MiB while
B uses 10 MiB. If B needs 30 MiB more, reclaim at least 10 MiB of eligible oldest
A history before admitting it. A stays at or above 40 MiB. If A's only candidate
is a 40 MiB blob, removing it would leave A at 30 MiB: refuse rather than violate
its share. If the candidate is also protected by a release, do not credit physical
space for removing only A's CI reason.

Test these examples plus zero shares, equal-ratio ties, cross-repository shared
hashes, cross-category hashes, unknown sizes, concurrent admissions, release
failures, newly arriving references during eviction, restart at every durable
transition, replay/backfill, same-run retries, new-run reuse, authorization changes,
and configuration changes. The canary must prove that A's borrowing cannot evict
B's protected history and that artifact pressure cannot evict logs.
