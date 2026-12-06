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

- **`attribution`:** parses `Assisted-by: <harness>:<model>` trailers and session transcripts, ranks models by capability tier and version tuple while preserving full model identifiers, merges trailers into commit messages without downgrading on amend, and formats pull request attribution footers.
- **`commit`:** parses subjects, blank separator lines, bodies, and trailing trailers, and lints against 72-character subject/body limits, trailing periods, `fixup!`/`squash!`/`amend!` prefixes, and allowed `Multi-commit:` trailer reasons.
- **`gfm`:** parses and formats GitHub Flavored Markdown through `comrak`'s AST to unwrap hard-wrapped paragraphs, turn `path:line` and `path:start-end` inline code spans into pinned GitHub blob permalinks without regular expressions, and compare bodies semantically.
- **`stack`:** models single-commit pull request stacks as a validated DAG with deterministic `BTreeMap`/`BTreeSet` topological ordering, ancestor/descendant queries, and cycle/duplicate/missing-parent rejection.
- **`journal`:** encodes and parses append-only JSONL journals with truncated-tail recovery at EOF and a thin `JournalFile` edge for durable appends and truncation.
- **`forge`:** defines the immutable pull request domain types, the `Forge` effect trait (`&self` for reads, `&mut self` for writes), `FakeForge` for offline tests, `forge::auth` for layered `GH_TOKEN`/`GITHUB_TOKEN` and SecretSpec token resolution, and `forge::github::GitHubForge` backed by `octocrab` (REST) and `graphql_client` (typed GraphQL).

## Pull request sync CLI (`git-marshal`)

Pass `-C <path>` (repeatable, matching `git -C`) to run any subcommand in another repository or worktree.

- **`git-marshal render`:** renders the pull request title and body from a commit range (unwrapped GFM paragraphs, pinned code links, trailers dropped by default, invisible `pr-body` SHA-256 marker appended, and an `Assisted by <harness>:<model>` footer inherited from the highest-ranked `Assisted-by:` trailer per harness when present) without touching GitHub.
- **`git-marshal sync`:** creates or updates the open pull request so it mirrors its commits, enforces the single-commit policy unless an allowed `Multi-commit:` trailer is present, verifies read-back, and refuses to overwrite unfolded hand-edited text unless `--dropped-text-saved <file>` or `--force` is passed.
- **`git-marshal check`:** compares the live pull request against the rendered commit range byte for byte without mutating GitHub.
- **`git-marshal edit-body`:** performs optimistic-concurrency body updates against the live pull request, writing a `git merge-file` three-way merge when the live body diverged from `--base-file`.
- **`git-marshal guard`:** evaluates PreToolUse hook JSON payloads on stdin to block hand-written `gh pr create --fill`, `gh pr edit --body`/`--title`, `gh api` mutations to `pulls`, and non-default `--base` retargets.
- **`git-marshal prepare-commit-msg`:** stamps `Assisted-by: <harness>:<model>` into a commit message file from live agent metadata or transcripts (or `GIT_MARSHAL_ATTRIBUTION`), preserving higher-tier trailers on amend and leaving human and merge commits untouched.

## Authentication

Commands that contact GitHub (`sync`, `check`, `edit-body`, `rewrite`, `close`, `status`, `watch`, `activity`, `stack publish`) resolve a token in four layers; offline commands (`render`, `guard`, `prepare-commit-msg`, `stack build`, `stack status`) never read credentials.

1. **Environment variables:** `GH_TOKEN`, then `GITHUB_TOKEN` (skipped by elevated merge operations in `git-merge-train`, which require SecretSpec elevation).
2. **CLI flags:** `--secretspec-file <path>`, `--secretspec-profile <name>`, and `--secretspec-secret <KEY>` on both `git-marshal` and `git-merge-train`.
3. **Config files:** `${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.toml`, optionally overridden by `.git-marshal.toml` in the repository root:

```toml
[auth.secretspec]
file = "~/.config/secretspec/github.toml" # optional
profile = "default"
merge_profile = "pull-request-merge"
secret = "GITHUB_TOKEN"
```

4. **Auto-discovery:** `./secretspec.toml` in the repository root when it declares the requested secret under the active profile, then `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`.

When falling back to SecretSpec, the CLI prints an `auth:` notice on `stderr` before running `secretspec get` from `PATH` (suppressed by `--quiet`) and never prints or logs the token value.

## Development

Enter the development shell with `nix develop` (or `direnv`).

```sh
nix fmt
cargo test --workspace
cargo clippy --all-targets -- --deny warnings
nix flake check
```
