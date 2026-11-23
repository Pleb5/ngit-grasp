# grasp-audit changelog

## [Unreleased]

### Changed

- **Breaking CLI change.** Both `probe` and `audit` now take `--service`.
  Replace `--relay` or `-r` in existing commands. A bare address selects TLS.
  Use `http://` or `ws://` for a plaintext service.

### Fixed

- Hardened probes check the newest served repository on the selected service,
  including when its local clone URL follows an upstream URL or the repository
  is archived under the service’s canonical Git path.
- Ref comparison checks annotated tag objects and lightweight tag targets.
  Peeled entries in a state event no longer cause a false missing-tag failure.
- GRASP-01 Git checks preserve the service’s TLS scheme, port, and mount path.
