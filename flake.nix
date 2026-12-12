{
  description = "git-marshal — pull request, stack, and merge-train tooling";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    crane.url = "github:ipetkov/crane";
  };

  outputs =
    inputs@{
      flake-parts,
      systems,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      # Partition development-only outputs (`checks`, `devShells`, `formatter`)
      # into `./dev`, keeping `agent-skills-nix`, `declarative-plans`,
      # `document-skills`, and `treefmt-nix` out of the root `flake.lock` for
      # downstream consumers.
      imports = [
        inputs.flake-parts.flakeModules.partitions
      ];

      partitionedAttrs = {
        checks = "dev";
        devShells = "dev";
        formatter = "dev";
      };

      partitions.dev = {
        extraInputsFlake = ./dev;
        module = {
          imports = [
            ./dev/flake-module.nix
          ];
        };
      };

      perSystem =
        {
          pkgs,
          lib,
          config,
          ...
        }:
        let
          craneLib = inputs.crane.mkLib pkgs;
          workspaceVersion = (lib.importTOML ./Cargo.toml).workspace.package.version;

          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              (craneLib.fileset.commonCargoSources ./.)
              (lib.fileset.fileFilter (file: file.hasExt "yaml") ./crates)
              ./crates/git-marshal/tests/fixtures
            ];
          };

          commonArgs = {
            inherit src;
            pname = "git-marshal-workspace";
            version = workspaceVersion;
            strictDeps = true;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          withArtifacts = commonArgs // {
            inherit cargoArtifacts;
          };

          gitMarshal = craneLib.buildPackage (
            withArtifacts
            // {
              pname = "git-marshal";
              doCheck = false;
              meta = {
                description = "Pull request, stack, and merge-train tooling";
                license = lib.licenses.asl20;
                mainProgram = "git-marshal";
              };
            }
          );
        in
        {
          _module.args.cargoWorkspace = {
            inherit
              craneLib
              workspaceVersion
              commonArgs
              cargoArtifacts
              withArtifacts
              ;
          };

          packages = {
            git-marshal = gitMarshal;
            default = config.packages.git-marshal;
          };
        };
    };
}
