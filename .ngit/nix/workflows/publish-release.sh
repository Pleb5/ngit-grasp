[[ $NGIT_CI_TRIGGER == push ]] || { echo 'NIP-82 publication requires a tag push' >&2; exit 1; }
mkdir -p dist
copy_archive() {
  local job=$1 archive="$release_package-$version-$2.tar.gz"
  cp "${NGIT_CI_INPUTS:?}/$job/artifacts/release-archive/$archive" "dist/$archive"
}
copy_archive archive x86_64-unknown-linux-musl
case "$release_package" in
  ngit-grasp) manifest=.ngit/release.yaml ;;
  grasp-audit)
    manifest=.ngit/grasp-audit-release.yaml
    copy_archive linux-arm64 aarch64-unknown-linux-musl
    copy_archive macos universal-apple-darwin
    ;;
esac
if [[ $version == *-* ]]; then
  prerelease=${version#*-}
  channel=${prerelease%%[.+]*}
else
  channel=main
fi
ngit release publish "$version" --repo "$repo" \
  --manifest "$manifest" --channel "$channel" \
  --tag "${NGIT_CI_REF#refs/tags/}" --commit "$NGIT_CI_COMMIT_SHA" \
  --released-at "$released_at" \
  --nbunksec-file "${NGIT_CI_SECRETS_DIR:?}/NGIT_PUBLISHER_NBUNKSEC" \
  --defaults --repo-relay-only --json
