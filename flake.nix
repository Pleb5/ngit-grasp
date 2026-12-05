{
  description = "ngit-grasp - A GRASP implementation in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # 26.05 is the last Nixpkgs release that supports Intel macOS.
    nixpkgs-intel-darwin.url = "github:NixOS/nixpkgs/nixpkgs-26.05-darwin";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    reference-blossom = {
      url = "github:hzrd149/blossom-server/a492dc61c4a581bbd0992546b2aec6f9aa543f75";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    ditto-blossom = {
      url = "git+https://relay.ngit.dev/npub10qdp2fc9ta6vraczxrcs8prqnv69fru2k6s2dj48gqjcylulmtjsg9arpj/ditto-blossom.git?rev=f3c9cf1bb7735ace5399712c0010ed9c8cabaf7d&allRefs=1";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    release-ngit = {
      url = "git+https://relay.ngit.dev/npub15qydau2hjma6ngxkl2cyar74wzyjshvl65za5k5rl69264ar2exs5cyejr/ngit.git?rev=2a19ffadb6320cea4f34c6a240c551219642fcb7&allRefs=1";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.nixpkgs-intel-darwin.follows = "nixpkgs-intel-darwin";
      inputs.rust-overlay.follows = "rust-overlay";
      inputs.crane.follows = "crane";
    };
  };

  outputs = { self, nixpkgs, nixpkgs-intel-darwin, rust-overlay, release-ngit, crane, ditto-blossom, reference-blossom }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [
        "aarch64-linux" "x86_64-linux" "aarch64-darwin" "x86_64-darwin"
      ];
      sourceRevision =
        if self ? rev then self.rev
        else if self ? dirtyRev then self.dirtyRev
        else "unknown";
      ngitGraspVersion =
        (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
      auditVersion = (builtins.fromTOML (builtins.readFile ./grasp-audit/Cargo.toml)).package.version;
      perSystem = forAllSystems (system:
      let
        overlays = [ (import rust-overlay) ];
        packageSet = if system == "x86_64-darwin" then nixpkgs-intel-darwin else nixpkgs;
        pkgs = import packageSet { inherit system overlays; };
        # Unstable still has OpenSSL 3.5.9. Borrow the fixed source from
        # 26.05, preserving the target's trust-store patches and build flags.
        packageOpenSSL = target:
          if target.openssl.version == "3.5.9" then let
            fixed = target.callPackages (nixpkgs-intel-darwin + "/pkgs/development/libraries/openssl") { };
          in target.openssl.overrideAttrs (_: { inherit (fixed.openssl_3_5) version src; })
          else target.openssl;
        openssl = packageOpenSSL pkgs;

        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [ "rust-src" "rust-analyzer" ];
        };
        dittoBlossomServer = if pkgs.stdenv.hostPlatform.isLinux then
          ditto-blossom.packages.${system}.default.overrideAttrs (old: {
            # Nixpkgs uses system SQLite for the fixture's rusqlite dependency.
            nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.pkg-config ];
            buildInputs = (old.buildInputs or [ ]) ++ [ pkgs.sqlite ];
          }) else null;
        referenceBlossomServer = if system == "x86_64-linux" then
          reference-blossom.packages.${system}.default.overrideAttrs (old: {
            # Fixture-only: let the kernel choose a port, with no bind/rebind race.
            postPatch = (old.postPatch or "") + ''
              substituteInPlace src/config/schema.ts \
                --replace-fail 'port: z.number().int().min(1).max(65535)' 'port: z.number().int().min(0).max(65535)'
            '';
          }) else null;
        staticBinary = pname: version: pkgs.pkgsStatic.rustPlatform.buildRustPackage {
          inherit pname version;
          src = ./.;
          NGIT_BUILD_REVISION = sourceRevision;
          cargoLock = {
            lockFile = ./Cargo.lock;
          };

          cargoBuildFlags = [ "-p" pname ];
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = [ (packageOpenSSL pkgs.pkgsStatic) ];

          doCheck = false;
        };
        releaseArchive = target: package: let inherit (package) pname version; in pkgs.runCommand "${pname}-release-archive" {
          nativeBuildInputs = [ pkgs.gnutar pkgs.gzip ];
        } ''
          archive="${pname}-${version}-${target}"
          mkdir -p "$archive" "$out/release"
          cp ${package}/bin/${pname} "$archive/"
          cp ${./LICENSE} "$archive/LICENSE"
          tar --sort=name --mtime=@1 --owner=0 --group=0 --numeric-owner \
            -czf "$out/release/$archive.tar.gz" "$archive"
        '';
        muslTarget = pkgs.pkgsStatic.stdenv.hostPlatform.rust.cargoShortTarget;
        ci = import ./.ngit/nix/workflows {
          inherit referenceBlossomServer;
          pkgs = pkgs // { inherit openssl; };
          blossomServer = dittoBlossomServer;
          rustToolchain = pkgs.rust-bin.stable.latest.default;
          craneLib = (crane.mkLib pkgs).overrideToolchain pkgs.rust-bin.stable.latest.default;
          src = self;
          version = ngitGraspVersion;
          ngit = import ./.ngit/nix/workflows/release-ngit.nix {
            inherit pkgs;
            sourcePackage = release-ngit.packages.${system}.default;
          };
        };
      in {
        checks = ci.checks;
        ciCommands = ci.commands;
        devShells.default = pkgs.mkShell {
          # Single dev shell for the whole workspace (ngit-grasp + grasp-audit).
          buildInputs = [ rustToolchain pkgs.pkg-config openssl pkgs.git pkgs.gitlint ];

          REFERENCE_BLOSSOM_BIN = if referenceBlossomServer != null then "${referenceBlossomServer}/bin/blossom-server" else "";
          DITTO_BLOSSOM_BIN = if dittoBlossomServer != null then "${dittoBlossomServer}/bin/ditto-blossom" else "";
          RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";

          shellHook = ''
            echo "🚀 ngit-grasp workspace development environment"
            echo "Rust version: $(rustc --version)"
            echo ""
            echo "Quick commands:"
            echo "  cargo build                  - Build the whole workspace"
            echo "  cargo test                   - Run ngit-grasp tests"
            echo "  cargo run                    - Run the relay"
            echo "  cargo build -p grasp-audit   - Build the audit tool"
            echo "  cargo test  -p grasp-audit   - Run grasp-audit unit tests"
            echo ""
          '';
        };

        # Both crates are members of a single workspace sharing one Cargo.lock.
        packages = {
          default = self.packages.${system}.ngit-grasp;
          ci-dependencies = ci.dependencies;
          ci-publisher-tools = ci.publisher-tools;
          ci-container-tools = ci.container-tools;

          ngit-grasp = pkgs.rustPlatform.buildRustPackage {
            pname = "ngit-grasp";
            version = ngitGraspVersion;
            src = ./.;
            NGIT_BUILD_REVISION = sourceRevision;
            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            # Only build/test the ngit-grasp package, not the whole workspace.
            cargoBuildFlags = [ "-p" "ngit-grasp" ];

            nativeBuildInputs = with pkgs; [ pkg-config git ];

            buildInputs = [ openssl ];

            # Run lib tests only; integration tests spawn a live relay and require
            # network access not available in the Nix sandbox.
            doCheck = true;
            cargoTestFlags = [ "-p" "ngit-grasp" "--lib" ];
          };

          grasp-audit = pkgs.rustPlatform.buildRustPackage {
            pname = "grasp-audit";
            version = auditVersion;
            src = ./.;
            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            cargoBuildFlags = [ "-p" "grasp-audit" ];

            nativeBuildInputs = with pkgs; [ pkg-config git ];

            buildInputs = [ openssl ];

            # Audit tests require a running Nostr relay; skip in the sandbox.
            doCheck = false;
          };
        } // pkgs.lib.optionalAttrs (referenceBlossomServer != null) {
          reference-blossom-fixture = referenceBlossomServer;
        } // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          static = staticBinary "ngit-grasp" ngitGraspVersion;
          release-archive = releaseArchive muslTarget self.packages.${system}.static;
          grasp-audit-release-archive = releaseArchive muslTarget (staticBinary "grasp-audit" auditVersion);
        } // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          grasp-audit-arm64-release-archive = let
            arm = pkgs.pkgsCross.aarch64-multiplatform-musl.pkgsStatic;
            armOpenSSL = packageOpenSSL arm;
            target = arm.stdenv.hostPlatform.rust.cargoShortTarget;
            rust = pkgs.rust-bin.stable.latest.default.override { targets = [ target ]; };
            # Cargo build scripts and proc macros run on the x86_64 builder.
            # Scope the cross compiler and OpenSSL to the ARM target only.
            binary = pkgs.rustPlatform.buildRustPackage {
              pname = "grasp-audit";
              version = auditVersion;
              src = ./.;
              cargoLock.lockFile = ./Cargo.lock;
              nativeBuildInputs = [ rust ];
              buildPhase = ''
                ${rust}/bin/cargo build --release --offline --locked -p grasp-audit --target ${target}
              '';
              installPhase = ''
                install -Dm755 target/${target}/release/grasp-audit "$out/bin/grasp-audit"
              '';
              env = {
                RUSTC = "${rust}/bin/rustc";
                CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "${arm.stdenv.cc}/bin/${target}-cc";
                CC_aarch64_unknown_linux_musl = "${arm.stdenv.cc}/bin/${target}-cc";
                AR_aarch64_unknown_linux_musl = "${arm.stdenv.cc.bintools}/bin/${target}-ar";
                AARCH64_UNKNOWN_LINUX_MUSL_OPENSSL_STATIC = "1";
                AARCH64_UNKNOWN_LINUX_MUSL_OPENSSL_LIB_DIR = "${pkgs.lib.getLib armOpenSSL}/lib";
                AARCH64_UNKNOWN_LINUX_MUSL_OPENSSL_INCLUDE_DIR = "${armOpenSSL.dev}/include";
              };
              doCheck = false;
              dontStrip = true; # native strip cannot process ARM objects
            };
          in releaseArchive target binary;
        };
      });
    in {
        packages = forAllSystems (system: perSystem.${system}.packages);
        checks = forAllSystems (system: perSystem.${system}.checks);
        devShells = forAllSystems (system: perSystem.${system}.devShells);
        ngit-ci.commands = forAllSystems (system: perSystem.${system}.ciCommands);
        # NixOS module for deployment
        nixosModules.default = { ... }: {
          imports = [ ./nix/module.nix ];
          _module.args.ngitGraspSourceRevision = sourceRevision;
        };
        nixosModules.ngit-grasp = self.nixosModules.default;
      };
}
