# git-marshal

Pull request, stack, and merge-train tooling written in Rust and packaged as a Nix flake.

## Workspace layout

| Crate | Kind | Purpose |
| --- | --- | --- |
| `crates/git-marshal-core` | library | Pure functional core (commit-message linter, `comrak` GFM AST utilities, stack DAG model, resumable JSONL journal) and the `Forge` effect trait with an offline `FakeForge` and a `GitHubForge` client |
| `crates/git-marshal` | binary | Pull request sync, rewrite, close, single-commit stack restacking, status, watcher, and activity CLI |
| `crates/git-merge-train` | binary | Multi-repository merge-train planner, combined tester, and resumable landing runner |

## Installing

- **With Nix:** `nix run github:nhooey/git-marshal -- --version`, or build `packages.<system>.git-marshal` and `packages.<system>.git-merge-train`.
- **With Cargo:** `cargo build --workspace` from a clone.

Requirements:

- **To build:** Rust, edition 2024.
- **To run:** `git` on `PATH` for repository operations.

## Core library (`git-marshal-core`)

- **`commit`:** parses subjects, blank separator lines, bodies, and trailing trailers, and lints against 72-character subject/body limits, trailing periods, `fixup!`/`squash!`/`amend!` prefixes, and allowed `Multi-commit:` trailer reasons.
- **`gfm`:** parses and formats GitHub Flavored Markdown through `comrak`'s AST to unwrap hard-wrapped paragraphs, turn `path:line` and `path:start-end` inline code spans into pinned GitHub blob permalinks without regular expressions, and compare bodies semantically.
- **`stack`:** models single-commit pull request stacks as a validated DAG with deterministic `BTreeMap`/`BTreeSet` topological ordering, ancestor/descendant queries, and cycle/duplicate/missing-parent rejection.
- **`journal`:** encodes and parses append-only JSONL journals with truncated-tail recovery at EOF and a thin `JournalFile` edge for durable appends and truncation.
- **`forge`:** defines the immutable pull request domain types, the `Forge` effect trait (`&self` for reads, `&mut self` for writes), `FakeForge` for offline tests, and `forge::github::GitHubForge` backed by `octocrab` (REST) and `graphql_client` (typed GraphQL).

## Development

Enter the development shell with `nix develop` (or `direnv`).

```sh
nix fmt
cargo test --workspace
cargo clippy --all-targets -- --deny warnings
nix flake check
```
