# Test fair Blossom budgets on a production canary

Use two disposable repositories owned by a test signer and explicitly listed in
`NGIT_BLOSSOM_SYNC_WHITELIST`. Enable the budget policy only on the canary relay.
Keep the dedicated keeper key and retention index across deployment and restart.

First run the local relay/ditto integration regression from the development shell:

```sh
nix develop -c env NGIT_REQUIRE_BLOSSOM_TEST_SERVERS=1 cargo test --test blossom_relay
```

The test named
`fair_ci_budgets_verify_provenance_evict_old_borrowing_and_survive_restart`
creates real signed maintainer requests, coordinator attestations and provider
results, and exercises actual keeper ownership through relay restart.

## Small production policy

Use the following policy with exactly two opted-in repositories:

```toml
total_bytes = 307200
member_bytes = 102400
non_member_bytes = 0
log_bytes = 102400
artifact_bytes = 102400

[default_share]
logs = 40960
artifacts = 40960
```

This gives each category 100 KiB, with a protected 40 KiB CI share per repository.
A five-second retention tick makes the rehearsal quicker. The keeper must report
sizes for these small test blobs: upload them first using the allowed test signer.
Unknown-size admissions reserve their class cap and will not fit this tiny policy.

Start with no keeper-owned blobs. Use distinct contents for each upload and
verify the downloaded bytes against their SHA-256. Publish a signed standing
Service Request from the repository maintainer to a disposable coordinator key
for each repository. For each test run, publish a provider Job Result containing
its repository, commit, workflow, job, run pointer and blob URL, followed by a
coordinator Workflow Result quoting that exact result and the maintainer request.
Use distinct run IDs and increasing `queued_at` timestamps. Keep ephemeral keys
in memory until cleanup; evidence files need only public signed events.

Wait for observable keeper-list or metric conditions with bounded deadlines at
each step. Relay acceptance alone does not prove retention.

| Step | Expected keeper behavior |
| --- | --- |
| A logs: 40, then 10, then 20 KiB; B logs: 10 KiB | All four blobs retained; A borrows 30 KiB |
| B adds a 30 KiB log | A's 10 KiB log loses keeper ownership; A's 40 KiB blob cannot be selected because removing it would cross its share |
| Repeat the same sizes in the artifact category | Artifact pressure leaves the four remaining logs unchanged |
| Also reference A's 10 KiB artifact from a maintainer-authored issue before causing pressure | Its CI reason is retired, but the issue preserves keeper ownership |
| Restart the relay and replay the evicted log event | Charges rebuild and the retired log stays unowned |

After the shared-artifact step, `ngit_blossom_budget_bytes` should report
102400 bytes for `ci_log`, 102400 for `ci_artifact`, 10240 for `member`, and
215040 for `physical`. A category charge describes its admitted reasons, while
physical usage includes the artifact now protected only by the issue.

Delete disposable provider results, coordinator results, requests and issues
using their respective signers. Wait until the keeper list contains none of the
test hashes and budget charges return to zero, then release the test uploader's
ownership as well. Preserve production keys, indexes and unrelated repositories.

## Recorded acceptance

On 2026-10-30, implementation commit `c22eec4b` passed this rehearsal against the
real ditto-blossom keeper on `ngit.danconwaydev.com`, using `ngit-blossom-smoke`
and `ngit-blossom-control`. Both category caps reached exactly 100 KiB; shared
physical usage was 210 KiB. The oldest eligible borrowed log was evicted, the
issue-protected artifact remained owned, restart/replay preserved the eviction,
and cleanup released all disposable keeper claims.

The deployment changed only the canary relay service. Other relay instances and
the CI coordinator retained their existing configuration. The budget policy is
still opt-in; see [configuration and limits](../reference/configuration.md#fair-ci-budgets).
