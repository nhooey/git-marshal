{
  inputs,
  self,
  ...
}:
{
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
      config,
      system,
      cargoWorkspace,
      ...
    }:
    let
      plansPkg = inputs.declarative-plans.packages.${system}.plans;
      markdownSentencePerLinePkg = inputs.document-skills.packages.${system}.markdown-sentence-per-line;
    in
    {
      checks = {
        package = config.packages.default;

        package-runs = pkgs.testers.testVersion {
          package = config.packages.git-marshal;
          version = cargoWorkspace.workspaceVersion;
        };

        crate-tests = cargoWorkspace.craneLib.cargoTest (
          cargoWorkspace.commonArgs
          // {
            inherit (cargoWorkspace) cargoArtifacts;
            nativeCheckInputs = [ pkgs.git ];
          }
        );

        crate-clippy = cargoWorkspace.craneLib.cargoClippy (
          cargoWorkspace.commonArgs
          // {
            inherit (cargoWorkspace) cargoArtifacts;
            cargoClippyExtraArgs = "--all-targets -- --deny warnings";
          }
        );

        plans =
          pkgs.runCommand "plans-check"
            {
              nativeBuildInputs = [
                plansPkg
                pkgs.jq
              ];
            }
            ''
              set -euo pipefail
              if [ ! -d "${self}/plans" ] && [ ! -f "${self}/.agents/skills/software-design-declarative-plan-graph.preferences.md" ]; then
                echo "No plans directory found; skipping plans check."
                touch "$out"
                exit 0
              fi
              out_json=$(plans -C ${self} check --json)
              echo "$out_json"
              jq -e '.ok == true and (.errors | length == 0) and (.warnings | length == 0)' <<<"$out_json" >/dev/null
              touch "$out"
            '';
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
          markdownSentencePerLinePkg
          plansPkg
          pkgs.babashka
          pkgs.cargo
          pkgs.clippy
          pkgs.git
          pkgs.rustc
          pkgs.rustfmt
        ];
      };
    };
}
