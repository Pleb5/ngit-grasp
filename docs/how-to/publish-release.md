# Publish releases with native Nix CI

All CI workflows and their support files live in `.ngit/nix/workflows/`.
`default.nix` groups commands by workflow and job; the root flake exports them
as `ngit-ci.commands`, so YAML selects each command by its job and step names. A `v*` tag push runs
`release.yaml`: a pure static-musl archive build and a container layout build,
followed by OCI publication, a pull-and-run verification, and NIP-82 publication.
The publisher copies the exact predecessor archive/layout; it does not rebuild
release products. The container builder preserves the repository Dockerfile
and `scripts/build-container-layout.sh`. Its base-image pulls retain that
Dockerfile's existing update policy.

Publisher and container jobs begin with explicit tool builds. Their closures
are shared through the provider cache before runtime commands start; credentials
are used only by the publisher step. These commands pin Git, Python, ngit, Cargo
and container tooling. The separate `release-ngit` input must support both release and container
publication; `checks.x86_64-linux.release-cli` verifies its required flags.
Checks and publishers share `.ngit/nix/workflows/release-ngit.nix`: on x86_64 Linux it installs
the SHA-256-pinned static v3.2.0 release archive, avoiding a lengthy LTO rebuild
in every fresh guest. The upstream source package disables its own tests, so
recompiling it added no CLI test coverage. Other platforms retain the pinned
source package. The archive pin trusts the upstream release build; it is not a
claim of locally reproduced binaries. Keep the archive version/hash and source
fallback revision aligned when updating this tooling.
Container build and verification jobs reuse the deployment test's job-owned
Docker daemon. They require a disposable root VM with the kernel facilities
listed in their workflow requirements, and clean up the daemon on exit.

Rust CI, archive builds, container builds and Cargo publication require at
least 4 GiB of guest RAM, including container verification.
These are provider-selection floors, not memory caps.

Review the provider summary at the top of the final job log when tuning these
minimums: observed guest RAM includes the guest OS, and swap activity or OOM
kills signal pressure. Compare cold dependency builds with cached runs and
leave headroom; a successful run alone does not measure peak memory.

Configure the repository `NGIT_PUBLISHER_NBUNKSEC` secret. Only the OCI and
NIP-82 publisher jobs request it, and pass its private
`$NGIT_CI_SECRETS_DIR/NGIT_PUBLISHER_NBUNKSEC` file directly to ngit. No secret
value enters a Nix derivation, output artifact, or command argument. The
existing `.ngit/release.yaml` and `.ngit/containers.yaml` retain the publication
metadata and relays. Both manifests list `https://relay.ngit.dev` first as the
primary Blossom server, followed by the existing replication servers. Archive
contents are reproducible with a fixed tar timestamp; the NIP-82 release date comes from the actual Git tag.

Every release command requires an explicit tag context and fetches that tag from
the Nostr repository. Ordinary tag pushes check the Cargo version and both
the checkout and peeled tag against the signed `NGIT_CI_COMMIT_SHA`. A moved tag fails before
publication. Branch or pull-request contexts cannot publish.

## Stable release checklist

1. Finish implementation changes and their changelog entries before the release
   commit. Run CI on the exact implementation commit and require successful Rust
   CI and container deployment checks; a successful push is not a CI result.
2. Prepare the final version commit: update `Cargo.toml`, the root package entry
   in `Cargo.lock`, and `nix/module.nix`; the flake derives its version from Cargo.
   Move Unreleased notes into a dated release section, with Security before
   Fixed and any operator security guidance under Security. Validate locked Cargo
   metadata, Nix module parsing, formatting, and the diff.
3. Prepare an annotated version tag and fast-forward the **local** `stable`
   branch to that same commit. Inspect branch/worktree state first; if `stable`
   has diverged, resolve that explicitly instead of forcing it. If further fixes
   are needed before publication, rerun CI and keep the release commit last.
4. When publication is authorized, push **all three refs**: `master`, `stable`,
   and the exact version tag. A tag push starts release publication.
5. Verify the remote branches and peeled tag point to the intended release
   commit, then check the release and crate publication workflows separately.
   Do not report publication complete just because Git accepted the refs.

On a release-prep branch, build the relay archive in CI at the version commit
before promoting it. The prep job retains the static Linux archive. Rust CI
and container deployment report their results separately.

```sh
ngit ci trigger "$coordinator" HEAD --workflow .ngit/nix/workflows/release_prep.yaml \
  --ref "refs/heads/$(git branch --show-current)" --json
```

For a new stable release, with a clean tree on `master` at the reviewed release
commit, replace `vX.Y.Z` with the version being released:

```sh
release_tag=vX.Y.Z
# Check local and remote branch state before preparing the refs.
git fetch origin
git status -sb
git worktree list
git tag -a "$release_tag" -m "ngit-grasp $release_tag"
git switch stable
git merge --ff-only master
git switch master

# All three must resolve to the same commit before publication.
git rev-parse master stable "${release_tag}^{commit}"

# Run only when publication is authorized.
git push origin master stable "refs/tags/$release_tag"
git ls-remote origin refs/heads/master refs/heads/stable \
  "refs/tags/$release_tag" "refs/tags/$release_tag^{}"
```

An annotated tag's direct ref identifies the tag object; compare its peeled
`^{}` result with the branch commit IDs. If the local tag was already prepared,
verify it instead of recreating it. Never move a published version tag. This is
one push invocation, not a guarantee of atomic updates across Nostr relays and
Git servers: inspect any partial failure and finish only the missing updates.

`stable` tracks the latest stable release commit, not subsequent development or
documentation commits on `master`. Prerelease tags do not advance `stable`.

## Update ngit-docs

After relay binary publication, the `update-docs` job uses the release
publisher to advance the stable relay reference and operator guides in
`ngit-docs`. The publisher must have maintainer access to that repository.
The job imports the exact final tag, builds the nsite, verifies both pins,
and pushes the generated changes to docs `main`. The docs site's own CI
publishes that commit. Prerelease and grasp-audit tags leave the relay
reference unchanged.

If docs main advances during validation, rerun `update-docs` on the relay
release result. A retry preserves a reviewed operator-docs pin for the
same release and skips a newer stable import.

## Manual container backfill

Replay `.ngit/nix/workflows/container_backfill.yaml` from a commit containing
this workflow with an explicit `refs/tags/v<version>` context. The current
reviewed command fetches only that historical tag, validates its Cargo version,
and extracts its source into the job's private workspace. It builds and
publishes only the exact OCI version tag, preserving `latest` and prerelease
aliases, then pulls and verifies the image. It does not publish a crate or
NIP-82 release.

This is the deliberate exception to ordinary release source matching: the
signed allocation commit supplies the workflow, tools and publisher while
the named historical tag supplies the Dockerfile and build context. A separate
predecessor provenance artifact records the version, ref, historical source
commit and allocation commit. The publisher refetches the tag and checks that
record before copying the layout and publishing. Historical source never
supplies the credentialed publisher code. Tags are neither moved nor created.

Crates.io publication remains independent; see
[publishing the crate](publish-crate.md). For nonpublishing validation run:

```sh
nix build .#checks.x86_64-linux.release-cli .#checks.x86_64-linux.release-scripts
```

These checks inspect CLI compatibility and exercise release guards, secret
handling and artifact fan-in using fake external commands. They do not publish
or perform a full Docker release run. Providers must allow enough predecessor
artifact bytes for the OCI layout (including extracted archive transport).

## Publish grasp-audit

Audit releases use `grasp-audit-v<version>`. Relay releases use `v<version>`.
For example, `grasp-audit-v0.3.0-rc.1` selects the audit workflow and its
`rc` channel. An audit release leaves the relay’s `stable` branch alone.

1. Before the first audit release, initialize or link the **grasp-audit**
   application under the release publisher’s identity. The pinned ngit CLI
   requires an explicit application when the repository already has a linked
   relay application. Use `ngit release app init --id grasp-audit --name grasp-audit
   --summary "GRASP service health and compliance checks" --platform linux-x86_64
   --license MIT` for a new application. Verify the linked identifier and
   owner with `ngit release app list --linked --json`. CI uses the same
   `NGIT_PUBLISHER_NBUNKSEC` secret as the relay release. Configure the
   repository's `CARGO_REGISTRY_TOKEN` with publish access to both workspace
   crates, since both workflows use that secret.
2. Set the version in `grasp-audit/Cargo.toml`, update the workspace
   `Cargo.lock`, and move the audit changelog’s Unreleased entries into a
   `## [<version>] - YYYY-MM-DD` section. Commit those changes.
3. Push the versioned candidate commit to a branch. Dispatch the
   [audit prep workflow](../../.ngit/nix/workflows/audit_release_prep.yaml)
   for that exact commit and branch. For example, from the candidate branch:

   ```bash
   candidate=$(git rev-parse HEAD)
   ngit ci trigger "$coordinator_npub" "$candidate" \
     --workflow .ngit/nix/workflows/audit_release_prep.yaml \
     --ref "$(git symbolic-ref HEAD)" --json
   ngit ci status "$candidate" --json
   ```

   Wait for the prep workflow's `ready` job to succeed. Linux builds static
   x86-64 and ARM64 archives. The Apple Silicon runner builds the universal
   archive, verifies its architectures, dependencies and signature, and runs
   the extracted binary. Both the x86-64 Linux and macOS jobs exercise the
   write probe, read-only probe and full audit against a disposable service.
   The Intel macOS slice is inspected; the Apple Silicon slice runs natively.
   Prep retains the three archives with their SHA-256 digests and source commit.
4. When publication is authorized, tag **the prepared commit**. For version
   0.3.0, with `candidate` set to the SHA from step 3:

   ```bash
   git tag -a grasp-audit-v0.3.0 "$candidate" -m "grasp-audit 0.3.0"
   git push origin refs/tags/grasp-audit-v0.3.0
   ```

The [audit publisher](../../.ngit/nix/workflows/audit_release.yaml) uses the
retained prep for that commit. It checks the remote tag, crate version,
prepared commit and digest of each archive before publishing through NIP-82.
If the candidate changes or its retained artifacts expire, repeat manual prep
on the intended commit before tagging it.

The tag starts two jobs after `prep.ready`. Job `publish` publishes the ngit
binaries and job `publish-crates` publishes the tagged `grasp-audit` crate to
crates.io. After the workflow concludes, retry just the failed job using the
audit release workflow result from `ngit ci status <tag> --json`:

```bash
ngit ci rerun "$coordinator_npub" "$release_result" --job publish-crates
ngit ci status "$tag" --watch
```

Use `--job publish` for the ngit publisher.
