{
  description = "git-marshal — pull request, stack, and merge-train tooling";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    cli-plugins = {
      url = "github:nhooey/cli-plugins";
      inputs = {
        flake-parts.follows = "flake-parts";
        nixpkgs.follows = "nixpkgs";
        systems.follows = "systems";
      };
    };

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
      # into `./dev`, keeping `declarative-plans`, `devshell`,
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

          craneChecks = inputs.cli-plugins.lib.mkCraneChecks {
            inherit pkgs lib craneLib;
            root = ./.;
            pname = "git-marshal-workspace";
            version = workspaceVersion;
            extraFilesets = [
              (lib.fileset.fileFilter (file: file.hasExt "yaml") ./crates)
              ./crates/git-marshal-core/tests/commit
              ./crates/git-marshal-core/tests/fixtures
              ./crates/git-marshal-core/tests/shell_words
              ./crates/git-marshal/tests/branch_name
              ./crates/git-marshal/tests/fixtures
              ./crates/git-marshal/tests/guard
              ./crates/git-marshal/tests/push_mode
            ];
            nextestArgs = "--no-fail-fast";
            extraPackageArgs = {
              pname = "git-marshal";
              meta = {
                description = "Pull request, stack, and merge-train tooling";
                license = lib.licenses.asl20;
                mainProgram = "git-marshal";
              };
            };
            extraNextestArgs = {
              nativeCheckInputs = [ pkgs.git ];
            };
          };
        in
        {
          _module.args.cargoWorkspace = {
            inherit workspaceVersion craneChecks;
          };

          packages = {
            git-marshal = craneChecks.package;
            default = config.packages.git-marshal;
          };
        };
    };
}
