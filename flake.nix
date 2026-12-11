{
  description = "git-marshal — pull request, stack, and merge-train tooling";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    # `agent-skills-nix` is the builder library, not a skill — it provides the
    # `flakeModules.devshellSkills` flake-parts module that wires the dev-shell
    # skill set in below. The skill sources live only in `skills-devshell/`'s
    # lock, invoked at runtime by the dev shell so this root flake carries zero
    # skill source inputs.
    agent-skills-nix = {
      url = "github:nhooey/agent-skills-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{
      flake-parts,
      systems,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import systems;

      imports = [
        inputs.agent-skills-nix.flakeModules.devshellSkills
        inputs.treefmt-nix.flakeModule
      ];

      # numtide/devshell installs its launcher as $DEVSHELL_DIR/bin/<name>,
      # so the name must not shadow `git-marshal`.
      agent-skills-nix.devshellSkills = {
        name = "git-marshal-dev";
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
                path: type: (craneLib.filterCargoSources path type) || (lib.hasInfix "/tests/fixtures/" path);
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
          packages = {
            git-marshal = buildBinary {
              pname = "git-marshal";
              description = "Pull request, stack, and merge-train tooling";
            };
            default = config.packages.git-marshal;
          };

          checks = {
            package = config.packages.default;

            package-runs = pkgs.testers.testVersion {
              package = config.packages.git-marshal;
              version = workspaceVersion;
            };

            crate-tests = craneLib.cargoTest (
              commonArgs
              // {
                inherit cargoArtifacts;
                nativeCheckInputs = [ pkgs.git ];
              }
            );

            crate-clippy = craneLib.cargoClippy (
              commonArgs
              // {
                inherit cargoArtifacts;
                cargoClippyExtraArgs = "--all-targets -- --deny warnings";
              }
            );
          };

          treefmt = {
            projectRootFile = "flake.nix";
            programs = {
              nixfmt.enable = true;
              rustfmt.enable = true;
            };
          };

          devshells.default = {
            packages = [
              pkgs.cargo
              pkgs.clippy
              pkgs.git
              pkgs.rustc
              pkgs.rustfmt
            ];
          };
        };
    };
}
