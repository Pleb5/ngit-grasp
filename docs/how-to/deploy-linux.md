# Deploy a static binary with systemd

Use this path for a conventional Debian, Ubuntu, Fedora, or other systemd Linux
server when containers are unnecessary. Build the portable binary on a Nix
build machine, then copy only the binary and service files to the server.

**Upgrading an existing installation?** First follow the
[maintenance checklist](maintain-relay.md). Keep its actual service account,
data paths, environment file, drop-ins, and relay identity. The installation
commands below are for a new service; do not overwrite a working deployment
with the examples.

## Build a pinned binary

From a clean checkout of the reviewed tag or revision:

```bash
nix build .#static
file result/bin/ngit-grasp
sha256sum result/bin/ngit-grasp
```

Record the full source revision as well as the artifact checksum, and verify
the checksum again after installation. `--version` alone does not distinguish
custom builds of the same release.

Copy `result/bin/ngit-grasp`, `deploy/systemd/ngit-grasp.service`, and
`deploy/systemd/ngit-grasp.env.example` to the server through your normal
authenticated deployment channel.

For the static artifact, the deployment host does not need Nix or Rust. It does
need Git and trusted CA certificates:

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates git
```

Use the equivalent packages on non-Debian distributions.

### Existing native build hosts

If an existing host already has a suitable native Cargo/Rust and system-library
toolchain, building the pinned checkout there is another option:

```bash
cargo build --locked --release --jobs 1 --package ngit-grasp --bin ngit-grasp
```

Use `target/release/ngit-grasp` (or the configured Cargo target directory) instead
of `result/bin/ngit-grasp`, and record and verify its checksum too. Build before
stopping the relay when capacity permits. A native build is not a verified
static or portable artifact and may require shared libraries at runtime; test
it on the target host rather than assuming it has the static package's properties.

## Install

```bash
getent group ngit-grasp >/dev/null || sudo groupadd --system ngit-grasp
id -u ngit-grasp >/dev/null 2>&1 || \
  sudo useradd --system --gid ngit-grasp --home-dir /var/lib/ngit-grasp \
    --create-home --shell /usr/sbin/nologin ngit-grasp
sudo install -Dm755 ngit-grasp /usr/local/bin/ngit-grasp
sudo install -Dm644 ngit-grasp.service \
  /etc/systemd/system/ngit-grasp.service
sudo install -Dm640 -o root -g ngit-grasp ngit-grasp.env.example \
  /etc/ngit-grasp/ngit-grasp.env
sudo install -d -m 0750 -o ngit-grasp -g ngit-grasp \
  /var/lib/ngit-grasp \
  /var/lib/ngit-grasp/git \
  /var/lib/ngit-grasp/relay
```

Edit `/etc/ngit-grasp/ngit-grasp.env` and set `NGIT_DOMAIN`.

If restoring an existing identity, install `.relay-owner.nsec` as mode `0600`
owned by `ngit-grasp` under `/var/lib/ngit-grasp`. Otherwise the first start
generates it there.

## Reverse proxy and TLS

Keep the service bound to `127.0.0.1:7334`. For Caddy, a domain-root virtual
host is:

```caddyfile
ngit.example.com {
    reverse_proxy 127.0.0.1:7334
}
```

Point DNS at the server and replace `ngit.example.com` in both Caddy and the
ngit-grasp environment file. Caddy preserves WebSocket upgrades automatically.

## Start and verify

On the server:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now ngit-grasp
sudo systemctl status ngit-grasp --no-pager
sudo journalctl -u ngit-grasp -n 50 --no-pager
```

From the repository checkout on the operator workstation:

```bash
scripts/verify-deployment.sh https://ngit.example.com
```

The service unit applies a restrictive umask, filesystem protection, private
temporary directory, empty capability set, and bounded five-minute shutdown.

## Upgrade and rollback

Build the new pinned binary before the outage where possible. Read
`CHANGELOG.md` and the linked migration guidance, then use the
[backup and verification checklist](maintain-relay.md) with the installation's
actual paths:

1. Stop the service gracefully and confirm that it exited successfully.
2. Take and verify a consistent snapshot of the full state, configuration, and
   relay identity; preserve the actual old executable as well.
3. Install the new binary, verify its checksum, and start the existing service
   without replacing its configuration with the sample unit or environment file.
4. Verify public endpoints, wait for both full integrity summaries from this
   invocation, and monitor restarts, CPU, disk headroom, and log growth.

An active process or passing endpoint verifier does not clear integrity
exceptions. If the release changed storage, restoring the old binary also
requires restoring its matching state snapshot, not overlaying old files onto
the migrated layout. Retain that pre-upgrade recovery point through later
hotfixes or cleanup.
