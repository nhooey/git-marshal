{
  inputs,
  self,
  ...
}:
{
  imports = [
    inputs.devshell.flakeModule
    inputs.treefmt-nix.flakeModule
    inputs.nix-dev-modules.flakeModules.default
  ];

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

        crate-tests = cargoWorkspace.craneChecks.nextest;

        crate-clippy = cargoWorkspace.craneChecks.clippy;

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

      nixDevModules = {
        analysisShell = {
          enable = true;
          name = "git-marshal-analysis";
          languages = [ "rust" ];
          extraPackages = [
            pkgs.cargo
            pkgs.rustc
          ];
        };

        treefmtPresets = {
          enable = true;
          markdown = false;
          rust = true;
          shell = false;
        };
      };

      # numtide/devshell installs its launcher as $DEVSHELL_DIR/bin/<name>,
      # so the name must not shadow `git-marshal`.
      devshells.default = {
        name = "git-marshal-dev";
        packages = [
          markdownSentencePerLinePkg
          plansPkg
          pkgs.babashka
          pkgs.cargo
          pkgs.cargo-nextest
          pkgs.clippy
          pkgs.git
          pkgs.rustc
          pkgs.rustfmt
        ];
      };
    };
}
