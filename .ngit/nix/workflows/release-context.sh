# Shared by release commands before any build or publication effect.
case "$release_package" in
  ngit-grasp) tag_prefix=v; cargo_manifest=Cargo.toml ;;
  grasp-audit) tag_prefix=grasp-audit-v; cargo_manifest=grasp-audit/Cargo.toml ;;
  *) echo 'Unknown release package' >&2; exit 1 ;;
esac
case "${NGIT_CI_TRIGGER:-}" in
  push | manual) ;;
  *) echo 'Release jobs require a tag push or manual tag replay' >&2; exit 1 ;;
esac
[[ ${NGIT_CI_REF_TYPE:-} == tag && ${NGIT_CI_REF:-} == "refs/tags/$tag_prefix"* ]] || {
  echo "Release jobs require a refs/tags/${tag_prefix}* allocation" >&2; exit 1;
}
[[ ${NGIT_CI_COMMIT_SHA:-} =~ ^[0-9a-f]{40}$ ]] || { echo 'Missing allocated commit' >&2; exit 1; }
[[ $(git rev-parse HEAD) == "$NGIT_CI_COMMIT_SHA" ]] || { echo 'Checkout differs from allocation' >&2; exit 1; }
repo=nostr://npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/relay.ngit.dev/ngit-grasp
# Provider checkouts have no ambient remote or tag objects. Fetch only the
# requested tag and reject a moved tag before it can drive a release effect.
timeout 60 git fetch --no-tags --depth=1 "$repo" "$NGIT_CI_REF:$NGIT_CI_REF"
release_revision=$(git rev-parse "$NGIT_CI_REF^{commit}")
[[ $release_revision =~ ^[0-9a-f]{40}$ ]] || { echo 'Invalid release revision' >&2; exit 1; }
# A job rerun carries a manual trigger. Audit publication still requires the
# exact tagged checkout, including when just one publisher is retried.
if [[ $NGIT_CI_TRIGGER == push || (
      ${NGIT_CI_WORKFLOW_PATH:-} == .ngit/nix/workflows/release.yaml &&
      ${NGIT_CI_JOB_ID:-} == update-docs && $release_package == ngit-grasp ) || ( $release_package == grasp-audit &&
      ${NGIT_CI_WORKFLOW_PATH:-} == .ngit/nix/workflows/audit_release.yaml ) ]]; then
  [[ $release_revision == "$NGIT_CI_COMMIT_SHA" ]] || {
    echo 'Release tag differs from allocated commit' >&2; exit 1;
  }
  version=$(python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["package"]["version"])' "$cargo_manifest")
else
  [[ $release_package == ngit-grasp && ${NGIT_CI_WORKFLOW_PATH:-} == .ngit/nix/workflows/container_backfill.yaml ]] || {
    echo 'Historical source is allowed only by the container backfill workflow' >&2; exit 1;
  }
  # Backfill deliberately builds historical source using the current reviewed
  # workflow. Only the named tag's data and Dockerfile are taken from it.
  version=$(git show "$release_revision:Cargo.toml" | python3 -c 'import sys,tomllib; print(tomllib.loads(sys.stdin.read())["package"]["version"])')
fi
[[ $NGIT_CI_REF == "refs/tags/$tag_prefix$version" ]] || {
  echo "Release tag must match $cargo_manifest version" >&2; exit 1;
}
released_at=$(git for-each-ref --format='%(creatordate:unix)' "$NGIT_CI_REF")
[[ $released_at =~ ^[0-9]+$ ]] || { echo 'Missing release tag date' >&2; exit 1; }
export version repo released_at release_revision
