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
        inherit (pkgs) lib stdenv;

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

        pnpmPkg = pkgs.pnpm_12;
        inspector-ui = stdenv.mkDerivation (final: {
          pname = "rss-funnel-inspector-ui";
          version = "0.0.0";
          src = lib.fileset.toSource {
            root = ./inspector;
            fileset = lib.fileset.unions [
              ./inspector/src
              ./inspector/package.json
              ./inspector/pnpm-lock.yaml
              ./inspector/pnpm-workspace.yaml
              ./inspector/.babelrc
            ];
          };
          nativeBuildInputs = [
            pkgs.nodejs
            pnpmPkg
            pkgs.pnpmConfigHook
            pkgs.pnpmBuildHook
          ];
          pnpmDeps = pkgs.fetchPnpmDeps {
            inherit (final) pname version src;
            pnpm = pnpmPkg;
            fetcherVersion = 5;
            hash = "sha256-uhaNXb1jHoY1VN+5dqQzwrQ4ALNtNmU408RbP7ojoyQ=";
          };

          installPhase = ''
            runHook preInstall
            mkdir -p $out/lib
            cp -r dist/* $out/lib/
            runHook postInstall
          '';
        });

        depsArgs = {
          inherit src;
          strictDeps = true;
          nativeBuildInputs = [pkgs.pkg-config];
        };
        buildArgs = depsArgs // {
          preBuild = ''
            mkdir -p inspector/dist/
            cp -r ${inspector-ui}/lib/* inspector/dist/
          '';
          nativeBuildInputs = [inspector-ui];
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
            pkgs.nodejs
            pnpmPkg
          ];
        };
      });
}
