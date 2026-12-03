{
  description = "git-marshal dev-shell skill set — an isolated sub-flake invoked at RUNTIME by the root devShell, never a root input. The skill sources (rust-hygiene-functional-style, all skills-git skills, and nix-flakes from skills-nix) live only in THIS flake's lock, so the root flake stays a leaf with zero skill inputs and transitive consumers never drag the skill mesh in.";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    systems.url = "github:nix-systems/default";

    # `agent-skills-nix` is the builder library, not a skill — it provides
    # `mkDevshellSkillsFlake`. Followed by every skill source below so the
    # whole tree shares one evaluation.
    agent-skills-nix = {
      url = "github:nhooey/agent-skills-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # Every input below this divider is a skill source.

    # rust-skills: pure functional Rust style.
    rust-skills = {
      url = "github:nhooey/rust-skills";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        systems.follows = "systems";
        agent-skills-nix.follows = "agent-skills-nix";
      };
    };

    # All of skills-git's skills (git hygiene, GitHub policy, PR lifecycle).
    skills-git = {
      url = "github:nhooey/skills-git";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        agent-skills-nix.follows = "agent-skills-nix";
      };
    };

    # skills-nix: only nix-flakes is cherry-picked below.
    skills-nix = {
      url = "github:nhooey/skills-nix";
      inputs = {
        nixpkgs.follows = "nixpkgs";
        agent-skills-nix.follows = "agent-skills-nix";
      };
    };
  };

  outputs =
    {
      nixpkgs,
      agent-skills-nix,
      rust-skills,
      skills-git,
      skills-nix,
      ...
    }@inputs:
    agent-skills-nix.lib.mkDevshellSkillsFlake {
      inherit nixpkgs;
      systems = import inputs.systems;
      name = "git-marshal-skills";
      sources = [
        {
          source = rust-skills;
          skills = [
            "rust-hygiene-functional-style"
          ];
        }
        { source = skills-git; }
        {
          source = skills-nix;
          skills = [
            "nix-flakes"
          ];
        }
      ];
    };
}
