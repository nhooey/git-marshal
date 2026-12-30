//! Shared CLI argument types, repository/forge loaders, and JSON helpers.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, ValueEnum};
use git_marshal_core::forge::RepoId;
use git_marshal_core::forge::auth::{
    AuthRequest, AuthRuntime, EnvDelta, PrivacyConfig, PrivacyVisibility, ProcessEffects, Reason,
    Scope, collect_auth_env, load_config_xdg,
};
use git_marshal_core::forge::github::GitHubForge;
use git_marshal_core::stack::PrNumber;

use crate::git::LocalRepo;
use crate::privacy::parse_visibility_setting;
use crate::sync::policy::{
    RangeCommit, SingleCommitPolicy, TrailerPolicy, single_commit_policy_from_preferences,
};
use crate::sync::{AttributionPolicy, RenderOptions};

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct ConfigOverrideArgs {
    /// Override a configuration key with YAML (`key.path=yaml_value`); repeatable.
    #[arg(long = "set", value_name = "KEY.PATH=YAML_VALUE", global = true)]
    pub(crate) set: Vec<String>,

    /// Path to a SecretSpec TOML manifest (pass "" to unset and enable auto-discovery).
    #[arg(long, global = true)]
    pub(crate) secretspec_file: Option<OsString>,

    /// SecretSpec profile for standard operations (`plugins.secretspec.profiles.standard`).
    #[arg(long, global = true)]
    pub(crate) secretspec_profile: Option<String>,

    /// SecretSpec profile for merge elevation (`plugins.secretspec.profiles.merge`).
    #[arg(long, global = true)]
    pub(crate) secretspec_merge_profile: Option<String>,

    /// SecretSpec secret key name (`plugins.secretspec.secret`).
    #[arg(long, global = true)]
    pub(crate) secretspec_secret: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CliAuthOverrides {
    pub(crate) cli_sets: Vec<String>,
    pub(crate) merge_profile_from_cli: bool,
}

impl ConfigOverrideArgs {
    pub(crate) fn to_auth_overrides(&self) -> CliAuthOverrides {
        let mut cli_sets = Vec::new();
        let mut merge_profile_from_cli = false;

        if let Some(ref raw_file) = self.secretspec_file {
            let text = raw_file.to_string_lossy();
            if text.is_empty() {
                cli_sets.push("plugins.secretspec.file=null".to_owned());
            } else {
                let quoted = serde_json::to_string(text.as_ref())
                    .unwrap_or_else(|_| format!("{:?}", text.as_ref()));
                cli_sets.push(format!("plugins.secretspec.file={quoted}"));
            }
        }
        if let Some(ref profile) = self.secretspec_profile {
            let quoted = serde_json::to_string(profile).unwrap_or_else(|_| format!("{profile:?}"));
            cli_sets.push(format!("plugins.secretspec.profiles.standard={quoted}"));
        }
        if let Some(ref merge_profile) = self.secretspec_merge_profile {
            let quoted = serde_json::to_string(merge_profile)
                .unwrap_or_else(|_| format!("{merge_profile:?}"));
            cli_sets.push(format!("plugins.secretspec.profiles.merge={quoted}"));
            merge_profile_from_cli = true;
        }
        if let Some(ref secret) = self.secretspec_secret {
            let quoted = serde_json::to_string(secret).unwrap_or_else(|_| format!("{secret:?}"));
            cli_sets.push(format!("plugins.secretspec.secret={quoted}"));
        }

        for raw in &self.set {
            if let Some((path, _)) = raw.split_once('=')
                && path.trim() == "plugins.secretspec.profiles.merge"
            {
                merge_profile_from_cli = true;
            }
            cli_sets.push(raw.clone());
        }

        CliAuthOverrides {
            cli_sets,
            merge_profile_from_cli,
        }
    }
}

#[derive(Debug, Clone, Parser)]
pub(crate) struct CommonSyncArgs {
    /// Base branch (defaults to repository default branch).
    #[arg(long)]
    pub(crate) base: Option<String>,

    /// Head branch (defaults to current branch).
    #[arg(long)]
    pub(crate) head: Option<String>,

    /// Repository slug (`owner/name`; defaults to `origin`).
    #[arg(long)]
    pub(crate) repo: Option<String>,

    /// Explicit pull request number.
    #[arg(long)]
    pub(crate) pr: Option<u64>,

    /// Explicit commit range `<a>..<b>` (defaults to `<base>..<head>`, preferring `origin/<base>` when ahead of or diverged from local `<base>`).
    #[arg(long)]
    pub(crate) range: Option<String>,

    /// Commit SHA prefix whose subject and body serve as the lead commit.
    #[arg(long)]
    pub(crate) lead: Option<String>,

    /// Whether to drop (default) or keep non-policy commit trailers in the body.
    #[arg(long, value_enum, default_value_t = TrailersArg::Drop)]
    pub(crate) trailers: TrailersArg,

    /// Custom attribution footer line.
    #[arg(long, conflicts_with = "no_footer")]
    pub(crate) footer: Option<String>,

    /// Omit the attribution line while keeping the invisible pr-body marker.
    #[arg(long)]
    pub(crate) no_footer: bool,

    /// Skip paragraph unwrapping.
    #[arg(long)]
    pub(crate) verbatim: bool,

    /// Allow merge commits in the pull request range (unrelated-history subtree imports are allowed automatically when paired with an allowed `Multi-commit:` trailer).
    #[arg(long)]
    pub(crate) allow_merge_commits: bool,

    /// Suppress non-error output.
    #[arg(long)]
    pub(crate) quiet: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum TrailersArg {
    Drop,
    Keep,
}

pub(crate) struct GitContext {
    pub(crate) cwd: PathBuf,
    pub(crate) repo: RepoId,
    pub(crate) head_ref: String,
    pub(crate) base_ref: String,
    pub(crate) explicit_pr: Option<PrNumber>,
    pub(crate) commits: Vec<RangeCommit>,
    pub(crate) local_git_visibility: Option<PrivacyVisibility>,
}

pub(crate) fn load_git_context(args: &CommonSyncArgs) -> Result<GitContext, String> {
    let cwd = std::env::current_dir().map_err(|err| err.to_string())?;
    let local = LocalRepo::discover(&cwd).map_err(|err| err.to_string())?;

    let repo = match &args.repo {
        Some(slug) => RepoId::parse(slug).map_err(|err| err.to_string())?,
        None => local.origin_repo_id().map_err(|err| err.to_string())?,
    };
    let head_ref = match &args.head {
        Some(head) => head.clone(),
        None => local.current_branch().map_err(|err| err.to_string())?,
    };
    let base_ref = match &args.base {
        Some(base) => base.clone(),
        None => local.default_branch().map_err(|err| err.to_string())?,
    };
    let explicit_pr = args
        .pr
        .map(PrNumber::new)
        .transpose()
        .map_err(|err| err.to_string())?;

    let (range_base, range_head) = match &args.range {
        Some(raw) => raw
            .split_once("..")
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .ok_or_else(|| format!("--range takes <a>..<b>, not {raw}"))?,
        None => {
            let resolved_base = local
                .resolve_default_range_base(&base_ref, &head_ref)
                .map_err(|err| err.to_string())?;
            (resolved_base, head_ref.clone())
        }
    };

    let commits = local
        .read_commit_range(&range_base, &range_head)
        .map_err(|err| err.to_string())?;
    let local_git_visibility = local
        .local_visibility_override()
        .and_then(|raw| parse_visibility_setting(&raw));

    Ok(GitContext {
        cwd,
        repo,
        head_ref,
        base_ref,
        explicit_pr,
        commits,
        local_git_visibility,
    })
}

pub(crate) fn load_privacy_config(
    project_dir: &Path,
    auth_overrides: &CliAuthOverrides,
) -> Result<PrivacyConfig, String> {
    let repo_root = LocalRepo::discover(project_dir)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| project_dir.to_path_buf());
    load_config_xdg(None, Some(&repo_root), &auth_overrides.cli_sets)
        .map(|loaded| loaded.value.privacy)
        .map_err(|err| err.to_string())
}

pub(crate) fn build_render_options(args: &CommonSyncArgs) -> RenderOptions {
    let attribution = if args.no_footer {
        AttributionPolicy::None
    } else if let Some(custom) = &args.footer {
        AttributionPolicy::Custom(custom.clone())
    } else {
        AttributionPolicy::InheritFromCommits
    };
    let trailers = match args.trailers {
        TrailersArg::Drop => TrailerPolicy::Drop,
        TrailersArg::Keep => TrailerPolicy::Keep,
    };

    RenderOptions {
        lead_prefix: args.lead.clone(),
        trailers,
        attribution,
        verbatim: args.verbatim,
        allow_merge_commits: args.allow_merge_commits,
        public_privacy: None,
    }
}

pub(crate) fn load_single_commit_policy(project_dir: &Path) -> SingleCommitPolicy {
    let texts = read_preference_files("github-hygiene-single-commit-pull-requests", project_dir);
    single_commit_policy_from_preferences(&texts)
}

pub(crate) fn read_preference_files(skill: &str, project_dir: &Path) -> Vec<String> {
    let filename = format!("{skill}.preferences.md");
    let user_claude_path = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|config_dir| PathBuf::from(config_dir).join("skills").join(&filename))
        .or_else(|| {
            std::env::var("HOME").ok().map(|home| {
                PathBuf::from(home)
                    .join(".claude")
                    .join("skills")
                    .join(&filename)
            })
        });

    let user_agents_path = std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".agents")
            .join("skills")
            .join(&filename)
    });

    let project_path = std::env::var("CLAUDE_PROJECT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| project_dir.to_path_buf())
        .join(".agents")
        .join("skills")
        .join(&filename);

    user_claude_path
        .into_iter()
        .chain(user_agents_path)
        .chain(std::iter::once(project_path))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
}

pub(crate) fn resolve_repo_arg(repo_arg: Option<&str>) -> Result<RepoId, String> {
    match repo_arg {
        Some(slug) => RepoId::parse(slug).map_err(|err| err.to_string()),
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            LocalRepo::discover(&cwd)
                .and_then(|local| local.origin_repo_id())
                .map_err(|err| err.to_string())
        }
    }
}

struct StandardAuthSession {
    runtime: AuthRuntime,
    env: git_marshal_core::forge::auth::AuthEnv,
    req: AuthRequest,
    fx: ProcessEffects,
    forge: GitHubForge,
}

fn open_standard_auth_session(
    auth_overrides: &CliAuthOverrides,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<StandardAuthSession, String> {
    let repo_root = LocalRepo::discover(project_dir)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| project_dir.to_path_buf());
    let loaded = load_config_xdg(None, Some(&repo_root), &auth_overrides.cli_sets)
        .map_err(|err| err.to_string())?;
    let runtime = AuthRuntime::from_config(&loaded.value, auth_overrides.merge_profile_from_cli)
        .map_err(|err| err.to_string())?;
    let env = collect_auth_env(Some(&repo_root));
    let req = AuthRequest {
        scope: Scope::Standard,
        reason: Reason::new(reason).map_err(|err| err.to_string())?,
    };
    let mut fx = ProcessEffects::new(quiet);
    let transport = runtime
        .open_http_transport(&req, &env, &mut fx)
        .map_err(|err| err.to_string())?;
    let forge = GitHubForge::from_transport(&transport).map_err(|err| err.to_string())?;
    Ok(StandardAuthSession {
        runtime,
        env,
        req,
        fx,
        forge,
    })
}

pub(crate) fn build_github_forge(
    auth_overrides: &CliAuthOverrides,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<GitHubForge, String> {
    Ok(open_standard_auth_session(auth_overrides, project_dir, reason, quiet)?.forge)
}

pub(crate) fn build_github_forge_and_child_env(
    auth_overrides: &CliAuthOverrides,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<(GitHubForge, EnvDelta), String> {
    // Share one ProcessEffects across both capabilities so equal SecretSpecGet plans
    // invoke `secretspec get` only once per run.
    let mut session = open_standard_auth_session(auth_overrides, project_dir, reason, quiet)?;
    let child_env = session
        .runtime
        .resolve_child_credentials(&session.req, &session.env, &mut session.fx)
        .map_err(|err| err.to_string())?;
    Ok((session.forge, child_env))
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    label: &str,
) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {label} {}: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("failed to parse {label} {} as JSON: {err}", path.display()))
}

pub(crate) fn print_json<T: serde::Serialize>(value: &T) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            eprintln!("failed to serialize JSON output: {err}");
            1
        }
    }
}
