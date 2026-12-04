# grasp-audit changelog

## [Unreleased]

### Changed

- Update the Nostr SDK minimum to 0.45.7 and refresh the audit CLI's locked dependencies.

## [0.3.0] - 2026-11-23

### Added

- Binary release archives for Linux ARM64 (static musl) and macOS 11 or later
  (one universal binary for Apple Silicon and Intel), alongside Linux x86-64.

### Changed

- Both commands now require a TLS-enabled, publicly addressed service by
  default. WebSocket, HTTP and Git share the same pinned destination.
  Remove `--harden-network` and use `--local` for loopback fixtures.
- Removed the unused `audit --git-data-dir` option. The audit checks the
  selected service through its network interfaces.
- **Breaking CLI change.** Both `probe` and `audit` now take `--service`.
  Replace `--relay` or `-r` in existing commands. A bare address selects TLS.
  Use `--local` with `http://` or `ws://` for a plaintext loopback service.

### Fixed

- The probe checks the latest announced repository at its canonical Git route
  under the selected service mount, including archived repositories. Read-only
  runs no longer prepare a local Git repository.
- Both probe modes validate NIP-11 JSON and Git packet framing. Failed or
  incomplete Nostr queries are reported separately from empty results. Write
  probes read back the signed announcement and state after pushing.
- The audit checks capability tokens, observes subscription closure, requires
  acknowledgements for event rejection, and verifies filtered Git object
  transfer. Capability-dependent requirements report a skip when inapplicable.
- HTTP reads and Git subprocess output have byte limits. Git commands have
  deadlines and terminate their helpers on timeout. Fixture writes replace
  untrusted checkout entries, and terminal diagnostics handle Unicode safely.
- Ref comparison checks annotated tag objects and lightweight tag targets.
  Peeled entries in a state event no longer cause a false missing-tag failure.
- GRASP-01 Git checks preserve the service’s TLS scheme, port, and mount path.
