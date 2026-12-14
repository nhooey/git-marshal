# git-marshal

Pull request, stack, and merge-train tooling written in Rust and packaged as a Nix flake.

## Workspace layout

| Crate | Kind | Purpose |
| --- | --- | --- |
| `crates/git-marshal-core` | library | Pure functional core (commit-message linter, `comrak` GFM AST utilities, stack DAG model, resumable JSONL journal) and the `Forge` effect trait with an offline `FakeForge` and a `GitHubForge` client |
| `crates/git-marshal` | binary | Pull request sync, rewrite, close, single-commit stack restacking, multi-repository merge trains, status, watcher, and activity CLI |

## Installing

- **With Nix:** `nix run github:nhooey/git-marshal -- --version`, or build `packages.<system>.git-marshal`.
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
- **`git-marshal merge`:** multi-repository merge-train subcommands (`plan`, `decide`, `conflicts`, `test`, `sync-checkout`, and `journal status`/`recover`) for deterministic planning, combined throwaway-branch testing with bisection, conflict work-file generation, and resumable landing.
- **`git-marshal watch`:** polls one or more pull requests for check, comment, review-thread, review-decision, mergeability, base-branch, and state changes, emitting concise single-line warnings on transient poll errors by default (`--verbose` or `RUST_BACKTRACE=1` for full details), waiting indefinitely by default, and exiting with code `124` when an explicit `--timeout` or `--max-polls` limit expires.
- **`git-marshal auth exec`:** resolves a GitHub token (`--scope standard` or `--scope merge`) and runs a child command with `GITHUB_TOKEN` injected strictly into the child environment (unsetting `GH_TOKEN` on `merge` scope) while forwarding the child exit code.
- **`git-marshal config show`:** prints effective `auth.secretspec` configuration with per-key provenance comments, or the shipped `defaults.yaml` verbatim with `--defaults`, without reading credentials or invoking `secretspec`.
- **`git-marshal guard`:** evaluates PreToolUse hook JSON payloads on stdin to block hand-written `gh pr create --fill`, `gh pr edit --body`/`--title`, `gh api` mutations to `pulls`, and non-default `--base` retargets.
- **`git-marshal prepare-commit-msg`:** stamps `Assisted-by: <harness>:<model>` into a commit message file from live agent metadata or transcripts (or `GIT_MARSHAL_ATTRIBUTION`), preserving higher-tier trailers on amend and leaving human and merge commits untouched.

## Authentication

Commands that contact GitHub (`sync`, `check`, `edit-body`, `rewrite`, `close`, `status`, `watch`, `activity`, `stack publish`, and `auth exec`) resolve a token across four layers.
Offline commands (`render`, `guard`, `prepare-commit-msg`, `stack build`, `stack status`, `merge plan`, `merge decide`, `merge conflicts`, `merge sync-checkout`, `merge journal`, and `config show`) never read `GH_TOKEN`/`GITHUB_TOKEN`, never probe SecretSpec manifests, and never invoke `secretspec`.

1. **Environment variables:** `GH_TOKEN`, then `GITHUB_TOKEN` for standard operations; elevated merge operations (`git-marshal merge` and `git-marshal auth exec --scope merge`) skip this layer so everyday tokens never bypass merge elevation.
2. **CLI flags:** `--secretspec-file <path>` (pass `""` to unset an earlier layer back to auto-discovery), `--secretspec-profile <name>`, and `--secretspec-secret <KEY>`.
3. **Layered configuration:** merged in strict precedence order from shipped defaults (`crates/git-marshal-core/src/forge/defaults.yaml`) -> user config (`${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.yaml`) -> project config (`<repo-root>/.git-marshal.yaml`) -> environment variables (`GIT_MARSHAL_AUTH_SECRETSPEC_FILE`, `GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE`, `GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE`, `GIT_MARSHAL_AUTH_SECRETSPEC_SECRET`) -> CLI flags.
4. **Auto-discovery:** `./secretspec.toml` in the repository root when it declares the requested secret under the active profile, then `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`.

### Configuration and inspection

Shipped defaults live in `crates/git-marshal-core/src/forge/defaults.yaml`:

```yaml
auth:
  secretspec:
    file: ""
    profile: default
    merge_profile: pull-request-merge
    secret: GITHUB_TOKEN
```

User and project YAML files (`config.yaml` / `.git-marshal.yaml`, accepting either nested `auth.secretspec.*` keys or top-level `secretspec_file`, `secretspec_profile`, `secretspec_merge_profile`, `secretspec_secret`) may be sparse or empty, overriding only the keys they set.
Omitting `file` inherits the value from earlier layers, while setting `file: ""` (or `secretspec_file: ""` / `null`) in a later layer unsets any earlier `file` back to auto-discovery.
Unknown sections or keys and empty `profile`, `merge_profile`, or `secret` values fail validation with actionable errors.
Run `git-marshal config show` to inspect effective values with per-key provenance comments, or pass `--defaults` to print the shipped `defaults.yaml` verbatim with comments.

### Profiles, reasons, and `auth exec`

Standard pull-request commands use `profile` (default `"default"`), while elevated merge operations use `merge_profile` (default `"pull-request-merge"`, overridable via `SECRETSPEC_PROFILE` or `--secretspec-profile`).
Every `secretspec get` call includes a command-scoped `--reason`, which a non-empty `SECRETSPEC_REASON` environment variable (or `--reason` on `auth exec`) overrides.
To run external tools such as `gh` with the same resolution and merge-elevation rules, wrap them with `git-marshal auth exec [--scope standard|merge] [--reason <reason>] [--quiet] -- <command> [<arg>...]`.
`secretspec` is invoked directly from `PATH` (never bundled in `flake.nix`), at most once per resolution with no fallback to `gh auth token` or `op read`.
Before invoking `secretspec`, the CLI writes and flushes a single-line `auth:` notice to `stderr` (suppressed by `--quiet`) and never prints, logs, or writes token bytes to disk.

## Development

Enter the development shell with `nix develop` (or `direnv`).

```sh
nix fmt
cargo test --workspace
cargo clippy --all-targets -- --deny warnings
nix flake check
```
