//! Pure GitHub token resolution planning and thin SecretSpec subprocess edge.
//!
//! Resolves a GitHub token across four explicit layers:
//! 1. Environment variables (`GH_TOKEN`, then `GITHUB_TOKEN`) for standard operations.
//! 2. CLI flags (`--secretspec-file`, `--secretspec-profile`, `--secretspec-secret`).
//! 3. TOML configuration (`${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.toml`,
//!    optionally overridden by `.git-marshal.toml` in the repository root).
//! 4. Auto-discovery (`./secretspec.toml` if it declares the requested secret under
//!    the requested profile, then `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`).
//!
//! Merge operations (`AuthScope::Merge`) skip layer 1 so everyday read/write
//! environment tokens never bypass merge elevation.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use thiserror::Error;

/// Embedded shipped default configuration parsed as the base layer on every
/// configuration load.
pub const SHIPPED_DEFAULTS_TOML: &str = include_str!("defaults.toml");

/// Operation scope controlling whether environment variables may satisfy auth
/// and which default SecretSpec profile is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthScope {
    /// Standard pull-request operations: prefers `GH_TOKEN`/`GITHUB_TOKEN`,
    /// falling back to `profile` (default `"default"`).
    Standard,
    /// Elevated merge operations: skips `GH_TOKEN`/`GITHUB_TOKEN` and resolves
    /// through SecretSpec using `merge_profile` (default `"pull-request-merge"`).
    Merge,
}

/// CLI flag overrides for SecretSpec token resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthFlags {
    pub secretspec_file: Option<PathBuf>,
    pub secretspec_profile: Option<String>,
    pub secretspec_secret: Option<String>,
}

/// Where a SecretSpec file path originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthSource {
    CliFlag,
    ProjectConfig,
    UserConfig,
    ProjectAutoDiscovery,
    UserAutoDiscovery,
}

/// Pure, inspectable authentication plan produced before touching any subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPlan {
    EnvVar {
        name: &'static str,
    },
    SecretSpec {
        file: PathBuf,
        profile: String,
        secret: String,
        reason: String,
        source: AuthSource,
    },
    Missing,
}

/// Effective SecretSpec configuration after merging user and project TOML over
/// shipped defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSpecConfig {
    pub file: Option<(PathBuf, AuthSource)>,
    pub profile: String,
    pub merge_profile: String,
    pub secret: String,
}

/// Snapshot of environment variables and probed configuration files passed into
/// the pure planner.
#[derive(Clone, Default)]
pub struct AuthInputs {
    pub gh_token: Option<String>,
    pub github_token: Option<String>,
    pub secretspec_profile_env: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub user_config: Option<(PathBuf, String)>,
    pub project_config: Option<(PathBuf, String)>,
    pub project_secretspec: Option<(PathBuf, String)>,
    pub user_secretspec_path: Option<PathBuf>,
}

impl fmt::Debug for AuthInputs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthInputs")
            .field("gh_token", &self.gh_token.as_ref().map(|_| "<redacted>"))
            .field(
                "github_token",
                &self.github_token.as_ref().map(|_| "<redacted>"),
            )
            .field("secretspec_profile_env", &self.secretspec_profile_env)
            .field("home_dir", &self.home_dir)
            .field("xdg_config_home", &self.xdg_config_home)
            .field(
                "user_config",
                &self.user_config.as_ref().map(|(path, _)| path),
            )
            .field(
                "project_config",
                &self.project_config.as_ref().map(|(path, _)| path),
            )
            .field(
                "project_secretspec",
                &self.project_secretspec.as_ref().map(|(path, _)| path),
            )
            .field("user_secretspec_path", &self.user_secretspec_path)
            .finish()
    }
}

/// Errors produced while planning or resolving a GitHub token.
///
/// Secret values are never stored in or formatted by any variant.
#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid git-marshal config `{}`: {detail}", path.display())]
    InvalidConfig { path: PathBuf, detail: String },

    #[error(
        "missing GitHub token: set GH_TOKEN or GITHUB_TOKEN, pass --secretspec-file <path>, \
         or configure [auth.secretspec] / secretspec.toml"
    )]
    MissingStandardToken,

    #[error(
        "missing elevated merge token: pass --secretspec-file <path> or provide a \
         secretspec.toml declaring the merge profile"
    )]
    MissingMergeToken,

    #[error("`secretspec` binary was not found on PATH")]
    SecretSpecNotFound,

    #[error(
        "secretspec failed for {secret} (file={}, profile={profile}, exit={exit_display}){stderr_suffix}",
        file.display(),
        exit_display = exit_code.map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        stderr_suffix = if stderr.is_empty() { String::new() } else { format!(": {stderr}") }
    )]
    SecretSpecFailed {
        file: PathBuf,
        profile: String,
        secret: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("secretspec returned an empty value for {secret} (profile={profile})")]
    EmptyToken { profile: String, secret: String },

    #[error("failed to execute `secretspec`: {0}")]
    SpawnFailed(String),
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ConfigFile {
    auth: Option<AuthSection>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AuthSection {
    secretspec: Option<SecretSpecPartialConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SecretSpecPartialConfig {
    file: Option<String>,
    profile: Option<String>,
    merge_profile: Option<String>,
    secret: Option<String>,
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.toml`.
#[must_use]
pub fn user_config_path(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_base_dir(xdg_config_home, home_dir)
        .map(|base| base.join("git-marshal").join("config.toml"))
}

/// Returns `<project_dir>/.git-marshal.toml`.
#[must_use]
pub fn project_config_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".git-marshal.toml")
}

/// Returns `<project_dir>/secretspec.toml`.
#[must_use]
pub fn project_secretspec_path(project_dir: &Path) -> PathBuf {
    project_dir.join("secretspec.toml")
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`.
#[must_use]
pub fn user_secretspec_path(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_base_dir(xdg_config_home, home_dir)
        .map(|base| base.join("secretspec").join("github.toml"))
}

fn config_base_dir(xdg_config_home: Option<&Path>, home_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home
        && !xdg.as_os_str().is_empty()
    {
        return Some(xdg.to_path_buf());
    }
    home_dir
        .filter(|home| !home.as_os_str().is_empty())
        .map(|home| home.join(".config"))
}

/// Expands a leading `~` or `~/` using `home_dir`.
#[must_use]
pub fn expand_tilde(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(home) = home_dir else {
        return path.to_path_buf();
    };
    if path == Path::new("~") {
        return home.to_path_buf();
    }
    if let Ok(rest) = path.strip_prefix("~") {
        return home.join(rest);
    }
    path.to_path_buf()
}

/// Abbreviates a leading `home_dir` prefix to `~` for display.
#[must_use]
pub fn abbreviate_home(path: &Path, home_dir: Option<&Path>) -> String {
    if let Some(home) = home_dir
        && !home.as_os_str().is_empty()
    {
        if path == home {
            return "~".to_owned();
        }
        if let Ok(rest) = path.strip_prefix(home) {
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

/// Parses [`SHIPPED_DEFAULTS_TOML`] as the base [`SecretSpecConfig`].
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if the embedded defaults fail to parse
/// or omit any required default key.
pub fn load_shipped_defaults() -> Result<SecretSpecConfig, AuthError> {
    let defaults_path = Path::new("<shipped defaults>");
    let parsed: ConfigFile =
        toml::from_str(SHIPPED_DEFAULTS_TOML).map_err(|err| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: err.to_string(),
        })?;
    let partial = parsed
        .auth
        .and_then(|auth| auth.secretspec)
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing [auth.secretspec] table in shipped defaults".to_owned(),
        })?;

    let file = partial
        .file
        .filter(|value| !value.trim().is_empty())
        .map(|value| (PathBuf::from(value), AuthSource::UserConfig));
    let profile = partial
        .profile
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing auth.secretspec.profile in shipped defaults".to_owned(),
        })?;
    let merge_profile = partial
        .merge_profile
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing auth.secretspec.merge_profile in shipped defaults".to_owned(),
        })?;
    let secret = partial
        .secret
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing auth.secretspec.secret in shipped defaults".to_owned(),
        })?;

    Ok(SecretSpecConfig {
        file,
        profile,
        merge_profile,
        secret,
    })
}

/// Merges optional user and project TOML config files over shipped defaults.
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if either TOML document fails to parse.
pub fn merge_config(
    user_config: Option<(&Path, &str)>,
    project_config: Option<(&Path, &str)>,
    home_dir: Option<&Path>,
) -> Result<SecretSpecConfig, AuthError> {
    let mut config = load_shipped_defaults()?;

    if let Some((path, text)) = user_config {
        apply_partial_config(&mut config, path, text, AuthSource::UserConfig, home_dir)?;
    }
    if let Some((path, text)) = project_config {
        apply_partial_config(&mut config, path, text, AuthSource::ProjectConfig, home_dir)?;
    }

    Ok(config)
}

fn apply_partial_config(
    config: &mut SecretSpecConfig,
    path: &Path,
    text: &str,
    source: AuthSource,
    home_dir: Option<&Path>,
) -> Result<(), AuthError> {
    let parsed: ConfigFile = toml::from_str(text).map_err(|err| AuthError::InvalidConfig {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    let Some(partial) = parsed.auth.and_then(|auth| auth.secretspec) else {
        return Ok(());
    };

    if let Some(file) = partial.file.filter(|value| !value.trim().is_empty()) {
        config.file = Some((expand_tilde(Path::new(&file), home_dir), source));
    }
    if let Some(profile) = partial.profile.filter(|value| !value.trim().is_empty()) {
        config.profile = profile;
    }
    if let Some(merge_profile) = partial
        .merge_profile
        .filter(|value| !value.trim().is_empty())
    {
        config.merge_profile = merge_profile;
    }
    if let Some(secret) = partial.secret.filter(|value| !value.trim().is_empty()) {
        config.secret = secret;
    }

    Ok(())
}

/// Returns `true` when `toml_text` is a valid SecretSpec file whose
/// `[profiles.<profile>]` table declares `secret`.
#[must_use]
pub fn secretspec_declares_secret(toml_text: &str, profile: &str, secret: &str) -> bool {
    let Ok(value) = toml::from_str::<toml::Value>(toml_text) else {
        return false;
    };
    value
        .get("profiles")
        .and_then(toml::Value::as_table)
        .and_then(|profiles| profiles.get(profile))
        .and_then(toml::Value::as_table)
        .is_some_and(|entries| entries.contains_key(secret))
}

/// Plans how a GitHub token will be resolved without performing I/O.
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if a configured TOML file is malformed.
pub fn plan_auth(
    scope: AuthScope,
    flags: &AuthFlags,
    reason: &str,
    inputs: &AuthInputs,
) -> Result<AuthPlan, AuthError> {
    if scope == AuthScope::Standard {
        if non_empty_str(inputs.gh_token.as_deref()).is_some() {
            return Ok(AuthPlan::EnvVar { name: "GH_TOKEN" });
        }
        if non_empty_str(inputs.github_token.as_deref()).is_some() {
            return Ok(AuthPlan::EnvVar {
                name: "GITHUB_TOKEN",
            });
        }
    }

    let home_dir = inputs.home_dir.as_deref();
    let config = merge_config(
        inputs
            .user_config
            .as_ref()
            .map(|(path, text)| (path.as_path(), text.as_str())),
        inputs
            .project_config
            .as_ref()
            .map(|(path, text)| (path.as_path(), text.as_str())),
        home_dir,
    )?;

    let profile = if let Some(flag_profile) = non_empty_str(flags.secretspec_profile.as_deref()) {
        flag_profile.to_owned()
    } else if scope == AuthScope::Merge {
        non_empty_str(inputs.secretspec_profile_env.as_deref())
            .map_or_else(|| config.merge_profile.clone(), str::to_owned)
    } else {
        config.profile.clone()
    };

    let secret = non_empty_str(flags.secretspec_secret.as_deref())
        .map_or_else(|| config.secret.clone(), str::to_owned);

    let resolved_file = if let Some(flag_file) = flags
        .secretspec_file
        .as_deref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        Some((expand_tilde(flag_file, home_dir), AuthSource::CliFlag))
    } else if let Some((config_file, source)) = config.file {
        Some((config_file, source))
    } else if let Some((project_file, project_toml)) = &inputs.project_secretspec
        && secretspec_declares_secret(project_toml, &profile, &secret)
    {
        Some((project_file.clone(), AuthSource::ProjectAutoDiscovery))
    } else {
        inputs
            .user_secretspec_path
            .as_ref()
            .map(|user_file| (user_file.clone(), AuthSource::UserAutoDiscovery))
    };

    match resolved_file {
        Some((file, source)) => Ok(AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason: reason.to_owned(),
            source,
        }),
        None => Ok(AuthPlan::Missing),
    }
}

/// Formats the transparency notice written to `stderr` before invoking
/// `secretspec`, abbreviating `home_dir` to `~` when possible.
#[must_use]
pub fn format_stderr_notice_with_home(plan: &AuthPlan, home_dir: Option<&Path>) -> Option<String> {
    match plan {
        AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason,
            ..
        } => {
            let display_file = abbreviate_home(file, home_dir);
            Some(format!(
                "auth: reading {secret} via secretspec ({display_file}, profile={profile}, reason=\"{reason}\")"
            ))
        }
        AuthPlan::EnvVar { .. } | AuthPlan::Missing => None,
    }
}

/// Formats the transparency notice using the current process `HOME` for `~`
/// abbreviation.
#[must_use]
pub fn format_stderr_notice(plan: &AuthPlan) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    format_stderr_notice_with_home(plan, home.as_deref())
}

fn non_empty_str(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

/// Arguments for a single `secretspec get` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretSpecInvocation<'a> {
    pub file: &'a Path,
    pub profile: &'a str,
    pub secret: &'a str,
    pub reason: &'a str,
}

/// Effect trait isolating the `secretspec` subprocess from token resolution.
pub trait TokenRunner {
    /// Invokes `secretspec get` and returns the trimmed secret value.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError`] without leaking any secret bytes if the command
    /// fails or returns an empty value.
    fn get_secret(&self, invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError>;
}

/// Production [`TokenRunner`] invoking `secretspec` from `PATH`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessSecretSpecRunner;

impl TokenRunner for ProcessSecretSpecRunner {
    fn get_secret(&self, invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError> {
        let output = Command::new("secretspec")
            .arg("get")
            .arg("--file")
            .arg(invocation.file)
            .arg("--profile")
            .arg(invocation.profile)
            .arg("--reason")
            .arg(invocation.reason)
            .arg(invocation.secret)
            .output()
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    AuthError::SecretSpecNotFound
                } else {
                    AuthError::SpawnFailed(err.to_string())
                }
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AuthError::SecretSpecFailed {
                file: invocation.file.to_path_buf(),
                profile: invocation.profile.to_owned(),
                secret: invocation.secret.to_owned(),
                exit_code: output.status.code(),
                stderr,
            });
        }

        let stdout = String::from_utf8(output.stdout).map_err(|_| AuthError::SecretSpecFailed {
            file: invocation.file.to_path_buf(),
            profile: invocation.profile.to_owned(),
            secret: invocation.secret.to_owned(),
            exit_code: output.status.code(),
            stderr: "secretspec output was not valid UTF-8".to_owned(),
        })?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(AuthError::EmptyToken {
                profile: invocation.profile.to_owned(),
                secret: invocation.secret.to_owned(),
            });
        }
        Ok(trimmed.to_owned())
    }
}

/// Executes a precomputed [`AuthPlan`] using `runner`, emitting the `stderr`
/// notice before invoking `secretspec` unless `quiet` is true.
///
/// # Errors
///
/// Returns [`AuthError`] if the plan is [`AuthPlan::Missing`] or if `runner`
/// fails.
pub fn resolve_token_with_runner<W: Write>(
    scope: AuthScope,
    plan: &AuthPlan,
    inputs: &AuthInputs,
    runner: &dyn TokenRunner,
    quiet: bool,
    stderr: &mut W,
) -> Result<String, AuthError> {
    match plan {
        AuthPlan::EnvVar { name } => {
            let raw = match *name {
                "GH_TOKEN" => inputs.gh_token.as_deref(),
                "GITHUB_TOKEN" => inputs.github_token.as_deref(),
                _ => None,
            };
            non_empty_str(raw)
                .map(str::to_owned)
                .ok_or(AuthError::MissingStandardToken)
        }
        AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason,
            ..
        } => {
            if !quiet
                && let Some(notice) =
                    format_stderr_notice_with_home(plan, inputs.home_dir.as_deref())
            {
                let _ = writeln!(stderr, "{notice}");
                let _ = stderr.flush();
            }
            runner.get_secret(&SecretSpecInvocation {
                file,
                profile,
                secret,
                reason,
            })
        }
        AuthPlan::Missing => Err(match scope {
            AuthScope::Standard => AuthError::MissingStandardToken,
            AuthScope::Merge => AuthError::MissingMergeToken,
        }),
    }
}

/// Thin filesystem and environment edge that gathers [`AuthInputs`] for
/// `project_dir`.
#[must_use]
pub fn collect_auth_inputs(project_dir: &Path) -> AuthInputs {
    let gh_token = std::env::var("GH_TOKEN").ok();
    let github_token = std::env::var("GITHUB_TOKEN").ok();
    let secretspec_profile_env = std::env::var("SECRETSPEC_PROFILE").ok();
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);

    let user_config =
        user_config_path(xdg_config_home.as_deref(), home_dir.as_deref()).and_then(|path| {
            std::fs::read_to_string(&path)
                .ok()
                .map(|contents| (path, contents))
        });

    let project_cfg_path = project_config_path(project_dir);
    let project_config = std::fs::read_to_string(&project_cfg_path)
        .ok()
        .map(|contents| (project_cfg_path, contents));

    let proj_secretspec_path = project_secretspec_path(project_dir);
    let project_secretspec = std::fs::read_to_string(&proj_secretspec_path)
        .ok()
        .map(|contents| (proj_secretspec_path, contents));

    let user_secretspec = user_secretspec_path(xdg_config_home.as_deref(), home_dir.as_deref())
        .filter(|path| path.is_file());

    AuthInputs {
        gh_token,
        github_token,
        secretspec_profile_env,
        home_dir,
        xdg_config_home,
        user_config,
        project_config,
        project_secretspec,
        user_secretspec_path: user_secretspec,
    }
}

/// Plans and resolves a GitHub token from the process environment, config files,
/// or `secretspec` on `PATH`.
///
/// # Errors
///
/// Returns [`AuthError`] if configuration is invalid, no token source is
/// available, or `secretspec` fails.
pub fn resolve_github_token(
    scope: AuthScope,
    flags: &AuthFlags,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<String, AuthError> {
    let inputs = collect_auth_inputs(project_dir);
    let plan = plan_auth(scope, flags, reason, &inputs)?;
    let mut stderr = std::io::stderr();
    resolve_token_with_runner(
        scope,
        &plan,
        &inputs,
        &ProcessSecretSpecRunner,
        quiet,
        &mut stderr,
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    struct RecordedInvocation {
        file: PathBuf,
        profile: String,
        secret: String,
        reason: String,
    }

    struct MockRunner {
        result: Result<String, AuthError>,
        recorded: RefCell<Vec<RecordedInvocation>>,
    }

    impl MockRunner {
        fn returning_ok(token: &str) -> Self {
            Self {
                result: Ok(token.to_owned()),
                recorded: RefCell::new(Vec::new()),
            }
        }

        fn returning_err(err: AuthError) -> Self {
            Self {
                result: Err(err),
                recorded: RefCell::new(Vec::new()),
            }
        }
    }

    impl TokenRunner for MockRunner {
        fn get_secret(&self, invocation: &SecretSpecInvocation<'_>) -> Result<String, AuthError> {
            self.recorded.borrow_mut().push(RecordedInvocation {
                file: invocation.file.to_path_buf(),
                profile: invocation.profile.to_owned(),
                secret: invocation.secret.to_owned(),
                reason: invocation.reason.to_owned(),
            });
            match &self.result {
                Ok(token) => Ok(token.clone()),
                Err(AuthError::SecretSpecNotFound) => Err(AuthError::SecretSpecNotFound),
                Err(AuthError::SecretSpecFailed {
                    file,
                    profile,
                    secret,
                    exit_code,
                    stderr,
                }) => Err(AuthError::SecretSpecFailed {
                    file: file.clone(),
                    profile: profile.clone(),
                    secret: secret.clone(),
                    exit_code: *exit_code,
                    stderr: stderr.clone(),
                }),
                Err(AuthError::EmptyToken { profile, secret }) => Err(AuthError::EmptyToken {
                    profile: profile.clone(),
                    secret: secret.clone(),
                }),
                Err(AuthError::SpawnFailed(msg)) => Err(AuthError::SpawnFailed(msg.clone())),
                Err(AuthError::InvalidConfig { path, detail }) => Err(AuthError::InvalidConfig {
                    path: path.clone(),
                    detail: detail.clone(),
                }),
                Err(AuthError::MissingStandardToken) => Err(AuthError::MissingStandardToken),
                Err(AuthError::MissingMergeToken) => Err(AuthError::MissingMergeToken),
            }
        }
    }

    #[test]
    fn env_var_takes_precedence_over_flags_config_and_discovery() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            gh_token: Some("gh-token-value".to_owned()),
            github_token: Some("github-token-value".to_owned()),
            user_secretspec_path: Some(PathBuf::from("/home/dev/.config/secretspec/github.toml")),
            ..AuthInputs::default()
        };
        let flags = AuthFlags {
            secretspec_file: Some(PathBuf::from("/explicit/secretspec.toml")),
            secretspec_profile: Some("custom".to_owned()),
            secretspec_secret: Some("CUSTOM_TOKEN".to_owned()),
        };

        let plan = plan_auth(AuthScope::Standard, &flags, "status owner/repo", &inputs)?;
        assert_eq!(plan, AuthPlan::EnvVar { name: "GH_TOKEN" });

        let mut inputs_github_only = inputs.clone();
        inputs_github_only.gh_token = Some("   ".to_owned());
        let plan_github = plan_auth(
            AuthScope::Standard,
            &flags,
            "status owner/repo",
            &inputs_github_only,
        )?;
        assert_eq!(
            plan_github,
            AuthPlan::EnvVar {
                name: "GITHUB_TOKEN"
            }
        );
        Ok(())
    }

    #[test]
    fn merge_scope_skips_env_vars_and_uses_merge_profile() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            gh_token: Some("everyday-token".to_owned()),
            home_dir: Some(PathBuf::from("/home/dev")),
            user_secretspec_path: Some(PathBuf::from("/home/dev/.config/secretspec/github.toml")),
            ..AuthInputs::default()
        };

        let plan = plan_auth(
            AuthScope::Merge,
            &AuthFlags::default(),
            "merge owner/repo#42",
            &inputs,
        )?;
        assert_eq!(
            plan,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/home/dev/.config/secretspec/github.toml"),
                profile: "pull-request-merge".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "merge owner/repo#42".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );
        Ok(())
    }

    #[test]
    fn cli_flags_override_config_and_auto_discovery() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/home/dev")),
            user_config: Some((
                PathBuf::from("/home/dev/.config/git-marshal/config.toml"),
                r#"
[auth.secretspec]
file = "~/.config/secretspec/from-user.toml"
profile = "user-prof"
secret = "USER_TOKEN"
"#
                .to_owned(),
            )),
            project_secretspec: Some((
                PathBuf::from("/work/repo/secretspec.toml"),
                "[profiles.default]\nGITHUB_TOKEN = {}\n".to_owned(),
            )),
            ..AuthInputs::default()
        };
        let flags = AuthFlags {
            secretspec_file: Some(PathBuf::from("~/custom.toml")),
            secretspec_profile: Some("flag-prof".to_owned()),
            secretspec_secret: Some("FLAG_TOKEN".to_owned()),
        };

        let plan = plan_auth(AuthScope::Standard, &flags, "sync owner/repo", &inputs)?;
        assert_eq!(
            plan,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/home/dev/custom.toml"),
                profile: "flag-prof".to_owned(),
                secret: "FLAG_TOKEN".to_owned(),
                reason: "sync owner/repo".to_owned(),
                source: AuthSource::CliFlag,
            }
        );
        Ok(())
    }

    #[test]
    fn partial_project_config_overrides_user_config_over_defaults() -> Result<(), AuthError> {
        let home = Path::new("/home/dev");
        let user_toml = r#"
[auth.secretspec]
file = "~/.config/secretspec/github.toml"
profile = "read-only"
"#;
        let project_toml = r#"
[auth.secretspec]
merge_profile = "release-merge"
secret = "GH_PAT"
"#;

        let merged = merge_config(
            Some((
                Path::new("/home/dev/.config/git-marshal/config.toml"),
                user_toml,
            )),
            Some((Path::new("/work/repo/.git-marshal.toml"), project_toml)),
            Some(home),
        )?;

        assert_eq!(
            merged.file,
            Some((
                PathBuf::from("/home/dev/.config/secretspec/github.toml"),
                AuthSource::UserConfig
            ))
        );
        assert_eq!(merged.profile, "read-only");
        assert_eq!(merged.merge_profile, "release-merge");
        assert_eq!(merged.secret, "GH_PAT");
        Ok(())
    }

    #[test]
    fn auto_discovery_prefers_project_secretspec_only_when_secret_is_declared()
    -> Result<(), AuthError> {
        let user_file = PathBuf::from("/home/dev/.config/secretspec/github.toml");

        let declaring = AuthInputs {
            project_secretspec: Some((
                PathBuf::from("/work/repo/secretspec.toml"),
                "[profiles.default]\nGITHUB_TOKEN = { required = true }\n".to_owned(),
            )),
            user_secretspec_path: Some(user_file.clone()),
            ..AuthInputs::default()
        };
        let plan_project = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "status owner/repo",
            &declaring,
        )?;
        assert_eq!(
            plan_project,
            AuthPlan::SecretSpec {
                file: PathBuf::from("/work/repo/secretspec.toml"),
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "status owner/repo".to_owned(),
                source: AuthSource::ProjectAutoDiscovery,
            }
        );

        let unrelated = AuthInputs {
            project_secretspec: Some((
                PathBuf::from("/work/repo/secretspec.toml"),
                "[profiles.default]\nDATABASE_URL = { required = true }\n".to_owned(),
            )),
            user_secretspec_path: Some(user_file.clone()),
            ..AuthInputs::default()
        };
        let plan_user = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "status owner/repo",
            &unrelated,
        )?;
        assert_eq!(
            plan_user,
            AuthPlan::SecretSpec {
                file: user_file,
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "status owner/repo".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );

        let empty = AuthInputs::default();
        let plan_missing = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "status owner/repo",
            &empty,
        )?;
        assert_eq!(plan_missing, AuthPlan::Missing);
        Ok(())
    }

    #[test]
    fn formats_stderr_notice_with_home_abbreviation() {
        let home = Path::new("/home/dev");
        let plan = AuthPlan::SecretSpec {
            file: PathBuf::from("/home/dev/.config/secretspec/github.toml"),
            profile: "default".to_owned(),
            secret: "GITHUB_TOKEN".to_owned(),
            reason: "git-marshal status owner/repo".to_owned(),
            source: AuthSource::UserAutoDiscovery,
        };
        assert_eq!(
            format_stderr_notice_with_home(&plan, Some(home)),
            Some(
                "auth: reading GITHUB_TOKEN via secretspec (~/.config/secretspec/github.toml, profile=default, reason=\"git-marshal status owner/repo\")"
                    .to_owned()
            )
        );
        assert_eq!(
            format_stderr_notice_with_home(&AuthPlan::EnvVar { name: "GH_TOKEN" }, Some(home)),
            None
        );
        assert_eq!(
            format_stderr_notice_with_home(&AuthPlan::Missing, Some(home)),
            None
        );
        assert_eq!(
            abbreviate_home(Path::new("/home/dev2/file.toml"), Some(home)),
            "/home/dev2/file.toml"
        );
    }

    #[test]
    fn mocked_runner_receives_exact_arguments_and_emits_notice() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/home/dev")),
            user_secretspec_path: Some(PathBuf::from("/home/dev/.config/secretspec/github.toml")),
            ..AuthInputs::default()
        };
        let plan = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "git-marshal sync owner/repo",
            &inputs,
        )?;
        let runner = MockRunner::returning_ok("secret-tok-123");
        let mut stderr_buf = Vec::new();

        let token = resolve_token_with_runner(
            AuthScope::Standard,
            &plan,
            &inputs,
            &runner,
            false,
            &mut stderr_buf,
        )?;
        assert_eq!(token, "secret-tok-123");

        let notice =
            String::from_utf8(stderr_buf).map_err(|err| AuthError::SpawnFailed(err.to_string()))?;
        assert_eq!(
            notice.trim(),
            "auth: reading GITHUB_TOKEN via secretspec (~/.config/secretspec/github.toml, profile=default, reason=\"git-marshal sync owner/repo\")"
        );
        assert!(!notice.contains("secret-tok-123"));

        let calls = runner.recorded.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].file,
            PathBuf::from("/home/dev/.config/secretspec/github.toml")
        );
        assert_eq!(calls[0].profile, "default");
        assert_eq!(calls[0].secret, "GITHUB_TOKEN");
        assert_eq!(calls[0].reason, "git-marshal sync owner/repo");
        Ok(())
    }

    #[test]
    fn quiet_suppresses_stderr_notice_and_errors_are_clear() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/home/dev")),
            user_secretspec_path: Some(PathBuf::from("/home/dev/.config/secretspec/github.toml")),
            ..AuthInputs::default()
        };
        let plan = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "git-marshal check owner/repo",
            &inputs,
        )?;
        let runner = MockRunner::returning_err(AuthError::SecretSpecNotFound);
        let mut stderr_buf = Vec::new();

        let err = resolve_token_with_runner(
            AuthScope::Standard,
            &plan,
            &inputs,
            &runner,
            true,
            &mut stderr_buf,
        );
        assert!(stderr_buf.is_empty());
        assert!(matches!(err, Err(AuthError::SecretSpecNotFound)));

        let missing_err = resolve_token_with_runner(
            AuthScope::Standard,
            &AuthPlan::Missing,
            &AuthInputs::default(),
            &runner,
            false,
            &mut stderr_buf,
        );
        let err_msg = match missing_err {
            Err(e) => e.to_string(),
            Ok(_) => String::new(),
        };
        assert!(err_msg.contains("GH_TOKEN"));
        assert!(err_msg.contains("GITHUB_TOKEN"));
        assert!(err_msg.contains("--secretspec-file"));
        Ok(())
    }

    #[test]
    fn debug_redacts_env_tokens() {
        let inputs = AuthInputs {
            gh_token: Some("super-secret-gh".to_owned()),
            github_token: Some("super-secret-github".to_owned()),
            ..AuthInputs::default()
        };
        let debug = format!("{inputs:?}");
        assert!(!debug.contains("super-secret-gh"));
        assert!(!debug.contains("super-secret-github"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn shipped_defaults_toml_parses_and_matches_schema_keys() -> Result<(), AuthError> {
        let table: toml::Table =
            toml::from_str(SHIPPED_DEFAULTS_TOML).map_err(|err| AuthError::InvalidConfig {
                path: PathBuf::from("defaults.toml"),
                detail: err.to_string(),
            })?;
        let top_keys: Vec<&str> = table.keys().map(String::as_str).collect();
        assert_eq!(top_keys, vec!["auth"]);

        let auth_table = table
            .get("auth")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| AuthError::InvalidConfig {
                path: PathBuf::from("defaults.toml"),
                detail: "missing [auth] table".to_owned(),
            })?;
        let auth_keys: Vec<&str> = auth_table.keys().map(String::as_str).collect();
        assert_eq!(auth_keys, vec!["secretspec"]);

        let secretspec_table = auth_table
            .get("secretspec")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| AuthError::InvalidConfig {
                path: PathBuf::from("defaults.toml"),
                detail: "missing [auth.secretspec] table".to_owned(),
            })?;
        let mut key_names: Vec<&str> = secretspec_table.keys().map(String::as_str).collect();
        key_names.sort_unstable();
        assert_eq!(
            key_names,
            vec!["file", "merge_profile", "profile", "secret"]
        );

        let defaults = load_shipped_defaults()?;
        assert_eq!(defaults.file, None);
        assert_eq!(defaults.profile, "default");
        assert_eq!(defaults.merge_profile, "pull-request-merge");
        assert_eq!(defaults.secret, "GITHUB_TOKEN");
        Ok(())
    }

    #[test]
    fn shipped_defaults_toml_has_doc_comment_above_every_key() {
        let lines: Vec<&str> = SHIPPED_DEFAULTS_TOML.lines().collect();
        let mut key_count = 0usize;
        for (idx, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
                continue;
            }
            if trimmed.contains('=') {
                key_count += 1;
                let prev = idx.checked_sub(1).and_then(|i| lines.get(i)).copied();
                assert!(
                    prev.is_some_and(|line| line.trim_start().starts_with('#')),
                    "expected a doc comment immediately above `{trimmed}`"
                );
            }
        }
        assert_eq!(key_count, 4);
    }
}
