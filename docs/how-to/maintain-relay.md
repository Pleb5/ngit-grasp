# Maintain an existing relay safely

Use this checklist for upgrades, incident response, and repository retirement.
The goal is to preserve service identity and data, make narrowly scoped changes,
and distinguish a running service from a fully verified one. For a fresh
installation, start with the [deployment guides](deploy.md).

## Plan against the installation you actually have

- Identify the correct host, service account, executable, working directory,
  configuration sources, Git and relay data paths, and relay identity source.
  Do not assume they match the examples or another server's SSH alias.
- Preserve existing configuration and service overrides. Example units and
  environment files are starting points for new installations, not replacement
  configuration for upgrades. Inspect only the settings needed for the change;
  complete environment and service dumps may contain secrets.
- Record the reviewed source revision and the built and installed artifact
  checksums. A version string alone does not identify a custom build. Build and
  validate the candidate before the outage where possible, using a trusted
  toolchain; avoid changing the host's toolchain during an incident unnecessarily.
- Budget space for the build, a new backup, migration overhead, and continuing
  log growth on each affected filesystem. Existing free space is not a reason
  to leave logging unbounded.
- Make one operational change at a time, with an expected result and a stopping
  condition. A command supplied to an operator is not evidence it succeeded;
  record the observed output before proceeding to a dependent step.

## Keep a recoverable system, not just an old executable

1. Allow a graceful stop and confirm that the process exited successfully before
   an offline backup or maintenance operation. The supplied systemd unit allows
   five minutes for shutdown; check the effective setting on an older install.
   Do not routinely replace draining with a forced kill.
2. Capture the complete Git and relay state from the same point in time,
   including hidden files and recovery data. Stop the service for a portable
   file backup, or use a coordinated snapshot that provides equivalent
   consistency. A collection of thin repository views is not a complete backup.
3. Preserve the actual old executable, not merely a symlink to it, and the
   configuration and identity needed to run that snapshot. Keep secret-bearing
   backups private and preserve ownership and permissions needed for restoration.
4. Verify the backup is readable, record checksums, and test restoration in an
   isolated environment with the matching version. Checksums detect later
   changes; they do not prove that the backup contains everything needed.
5. Keep a fresh recovery point before later destructive maintenance without
   replacing the pre-migration backup. A binary/configuration-only hotfix backup
   is not a data snapshot. Keep an off-host copy as well: a backup on the same
   disk is not protection against losing that host or disk.

For a one-way storage migration, rollback requires the **matching old binary,
configuration, and complete pre-upgrade state**. Do not run an older binary
against migrated data or overlay old files onto the new layout. Follow the
[Git family storage upgrade guide](upgrade-git-family-storage.md).

## Verify availability, integrity, and sustained operation separately

| Check | What it establishes | What it does not establish |
| --- | --- | --- |
| Process is active, with no unexpected restarts | The service started and remains running | Migrations or background checks have all completed |
| Public deployment verifier passes | NIP-11, WebSocket upgrade, and metrics are reachable through the proxy | A successful Git push, event recovery, or authorization clearance |
| Full storage-integrity pass completes cleanly | Git object families and their views passed structural checks | Every ref is authorized by signed events |
| Full authorization-integrity pass completes without unresolved findings | No unhandled ref-authorization discrepancies were found in the checked views | Untested client workflows or future events will succeed |
| CPU, disk use, and log growth stay within budget after startup | The observed workload is operationally sustainable | A brief healthy sample guarantees long-term health |

Wait for **both terminal integrity summaries from the new process invocation**,
not just an HTTP response or a message saying a check started. A scoped check
clears only its selected identifiers. Keep outstanding exceptions explicit even
if the service is available.

Recheck effective settings after restart rather than relying on an edited file.
For example, verify the startup log's effective logging filter and the intended
repository blacklist. Inspect only named non-secret settings, not an entire
process environment. If write-path acceptance is required, arrange a separate
authorized test push and verify its resulting refs and events.

## Keep diagnostics bounded

Use `NGIT_LOG_LEVEL=info` for normal operation and when collecting the INFO-level
integrity summaries. Enable more verbose logging only for a targeted, time-limited
investigation. Confirm the effective filter after restarting.

On systemd hosts, this example selects only the running invocation and a recent
time window. Substitute the actual unit name. If the startup was earlier, use
an explicit small UTC window around that launch instead:

```bash
service=ngit-grasp.service
invocation=$(systemctl show "$service" -p InvocationID --value)

sudo timeout 10s journalctl -u "$service" \
  "_SYSTEMD_INVOCATION_ID=$invocation" \
  --since '10 minutes ago' --until now --utc --no-pager \
  --grep='Git (storage|authorization)-integrity startup pass completed' -n 20
```

`-n` limits returned messages, not the cost of searching a large history for
matches. Bound the invocation, time range, and command runtime as well. No
matching output, a timeout, or a journal read error is not a successful check;
nor does a journal error by itself establish Git or relay-database corruption.

During a log flood:

1. Save a small, private sample with timestamps and process identity before
   reducing verbosity. Separate peer failures from local failures rather than
   assuming the most visible message explains the incident.
2. Check CPU and log-size changes over a measured interval, not just lifetime
   average CPU or a single file size. Lower verbosity can protect disk space,
   but does not fix a process that keeps repeating work without making progress.
3. Check every log destination: journal, forwarded syslog/text files, container
   logs, and collectors. Journal suppression or retention limits do not bound
   another destination. Apply rotation and size budgets and alert on remaining
   disk headroom, especially when logs share a filesystem with persistent data.
4. If emergency space reclamation is needed, first contain the source and agree
   exactly which logs may be discarded. Clearing a shared system log also
   destroys other services' history. Preserve recovery backups and incident
   evidence; do not delete repositories or run Git garbage collection to make
   room for continuing log growth.

## Treat integrity findings as evidence, not deletion instructions

A manual-inspection finding means the checker could not establish a safe
automatic decision for that view or ref. It is not, by itself, proof of
corruption, an attack, or damage introduced by the upgrade.

- Record the exact owner, identifier, ref, target, and reason before changing
  anything. Storage summaries count families; authorization summaries count
  views, not individual problematic refs. Detailed output may be capped, so a
  suppression notice means the inventory is incomplete.
- Compare with the pre-change backup when investigating provenance. An unchanged
  ref proves it predates the operation; it does not prove authorization or that
  the Nostr metadata stayed unchanged.
- Distinguish a missing event from an event that exists but does not authorize
  this particular owner/repository coordinate. A shared project name or a
  maintainer listing alone is not enough. See the
  [authorization rules](upgrade-git-family-storage.md#upgrade).
- An empty public relay query is not a complete database or historical audit.
  Inspect the relevant signed events and deletion history; use an isolated copy
  or a stopped-service database inspection when needed, rather than opening
  live databases casually.
- Start with check-only tools and explicit production data paths, using the
  service account. Do not add `--repair`, weaken authorization, or publish new
  authorization events simply to make the warning count disappear.

## Retire an explicit repository scope

1. Agree on the exact **owner and identifier** for every view to retire, and
   list the views to retain. Test-looking names are not permission to delete;
   neither is an integrity warning.
2. Take a fresh consistent backup and inventory the current views, refs, pending
   work, and shared-storage dependencies. Thin views and historical archives
   can depend on shared objects: the absence of other live consumers does not
   prove a family is safe to erase. Do not move a thin view as if it were
   self-contained.
3. Preview the maintenance tool's actual scope. `cleanup-empty-repos` defaults
   to dry-run but has **no owner/identifier filter**: `--execute` acts on all
   candidates under the supplied data roots, and `--purge-orphans` extends that
   to non-empty orphan views. A global cleanup is not a targeted removal recipe;
   unrelated candidates in its report are not additional authorization to act.
4. Use the supported repository lifecycle where possible. For an orphan requiring
   offline intervention, stop the service and validate the exact paths before
   removing anything; never use an owner-wide wildcard for a named subset.
5. Decide whether future hosting of those coordinates should be blocked. A
   repository blacklist entry of `<npub>/<identifier>` is narrower than an
   entire owner or an identifier across all owners. It rejects announcements;
   do not assume it also removes an orphan directory with no announcement.
   Check restoration policy and verify the effective settings after restart.
6. Verify both sides of the change: retired views are absent, retained views and
   their refs remain, and the full integrity summaries contain only the
   explicitly outstanding exceptions. A lower warning count caused by retiring
   views is not evidence that their authorization metadata was repaired.

Report precisely what was removed. **Removing a live view is not erasing every
copy**: shared objects, holding archives, backups, and copies on other relays may
remain. Any permanent historical-data purge needs its own dependency and scope
review. See [repository lifecycle](../explanation/repository-lifecycle.md) for
retention and recovery behavior.

## Leave a short operational record

Record the installed revision/checksum, backup locations and verification,
changed settings, observed startup and integrity results, and any unresolved
exceptions. Keep secrets out. Separate completed actions from proposed commands
and distinguish availability from full integrity clearance. This is more useful
to the next operator than an unfiltered terminal transcript.
