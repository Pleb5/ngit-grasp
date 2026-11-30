{ pkgs, rustToolchain, src, version, craneLib, ngit, blossomServer ? null, referenceBlossomServer ? null }:
let
  ci = import ./ci.nix { inherit pkgs rustToolchain src version craneLib blossomServer referenceBlossomServer; };
  release = import ./release.nix { inherit pkgs rustToolchain version ngit; };
in {
  checks = release.checks;
  dependencies = ci.dependencies;
  publisher-tools = release.tools;
  container-tools = pkgs.linkFarm "ngit-grasp-container-tools" [
    { name = "daemon"; path = ci.container; }
    { name = "release-context"; path = release.tools; }
  ];
  commands = {
    rust_ci.rust = ci.commands;
    container_deployment.container-deployment.test = ci.container;
    release = {
      update-docs = release.commands.update-docs;
      container.build = release.commands.release-container;
      publish-container.publish = release.commands.publish-container;
      verify-container.verify = release.commands.verify-container;
      publish-release.publish = release.commands.publish-release;
    };
    audit_release.publish.publish = release.commands.publish-audit;
    audit_release.publish-crates.publish = release.commands.publish-audit-crates;
    audit_release_prep = {
      tests.test = ci.auditTests;
      ready.collect = release.commands.prepare-audit;
    } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "aarch64-darwin") {
      macos.build = ci.auditMacArchive;
    };
    crates_release.publish.publish = release.commands.publish-crates;
    container_backfill = {
      container.build = release.commands.backfill-container;
      publish-container.publish = release.commands.publish-container;
      verify-container.verify = release.commands.verify-container;
    };
  };
}
