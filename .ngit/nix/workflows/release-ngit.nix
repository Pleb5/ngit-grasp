# Release tooling uses the published static CLI on its supported target.
# v3.2.0 corresponds to source commit 2a19ffadb6320cea4f34c6a240c551219642fcb7.
# Signed NIP-82 asset event: 7f4c7a5065e5d776e9023e0fa880e881d6d740f411c3628c6e16c66d423fa0b6
# Other targets retain the exact source-pinned package supplied by the flake.
{ pkgs, sourcePackage }:
if pkgs.stdenv.hostPlatform.system != "x86_64-linux" then sourcePackage else
pkgs.stdenvNoCC.mkDerivation {
  pname = "ngit-release-cli";
  version = "3.2.0";
  src = pkgs.fetchurl {
    urls = [
      "https://relay.ngit.dev/20955b31e01612bae5bbfc68ec9a95fc4d7138228564179cf328783ae409b332"
      "https://github.com/DanConwayDev/ngit-cli/releases/download/v3.2.0/ngit-v3.2.0-x86_64-unknown-linux-musl.tar.gz"
    ];
    sha256 = "20955b31e01612bae5bbfc68ec9a95fc4d7138228564179cf328783ae409b332";
    name = "ngit-3.2.0.tar.gz";
  };
  sourceRoot = ".";
  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;
  dontPatchELF = true;
  installPhase = ''
    runHook preInstall
    install -Dm755 ngit "$out/bin/ngit"
    install -Dm755 git-remote-nostr "$out/bin/git-remote-nostr"
    runHook postInstall
  '';
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    test "$("$out/bin/ngit" --version)" = 'ngit 3.2.0'
    runHook postInstallCheck
  '';
  meta.platforms = [ "x86_64-linux" ];
}
