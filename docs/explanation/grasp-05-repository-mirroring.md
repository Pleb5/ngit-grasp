# GRASP-05 Repository Mirroring

A GRASP-05 mirror keeps a local copy of Git data and Nostr collaboration events.
A team can point clients at a mirror on its LAN to fetch from a nearby server.
The upstream repository announcement can continue to list the original hosts.

Operators choose repositories by maintainer, identifier, or source GRASP server,
or opt in to mirroring everything. With no selection mirroring is off. When selecting repositories, choose `only` for a dedicated mirror or
`alongside` to mirror while hosting listed repositories.

## How It Works

### Three Whitelist Formats

| Format | Example | Mirrors |
|--------|---------|----------|
| `<npub>` | `npub1alice...` | All repos from Alice |
| `<npub>/<identifier>` | `npub1bob.../linux` | Only Bob's linux repo |
| `<identifier>` | `bitcoin-core` | Any bitcoin-core repo (⚠️ any pubkey) |

**Configuration:**
```bash
# Specific repos (safest)
NGIT_MIRROR_WHITELIST=npub1torvalds.../linux,npub1satoshi.../bitcoin
NGIT_MIRROR_MODE=only

# All repos from trusted maintainers
NGIT_MIRROR_WHITELIST=npub1alice...,npub1bob...
NGIT_MIRROR_MODE=only

# Mirror everything (⚠️ storage risk)
NGIT_MIRROR_ALL=true
NGIT_MIRROR_MODE=only
```

### Validation Priority

The blacklist takes precedence. In dedicated mirror mode, announcements must match
the configured mirror selection. With `NGIT_MIRROR_MODE=alongside`, the
normal hosting policy also applies to announcements that list this service.

### Storage Model

Mirrored repos use the same directory structure as hosted repos:
```
<git_data_path>/
  npub1alice.../
    hosted-repo.git/     # Lists your service (writable)
    mirrored-repo.git/   # Whitelisted (selected for mirroring)
```

**No flags or metadata** - mirror status determined dynamically from config + announcement contents.

### Dedicated Mirror Mode

A dedicated mirror accepts only selected repositories (`NGIT_MIRROR_MODE=only`):
- Repository announcements are accepted according to the mirror selection
- Announcements can list other hosts
- NIP-11 document advertises `GRASP-05` support
- NIP-11 `curation` field indicates read-only sync scope:
  - `"Read-only sync of all repositories found on network"` (if `NGIT_MIRROR_ALL=true`)
  - `"Read-only sync of whitelisted repositories and maintainers"` (if whitelist configured)

### Full Sync

Mirrored repositories trigger complete GRASP-02 sync:
- ✅ Nostr events (PRs, issues, patches)
- ✅ Git data via purgatory
- ✅ Same validation as hosted repos

NIP-11 describes the relay’s mirroring policy. Clients that need a particular mirror must already know its endpoint.

## Security Considerations

### 1. Mirror-All Mode (Dangerous)

**Don't use `NGIT_MIRROR_ALL=true` unless:**
- You have unlimited storage/bandwidth
- You trust the relay network
- You've implemented monitoring

**Attack vector:** Anyone can publish announcements → unlimited storage consumption.

### 2. Identifier-Only Format (Risky)

```bash
NGIT_MIRROR_WHITELIST=bitcoin-core  # Matches ANY pubkey!
```

Malicious users can publish fake repos with popular identifiers. Use `<npub>/<identifier>` for high-value mirrors.

### 3. Npub Validation

The relay skips invalid npub entries with a warning and uses the remaining entries. A dedicated mirror needs at least one active selection to start.

## Operational Guide

### Start Small

```bash
# Day 1: One critical repo
NGIT_MIRROR_MODE=only
NGIT_MIRROR_WHITELIST=npub1torvalds.../linux

# Week 1: Add trusted maintainers
NGIT_MIRROR_WHITELIST=npub1alice...,npub1bob...

# Month 1: Consider popular identifiers (with monitoring)
NGIT_MIRROR_WHITELIST=npub1alice...,bitcoin-core
```

### Monitor Growth

Watch for:
- Storage consumption rate
- Purgatory git fetch failures
- Bandwidth usage spikes

### Whitelist Changes

**Current:** Static config - edit `.env`, restart server

**Future:** REST API for dynamic management (no restart)

## Comparison: Hosted vs Mirrored

| Aspect | Hosted (GRASP-01) | Mirrored (GRASP-05) |
|--------|-------------------|-------------------------------|
| Announcement must list you | ✅ Required | ❌ Whitelisted instead |
| GRASP-02 sync | ✅ Full sync | ✅ Full sync |
| Relay discovery | ✅ Listed in announcements | ❌ Not listed (passive sync) |
| NIP-11 supported_grasps | `["GRASP-01", "GRASP-02"]` | `["GRASP-01", "GRASP-05", "GRASP-02"]` |
| NIP-11 curation field | `null` | Describes mirror scope |
| Use case | Hosting workspace | Local or public read access |

## Related Documentation

- [Configuration Reference](../reference/configuration.md) - `NGIT_MIRROR_*` options
- [GRASP-05 Spec](https://gitworkshop.dev/danconwaydev.com/grasp/05.md) - Protocol specification
- [GRASP-02 Sync](./grasp-02-proactive-sync.md) - How sync works

---

_Part of the [ngit-grasp explanation documentation](./)_
