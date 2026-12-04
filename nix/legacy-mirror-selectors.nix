{ lib, ... }:

# Keep these aliases in their own module. Their forwarded definitions retain
# this source location after Nix resolves priorities and merges modules.
{
  imports = [
    (lib.mkRenamedOptionModule [ "archiveAll" ] [ "mirrorAll" ])
    (lib.mkRenamedOptionModule [ "archiveWhitelist" ] [ "mirrorWhitelist" ])
    (lib.mkRenamedOptionModule [ "archiveGraspServices" ] [ "mirrorGraspServices" ])
  ];
}
