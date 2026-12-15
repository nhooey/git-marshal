//! Push-mode guard (`git-workflow-push-mode` / `git-hygiene-and-workflows`)
//! enforced in both PreToolUse `git-marshal guard` and `git-marshal pre-push`
//! using local git refs only (zero network calls).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::forge::{Forge, RepoId};
use git_marshal_core::push::{PushDefault, PushTarget, resolve_push_targets_with_tags};

use crate::body::guard::{extract_simple_commands, strip_env_and_wrappers};
use crate::guard::pre_push::PrePushRefUpdate;
use crate::guard::{parse_git_global_prefix, resolve_repo_dir};
use crate::sync::policy::{preference_choice, preference_value};

/// Configured push workflow mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PushMode {
    /// Mode 1: direct pushes to the default branch allowed.
    Mode1,
    /// Mode 2: pull requests always; pushing to the default branch is blocked.
    Mode2,
    /// Mode 3: ask before every push.
    Mode3,
    /// No saved mode yet.
    #[default]
    Unset,
}

/// Decision returned by the push-mode guard for a PreToolUse `git push`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushModeDecision {
    Allow,
    Ask(String),
    Block(String),
}

/// Result of probing repository PR history and current branch state to
/// recommend an initial push workflow mode (absorbing `detect-push-mode.sh`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushModeProbe {
    pub branch: String,
    pub pr_history: PrHistorySignal,
    pub open_pr: OpenPrSignal,
    pub recommended_mode: u8,
}

/// Whether the repository has any pull request history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrHistorySignal {
    Yes,
    No,
    Unknown,
}

/// Whether the current branch has an open pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenPrSignal {
    Number(u64),
    None,
    Unknown,
}

impl PushModeProbe {
    /// Formats the probe output in the `KEY=value` contract of `detect-push-mode.sh`.
    #[must_use]
    pub fn format_key_value(&self) -> String {
        let history = match self.pr_history {
            PrHistorySignal::Yes => "yes",
            PrHistorySignal::No => "no",
            PrHistorySignal::Unknown => "unknown",
        };
        let open_pr = match self.open_pr {
            OpenPrSignal::Number(num) => num.to_string(),
            OpenPrSignal::None => "none".to_owned(),
            OpenPrSignal::Unknown => "unknown".to_owned(),
        };
        format!(
            "branch={}\npr_history={history}\nopen_pr={open_pr}\nrecommended_mode={}",
            self.branch, self.recommended_mode
        )
    }
}

/// Probes push-mode recommendation signals using `branch`, `repo`, and optional
/// `forge`. Falls back cleanly to `unknown` / `recommended_mode=2` when forge
/// access is unavailable.
#[must_use]
pub fn probe_push_mode<F: Forge>(
    branch: Option<&str>,
    repo: Option<&RepoId>,
    forge: Option<&F>,
) -> PushModeProbe {
    let branch_label = branch.unwrap_or("DETACHED").to_owned();
    let (Some(repo_id), Some(forge_client)) = (repo, forge) else {
        return PushModeProbe {
            branch: branch_label,
            pr_history: PrHistorySignal::Unknown,
            open_pr: OpenPrSignal::Unknown,
            recommended_mode: 2,
        };
    };

    let Ok(has_history) = forge_client.has_pull_request_history(repo_id) else {
        return PushModeProbe {
            branch: branch_label,
            pr_history: PrHistorySignal::Unknown,
            open_pr: OpenPrSignal::Unknown,
            recommended_mode: 2,
        };
    };

    let (pr_history, recommended_mode) = if has_history {
        (PrHistorySignal::Yes, 2)
    } else {
        (PrHistorySignal::No, 1)
    };

    let open_pr = match branch {
        Some(head) => match forge_client.list_open_pull_requests(repo_id) {
            Ok(prs) => prs
                .into_iter()
                .find(|pr| pr.head_ref == head)
                .map_or(OpenPrSignal::None, |pr| {
                    OpenPrSignal::Number(pr.number.get())
                }),
            Err(_) => OpenPrSignal::Unknown,
        },
        None => OpenPrSignal::None,
    };

    PushModeProbe {
        branch: branch_label,
        pr_history,
        open_pr,
        recommended_mode,
    }
}

/// Decision returned by the push-mode guard for a `pre-push` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrePushModeDecision {
    Allow,
    Notice(String),
    Block(String),
}

/// Parsed `git push` invocation with its `-C` prefixes and push arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitPush {
    pub repo_dirs: Vec<PathBuf>,
    pub args: Vec<String>,
}

/// Local git metadata inspected for a push-mode check (zero network calls).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalPushContext {
    pub toplevel: Option<PathBuf>,
    pub current_branch: Option<String>,
    pub upstream_branch: Option<String>,
    pub push_default: PushDefault,
    pub remote_default_branch: Option<String>,
    pub known_tags: BTreeSet<String>,
    pub push_mode: PushMode,
    pub unattended_commit_only: bool,
}

/// Effect boundary for reading local git state and preference files (zero
/// network calls).
pub trait PushModeEdge {
    /// Inspects local git refs, config, and preferences for `repo_dir` and
    /// `remote` (defaulting to `"origin"` when `None`).
    fn inspect_local_context(&self, repo_dir: &Path, remote: Option<&str>) -> LocalPushContext;
}

/// Production [`PushModeEdge`] reading local git metadata via `git` and
/// preferences from disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitPushModeEdge;

impl PushModeEdge for GitPushModeEdge {
    fn inspect_local_context(&self, repo_dir: &Path, remote: Option<&str>) -> LocalPushContext {
        let toplevel = git_stdout(repo_dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from);
        let effective_dir = toplevel.as_deref().unwrap_or(repo_dir);

        let current_branch = git_stdout(effective_dir, &["symbolic-ref", "--short", "HEAD"]);

        let effective_remote = remote
            .map(str::to_owned)
            .or_else(|| {
                current_branch.as_deref().and_then(|branch| {
                    git_stdout(
                        effective_dir,
                        &["config", "--get", &format!("branch.{branch}.remote")],
                    )
                })
            })
            .unwrap_or_else(|| "origin".to_owned());

        let upstream_branch = git_stdout(
            effective_dir,
            &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        )
        .map(|raw| {
            raw.strip_prefix(&format!("{effective_remote}/"))
                .or_else(|| raw.split_once('/').map(|(_, branch)| branch))
                .unwrap_or(&raw)
                .to_owned()
        });

        let push_default = git_stdout(effective_dir, &["config", "--get", "push.default"])
            .as_deref()
            .map(PushDefault::parse)
            .unwrap_or_default();

        let remote_default_branch =
            resolve_local_remote_default_branch(effective_dir, &effective_remote);

        let known_tags = git_stdout(
            effective_dir,
            &["for-each-ref", "--format=%(refname:short)", "refs/tags/"],
        )
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

        let push_mode = load_push_mode_preferences(effective_dir);
        let unattended_commit_only = std::env::var("UNATTENDED_COMMIT_ONLY")
            .ok()
            .is_some_and(|val| val.trim() == "1");

        LocalPushContext {
            toplevel,
            current_branch,
            upstream_branch,
            push_default,
            remote_default_branch,
            known_tags,
            push_mode,
            unattended_commit_only,
        }
    }
}

/// Resolves the remote's default branch strictly from local refs:
/// `git symbolic-ref --short refs/remotes/<remote>/HEAD`, falling back to
/// `main` or `master` only when present under `refs/remotes/<remote>/`.
#[must_use]
pub fn resolve_local_remote_default_branch(repo_dir: &Path, remote: &str) -> Option<String> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    if let Some(sym) = git_stdout(repo_dir, &["symbolic-ref", "--short", &head_ref]) {
        let prefix = format!("{remote}/");
        let stripped = sym.strip_prefix(&prefix).unwrap_or(&sym);
        if !stripped.is_empty() {
            return Some(stripped.to_owned());
        }
    }

    for candidate in ["main", "master"] {
        let full_ref = format!("refs/remotes/{remote}/{candidate}");
        if git_status_ok(repo_dir, &["show-ref", "--verify", "--quiet", &full_ref]) {
            return Some(candidate.to_owned());
        }
    }

    None
}

/// Parses [`PushMode`] from preference texts of
/// `git-workflow-push-mode.preferences.md` (`- Mode: N`) and
/// `git-hygiene-and-workflows.preferences.md` (`- Push mode: N`).
///
/// Later entries override earlier entries (pass user files before project
/// files so project > user > default).
#[must_use]
pub fn push_mode_from_preferences(
    push_mode_texts: &[String],
    git_hygiene_texts: &[String],
) -> PushMode {
    let parse_mode_token = |raw: &str| -> Option<PushMode> {
        let normalized = raw.trim().to_ascii_lowercase();
        let cleaned = normalized
            .strip_prefix("mode")
            .map_or(normalized.as_str(), str::trim);
        if cleaned.starts_with('1') {
            Some(PushMode::Mode1)
        } else if cleaned.starts_with('2') {
            Some(PushMode::Mode2)
        } else if cleaned.starts_with('3') {
            Some(PushMode::Mode3)
        } else {
            None
        }
    };

    // Prefer exact choice via `preference_choice` when value is `1|2|3`, and
    // also support descriptive values like `2 (PRs always)` via `preference_value`.
    let from_hygiene = match preference_choice(git_hygiene_texts, "push mode", &["1", "2", "3"], "")
    {
        "1" => Some(PushMode::Mode1),
        "2" => Some(PushMode::Mode2),
        "3" => Some(PushMode::Mode3),
        _ => preference_value(git_hygiene_texts, "push mode")
            .as_deref()
            .and_then(parse_mode_token),
    };

    let from_push_mode = match preference_choice(push_mode_texts, "mode", &["1", "2", "3"], "") {
        "1" => Some(PushMode::Mode1),
        "2" => Some(PushMode::Mode2),
        "3" => Some(PushMode::Mode3),
        _ => preference_value(push_mode_texts, "mode")
            .as_deref()
            .and_then(parse_mode_token),
    };

    from_push_mode.or(from_hygiene).unwrap_or(PushMode::Unset)
}

/// Formats a push-mode diagnostic in the uniform template:
/// ``Push-mode guard (`git-hygiene-and-workflows`): <finding>; <why>. Push a feature branch and open the pull request: `git push --set-upstream origin <branch>` then `git-marshal sync`.``
#[must_use]
pub fn format_push_mode_message(finding: &str, why: &str) -> String {
    format!(
        "Push-mode guard (`git-hygiene-and-workflows`): {finding}; {why}. \
         Push a feature branch and open the pull request: \
         `git push --set-upstream origin <branch>` then `git-marshal sync`."
    )
}

/// Extracts all `git push` invocations (with `-C` dirs and raw push args) from
/// `command_line`, recursing into `bash -c`/`sh -c`/`zsh -c`/`eval`.
#[must_use]
pub fn extract_git_pushes(command_line: &str) -> Vec<ParsedGitPush> {
    extract_simple_commands(command_line)
        .into_iter()
        .flat_map(|words| inspect_words_for_git_push(&words))
        .collect()
}

/// Evaluates PreToolUse `git push` commands in `command_line` against the
/// push-mode policy.
#[must_use]
pub fn evaluate_push_mode_guard<E: PushModeEdge>(
    command_line: &str,
    base_cwd: &Path,
    edge: &E,
) -> PushModeDecision {
    let pushes = extract_git_pushes(command_line);
    if pushes.is_empty() {
        return PushModeDecision::Allow;
    }

    let mut pending_ask: Option<String> = None;

    for push in pushes {
        let repo_dir = resolve_repo_dir(base_cwd, &push.repo_dirs);
        // Quick parse without tags first to extract explicit remote name.
        let initial = resolve_push_targets_with_tags(
            &push.args,
            None,
            None,
            PushDefault::Simple,
            &BTreeSet::new(),
        );
        if initial.dry_run {
            continue;
        }

        let ctx = edge.inspect_local_context(&repo_dir, initial.remote.as_deref());
        let resolved = resolve_push_targets_with_tags(
            &push.args,
            ctx.current_branch.as_deref(),
            ctx.upstream_branch.as_deref(),
            ctx.push_default,
            &ctx.known_tags,
        );

        match decide_pretooluse_push(&resolved.targets, &ctx) {
            PushModeDecision::Block(msg) => return PushModeDecision::Block(msg),
            PushModeDecision::Ask(msg) => {
                if pending_ask.is_none() {
                    pending_ask = Some(msg);
                }
            }
            PushModeDecision::Allow => {}
        }
    }

    pending_ask.map_or(PushModeDecision::Allow, PushModeDecision::Ask)
}

/// Evaluates a `pre-push` hook's ref updates against the push-mode policy.
#[must_use]
pub fn evaluate_pre_push_mode(
    updates: &[PrePushRefUpdate],
    ctx: &LocalPushContext,
) -> PrePushModeDecision {
    let targets: Vec<PushTarget> = updates
        .iter()
        .filter_map(|u| {
            if u.remote_ref.starts_with("refs/tags/") {
                return None;
            }
            let branch = u
                .remote_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&u.remote_ref);
            Some(PushTarget::Branch(branch.to_owned()))
        })
        .collect();

    if targets.is_empty() {
        return PrePushModeDecision::Allow;
    }

    let Some(default_branch) = ctx.remote_default_branch.as_deref() else {
        return PrePushModeDecision::Allow;
    };

    let hits_default = targets_hit_default(&targets, default_branch);
    match ctx.push_mode {
        PushMode::Mode1 | PushMode::Mode3 => PrePushModeDecision::Allow,
        PushMode::Mode2 => {
            if hits_default {
                PrePushModeDecision::Block(format_push_mode_message(
                    &format!(
                        "push targets default branch `{default_branch}` under Mode 2 (PRs always)"
                    ),
                    "direct pushes to the default branch bypass pull request review",
                ))
            } else {
                PrePushModeDecision::Allow
            }
        }
        PushMode::Unset => {
            if hits_default {
                PrePushModeDecision::Notice(format_push_mode_message(
                    &format!(
                        "push targets default branch `{default_branch}` with no push mode configured"
                    ),
                    "set `- Mode: 1|2|3` in `.agents/skills/git-workflow-push-mode.preferences.md`",
                ))
            } else {
                PrePushModeDecision::Allow
            }
        }
    }
}

/// Pure decision function for PreToolUse `git push` targets given
/// [`LocalPushContext`].
#[must_use]
pub fn decide_pretooluse_push(targets: &[PushTarget], ctx: &LocalPushContext) -> PushModeDecision {
    if targets.is_empty() {
        return PushModeDecision::Allow;
    }

    match ctx.push_mode {
        PushMode::Mode1 => PushModeDecision::Allow,
        PushMode::Mode3 => {
            let desc = describe_targets(targets);
            PushModeDecision::Ask(format_push_mode_message(
                &format!("push to {desc} requires confirmation under Mode 3 (ask each time)"),
                "confirm whether this push should proceed directly or via a pull request",
            ))
        }
        PushMode::Mode2 => {
            let Some(default_branch) = ctx.remote_default_branch.as_deref() else {
                return PushModeDecision::Allow;
            };
            if targets_hit_default(targets, default_branch) {
                PushModeDecision::Block(format_push_mode_message(
                    &format!(
                        "push targets default branch `{default_branch}` under Mode 2 (PRs always)"
                    ),
                    "direct pushes to the default branch bypass pull request review",
                ))
            } else {
                PushModeDecision::Allow
            }
        }
        PushMode::Unset => {
            let Some(default_branch) = ctx.remote_default_branch.as_deref() else {
                return PushModeDecision::Allow;
            };
            if targets_hit_default(targets, default_branch) {
                let msg = format_push_mode_message(
                    &format!(
                        "push targets default branch `{default_branch}` with no push mode configured"
                    ),
                    "confirm push mode before pushing to the default branch",
                );
                if ctx.unattended_commit_only {
                    PushModeDecision::Block(msg)
                } else {
                    PushModeDecision::Ask(msg)
                }
            } else {
                PushModeDecision::Allow
            }
        }
    }
}

fn targets_hit_default(targets: &[PushTarget], default_branch: &str) -> bool {
    targets.iter().any(|target| match target {
        PushTarget::Branch(name) => name == default_branch,
        PushTarget::AllBranches => true,
    })
}

fn describe_targets(targets: &[PushTarget]) -> String {
    targets
        .iter()
        .map(|target| match target {
            PushTarget::Branch(name) => format!("`{name}`"),
            PushTarget::AllBranches => "all branches".to_owned(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn inspect_words_for_git_push(words: &[String]) -> Vec<ParsedGitPush> {
    let stripped = strip_env_and_wrappers(words);
    let Some((program, args)) = stripped.split_first() else {
        return Vec::new();
    };
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "git" => parse_git_global_prefix(args)
            .filter(|(_, subcommand, _)| *subcommand == "push")
            .map(|(repo_dirs, _, sub_args)| ParsedGitPush {
                repo_dirs,
                args: sub_args.to_vec(),
            })
            .into_iter()
            .collect(),
        "bash" | "sh" | "zsh" => args
            .windows(2)
            .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
            .map(extract_git_pushes)
            .unwrap_or_default(),
        "eval" => extract_git_pushes(&args.join(" ")),
        _ => Vec::new(),
    }
}

fn load_push_mode_preferences(toplevel: &Path) -> PushMode {
    let push_mode_texts = read_skill_preference_files("git-workflow-push-mode", toplevel);
    let git_hygiene_texts = read_skill_preference_files("git-hygiene-and-workflows", toplevel);
    push_mode_from_preferences(&push_mode_texts, &git_hygiene_texts)
}

fn read_skill_preference_files(skill: &str, toplevel: &Path) -> Vec<String> {
    let filename = format!("{skill}.preferences.md");
    let user_path = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|dir| PathBuf::from(dir).join("skills").join(&filename))
        .or_else(|| {
            std::env::var("HOME").ok().map(|home| {
                PathBuf::from(home)
                    .join(".claude")
                    .join("skills")
                    .join(&filename)
            })
        });

    let project_path = toplevel.join(".agents").join("skills").join(&filename);

    user_path
        .into_iter()
        .chain(std::iter::once(project_path))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
}

fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn git_status_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .is_ok_and(|out| out.status.success())
}
