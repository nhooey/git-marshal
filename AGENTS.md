# Working on this repository

This repository is a Cargo workspace with three crates: `git-marshal-core` (library), `git-marshal` (binary), and `git-merge-train` (binary).
`README.md` describes what each crate provides; `flake.nix` packages both binaries and wires the checks.

## Layout

- **`crates/git-marshal-core`:** pure functional core over immutable values plus thin I/O edges.
  - `src/attribution.rs`: `Assisted-by:` trailer parsing, model tier/version ranking, transcript JSONL extraction, commit-message trailer merging, and PR footer formatting (pure).
  - `src/commit.rs`: commit-message parser and linter (pure).
  - `src/gfm.rs`: `comrak` GFM AST paragraph unwrapping, code-reference linkification, and semantic body comparison (pure).
  - `src/stack.rs`: validated stack DAG, deterministic topological sort, and ancestry queries (pure).
  - `src/journal.rs`: pure JSONL parser with truncated-tail recovery, plus the `JournalFile` filesystem edge.
  - `src/forge/mod.rs`: forge domain types, `Forge` effect trait (`&self` reads, `&mut self` acts), and in-memory `FakeForge`.
  - `src/forge/github.rs`: `GitHubForge` implementing `Forge` over `octocrab` REST and `graphql_client` typed GraphQL.
- **`crates/git-marshal`:** CLI binary for pull request and stack workflows.
  - `src/sync/`: pure commit-mirrored PR rendering, `pr-body` SHA-256 footer markers, `comrak` AST fold checking, single-commit policy, drift reporting, and sync planning.
  - `src/body/`: optimistic-concurrency `edit-body` (`git merge-file` fallback) and pure PreToolUse `guard` shell analyzer.
  - `src/git.rs`: read-only `gix` repository discovery and commit-range reader.
  - `src/prepare_commit_msg.rs`: thin env/transcript edge for `git-marshal prepare-commit-msg`.
  - `src/cli.rs`: `clap` subcommands (`render`, `sync`, `check`, `edit-body`, `guard`, `prepare-commit-msg`).
- **`crates/git-merge-train`:** CLI binary for multi-repository merge trains.
- **`skills-devshell/`:** isolated sub-flake invoked at runtime by the root dev shell to reconcile `.agents/skills/` without adding skill source inputs to the root `flake.lock`.

## Style

- `#![forbid(unsafe_code)]` at every crate root.
- Workspace Clippy lints deny `unwrap_used`, `expect_used`, `panic`, and `wildcard_enum_match_arm`.
- Keep domain logic pure over immutable values (`BTreeMap`/`BTreeSet` when order matters); isolate network, clock, environment, and filesystem effects behind explicit edge modules or traits.
- Use `comrak` or format-specific parsers rather than regular expressions over structured text.
- Keep public files, commits, and pull requests free of private repository names and local home-directory paths.

## Checks

There is no hosted CI.
Stage new files before running Nix checks, because Nix evaluates only tracked files.

- `nix fmt`: formats Nix (`nixfmt`) and Rust (`rustfmt`) via `treefmt-nix`.
- `cargo test --workspace` and `cargo clippy --all-targets -- --deny warnings`.
- `nix flake check`: builds both binaries, verifies `--version` via `testers.testVersion`, and runs `crate-tests`, `crate-clippy`, and `formatting`.

## Dev shell

Enter it with `nix develop` (or `direnv`).
It provides `cargo`, `rustc`, `clippy`, `rustfmt`, and `git`, and reconciles the repository's skills into `.agents/skills/` from `skills-devshell/`.
