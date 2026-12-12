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
          workspaceVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

          commonArgs = {
            pname = "git-marshal-workspace";
            version = workspaceVersion;
            src = lib.cleanSourceWith {
              src = ./.;
              filter =
                path: type:
                (craneLib.filterCargoSources path type)
                || (lib.hasInfix "/tests/fixtures/" path)
                || (lib.hasSuffix ".yaml" path);
            };
            strictDeps = true;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;

          buildBinary =
            {
              pname,
              description,
            }:
            craneLib.buildPackage (
              commonArgs
              // {
                inherit pname cargoArtifacts;
                cargoExtraArgs = "--package ${pname}";
                doCheck = false;
                meta = {
                  inherit description;
                  license = lib.licenses.asl20;
                  mainProgram = pname;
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
              ;
          };

          packages = {
            git-marshal = buildBinary {
              pname = "git-marshal";
              description = "Pull request, stack, and merge-train tooling";
            };
            default = config.packages.git-marshal;
          };
        };
    };
}
