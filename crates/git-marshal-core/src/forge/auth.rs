//! Layered YAML configuration and capability-based GitHub authentication built on
//! `cli-plugin-config`, `cli-auth-traits`, `cli-plugin-env`, and `cli-plugin-secretspec`.
//!
//! Configuration is pure YAML only (`${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.yaml` and
//! optional `<repo-root>/.git-marshal.yaml` with project trust-boundary enforcement). No TOML
//! configuration files or shims are read.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub use cli_auth_traits::{
    ApiBase, AuthEnv, AuthError, AuthPreflight, AuthRequest, Capability, Chain, ChildCredentials,
    CommandElevator, CommandSpec, Effects, ElevatedSession, EnvDelta, EnvValue, Finding,
    HttpTransport, ManifestSource, Mechanism, NonePlugin, Plan, Planned, Probe, ProviderId, Reason,
    Scope, Severity, TokenResolver, TokenTransport, TransportSpec, abbreviate_home,
};
pub use cli_plugin_config::{ConfigError, LoadSpec, Loaded, NamedYaml, xdg_config_path};
pub use cli_plugin_env::{EnvPlugin, EnvPluginConfig};
pub use cli_plugin_secretspec::{
    ElevationMode, SecretSpecPlugin, SecretSpecPluginConfig, SecretSpecProfiles,
    manifest_declares_secret,
};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::commit::{DEFAULT_ALLOWED_HOME_NAMES, PublicPrivacyConfig};

/// Application identifier used for XDG discovery and `GIT_MARSHAL__*` environment overrides.
pub const APP_NAME: &str = "git-marshal";

/// Embedded shipped default YAML configuration.
pub const SHIPPED_DEFAULTS_YAML: &str = include_str!("defaults.yaml");

/// Top-level YAML configuration schema for `git-marshal`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct GitMarshalConfig {
    /// Per-plugin configuration tables (`plugins.env`, `plugins.secretspec`).
    #[serde(default)]
    pub plugins: PluginsConfig,
    /// Ordered provider chains for each authentication capability.
    #[serde(default)]
    pub capabilities: CapabilitiesConfig,
    /// Stack build defaults (`stack.on-lock-file`).
    #[serde(default)]
    pub stack: StackConfig,
    /// Public-repository commit and pull-request privacy checks (`privacy.*`).
    #[serde(default)]
    pub privacy: PrivacyConfig,
}

/// Visibility policy mode under `privacy.visibility`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrivacyVisibility {
    /// Detect visibility automatically and fail closed (enforce public checks)
    /// when visibility is unknown.
    #[default]
    Auto,
    /// Always enforce public-repository privacy checks (use for private
    /// repositories staged for future public release).
    Public,
    /// Treat the repository as confirmed private unless listed in
    /// `privacy.staged-public-repositories` or reported public by the forge.
    Private,
    /// Disable public-repository privacy checks.
    Off,
}

/// Public-repository privacy configuration under top-level `privacy:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PrivacyConfig {
    /// Visibility policy mode (`auto`, `public`, `private`, or `off`).
    #[serde(default)]
    pub visibility: PrivacyVisibility,
    /// Detect host-specific local home directory paths (`/Users/<name>`,
    /// `/home/<name>`, and Windows `<drive>:\Users\<name>`) in public repos.
    #[serde(default = "default_true")]
    pub check_home_paths: bool,
    /// Non-personal or generic documentation home-directory usernames exempted
    /// from local home-path detection (ASCII case-insensitive).
    #[serde(default = "default_allowed_home_names")]
    pub allowed_home_names: Vec<String>,
    /// Private repository names or `owner/name` slugs forbidden in public
    /// commits and mirrored pull requests.
    #[serde(default)]
    pub private_repositories: Vec<String>,
    /// Currently-private repositories staged for future public release whose
    /// own commits and pull requests must remain public-clean.
    #[serde(default)]
    pub staged_public_repositories: Vec<String>,
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            visibility: PrivacyVisibility::Auto,
            check_home_paths: true,
            allowed_home_names: default_allowed_home_names(),
            private_repositories: Vec::new(),
            staged_public_repositories: Vec::new(),
        }
    }
}

impl PrivacyConfig {
    /// Converts this configuration section into a pure [`PublicPrivacyConfig`]
    /// for `git-marshal-core::commit`.
    #[must_use]
    pub fn to_public_privacy_config(&self) -> PublicPrivacyConfig {
        PublicPrivacyConfig::default()
            .with_check_home_paths(self.check_home_paths)
            .with_allowed_home_names(self.allowed_home_names.iter().cloned())
            .with_private_repositories(self.private_repositories.iter().cloned())
    }
}

const fn default_true() -> bool {
    true
}

fn default_allowed_home_names() -> Vec<String> {
    DEFAULT_ALLOWED_HOME_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

/// Stack build configuration under top-level `stack:`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct StackConfig {
    /// Default lock-file reconciliation command used by `git-marshal stack build`
    /// when `--on-lock-file` is not passed on the CLI.
    #[serde(default)]
    pub on_lock_file: Option<String>,
}

/// Plugin settings under top-level `plugins:`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct PluginsConfig {
    /// Environment-variable token plugin (`plugins.env`).
    #[serde(default)]
    pub env: EnvPluginConfig,
    /// SecretSpec manifest plugin (`plugins.secretspec`).
    #[serde(default)]
    pub secretspec: SecretSpecPluginConfig,
}

/// Capability provider bindings under top-level `capabilities:`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct CapabilitiesConfig {
    /// Ordered providers for in-process GitHub HTTP transport (`GitHubForge`).
    #[serde(default = "default_standard_chain")]
    pub http_transport: Vec<String>,
    /// Ordered providers for standard-scope child process credentials (`auth exec`, `gh stack link`).
    #[serde(default = "default_standard_chain")]
    pub child_credentials: Vec<String>,
    /// Ordered providers for merge-scope command elevation (`auth exec --scope merge`, `merge`).
    #[serde(default = "default_merge_chain")]
    pub command_elevator: Vec<String>,
}

impl Default for CapabilitiesConfig {
    fn default() -> Self {
        Self {
            http_transport: default_standard_chain(),
            child_credentials: default_standard_chain(),
            command_elevator: default_merge_chain(),
        }
    }
}

fn default_standard_chain() -> Vec<String> {
    vec!["env".to_owned(), "secretspec".to_owned()]
}

fn default_merge_chain() -> Vec<String> {
    vec!["secretspec".to_owned()]
}

/// Errors produced while loading configuration or resolving authentication capabilities.
///
/// Secret bytes are never stored in or formatted by any variant.
#[derive(Debug, Error)]
pub enum GitMarshalAuthError {
    /// Configuration loading, parsing, secret-prefix, or trust-boundary failure.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// Semantic configuration validation failure.
    #[error("invalid git-marshal configuration: {0}")]
    Validation(String),

    /// A capability chain named `credentinel`, which is deferred in this build.
    #[error(
        "plugin `credentinel` in `capabilities.{capability}` is not enabled in this build \
         (deferred until Credentinel's live gh.sock lands)"
    )]
    DeferredPlugin { capability: &'static str },

    /// A capability chain named a plugin that does not exist.
    #[error("unknown plugin `{plugin}` in `capabilities.{capability}`")]
    UnknownPlugin {
        capability: &'static str,
        plugin: String,
    },

    /// A capability chain named a known plugin that does not implement that capability.
    #[error("plugin `{plugin}` cannot serve `capabilities.{capability}`")]
    UnsupportedCapability {
        capability: &'static str,
        plugin: String,
    },

    /// Failed to serialize effective configuration to YAML.
    #[error("failed to serialize effective configuration to YAML: {0}")]
    YamlSerialize(String),

    /// Runtime authentication planning or execution error.
    #[error(transparent)]
    Auth(#[from] AuthError),
}

impl GitMarshalConfig {
    /// Validates semantic invariants across `plugins:` and `capabilities:`.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] when any plugin setting or capability binding is invalid.
    pub fn validate(&self) -> Result<(), GitMarshalAuthError> {
        if self.plugins.env.scopes.contains(&Scope::Merge) {
            return Err(GitMarshalAuthError::Validation(
                "`plugins.env.scopes` must not include `merge`; merge elevation never accepts env tokens"
                    .to_owned(),
            ));
        }
        if self.plugins.secretspec.secret.trim().is_empty() {
            return Err(GitMarshalAuthError::Validation(
                "`plugins.secretspec.secret` must be non-empty".to_owned(),
            ));
        }
        if self.plugins.secretspec.profiles.standard.trim().is_empty() {
            return Err(GitMarshalAuthError::Validation(
                "`plugins.secretspec.profiles.standard` must be non-empty".to_owned(),
            ));
        }
        if self.plugins.secretspec.profiles.merge.trim().is_empty() {
            return Err(GitMarshalAuthError::Validation(
                "`plugins.secretspec.profiles.merge` must be non-empty".to_owned(),
            ));
        }
        if let Some(ref file) = self.plugins.secretspec.file
            && file.contains('\0')
        {
            return Err(GitMarshalAuthError::Validation(
                "`plugins.secretspec.file` must not contain NUL bytes".to_owned(),
            ));
        }
        if let Some(ref on_lock_file) = self.stack.on_lock_file {
            if on_lock_file.trim().is_empty() {
                return Err(GitMarshalAuthError::Validation(
                    "`stack.on-lock-file` must be non-empty when set".to_owned(),
                ));
            }
            if on_lock_file.contains('\0') {
                return Err(GitMarshalAuthError::Validation(
                    "`stack.on-lock-file` must not contain NUL bytes".to_owned(),
                ));
            }
        }

        for (field, entries) in [
            (
                "privacy.allowed-home-names",
                &self.privacy.allowed_home_names,
            ),
            (
                "privacy.private-repositories",
                &self.privacy.private_repositories,
            ),
            (
                "privacy.staged-public-repositories",
                &self.privacy.staged_public_repositories,
            ),
        ] {
            for entry in entries {
                if entry.trim().is_empty() {
                    return Err(GitMarshalAuthError::Validation(format!(
                        "`{field}` entries must be non-empty"
                    )));
                }
                if entry.contains('\0') {
                    return Err(GitMarshalAuthError::Validation(format!(
                        "`{field}` entries must not contain NUL bytes"
                    )));
                }
            }
        }

        validate_chain(
            "http-transport",
            &self.capabilities.http_transport,
            &["env", "secretspec", "none"],
        )?;
        validate_chain(
            "child-credentials",
            &self.capabilities.child_credentials,
            &["env", "secretspec", "none"],
        )?;
        validate_chain(
            "command-elevator",
            &self.capabilities.command_elevator,
            &["secretspec"],
        )?;

        Ok(())
    }

    /// Renders this effective configuration as clean YAML (without per-key provenance comments).
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError::YamlSerialize`] if YAML serialization fails.
    pub fn to_yaml(&self) -> Result<String, GitMarshalAuthError> {
        serde_yaml_ng::to_string(self)
            .map_err(|err| GitMarshalAuthError::YamlSerialize(err.to_string()))
    }
}

fn validate_chain(
    capability: &'static str,
    providers: &[String],
    allowed: &[&str],
) -> Result<(), GitMarshalAuthError> {
    for raw in providers {
        let name = raw.as_str();
        if name == "credentinel" {
            return Err(GitMarshalAuthError::DeferredPlugin { capability });
        }
        if allowed.contains(&name) {
            continue;
        }
        if matches!(name, "env" | "secretspec" | "none") {
            return Err(GitMarshalAuthError::UnsupportedCapability {
                capability,
                plugin: raw.clone(),
            });
        }
        return Err(GitMarshalAuthError::UnknownPlugin {
            capability,
            plugin: raw.clone(),
        });
    }
    Ok(())
}

/// Returns `<project_root>/.git-marshal.yaml`.
#[must_use]
pub fn project_config_path(project_root: &Path) -> PathBuf {
    project_root.join(".git-marshal.yaml")
}

/// Pure 5-layer YAML configuration loader and semantic validator.
///
/// # Errors
///
/// Returns [`GitMarshalAuthError`] on YAML syntax, duplicate key, multi-document, secret-prefix,
/// project trust-boundary, unknown-field, or semantic validation errors.
pub fn load_config_from(
    spec: &LoadSpec<'_>,
) -> Result<Loaded<GitMarshalConfig>, GitMarshalAuthError> {
    let loaded: Loaded<GitMarshalConfig> = cli_plugin_config::load_from(spec)?;
    loaded.value.validate()?;
    Ok(loaded)
}

/// Thin filesystem/environment edge loading `$XDG_CONFIG_HOME/git-marshal/config.yaml` (or an
/// explicit `--config` path), optional `<project_root>/.git-marshal.yaml`, `GIT_MARSHAL__*`
/// environment variables, and `--set` CLI overrides.
///
/// When `explicit_user_config` is `None` and the process environment has neither `XDG_CONFIG_HOME`
/// nor `HOME` (for example under `env_clear()`), skips user-config discovery cleanly while still
/// loading defaults, project YAML, environment overrides, and CLI `--set` overrides.
///
/// # Errors
///
/// Returns [`GitMarshalAuthError`] if an explicit config path cannot be read or any config layer
/// fails validation.
pub fn load_config_xdg(
    explicit_user_config: Option<&Path>,
    project_root: Option<&Path>,
    cli_sets: &[String],
) -> Result<Loaded<GitMarshalConfig>, GitMarshalAuthError> {
    let project_path = project_root.map(project_config_path);
    let has_env_user_dir = std::env::var_os("XDG_CONFIG_HOME").is_some_and(|v| !v.is_empty())
        || std::env::var_os("HOME").is_some_and(|v| !v.is_empty());

    if explicit_user_config.is_some() || (has_env_user_dir && xdg_config_path(APP_NAME).is_ok()) {
        let loaded: Loaded<GitMarshalConfig> = cli_plugin_config::load_xdg(
            APP_NAME,
            SHIPPED_DEFAULTS_YAML,
            explicit_user_config,
            project_path.as_deref(),
            cli_sets,
        )?;
        loaded.value.validate()?;
        return Ok(loaded);
    }

    let project_owned = match project_path {
        Some(ref path) if path.exists() => {
            let contents = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
                path: path.clone(),
                source,
            })?;
            Some((format!("project: {}", path.display()), contents))
        }
        Some(_) | None => None,
    };

    let env_vars: BTreeMap<String, String> = std::env::vars().collect();
    let mut spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env_vars, cli_sets);
    if let Some((ref label, ref yaml)) = project_owned {
        spec.project_yaml = Some(NamedYaml { label, yaml });
    }
    load_config_from(&spec)
}

/// Pure runtime binding configured plugins to `git-marshal`'s capability chains.
#[derive(Debug, Clone)]
pub struct AuthRuntime {
    env_plugin: EnvPlugin,
    secretspec_plugin: SecretSpecPlugin,
    none_plugin: NonePlugin,
    capabilities: CapabilitiesConfig,
    api_base: ApiBase,
}

impl AuthRuntime {
    /// Builds an [`AuthRuntime`] from a validated [`GitMarshalConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if `config` fails semantic validation.
    pub fn from_config(
        config: &GitMarshalConfig,
        merge_profile_from_cli: bool,
    ) -> Result<Self, GitMarshalAuthError> {
        config.validate()?;
        Ok(Self {
            env_plugin: EnvPlugin::new(config.plugins.env.clone()),
            secretspec_plugin: SecretSpecPlugin::new(config.plugins.secretspec.clone())
                .with_merge_profile_from_cli(merge_profile_from_cli),
            none_plugin: NonePlugin,
            capabilities: config.capabilities.clone(),
            api_base: ApiBase::github_https(),
        })
    }

    /// Plans an in-process [`HttpTransport`] without running subprocesses.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if no configured provider can serve `req`.
    pub fn plan_http_transport(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        probe: &dyn Probe,
    ) -> Result<Plan, GitMarshalAuthError> {
        let env_http = self.env_plugin.as_http(self.api_base.clone());
        let ss_http = self.secretspec_plugin.as_http(self.api_base.clone());
        let providers = self.http_providers(&env_http, &ss_http)?;
        let chain = Chain {
            capability: Capability::HttpTransport,
            providers,
        };
        let (plan, _) = chain.select(req.scope, |p| p.plan_transport(req, env, probe))?;
        Ok(plan)
    }

    /// Plans and opens an in-process [`TransportSpec`] via the `http-transport` capability chain.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if planning or opening the transport fails.
    pub fn open_http_transport(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        fx: &mut dyn Effects,
    ) -> Result<TransportSpec, GitMarshalAuthError> {
        let env_http = self.env_plugin.as_http(self.api_base.clone());
        let ss_http = self.secretspec_plugin.as_http(self.api_base.clone());
        let providers = self.http_providers(&env_http, &ss_http)?;
        let chain = Chain {
            capability: Capability::HttpTransport,
            providers,
        };
        let (plan, provider) = chain.select(req.scope, |p| p.plan_transport(req, env, fx))?;
        Ok(provider.open_transport(&plan, env, fx)?)
    }

    /// Plans standard-scope child process credentials without running subprocesses.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if no configured provider can serve `req`.
    pub fn plan_child_credentials(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        probe: &dyn Probe,
    ) -> Result<Plan, GitMarshalAuthError> {
        let providers = self.child_providers()?;
        let chain = Chain {
            capability: Capability::ChildCredentials,
            providers,
        };
        let (plan, _) = chain.select(req.scope, |p| p.plan_child(req, env, probe))?;
        Ok(plan)
    }

    /// Plans and resolves child-process [`EnvDelta`] via the `child-credentials` capability chain.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if planning or resolving credentials fails.
    pub fn resolve_child_credentials(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        fx: &mut dyn Effects,
    ) -> Result<EnvDelta, GitMarshalAuthError> {
        let providers = self.child_providers()?;
        let chain = Chain {
            capability: Capability::ChildCredentials,
            providers,
        };
        let (plan, provider) = chain.select(req.scope, |p| p.plan_child(req, env, fx))?;
        Ok(provider.child_env(&plan, env, fx)?)
    }

    /// Plans merge-scope command elevation without running subprocesses.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if no configured provider can serve `req`.
    pub fn plan_command_elevation(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        probe: &dyn Probe,
    ) -> Result<Plan, GitMarshalAuthError> {
        let providers = self.elevator_providers()?;
        let chain = Chain {
            capability: Capability::CommandElevator,
            providers,
        };
        let (plan, _) = chain.select(req.scope, |p| p.plan_elevation(req, env, probe))?;
        Ok(plan)
    }

    /// Plans and opens an [`ElevatedSession`] via the `command-elevator` capability chain.
    ///
    /// # Errors
    ///
    /// Returns [`GitMarshalAuthError`] if planning or opening the elevated session fails.
    pub fn open_command_elevation(
        &self,
        req: &AuthRequest,
        env: &AuthEnv,
        fx: &mut dyn Effects,
    ) -> Result<ElevatedSession, GitMarshalAuthError> {
        let providers = self.elevator_providers()?;
        let chain = Chain {
            capability: Capability::CommandElevator,
            providers,
        };
        let (plan, provider) = chain.select(req.scope, |p| p.plan_elevation(req, env, fx))?;
        Ok(provider.open_session(&plan, env, fx)?)
    }

    /// Runs read-only preflight checks across configured providers without reading secrets.
    #[must_use]
    pub fn preflight(
        &self,
        needs: &[(Capability, Scope)],
        env: &AuthEnv,
        probe: &dyn Probe,
    ) -> Vec<Finding> {
        let mut findings = Vec::new();
        findings.extend(self.env_plugin.preflight(needs, env, probe));
        findings.extend(self.secretspec_plugin.preflight(needs, env, probe));
        findings
    }

    fn http_providers<'a>(
        &'a self,
        env_http: &'a TokenTransport<'a, EnvPlugin>,
        ss_http: &'a TokenTransport<'a, SecretSpecPlugin>,
    ) -> Result<Vec<&'a dyn HttpTransport>, GitMarshalAuthError> {
        self.capabilities
            .http_transport
            .iter()
            .map(|name| match name.as_str() {
                "env" => Ok(env_http as &dyn HttpTransport),
                "secretspec" => Ok(ss_http as &dyn HttpTransport),
                "none" => Ok(&self.none_plugin as &dyn HttpTransport),
                "credentinel" => Err(GitMarshalAuthError::DeferredPlugin {
                    capability: "http-transport",
                }),
                _ => Err(GitMarshalAuthError::UnknownPlugin {
                    capability: "http-transport",
                    plugin: name.clone(),
                }),
            })
            .collect()
    }

    fn child_providers(&self) -> Result<Vec<&dyn ChildCredentials>, GitMarshalAuthError> {
        self.capabilities
            .child_credentials
            .iter()
            .map(|name| match name.as_str() {
                "env" => Ok(&self.env_plugin as &dyn ChildCredentials),
                "secretspec" => Ok(&self.secretspec_plugin as &dyn ChildCredentials),
                "none" => Ok(&self.none_plugin as &dyn ChildCredentials),
                "credentinel" => Err(GitMarshalAuthError::DeferredPlugin {
                    capability: "child-credentials",
                }),
                _ => Err(GitMarshalAuthError::UnknownPlugin {
                    capability: "child-credentials",
                    plugin: name.clone(),
                }),
            })
            .collect()
    }

    fn elevator_providers(&self) -> Result<Vec<&dyn CommandElevator>, GitMarshalAuthError> {
        self.capabilities
            .command_elevator
            .iter()
            .map(|name| match name.as_str() {
                "secretspec" => Ok(&self.secretspec_plugin as &dyn CommandElevator),
                "credentinel" => Err(GitMarshalAuthError::DeferredPlugin {
                    capability: "command-elevator",
                }),
                "env" | "none" => Err(GitMarshalAuthError::UnsupportedCapability {
                    capability: "command-elevator",
                    plugin: name.clone(),
                }),
                _ => Err(GitMarshalAuthError::UnknownPlugin {
                    capability: "command-elevator",
                    plugin: name.clone(),
                }),
            })
            .collect()
    }
}

/// Captures the current process environment into an [`AuthEnv`] snapshot.
#[must_use]
pub fn collect_auth_env(project_root: Option<&Path>) -> AuthEnv {
    let vars: BTreeMap<String, String> = std::env::vars().collect();
    let home = vars
        .get("HOME")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let xdg_config_home = vars
        .get("XDG_CONFIG_HOME")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    AuthEnv {
        vars,
        home,
        xdg_config_home,
        project_root: project_root.map(Path::to_path_buf),
    }
}

/// Applies an [`EnvDelta`] to a `std::process::Command` (`remove` first, then `set`).
pub fn apply_env_delta(cmd: &mut Command, delta: &EnvDelta) {
    for key in &delta.remove {
        cmd.env_remove(key);
    }
    for (key, value) in &delta.set {
        cmd.env(key, value.expose());
    }
}

/// Returns ordered fallback directories commonly housing the 1Password CLI (`op`)
/// when invoked from non-login, hook, or agent shells whose `PATH` omits Homebrew
/// or user-local bin directories.
#[must_use]
pub fn op_fallback_dirs(home: Option<&Path>, user: Option<&str>) -> Vec<PathBuf> {
    let user_profile = user
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.contains(['/', '\\', '\0']))
        .map(|name| {
            PathBuf::from("/etc/profiles/per-user")
                .join(name)
                .join("bin")
        });
    let home_dirs = home
        .filter(|path| !path.as_os_str().is_empty())
        .into_iter()
        .flat_map(|dir| {
            [
                dir.join(".nix-profile").join("bin"),
                dir.join(".local").join("bin"),
            ]
        });

    [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/run/current-system/sw/bin"),
    ]
    .into_iter()
    .chain(user_profile)
    .chain(home_dirs)
    .chain([
        PathBuf::from("/home/linuxbrew/.linuxbrew/bin"),
        PathBuf::from("/snap/bin"),
        PathBuf::from("/usr/bin"),
    ])
    .collect()
}

/// Pure `PATH` augmentation for helper binaries such as `op` (1Password CLI).
///
/// Returns `None` when `binary` is already executable on `current_path` or when
/// no directory in `fallback_dirs` provides an executable `binary`. Otherwise
/// returns `Some(augmented_path)` with the first matching fallback directory
/// appended to the end of `current_path` so caller precedence is preserved.
#[must_use]
pub fn augment_path_for_binary(
    current_path: Option<&OsStr>,
    binary: &str,
    fallback_dirs: &[PathBuf],
    is_executable: impl Fn(&Path) -> bool,
) -> Option<OsString> {
    let existing: Vec<PathBuf> = current_path
        .filter(|raw| !raw.is_empty())
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();

    let already_present = existing
        .iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| is_executable(&dir.join(binary)));
    if already_present {
        return None;
    }

    let discovered = fallback_dirs
        .iter()
        .find(|dir| !existing.contains(dir) && is_executable(&dir.join(binary)))?;

    std::env::join_paths(
        existing
            .into_iter()
            .chain(std::iter::once(discovered.clone())),
    )
    .ok()
}

fn is_secretspec_program(program: &OsStr) -> bool {
    Path::new(program).file_name() == Some(OsStr::new("secretspec"))
}

fn program_is_resolvable(
    program: &OsStr,
    current_path: Option<&OsStr>,
    is_executable: impl Fn(&Path) -> bool,
) -> bool {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return is_executable(path);
    }
    current_path
        .filter(|raw| !raw.is_empty())
        .is_some_and(|raw| {
            std::env::split_paths(raw)
                .filter(|dir| !dir.as_os_str().is_empty())
                .any(|dir| is_executable(&dir.join(program)))
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn env_string_from_delta_or_process(delta: &EnvDelta, key: &str) -> Option<String> {
    if delta.remove.contains(key) {
        return None;
    }
    delta
        .set
        .get(key)
        .map(|val| val.expose().to_owned())
        .or_else(|| std::env::var(key).ok())
}

fn env_path_from_delta_or_process(delta: &EnvDelta, key: &str) -> Option<PathBuf> {
    if delta.remove.contains(key) {
        return None;
    }
    delta
        .set
        .get(key)
        .map(|val| PathBuf::from(val.expose()))
        .or_else(|| std::env::var_os(key).map(PathBuf::from))
}

/// Converts a pure [`CommandSpec`] into a `std::process::Command`.
///
/// When spawning `secretspec`, ensures the 1Password CLI (`op`) is resolvable on
/// `PATH` by appending the first standard fallback directory containing an
/// executable `op` if `op` is not already present on `PATH`.
#[must_use]
pub fn command_from_spec(spec: &CommandSpec) -> Command {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args);
    if let Some(ref cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    apply_env_delta(&mut cmd, &spec.env);

    if is_secretspec_program(&spec.program) && !spec.env.remove.contains("PATH") {
        let effective_path = spec
            .env
            .set
            .get("PATH")
            .map(|val| OsString::from(val.expose()))
            .or_else(|| std::env::var_os("PATH"));
        if program_is_resolvable(&spec.program, effective_path.as_deref(), is_executable_file) {
            let home = env_path_from_delta_or_process(&spec.env, "HOME");
            let user = env_string_from_delta_or_process(&spec.env, "USER");
            let fallbacks = op_fallback_dirs(home.as_deref(), user.as_deref());
            if let Some(augmented) = augment_path_for_binary(
                effective_path.as_deref(),
                "op",
                &fallbacks,
                is_executable_file,
            ) {
                cmd.env("PATH", augmented);
            }
        }
    }

    cmd
}

/// Production [`Probe`] backed by the host filesystem and `PATH`.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsProbe;

impl Probe for OsProbe {
    fn read_to_string(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn is_socket(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            std::fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            false
        }
    }

    fn command_on_path(&self, program: &str) -> bool {
        let Some(path_var) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(program)))
    }
}

/// Production [`Effects`] running real subprocesses, flushing transparency notices to stderr
/// immediately before any prompt, and memoizing equal plans per run.
#[derive(Default)]
pub struct ProcessEffects {
    probe: OsProbe,
    quiet: bool,
    cache: BTreeMap<Plan, SecretString>,
}

impl ProcessEffects {
    /// Creates a new [`ProcessEffects`]. When `quiet` is `true`, transparency notices are suppressed.
    #[must_use]
    pub fn new(quiet: bool) -> Self {
        Self {
            probe: OsProbe,
            quiet,
            cache: BTreeMap::new(),
        }
    }
}

impl Probe for ProcessEffects {
    fn read_to_string(&self, path: &Path) -> Option<String> {
        self.probe.read_to_string(path)
    }

    fn is_file(&self, path: &Path) -> bool {
        self.probe.is_file(path)
    }

    fn is_socket(&self, path: &Path) -> bool {
        self.probe.is_socket(path)
    }

    fn command_on_path(&self, program: &str) -> bool {
        self.probe.command_on_path(program)
    }
}

impl Effects for ProcessEffects {
    fn capture(&mut self, cmd: &CommandSpec) -> Result<SecretString, AuthError> {
        let mut process = command_from_spec(cmd);
        process
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let program_label = Path::new(&cmd.program).display().to_string();
        let output = process.output().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AuthError::NotFound {
                    program: program_label.clone(),
                }
            } else {
                AuthError::Failed {
                    program: program_label.clone(),
                    exit: "spawn-error".to_owned(),
                    stderr: err.to_string(),
                }
            }
        })?;

        if !output.status.success() {
            let exit = output
                .status
                .code()
                .map_or_else(|| "signal".to_owned(), |code| code.to_string());
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AuthError::Failed {
                program: program_label,
                exit,
                stderr,
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        Ok(SecretString::from(stdout))
    }

    fn notice(&mut self, line: &str) {
        if !self.quiet {
            let mut stderr = std::io::stderr();
            let _ = writeln!(stderr, "{line}");
            let _ = stderr.flush();
        }
    }

    fn cached(&mut self, plan: &Plan) -> Option<SecretString> {
        self.cache.get(plan).cloned()
    }

    fn remember(&mut self, plan: &Plan, secret: &SecretString) {
        self.cache.insert(plan.clone(), secret.clone());
    }
}

#[cfg(test)]
mod tests {
    use cli_auth_traits::testing::{EffectEvent, FakeEffects};
    use secrecy::ExposeSecret;

    use super::*;

    fn default_config() -> Result<GitMarshalConfig, GitMarshalAuthError> {
        let env = BTreeMap::new();
        let spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env, &[]);
        Ok(load_config_from(&spec)?.value)
    }

    #[test]
    fn shipped_defaults_parse_validate_and_serialize_to_yaml()
    -> Result<(), Box<dyn std::error::Error>> {
        let cfg = default_config()?;
        assert_eq!(cfg.plugins.env.variables, vec!["GH_TOKEN", "GITHUB_TOKEN"]);
        assert_eq!(cfg.plugins.env.scopes, vec![Scope::Standard]);
        assert_eq!(
            cfg.plugins.env.reject_values,
            vec!["credentinel-placeholder"]
        );
        assert_eq!(cfg.plugins.secretspec.file, None);
        assert_eq!(cfg.plugins.secretspec.secret, "GITHUB_TOKEN");
        assert_eq!(cfg.plugins.secretspec.profiles.standard, "default");
        assert_eq!(cfg.plugins.secretspec.profiles.merge, "pull-request-merge");
        assert_eq!(cfg.plugins.secretspec.elevation, ElevationMode::Get);
        assert_eq!(cfg.capabilities.http_transport, vec!["env", "secretspec"]);
        assert_eq!(
            cfg.capabilities.child_credentials,
            vec!["env", "secretspec"]
        );
        assert_eq!(cfg.capabilities.command_elevator, vec!["secretspec"]);
        assert_eq!(cfg.privacy, PrivacyConfig::default());
        assert_eq!(
            cfg.privacy.to_public_privacy_config(),
            PublicPrivacyConfig::default()
        );

        let rendered = cfg.to_yaml()?;
        assert!(rendered.contains("plugins:"));
        assert!(rendered.contains("capabilities:"));
        assert!(rendered.contains("privacy:"));
        Ok(())
    }

    #[test]
    fn project_trust_boundary_rejects_capabilities_file_credentinel_and_reject_values() {
        let env = BTreeMap::new();
        for (label, bad_yaml) in [
            ("capabilities", "capabilities:\n  http-transport: [none]\n"),
            (
                "plugins.file",
                "plugins:\n  secretspec:\n    file: /etc/hosts\n",
            ),
            (
                "plugins.credentinel",
                "plugins:\n  credentinel:\n    gh-socket: /tmp/gh.sock\n",
            ),
            (
                "plugins.env.reject-values",
                "plugins:\n  env:\n    reject-values: []\n",
            ),
        ] {
            let mut spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env, &[]);
            spec.project_yaml = Some(NamedYaml {
                label: "project: .git-marshal.yaml",
                yaml: bad_yaml,
            });
            let result = load_config_from(&spec);
            assert!(
                matches!(
                    result,
                    Err(GitMarshalAuthError::Config(
                        ConfigError::TrustBoundaryViolation { .. }
                    ))
                ),
                "expected trust boundary error for {label}, got {result:?}"
            );
        }
    }

    #[test]
    fn config_validation_still_runs_even_when_gh_token_is_set() {
        let mut env = BTreeMap::new();
        env.insert("GH_TOKEN".to_owned(), "ghp_real_token_value".to_owned());
        let mut spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env, &[]);
        spec.project_yaml = Some(NamedYaml {
            label: "project: .git-marshal.yaml",
            yaml: "unknown-key: true\n",
        });
        assert!(load_config_from(&spec).is_err());
    }

    #[test]
    fn merge_scope_never_accepts_env_tokens_and_rejects_env_merge_scope_config()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Config attempting to enable `merge` in `plugins.env.scopes` is rejected.
        let env_map = BTreeMap::new();
        let mut bad_spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env_map, &[]);
        bad_spec.user_yaml = Some(NamedYaml {
            label: "user: config.yaml",
            yaml: "plugins:\n  env:\n    scopes: [standard, merge]\n",
        });
        assert!(matches!(
            load_config_from(&bad_spec),
            Err(GitMarshalAuthError::Validation(_))
        ));

        // 2. Config attempting to bind `env` to `capabilities.command-elevator` is rejected.
        let mut bad_elev = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env_map, &[]);
        bad_elev.user_yaml = Some(NamedYaml {
            label: "user: config.yaml",
            yaml: "capabilities:\n  command-elevator: [env, secretspec]\n",
        });
        assert!(matches!(
            load_config_from(&bad_elev),
            Err(GitMarshalAuthError::UnsupportedCapability {
                capability: "command-elevator",
                ..
            })
        ));

        // 3. Runtime Merge request ignores GH_TOKEN and selects SecretSpec merge profile.
        let cfg = default_config()?;
        let runtime = AuthRuntime::from_config(&cfg, false)?;
        let project_root = PathBuf::from("/repo");
        let manifest = project_root.join("secretspec.toml");
        let fx = FakeEffects::new().with_file(
            manifest,
            "[profiles.pull-request-merge]\nGITHUB_TOKEN = {}\n",
        );
        let auth_env = AuthEnv {
            vars: BTreeMap::from([("GH_TOKEN".to_owned(), "everyday-token".to_owned())]),
            home: Some(PathBuf::from("/home/tester")),
            xdg_config_home: None,
            project_root: Some(project_root),
        };
        let req = AuthRequest {
            scope: Scope::Merge,
            reason: Reason::new("merge train")?,
        };
        let plan = runtime.plan_command_elevation(&req, &auth_env, &fx)?;
        assert_eq!(plan.provider, SecretSpecPlugin::ID);
        assert!(matches!(
            plan.mechanism,
            Mechanism::SecretSpecGet { ref profile, .. } if profile == "pull-request-merge"
        ));
        Ok(())
    }

    #[test]
    fn credentinel_placeholder_is_rejected_and_falls_through_to_secretspec_stripping_gh_token()
    -> Result<(), Box<dyn std::error::Error>> {
        let cfg = default_config()?;
        let runtime = AuthRuntime::from_config(&cfg, false)?;
        let project_root = PathBuf::from("/repo");
        let manifest = project_root.join("secretspec.toml");

        let mut fx = FakeEffects::new()
            .with_file(manifest, "[profiles.default]\nGITHUB_TOKEN = {}\n")
            .with_capture_ok("resolved-secret-123\n");

        let auth_env = AuthEnv {
            vars: BTreeMap::from([("GH_TOKEN".to_owned(), "credentinel-placeholder".to_owned())]),
            home: Some(PathBuf::from("/home/tester")),
            xdg_config_home: None,
            project_root: Some(project_root),
        };
        let req = AuthRequest {
            scope: Scope::Standard,
            reason: Reason::new("sync PR")?,
        };

        let delta = runtime.resolve_child_credentials(&req, &auth_env, &mut fx)?;
        assert_eq!(
            delta.set.get("GITHUB_TOKEN").map(EnvValue::expose),
            Some("resolved-secret-123")
        );
        assert!(delta.remove.contains("GH_TOKEN"));

        // Transparency notice MUST appear before `secretspec get` capture!
        assert_eq!(fx.events.len(), 2);
        assert!(matches!(
            &fx.events[0],
            EffectEvent::Notice(line) if line.starts_with("auth: reading GITHUB_TOKEN via secretspec")
        ));
        assert_eq!(
            fx.events[1],
            EffectEvent::Capture(vec![
                "secretspec".to_owned(),
                "get".to_owned(),
                "--file".to_owned(),
                "/repo/secretspec.toml".to_owned(),
                "--profile".to_owned(),
                "default".to_owned(),
                "--reason".to_owned(),
                "sync PR".to_owned(),
                "GITHUB_TOKEN".to_owned(),
            ])
        );

        // Second call with equal plan hits memoization and does NOT re-run `secretspec get`!
        let transport = runtime.open_http_transport(&req, &auth_env, &mut fx)?;
        assert_eq!(fx.events.len(), 2);
        assert!(matches!(
            transport,
            TransportSpec::DirectBearer { ref token, .. } if token.expose_secret() == "resolved-secret-123"
        ));
        Ok(())
    }

    #[test]
    fn deferred_credentinel_plugin_produces_clear_error() {
        let env_map = BTreeMap::new();
        let mut spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env_map, &[]);
        spec.user_yaml = Some(NamedYaml {
            label: "user: config.yaml",
            yaml: "capabilities:\n  http-transport: [credentinel]\n",
        });
        assert!(matches!(
            load_config_from(&spec),
            Err(GitMarshalAuthError::DeferredPlugin {
                capability: "http-transport"
            })
        ));
    }

    #[test]
    fn augment_path_for_op_appends_first_executable_fallback_without_shadowing()
    -> Result<(), Box<dyn std::error::Error>> {
        let fallbacks = op_fallback_dirs(Some(Path::new("/home/tester")), Some("tester"));
        assert_eq!(fallbacks[0], PathBuf::from("/opt/homebrew/bin"));
        assert_eq!(fallbacks[1], PathBuf::from("/usr/local/bin"));
        assert!(fallbacks.contains(&PathBuf::from("/etc/profiles/per-user/tester/bin")));
        assert!(fallbacks.contains(&PathBuf::from("/home/tester/.local/bin")));

        let base_path = std::env::join_paths(["/custom/bin", "/usr/bin"])?;

        // 1. `op` missing from PATH, present in `/opt/homebrew/bin` -> appended at end.
        let augmented = augment_path_for_binary(Some(&base_path), "op", &fallbacks, |path| {
            path == Path::new("/opt/homebrew/bin/op") || path == Path::new("/usr/local/bin/op")
        })
        .ok_or("expected augmented PATH when op is in fallback dir")?;
        let entries: Vec<PathBuf> = std::env::split_paths(&augmented).collect();
        assert_eq!(
            entries,
            vec![
                PathBuf::from("/custom/bin"),
                PathBuf::from("/usr/bin"),
                PathBuf::from("/opt/homebrew/bin"),
            ]
        );

        // 2. `op` already on PATH -> returns None (PATH untouched).
        let untouched = augment_path_for_binary(Some(&base_path), "op", &fallbacks, |path| {
            path == Path::new("/custom/bin/op") || path == Path::new("/opt/homebrew/bin/op")
        });
        assert_eq!(untouched, None);

        // 3. `op` not installed anywhere -> returns None.
        let missing = augment_path_for_binary(Some(&base_path), "op", &fallbacks, |_| false);
        assert_eq!(missing, None);

        // 4. Empty or unset PATH -> yields only the discovered fallback directory (no leading `:`).
        let from_empty = augment_path_for_binary(Some(OsStr::new("")), "op", &fallbacks, |path| {
            path == Path::new("/usr/local/bin/op")
        })
        .ok_or("expected discovered fallback dir for empty PATH")?;
        assert_eq!(from_empty, OsString::from("/usr/local/bin"));
        Ok(())
    }

    #[test]
    fn is_executable_file_follows_symlinks_and_rejects_non_executable_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let real_op = dir.path().join("op-real");
        std::fs::write(&real_op, "#!/bin/sh\nexit 0\n")?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt, symlink};

            // Non-executable file returns false.
            std::fs::set_permissions(&real_op, std::fs::Permissions::from_mode(0o644))?;
            assert!(!is_executable_file(&real_op));

            // Executable target reached via symlink (like Homebrew Caskroom) returns true.
            std::fs::set_permissions(&real_op, std::fs::Permissions::from_mode(0o755))?;
            let link_op = dir.path().join("op");
            symlink(&real_op, &link_op)?;
            assert!(is_executable_file(&link_op));
        }

        Ok(())
    }

    #[test]
    fn privacy_config_supports_sparse_overrides_env_vars_and_validates_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut env_map = BTreeMap::new();
        env_map.insert(
            "GIT_MARSHAL__PRIVACY__VISIBILITY".to_owned(),
            "public".to_owned(),
        );
        let mut spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &env_map, &[]);
        spec.user_yaml = Some(NamedYaml {
            label: "user: config.yaml",
            yaml: "privacy:\n  allowed-home-names: [Shared, demo]\n  private-repositories: [acme-private-ops]\n  staged-public-repositories: [acme/future-oss]\n",
        });
        let loaded = load_config_from(&spec)?;
        assert_eq!(loaded.value.privacy.visibility, PrivacyVisibility::Public);
        assert!(loaded.value.privacy.check_home_paths);
        assert_eq!(
            loaded.value.privacy.allowed_home_names,
            vec!["Shared", "demo"]
        );
        assert_eq!(
            loaded.value.privacy.private_repositories,
            vec!["acme-private-ops"]
        );
        assert_eq!(
            loaded.value.privacy.staged_public_repositories,
            vec!["acme/future-oss"]
        );

        // Blank entries are rejected by semantic validation.
        let empty_env = BTreeMap::new();
        let mut invalid_spec = LoadSpec::new(APP_NAME, SHIPPED_DEFAULTS_YAML, &empty_env, &[]);
        invalid_spec.user_yaml = Some(NamedYaml {
            label: "user: config.yaml",
            yaml: "privacy:\n  private-repositories: [\"  \"]\n",
        });
        assert!(matches!(
            load_config_from(&invalid_spec),
            Err(GitMarshalAuthError::Validation(_))
        ));
        Ok(())
    }
}
