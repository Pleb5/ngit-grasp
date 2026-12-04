# nix-instantiate --eval --strict --expr 'import ./tests/nix/mirror-selectors.nix {}'
# The instances stay disabled. Reading their selector environment is sufficient
# to exercise Nix module merging without forcing the relay package.
{ nixpkgs ? <nixpkgs> }:
let
  evaluated = import (nixpkgs + "/nixos/lib/eval-config.nix") {
    modules = [
      ../../nix/module.nix
      ({ lib, ... }: {
        services.ngit-grasp = {
          migrated.archiveWhitelist = [];
          legacy.archiveWhitelist = [ "legacy" ];
          mixed.archiveWhitelist = [ "legacy" ];
          forced.archiveWhitelist = lib.mkForce [ "legacy" ];
          enabledByBoth.archiveAll = true;
          services.archiveGraspServices = [];
        };
      })
      ({ ... }: {
        services.ngit-grasp = {
          migrated.mirrorWhitelist = [ "upstream" ];
          legacy.mirrorWhitelist = [];
          mixed.mirrorWhitelist = [ "upstream" ];
          forced.mirrorWhitelist = [ "overridden" ];
          enabledByBoth.mirrorAll = true;
          services.mirrorGraspServices = [ "source.example" ];
        };
      })
    ];
  };
  inherit (evaluated) config;
  env = name: config.services.ngit-grasp.${name}.mirrorSelectorEnvironment;
in
assert (env "migrated").NGIT_MIRROR_WHITELIST == "upstream";
assert (env "legacy").NGIT_ARCHIVE_WHITELIST == "legacy";
assert builtins.sort builtins.lessThan (evaluated.pkgs.lib.splitString "," (env "mixed").NGIT_MIRROR_WHITELIST) == [ "legacy" "upstream" ];
assert (env "forced").NGIT_ARCHIVE_WHITELIST == "legacy";
assert (env "enabledByBoth").NGIT_MIRROR_ALL == "true";
assert (env "services").NGIT_MIRROR_GRASP_SERVICES == "source.example";
true
