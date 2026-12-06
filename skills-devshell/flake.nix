{
  description = "git-marshal dev-shell skill set — an isolated sub-flake invoked at runtime by the root dev shell, never a root input, so skill sources live only in this flake's lock.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    systems.url = "github:nix-systems/default";

    # The builder library; it carries no skill inputs.
    agent-skills-nix = {
      url = "github:nhooey/agent-skills-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # agent-skills-nixpkgs' family combinations, through their own subdir
    # flake; this repository takes the `applications` and `rust` sets.
    agent-skills-nixpkgs-combinations = {
      url = "github:nhooey/agent-skills-nixpkgs?dir=sources/combinations";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      agent-skills-nix,
      ...
    }@inputs:
    agent-skills-nix.lib.mkDevshellSkillsFlake {
      inherit nixpkgs;
      systems = import inputs.systems;
      name = "git-marshal-skills";
      sources = [
        # The base set, shipped defaults, and changelog skill.
        { source = inputs.agent-skills-nixpkgs-combinations.combinations.applications; }
        # Rust style, functional architecture, async, build-time, and ecosystem guidance.
        { source = inputs.agent-skills-nixpkgs-combinations.combinations.rust; }
      ];
    };
}
