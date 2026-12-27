{
  description = "Build a cargo project";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    fenix.url = "github:nix-community/fenix";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, fenix, crane, flake-utils, ... }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        inherit (pkgs) lib;

        fenixPkgs = fenix.packages.${system};
        toolchain = fenixPkgs.fromToolchainFile {
          file = ./rust-toolchain.toml;
          sha256 = "sha256-t1CsQqHaN+T3yycrJ5JtzP14MqXFAuxXBqS7nG4fRB8=";
        };
        craneLib = (crane.mkLib pkgs).overrideToolchain toolchain;
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            (craneLib.fileset.commonCargoSources ./.)
            ./static # Include front-end assets
            ./fixtures # Include fixtures for testing
          ];
        };

        # Runs the same script as other builds, so the per-file hashes have one owner.
        vendor = pkgs.runCommand "rss-funnel-vendor" {
          nativeBuildInputs = [pkgs.curl];
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
          outputHashMode = "recursive";
          outputHashAlgo = "sha256";
          outputHash = "sha256-grjmUeaEPFyd+hnnFr7blsOqM6uR3Y5hUFKaCtkV3Fg=";
        } "sh ${./scripts/fetch-vendor.sh} $out";

        depsArgs = {
          inherit src;
          strictDeps = true;
          nativeBuildInputs = [pkgs.pkg-config];
        };
        buildArgs = depsArgs // {
          cargoArtifacts = craneLib.buildDepsOnly depsArgs;
          cargoTestCommand = "cargo test --profile release --features _test-offline";
          preBuild = ''
            mkdir -p static/vendor
            cp ${vendor}/* static/vendor/
          '';
        };

        rss-funnel = craneLib.buildPackage buildArgs;
      in {
        checks = {inherit rss-funnel;};
        packages.default = rss-funnel;
        apps.default = flake-utils.lib.mkApp {drv = rss-funnel;};

        devShells.default = craneLib.devShell {
          
          RUST_SRC_PATH = "${fenixPkgs.complete.rust-src}/lib/rustlib/src/rust/library";

          packages = [
            fenixPkgs.rust-analyzer
            pkgs.pkg-config
          ];
        };
      });
}
