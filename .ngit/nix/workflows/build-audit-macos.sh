# Use Apple's compiler, SDK and linker so both slices run outside Nix.
# Keep the pinned Nix tools first and make Apple developer tools available to build scripts.
export PATH="$PATH:/usr/bin:/bin"
export SDKROOT
SDKROOT=$(/usr/bin/xcrun --sdk macosx --show-sdk-path)
export CC=/usr/bin/clang CXX=/usr/bin/clang++
export CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=/usr/bin/clang
export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER=/usr/bin/clang
export CARGO_HOME="$PWD/target/audit-archive-cargo"
export CARGO_TARGET_DIR="$PWD/target/audit-archive"
mkdir -p "$CARGO_HOME" "$CARGO_TARGET_DIR"
cp "$AUDIT_CARGO_VENDOR/config.toml" "$CARGO_HOME/config.toml"
export MACOSX_DEPLOYMENT_TARGET=11.0
for arch in aarch64 x86_64; do
  cargo build --locked --offline --release -p grasp-audit --bin grasp-audit --target "$arch-apple-darwin"
done

archive="grasp-audit-$AUDIT_VERSION-universal-apple-darwin"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$archive" "$NGIT_CI_OUTPUT_DIR/release"
binary="$stage/$archive/grasp-audit"
/usr/bin/lipo -create \
  "$CARGO_TARGET_DIR/aarch64-apple-darwin/release/grasp-audit" \
  "$CARGO_TARGET_DIR/x86_64-apple-darwin/release/grasp-audit" -output "$binary"
/usr/bin/lipo "$binary" -verify_arch arm64 x86_64
/usr/bin/otool -arch all -L "$binary" | awk '
  /^\t/ && $1 !~ /^\/(usr\/lib|System\/Library)\// {
    print "Non-system macOS dependency:", $1 > "/dev/stderr"
    exit 1
  }'
/usr/bin/codesign --force --sign - "$binary"
/usr/bin/codesign --verify --strict --all-architectures "$binary"
[[ $("$binary" --version) == "grasp-audit $AUDIT_VERSION" ]]
cp LICENSE "$stage/$archive/LICENSE"
tar --sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner \
  -C "$stage" -czf "$NGIT_CI_OUTPUT_DIR/release/$archive.tar.gz" "$archive"

# Exercise the actual archive on the native slice against a disposable service.
mkdir "$stage/extracted"
tar -xzf "$NGIT_CI_OUTPUT_DIR/release/$archive.tar.gz" -C "$stage/extracted"
export GRASP_AUDIT_TEST_BINARY="$stage/extracted/$archive/grasp-audit"
cargo test --locked --offline --target aarch64-apple-darwin -p ngit-grasp \
  --test audit_probe_state audit_release_cli_on_local_service -- --ignored --exact
