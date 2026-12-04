{ pkgs, rustToolchain, version, ngit }:
let
  tools = [ pkgs.git pkgs.coreutils pkgs.python3 ngit ];
  packageContext = package: "release_package=${package}\n" + builtins.readFile ./release-context.sh;
  context = packageContext "ngit-grasp";
  command = name: inputs: text: pkgs.writeShellApplication {
      inherit name;
      runtimeInputs = tools ++ inputs;
      text = context + text;
  };
  cratesCommand = name: text: pkgs.writeShellApplication {
    inherit name text;
    runtimeInputs = tools ++ [ rustToolchain pkgs.stdenv.cc pkgs.pkg-config pkgs.openssl ];
    runtimeEnv.PKG_CONFIG_PATH = "${pkgs.openssl.dev}/lib/pkgconfig";
  };
  cratesToolchainCheck = cratesCommand "check-crates-toolchain" ''
    printf 'fn main() {}\n' > main.rs
    rustc main.rs -o rust-check
    ./rust-check
    printf '#include <openssl/crypto.h>\nint main(void) { return OpenSSL_version_num() == 0; }\n' > main.c
    read -r -a openssl_flags <<< "$(pkg-config --cflags --libs openssl)"
    cc main.c "''${openssl_flags[@]}" -o native-check
    ./native-check
  '';
  provenance = ''
    python3 - <<'PYTHON'
import json, os
from pathlib import Path
Path(os.environ["NGIT_CI_OUTPUT_DIR"], "provenance.json").write_text(json.dumps({
    "tag": os.environ["NGIT_CI_REF"],
    "version": os.environ["version"],
    "source_commit": os.environ["release_revision"],
    "workflow_commit": os.environ["NGIT_CI_COMMIT_SHA"],
}))
PYTHON
  '';
  containerCommand = name: workload: import ./ci-container.nix {
      inherit pkgs version name;
      extraInputs = tools ++ [ pkgs.gnutar ];
      workload = context + workload;
  };
in {
  tools = pkgs.linkFarm "ngit-grasp-publisher-tools"
    (map (tool: { name = tool.name; path = tool; }) tools);
  commands = {
    release-container = containerCommand "ngit-grasp-release-container" ''
      [[ $NGIT_CI_TRIGGER == push ]] || { echo 'Use container backfill for manual runs' >&2; exit 1; }
      scripts/build-container-layout.sh "$version" "$release_revision" "$NGIT_CI_OUTPUT_DIR/layout"
      ${provenance}
    '';
    backfill-container = containerCommand "ngit-grasp-backfill-container" ''
      [[ $NGIT_CI_TRIGGER == manual ]] || { echo 'Backfill requires a manual run' >&2; exit 1; }
      source_directory=$(mktemp -d "$TMPDIR/backfill-source.XXXXXX")
      git archive "$release_revision" | tar -xf - -C "$source_directory"
      CONTAINER_CONTEXT="$source_directory" CONTAINER_EXACT_ONLY=true \
        scripts/build-container-layout.sh "$version" "$release_revision" "$NGIT_CI_OUTPUT_DIR/layout"
      ${provenance}
    '';
    verify-container = containerCommand "ngit-grasp-verify-container" ''
      scripts/verify-published-container.sh "$version"
    '';
    update-docs = command "ngit-grasp-update-docs" [ pkgs.nodejs pkgs.nix pkgs.bash pkgs.diffutils pkgs.cacert ] ''
      exec python3 ${./update-docs.py}
    '';
    publish-container = command "ngit-grasp-publish-container" [] (builtins.readFile ./publish-container.sh);
    publish-release = command "ngit-grasp-publish-release" [] (builtins.readFile ./publish-release.sh);
    prepare-audit = pkgs.writeShellApplication {
      name = "grasp-audit-prepare-release";
      runtimeInputs = [ pkgs.python3 pkgs.git ];
      text = "python3 ${./audit-archives.py} prepare";
    };
    publish-audit = pkgs.writeShellApplication {
      name = "grasp-audit-publish-release";
      runtimeInputs = tools;
      text = packageContext "grasp-audit" + ''
        python3 ${./audit-archives.py} verify
      '' + builtins.readFile ./publish-release.sh;
    };
    publish-audit-crates = cratesCommand "grasp-audit-publish-crates"
      (packageContext "grasp-audit" + builtins.readFile ./publish-crates.sh);
    publish-crates = cratesCommand "ngit-grasp-publish-crates"
      (context + builtins.readFile ./publish-crates.sh);
  };
  checks.release-cli = pkgs.runCommand "ngit-grasp-release-cli-check" {
    nativeBuildInputs = [ ngit ];
  } ''
    # Parse the publisher invocations. A trailing --help exits before signing.
    ngit release publish 1.0.0 --repo origin --manifest .ngit/release.yaml \
      --channel main --tag v1.0.0 --commit 0000000000000000000000000000000000000000 \
      --released-at 1 --nbunksec-file unused --defaults --repo-relay-only --json --help >/dev/null
    ngit container publish ngit-grasp --repo origin --manifest .ngit/containers.yaml \
      --nbunksec-file unused --defaults --repo-relay-only --json --help >/dev/null
    mkdir -p "$out"
    ln -s ${ngit} "$out/ngit"
  '';
  checks.release-scripts = pkgs.runCommand "ngit-grasp-release-script-tests" {
    nativeBuildInputs = [ (pkgs.python3.withPackages (p: [ p.pyyaml ])) pkgs.bash pkgs.git pkgs.coreutils ];
  } ''
    python3 ${./release-tests.py} ${./.} ${../../grasp-audit-release.yaml}
    touch "$out"
  '';
  checks.crates-toolchain = pkgs.runCommand "ngit-grasp-crates-toolchain-check" {} ''
    env -i HOME="$TMPDIR" TMPDIR="$TMPDIR" \
      ${cratesToolchainCheck}/bin/check-crates-toolchain
    touch "$out"
  '';
}
