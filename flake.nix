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
          sha256 = "sha256-W3A3rtdDaQW5yOvFr5JVTfngRUCKKUqPCPIW/3aH0nM=";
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

        depsArgs = {
          inherit src;
          strictDeps = true;
          nativeBuildInputs = [pkgs.pkg-config];
        };
        buildArgs = depsArgs // {
          cargoArtifacts = craneLib.buildDepsOnly depsArgs;
          cargoTestCommand = "cargo test --profile release --features _test-offline";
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
