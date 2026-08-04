# Migrate Pre-1.2 Deletion Tombstones

ngit-grasp 1.2 stores NIP-09 requests in a dedicated tombstone database. Older
versions relied on private LMDB tombstone tables that the 1.2 lifecycle code
cannot read. Run this one-time utility before starting 1.2 against an existing
relay database.

The utility copies actionable kind-5 events into the new tombstone database. It
does not replay deletion cascades, archive Git repositories, or remove live data.

## 1. Build The Utility

```bash
cargo build --release --example migrate_deletion_tombstones
```

## 2. Stop And Back Up The Relay

Stop the systemd service and back up the complete relay and Git data directories.
Do not run execute mode while the relay has either LMDB open.

## 3. Preview The Migration

```bash
./target/release/examples/migrate_deletion_tombstones \
  --relay-data-path /path/to/relay-data
```

Review the number of historical and actionable requests.

## 4. Execute

```bash
./target/release/examples/migrate_deletion_tombstones \
  --relay-data-path /path/to/relay-data \
  --execute
```

The command is idempotent. It is safe to rerun while the relay remains stopped.

This utility migrates NIP-09 kind-5 requests only. Audit NIP-62 kind-62 events
separately before upgrading a relay that has previously accepted vanish requests.
