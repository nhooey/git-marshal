//! Pure GitHub token resolution planning and thin SecretSpec subprocess edge.
//!
//! Resolves a GitHub token across four explicit layers:
//! 1. Environment variables (`GH_TOKEN`, then `GITHUB_TOKEN`) for standard operations.
//! 2. CLI flags (`--secretspec-file`, `--secretspec-profile`, `--secretspec-secret`).
//! 3. YAML configuration (`${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.yaml`,
//!    optionally overridden by `.git-marshal.yaml` in the repository root).
//! 4. Auto-discovery (`./secretspec.toml` if it declares the requested secret under
//!    the requested profile, then `${XDG_CONFIG_HOME:-~/.config}/secretspec/github.toml`).
//!
//! Merge operations (`AuthScope::Merge`) skip layer 1 so everyday read/write
//! environment tokens never bypass merge elevation.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;
use yaml_rust2::{Yaml, YamlLoader};

/// Embedded shipped default configuration parsed as the base layer on every
/// configuration load.
pub const SHIPPED_DEFAULTS_YAML: &str = include_str!("defaults.yaml");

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
    EnvVar,
    ProjectConfig,
    UserConfig,
    ProjectAutoDiscovery,
    UserAutoDiscovery,
}

/// Configuration layer in strict precedence order (lowest to highest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConfigLayer {
    Defaults,
    User,
    Project,
    Env,
    Cli,
}

/// Provenance of a single effective configuration value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProvenance {
    pub layer: ConfigLayer,
    /// Source file path when `layer` is [`ConfigLayer::User`] or
    /// [`ConfigLayer::Project`].
    pub source_path: Option<PathBuf>,
}

impl ConfigProvenance {
    #[must_use]
    pub const fn defaults() -> Self {
        Self {
            layer: ConfigLayer::Defaults,
            source_path: None,
        }
    }

    #[must_use]
    pub fn from_file(layer: ConfigLayer, path: &Path) -> Self {
        Self {
            layer,
            source_path: Some(path.to_path_buf()),
        }
    }

    #[must_use]
    pub const fn env() -> Self {
        Self {
            layer: ConfigLayer::Env,
            source_path: None,
        }
    }

    #[must_use]
    pub const fn cli() -> Self {
        Self {
            layer: ConfigLayer::Cli,
            source_path: None,
        }
    }
}

/// A configuration value paired with the layer that supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedValue<T> {
    pub value: T,
    pub provenance: ConfigProvenance,
}

/// Environment-variable overrides for `[auth.secretspec]` configuration keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigEnvOverrides {
    pub file: Option<String>,
    pub profile: Option<String>,
    pub merge_profile: Option<String>,
    pub secret: Option<String>,
}

/// Snapshot of raw configuration inputs across all non-default layers.
///
/// Collecting `ConfigInputs` never reads `GH_TOKEN`/`GITHUB_TOKEN`, never
/// probes SecretSpec manifests, and never invokes `secretspec`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigInputs {
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub user_config: Option<(PathBuf, String)>,
    pub project_config: Option<(PathBuf, String)>,
    pub env: ConfigEnvOverrides,
}

/// Effective SecretSpec configuration merged across defaults, user config,
/// project config, environment variables, and CLI flags, with per-key provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveConfig {
    pub file: SourcedValue<Option<PathBuf>>,
    pub profile: SourcedValue<String>,
    pub merge_profile: SourcedValue<String>,
    pub secret: SourcedValue<String>,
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

/// Snapshot of environment variables and probed configuration files passed into
/// the pure planner.
#[derive(Clone, Default)]
pub struct AuthInputs {
    pub gh_token: Option<String>,
    pub github_token: Option<String>,
    pub secretspec_profile_env: Option<String>,
    pub secretspec_reason_env: Option<String>,
    pub home_dir: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub user_config: Option<(PathBuf, String)>,
    pub project_config: Option<(PathBuf, String)>,
    pub config_env: ConfigEnvOverrides,
    pub project_secretspec: Option<(PathBuf, String)>,
    pub user_secretspec_path: Option<PathBuf>,
}

impl AuthInputs {
    /// Extracts the configuration-only view of these inputs.
    #[must_use]
    pub fn config_inputs(&self) -> ConfigInputs {
        ConfigInputs {
            home_dir: self.home_dir.clone(),
            xdg_config_home: self.xdg_config_home.clone(),
            user_config: self.user_config.clone(),
            project_config: self.project_config.clone(),
            env: self.config_env.clone(),
        }
    }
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
            .field("secretspec_reason_env", &self.secretspec_reason_env)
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
            .field("config_env", &self.config_env)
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

const KNOWN_YAML_TOP_KEYS: &[&str] = &[
    "auth",
    "secretspec_file",
    "secretspec_merge_profile",
    "secretspec_profile",
    "secretspec_secret",
];
const KNOWN_AUTH_SECTIONS: &[&str] = &["secretspec"];
const KNOWN_SECRETSPEC_KEYS: &[&str] = &["file", "merge_profile", "profile", "secret"];

#[derive(Debug, Default)]
struct ParsedSecretSpecLayer {
    file: Option<String>,
    profile: Option<String>,
    merge_profile: Option<String>,
    secret: Option<String>,
}

/// Returns `${XDG_CONFIG_HOME:-~/.config}/git-marshal/config.yaml`.
#[must_use]
pub fn user_config_path(
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    config_base_dir(xdg_config_home, home_dir)
        .map(|base| base.join("git-marshal").join("config.yaml"))
}

/// Returns `<project_dir>/.git-marshal.yaml`.
#[must_use]
pub fn project_config_path(project_dir: &Path) -> PathBuf {
    project_dir.join(".git-marshal.yaml")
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

/// Parses [`SHIPPED_DEFAULTS_YAML`] as the base [`EffectiveConfig`].
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if the embedded defaults fail to parse
/// or omit any required default key.
pub fn load_shipped_defaults() -> Result<EffectiveConfig, AuthError> {
    let defaults_path = Path::new("<shipped defaults>");
    let parsed = parse_yaml_layer(defaults_path, SHIPPED_DEFAULTS_YAML)?;

    let raw_file = parsed.file.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.file\" in shipped defaults".to_owned(),
    })?;
    let file = parse_file_value(defaults_path, "auth.secretspec.file", &raw_file, None)?;

    let raw_profile = parsed.profile.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.profile\" in shipped defaults".to_owned(),
    })?;
    let profile = validate_non_empty_value(defaults_path, "auth.secretspec.profile", &raw_profile)?;

    let raw_merge_profile = parsed
        .merge_profile
        .ok_or_else(|| AuthError::InvalidConfig {
            path: defaults_path.to_path_buf(),
            detail: "missing key \"auth.secretspec.merge_profile\" in shipped defaults".to_owned(),
        })?;
    let merge_profile = validate_non_empty_value(
        defaults_path,
        "auth.secretspec.merge_profile",
        &raw_merge_profile,
    )?;

    let raw_secret = parsed.secret.ok_or_else(|| AuthError::InvalidConfig {
        path: defaults_path.to_path_buf(),
        detail: "missing key \"auth.secretspec.secret\" in shipped defaults".to_owned(),
    })?;
    let secret = validate_non_empty_value(defaults_path, "auth.secretspec.secret", &raw_secret)?;

    let provenance = ConfigProvenance::defaults();
    Ok(EffectiveConfig {
        file: SourcedValue {
            value: file,
            provenance: provenance.clone(),
        },
        profile: SourcedValue {
            value: profile,
            provenance: provenance.clone(),
        },
        merge_profile: SourcedValue {
            value: merge_profile,
            provenance: provenance.clone(),
        },
        secret: SourcedValue {
            value: secret,
            provenance,
        },
    })
}

/// Resolves the [`EffectiveConfig`] by merging layers in strict precedence
/// order: shipped defaults -> user YAML -> project YAML -> environment
/// variables -> CLI flags.
///
/// # Errors
///
/// Returns [`AuthError::InvalidConfig`] if any YAML config file has syntax errors,
/// unknown sections/keys, wrong value types, or invalid empty values.
pub fn resolve_effective_config(
    inputs: &ConfigInputs,
    flags: &AuthFlags,
) -> Result<EffectiveConfig, AuthError> {
    let home_dir = inputs.home_dir.as_deref();
    let base = load_shipped_defaults()?;

    let after_user = match &inputs.user_config {
        Some((path, text)) => {
            let layer = parse_yaml_layer(path, text)?;
            apply_parsed_layer(
                base,
                &layer,
                path,
                ConfigProvenance::from_file(ConfigLayer::User, path),
                home_dir,
            )?
        }
        None => base,
    };

    let after_project = match &inputs.project_config {
        Some((path, text)) => {
            let layer = parse_yaml_layer(path, text)?;
            apply_parsed_layer(
                after_user,
                &layer,
                path,
                ConfigProvenance::from_file(ConfigLayer::Project, path),
                home_dir,
            )?
        }
        None => after_user,
    };

    let after_env = apply_env_layer(after_project, &inputs.env, home_dir)?;
    apply_cli_layer(after_env, flags, home_dir)
}

fn parse_yaml_layer(path: &Path, text: &str) -> Result<ParsedSecretSpecLayer, AuthError> {
    let docs = YamlLoader::load_from_str(text).map_err(|err| AuthError::InvalidConfig {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    if docs.is_empty() {
        return Ok(ParsedSecretSpecLayer::default());
    }
    if docs.len() > 1 {
        return Err(AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: "expected a single YAML document".to_owned(),
        });
    }
    let root = &docs[0];
    if matches!(root, Yaml::Null) {
        return Ok(ParsedSecretSpecLayer::default());
    }
    let Some(root_map) = root.as_hash() else {
        return Err(AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!(
                "expected mapping at document root, got {}",
                yaml_type_name(root)
            ),
        });
    };

    for key in root_map.keys() {
        let key_str = yaml_key_str(path, key)?;
        if !KNOWN_YAML_TOP_KEYS.contains(&key_str) {
            return Err(unknown_key_error(path, key_str, KNOWN_YAML_TOP_KEYS));
        }
    }

    let flat_file =
        extract_yaml_optional_string_or_null(path, root_map, "secretspec_file", "secretspec_file")?;
    let flat_profile =
        extract_yaml_optional_string(path, root_map, "secretspec_profile", "secretspec_profile")?;
    let flat_merge_profile = extract_yaml_optional_string(
        path,
        root_map,
        "secretspec_merge_profile",
        "secretspec_merge_profile",
    )?;
    let flat_secret =
        extract_yaml_optional_string(path, root_map, "secretspec_secret", "secretspec_secret")?;

    let nested = match root_map.get(&Yaml::String("auth".to_owned())) {
        None | Some(Yaml::Null) => ParsedSecretSpecLayer::default(),
        Some(auth_value) => {
            let Some(auth_map) = auth_value.as_hash() else {
                return Err(AuthError::InvalidConfig {
                    path: path.to_path_buf(),
                    detail: format!(
                        "expected mapping for \"auth\", got {}",
                        yaml_type_name(auth_value)
                    ),
                });
            };
            for key in auth_map.keys() {
                let key_str = yaml_key_str(path, key)?;
                if !KNOWN_AUTH_SECTIONS.contains(&key_str) {
                    return Err(unknown_key_error(
                        path,
                        &format!("auth.{key_str}"),
                        &["auth.secretspec"],
                    ));
                }
            }
            match auth_map.get(&Yaml::String("secretspec".to_owned())) {
                None | Some(Yaml::Null) => ParsedSecretSpecLayer::default(),
                Some(secretspec_value) => {
                    let Some(ss_map) = secretspec_value.as_hash() else {
                        return Err(AuthError::InvalidConfig {
                            path: path.to_path_buf(),
                            detail: format!(
                                "expected mapping for \"auth.secretspec\", got {}",
                                yaml_type_name(secretspec_value)
                            ),
                        });
                    };
                    for key in ss_map.keys() {
                        let key_str = yaml_key_str(path, key)?;
                        if !KNOWN_SECRETSPEC_KEYS.contains(&key_str) {
                            return Err(unknown_key_error(path, key_str, KNOWN_SECRETSPEC_KEYS));
                        }
                    }
                    ParsedSecretSpecLayer {
                        file: extract_yaml_optional_string_or_null(
                            path,
                            ss_map,
                            "file",
                            "auth.secretspec.file",
                        )?,
                        profile: extract_yaml_optional_string(
                            path,
                            ss_map,
                            "profile",
                            "auth.secretspec.profile",
                        )?,
                        merge_profile: extract_yaml_optional_string(
                            path,
                            ss_map,
                            "merge_profile",
                            "auth.secretspec.merge_profile",
                        )?,
                        secret: extract_yaml_optional_string(
                            path,
                            ss_map,
                            "secret",
                            "auth.secretspec.secret",
                        )?,
                    }
                }
            }
        }
    };

    Ok(ParsedSecretSpecLayer {
        file: merge_yaml_alias(path, "secretspec_file", "file", flat_file, nested.file)?,
        profile: merge_yaml_alias(
            path,
            "secretspec_profile",
            "profile",
            flat_profile,
            nested.profile,
        )?,
        merge_profile: merge_yaml_alias(
            path,
            "secretspec_merge_profile",
            "merge_profile",
            flat_merge_profile,
            nested.merge_profile,
        )?,
        secret: merge_yaml_alias(
            path,
            "secretspec_secret",
            "secret",
            flat_secret,
            nested.secret,
        )?,
    })
}

fn merge_yaml_alias(
    path: &Path,
    flat_key: &str,
    nested_key: &str,
    flat: Option<String>,
    nested: Option<String>,
) -> Result<Option<String>, AuthError> {
    match (flat, nested) {
        (Some(_), Some(_)) => Err(AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!(
                "conflicting keys \"{flat_key}\" and \"auth.secretspec.{nested_key}\" in the same config file"
            ),
        }),
        (Some(v), None) | (None, Some(v)) => Ok(Some(v)),
        (None, None) => Ok(None),
    }
}

fn yaml_key_str<'a>(path: &Path, key: &'a Yaml) -> Result<&'a str, AuthError> {
    key.as_str().ok_or_else(|| AuthError::InvalidConfig {
        path: path.to_path_buf(),
        detail: format!("expected string key, got {}", yaml_type_name(key)),
    })
}

fn extract_yaml_optional_string(
    path: &Path,
    map: &yaml_rust2::yaml::Hash,
    key: &str,
    full_key: &str,
) -> Result<Option<String>, AuthError> {
    let Some(value) = map.get(&Yaml::String(key.to_owned())) else {
        return Ok(None);
    };
    value
        .as_str()
        .map(|s| Some(s.to_owned()))
        .ok_or_else(|| AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!(
                "expected string for \"{full_key}\", got {}",
                yaml_type_name(value)
            ),
        })
}

fn extract_yaml_optional_string_or_null(
    path: &Path,
    map: &yaml_rust2::yaml::Hash,
    key: &str,
    full_key: &str,
) -> Result<Option<String>, AuthError> {
    let Some(value) = map.get(&Yaml::String(key.to_owned())) else {
        return Ok(None);
    };
    match value {
        Yaml::Null => Ok(Some(String::new())),
        Yaml::String(s) => Ok(Some(s.clone())),
        other @ (Yaml::Real(_)
        | Yaml::Integer(_)
        | Yaml::Boolean(_)
        | Yaml::Array(_)
        | Yaml::Hash(_)
        | Yaml::Alias(_)
        | Yaml::BadValue) => Err(AuthError::InvalidConfig {
            path: path.to_path_buf(),
            detail: format!(
                "expected string or null for \"{full_key}\", got {}",
                yaml_type_name(other)
            ),
        }),
    }
}

fn yaml_type_name(value: &Yaml) -> &'static str {
    match value {
        Yaml::Real(_) => "float",
        Yaml::Integer(_) => "integer",
        Yaml::String(_) => "string",
        Yaml::Boolean(_) => "boolean",
        Yaml::Array(_) => "sequence",
        Yaml::Hash(_) => "mapping",
        Yaml::Alias(_) => "alias",
        Yaml::Null => "null",
        Yaml::BadValue => "invalid value",
    }
}

fn apply_parsed_layer(
    prev: EffectiveConfig,
    layer: &ParsedSecretSpecLayer,
    source_label: &Path,
    provenance: ConfigProvenance,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let file = match &layer.file {
        Some(raw) => SourcedValue {
            value: parse_file_value(source_label, "auth.secretspec.file", raw, home_dir)?,
            provenance: provenance.clone(),
        },
        None => prev.file,
    };

    let profile = match &layer.profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.profile", raw)?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };

    let merge_profile = match &layer.merge_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.merge_profile", raw)?,
            provenance: provenance.clone(),
        },
        None => prev.merge_profile,
    };

    let secret = match &layer.secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(source_label, "auth.secretspec.secret", raw)?,
            provenance,
        },
        None => prev.secret,
    };

    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile,
        secret,
    })
}

fn apply_env_layer(
    prev: EffectiveConfig,
    env: &ConfigEnvOverrides,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let provenance = ConfigProvenance::env();

    let file = match &env.file {
        Some(raw) => SourcedValue {
            value: parse_file_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_FILE"),
                "auth.secretspec.file",
                raw,
                home_dir,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.file,
    };

    let profile = match &env.profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE"),
                "auth.secretspec.profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };

    let merge_profile = match &env.merge_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE"),
                "auth.secretspec.merge_profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.merge_profile,
    };

    let secret = match &env.secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("GIT_MARSHAL_AUTH_SECRETSPEC_SECRET"),
                "auth.secretspec.secret",
                raw,
            )?,
            provenance,
        },
        None => prev.secret,
    };

    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile,
        secret,
    })
}

fn apply_cli_layer(
    prev: EffectiveConfig,
    flags: &AuthFlags,
    home_dir: Option<&Path>,
) -> Result<EffectiveConfig, AuthError> {
    let provenance = ConfigProvenance::cli();

    let file = match &flags.secretspec_file {
        Some(raw_path) => {
            let value = if raw_path.as_os_str().is_empty() {
                None
            } else if raw_path.to_str().is_some_and(|s| s.trim().is_empty()) {
                let raw = raw_path.to_string_lossy();
                return Err(AuthError::InvalidConfig {
                    path: PathBuf::from("--secretspec-file"),
                    detail: format!(
                        "\"auth.secretspec.file\" must be a non-empty path or \"\" to unset, got {}",
                        quote_value(&raw)
                    ),
                });
            } else {
                Some(expand_tilde(raw_path, home_dir))
            };
            SourcedValue {
                value,
                provenance: provenance.clone(),
            }
        }
        None => prev.file,
    };

    let profile = match &flags.secretspec_profile {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("--secretspec-profile"),
                "auth.secretspec.profile",
                raw,
            )?,
            provenance: provenance.clone(),
        },
        None => prev.profile,
    };

    let secret = match &flags.secretspec_secret {
        Some(raw) => SourcedValue {
            value: validate_non_empty_value(
                Path::new("--secretspec-secret"),
                "auth.secretspec.secret",
                raw,
            )?,
            provenance,
        },
        None => prev.secret,
    };

    Ok(EffectiveConfig {
        file,
        profile,
        merge_profile: prev.merge_profile,
        secret,
    })
}

fn parse_file_value(
    source: &Path,
    key: &str,
    raw: &str,
    home_dir: Option<&Path>,
) -> Result<Option<PathBuf>, AuthError> {
    if raw.is_empty() {
        return Ok(None);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AuthError::InvalidConfig {
            path: source.to_path_buf(),
            detail: format!(
                "{} must be a non-empty path or \"\" to unset, got {}",
                quote_value(key),
                quote_value(raw)
            ),
        });
    }
    Ok(Some(expand_tilde(Path::new(trimmed), home_dir)))
}

fn validate_non_empty_value(source: &Path, key: &str, raw: &str) -> Result<String, AuthError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AuthError::InvalidConfig {
            path: source.to_path_buf(),
            detail: format!(
                "{} must not be empty, got {}",
                quote_value(key),
                quote_value(raw)
            ),
        });
    }
    Ok(trimmed.to_owned())
}

fn quote_value(value: &str) -> String {
    format!("{value:?}")
}

fn unknown_key_error(path: &Path, unknown: &str, known: &[&str]) -> AuthError {
    let suggestion = closest_known_key(unknown, known)
        .map(|candidate| format!("; did you mean {}?", quote_value(candidate)))
        .unwrap_or_default();
    AuthError::InvalidConfig {
        path: path.to_path_buf(),
        detail: format!("unknown key {}{suggestion}", quote_value(unknown)),
    }
}

fn closest_known_key<'a>(unknown: &str, known: &[&'a str]) -> Option<&'a str> {
    known
        .iter()
        .copied()
        .min_by_key(|candidate| (levenshtein(unknown, candidate), *candidate))
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let initial: Vec<usize> = (0..=b_chars.len()).collect();
    let final_row = a
        .chars()
        .enumerate()
        .fold(initial, |prev_row, (i, a_char)| {
            let mut next_row = Vec::with_capacity(b_chars.len() + 1);
            next_row.push(i + 1);
            for (j, &b_char) in b_chars.iter().enumerate() {
                let cost = usize::from(a_char != b_char);
                let deletion = prev_row[j + 1] + 1;
                let insertion = next_row[j] + 1;
                let substitution = prev_row[j] + cost;
                next_row.push(deletion.min(insertion).min(substitution));
            }
            next_row
        });
    final_row.last().copied().unwrap_or(0)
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

/// Plans how a GitHub token will be resolved from a pre-resolved
/// [`EffectiveConfig`] without performing I/O.
#[must_use]
pub fn plan_auth_with_config(
    scope: AuthScope,
    config: &EffectiveConfig,
    reason: &str,
    inputs: &AuthInputs,
) -> AuthPlan {
    if scope == AuthScope::Standard {
        if non_empty_str(inputs.gh_token.as_deref()).is_some() {
            return AuthPlan::EnvVar { name: "GH_TOKEN" };
        }
        if non_empty_str(inputs.github_token.as_deref()).is_some() {
            return AuthPlan::EnvVar {
                name: "GITHUB_TOKEN",
            };
        }
    }

    let profile = if config.profile.provenance.layer == ConfigLayer::Cli {
        config.profile.value.clone()
    } else if scope == AuthScope::Merge {
        non_empty_str(inputs.secretspec_profile_env.as_deref())
            .map_or_else(|| config.merge_profile.value.clone(), str::to_owned)
    } else {
        config.profile.value.clone()
    };

    let secret = config.secret.value.clone();
    let effective_reason = non_empty_str(inputs.secretspec_reason_env.as_deref())
        .unwrap_or(reason)
        .to_owned();

    let resolved_file = if let Some(config_file) = &config.file.value {
        let source = match config.file.provenance.layer {
            ConfigLayer::Cli => AuthSource::CliFlag,
            ConfigLayer::Env => AuthSource::EnvVar,
            ConfigLayer::Project => AuthSource::ProjectConfig,
            ConfigLayer::User | ConfigLayer::Defaults => AuthSource::UserConfig,
        };
        Some((config_file.clone(), source))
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
        Some((file, source)) => AuthPlan::SecretSpec {
            file,
            profile,
            secret,
            reason: effective_reason,
            source,
        },
        None => AuthPlan::Missing,
    }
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

    let config = resolve_effective_config(&inputs.config_inputs(), flags)?;
    Ok(plan_auth_with_config(scope, &config, reason, inputs))
}

/// Formats an [`EffectiveConfig`] as dotted TOML assignments with per-key
/// provenance comments, abbreviating `home_dir` to `~` when possible.
#[must_use]
pub fn format_effective_config(config: &EffectiveConfig, home_dir: Option<&Path>) -> String {
    let file_value = match &config.file.value {
        Some(path) => quote_value(&abbreviate_home(path, home_dir)),
        None => "\"\"".to_owned(),
    };
    let rows = [
        (
            "auth.secretspec.file",
            file_value,
            format_provenance(
                &config.file.provenance,
                home_dir,
                "GIT_MARSHAL_AUTH_SECRETSPEC_FILE",
                Some("--secretspec-file"),
            ),
        ),
        (
            "auth.secretspec.profile",
            quote_value(&config.profile.value),
            format_provenance(
                &config.profile.provenance,
                home_dir,
                "GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE",
                Some("--secretspec-profile"),
            ),
        ),
        (
            "auth.secretspec.merge_profile",
            quote_value(&config.merge_profile.value),
            format_provenance(
                &config.merge_profile.provenance,
                home_dir,
                "GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE",
                None,
            ),
        ),
        (
            "auth.secretspec.secret",
            quote_value(&config.secret.value),
            format_provenance(
                &config.secret.provenance,
                home_dir,
                "GIT_MARSHAL_AUTH_SECRETSPEC_SECRET",
                Some("--secretspec-secret"),
            ),
        ),
    ];

    rows.into_iter()
        .map(|(key, value, comment)| format!("{key} = {value}  # {comment}\n"))
        .collect()
}

fn format_provenance(
    provenance: &ConfigProvenance,
    home_dir: Option<&Path>,
    env_var: &str,
    cli_flag: Option<&str>,
) -> String {
    match provenance.layer {
        ConfigLayer::Defaults => "defaults".to_owned(),
        ConfigLayer::User => match &provenance.source_path {
            Some(path) => format!("user: {}", abbreviate_home(path, home_dir)),
            None => "user".to_owned(),
        },
        ConfigLayer::Project => match &provenance.source_path {
            Some(path) => format!("project: {}", abbreviate_home(path, home_dir)),
            None => "project".to_owned(),
        },
        ConfigLayer::Env => format!("env: {env_var}"),
        ConfigLayer::Cli => match cli_flag {
            Some(flag) => format!("cli: {flag}"),
            None => "cli".to_owned(),
        },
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

/// Thin filesystem and environment edge that gathers [`ConfigInputs`] for
/// `project_dir` without reading credentials or probing SecretSpec manifests.
#[must_use]
pub fn collect_config_inputs(project_dir: &Path) -> ConfigInputs {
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

    let env = ConfigEnvOverrides {
        file: std::env::var("GIT_MARSHAL_AUTH_SECRETSPEC_FILE").ok(),
        profile: std::env::var("GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE").ok(),
        merge_profile: std::env::var("GIT_MARSHAL_AUTH_SECRETSPEC_MERGE_PROFILE").ok(),
        secret: std::env::var("GIT_MARSHAL_AUTH_SECRETSPEC_SECRET").ok(),
    };

    ConfigInputs {
        home_dir,
        xdg_config_home,
        user_config,
        project_config,
        env,
    }
}

/// Thin filesystem and environment edge that gathers [`AuthInputs`] for
/// `project_dir`.
#[must_use]
pub fn collect_auth_inputs(project_dir: &Path) -> AuthInputs {
    let gh_token = std::env::var("GH_TOKEN").ok();
    let github_token = std::env::var("GITHUB_TOKEN").ok();
    let secretspec_profile_env = std::env::var("SECRETSPEC_PROFILE").ok();
    let secretspec_reason_env = std::env::var("SECRETSPEC_REASON").ok();
    let config = collect_config_inputs(project_dir);

    let proj_secretspec_path = project_secretspec_path(project_dir);
    let project_secretspec = std::fs::read_to_string(&proj_secretspec_path)
        .ok()
        .map(|contents| (proj_secretspec_path, contents));

    let user_secretspec = user_secretspec_path(
        config.xdg_config_home.as_deref(),
        config.home_dir.as_deref(),
    )
    .filter(|path| path.is_file());

    AuthInputs {
        gh_token,
        github_token,
        secretspec_profile_env,
        secretspec_reason_env,
        home_dir: config.home_dir,
        xdg_config_home: config.xdg_config_home,
        user_config: config.user_config,
        project_config: config.project_config,
        config_env: config.env,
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
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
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
            home_dir: Some(PathBuf::from("/example/home")),
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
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
                file: PathBuf::from("/example/home/.config/secretspec/github.toml"),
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
            home_dir: Some(PathBuf::from("/example/home")),
            user_config: Some((
                PathBuf::from("/example/home/.config/git-marshal/config.yaml"),
                concat!(
                    "auth:\n",
                    "  secretspec:\n",
                    "    file: ~/.config/secretspec/from-user.toml\n",
                    "    profile: user-prof\n",
                    "    secret: USER_TOKEN\n",
                )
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
                file: PathBuf::from("/example/home/custom.toml"),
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
        let user_path = PathBuf::from("/example/home/.config/git-marshal/config.yaml");
        let project_path = PathBuf::from("/work/repo/.git-marshal.yaml");
        let inputs = ConfigInputs {
            home_dir: Some(PathBuf::from("/example/home")),
            user_config: Some((
                user_path.clone(),
                concat!(
                    "auth:\n",
                    "  secretspec:\n",
                    "    file: ~/.config/secretspec/github.toml\n",
                    "    profile: read-only\n",
                )
                .to_owned(),
            )),
            project_config: Some((
                project_path.clone(),
                concat!(
                    "auth:\n",
                    "  secretspec:\n",
                    "    merge_profile: release-merge\n",
                    "    secret: GH_PAT\n",
                )
                .to_owned(),
            )),
            ..ConfigInputs::default()
        };

        let merged = resolve_effective_config(&inputs, &AuthFlags::default())?;

        assert_eq!(
            merged.file,
            SourcedValue {
                value: Some(PathBuf::from(
                    "/example/home/.config/secretspec/github.toml"
                )),
                provenance: ConfigProvenance::from_file(ConfigLayer::User, &user_path),
            }
        );
        assert_eq!(
            merged.profile,
            SourcedValue {
                value: "read-only".to_owned(),
                provenance: ConfigProvenance::from_file(ConfigLayer::User, &user_path),
            }
        );
        assert_eq!(
            merged.merge_profile,
            SourcedValue {
                value: "release-merge".to_owned(),
                provenance: ConfigProvenance::from_file(ConfigLayer::Project, &project_path),
            }
        );
        assert_eq!(
            merged.secret,
            SourcedValue {
                value: "GH_PAT".to_owned(),
                provenance: ConfigProvenance::from_file(ConfigLayer::Project, &project_path),
            }
        );
        Ok(())
    }

    #[test]
    fn layered_precedence_and_unset_file_semantics() -> Result<(), AuthError> {
        let user_path = PathBuf::from("/example/home/.config/git-marshal/config.yaml");
        let project_path = PathBuf::from("/work/repo/.git-marshal.yaml");

        // Project `file: ""` unsets user's `file` back to auto-discovery.
        let unset_in_project = ConfigInputs {
            home_dir: Some(PathBuf::from("/example/home")),
            user_config: Some((
                user_path.clone(),
                "auth:\n  secretspec:\n    file: ~/.config/secretspec/user.toml\n".to_owned(),
            )),
            project_config: Some((
                project_path.clone(),
                "auth:\n  secretspec:\n    file: \"\"\n".to_owned(),
            )),
            ..ConfigInputs::default()
        };
        let resolved = resolve_effective_config(&unset_in_project, &AuthFlags::default())?;
        assert_eq!(resolved.file.value, None);
        assert_eq!(
            resolved.file.provenance,
            ConfigProvenance::from_file(ConfigLayer::Project, &project_path)
        );

        // Env overrides project, and CLI overrides env.
        let with_env = ConfigInputs {
            env: ConfigEnvOverrides {
                file: Some("~/env.toml".to_owned()),
                profile: Some("env-prof".to_owned()),
                merge_profile: Some("env-merge".to_owned()),
                secret: Some("ENV_TOKEN".to_owned()),
            },
            ..unset_in_project
        };
        let resolved_env = resolve_effective_config(&with_env, &AuthFlags::default())?;
        assert_eq!(
            resolved_env.file,
            SourcedValue {
                value: Some(PathBuf::from("/example/home/env.toml")),
                provenance: ConfigProvenance::env(),
            }
        );
        assert_eq!(resolved_env.profile.value, "env-prof");
        assert_eq!(resolved_env.profile.provenance, ConfigProvenance::env());
        assert_eq!(resolved_env.merge_profile.value, "env-merge");
        assert_eq!(resolved_env.secret.value, "ENV_TOKEN");

        let cli_flags = AuthFlags {
            secretspec_file: Some(PathBuf::new()),
            secretspec_profile: Some("cli-prof".to_owned()),
            secretspec_secret: Some("CLI_TOKEN".to_owned()),
        };
        let resolved_cli = resolve_effective_config(&with_env, &cli_flags)?;
        assert_eq!(resolved_cli.file.value, None);
        assert_eq!(resolved_cli.file.provenance, ConfigProvenance::cli());
        assert_eq!(resolved_cli.profile.value, "cli-prof");
        assert_eq!(resolved_cli.profile.provenance, ConfigProvenance::cli());
        assert_eq!(resolved_cli.merge_profile.value, "env-merge");
        assert_eq!(
            resolved_cli.merge_profile.provenance,
            ConfigProvenance::env()
        );
        assert_eq!(resolved_cli.secret.value, "CLI_TOKEN");
        assert_eq!(resolved_cli.secret.provenance, ConfigProvenance::cli());
        Ok(())
    }

    #[test]
    fn empty_yaml_files_are_valid_and_yield_defaults() -> Result<(), AuthError> {
        let inputs = ConfigInputs {
            user_config: Some((
                PathBuf::from("/example/home/.config/git-marshal/config.yaml"),
                "# comment only\n".to_owned(),
            )),
            project_config: Some((PathBuf::from("/work/repo/.git-marshal.yaml"), String::new())),
            ..ConfigInputs::default()
        };
        let resolved = resolve_effective_config(&inputs, &AuthFlags::default())?;
        assert_eq!(resolved, load_shipped_defaults()?);
        Ok(())
    }

    #[test]
    fn rejects_unknown_sections_and_keys_with_closest_suggestion() {
        let path = PathBuf::from("/work/repo/.git-marshal.yaml");

        let bad_section = ConfigInputs {
            project_config: Some((path.clone(), "atuh: {}\n".to_owned())),
            ..ConfigInputs::default()
        };
        let err_section = resolve_effective_config(&bad_section, &AuthFlags::default())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err_section.contains("/work/repo/.git-marshal.yaml"));
        assert!(err_section.contains("\"atuh\""));
        assert!(err_section.contains("did you mean \"auth\"?"));

        let bad_key = ConfigInputs {
            project_config: Some((
                path,
                "auth:\n  secretspec:\n    profiel: default\n".to_owned(),
            )),
            ..ConfigInputs::default()
        };
        let err_key = resolve_effective_config(&bad_key, &AuthFlags::default())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(err_key.contains("/work/repo/.git-marshal.yaml"));
        assert!(err_key.contains("\"profiel\""));
        assert!(err_key.contains("did you mean \"profile\"?"));
    }

    #[test]
    fn rejects_empty_profile_merge_profile_secret_and_whitespace_file_with_quoted_values() {
        let path = PathBuf::from("/work/repo/.git-marshal.yaml");
        for (key, value) in [
            ("profile", ""),
            ("merge_profile", "   "),
            ("secret", ""),
            ("file", "  \t "),
        ] {
            let inputs = ConfigInputs {
                project_config: Some((
                    path.clone(),
                    format!("auth:\n  secretspec:\n    {key}: {value:?}\n"),
                )),
                ..ConfigInputs::default()
            };
            let err = resolve_effective_config(&inputs, &AuthFlags::default())
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(
                err.contains(&format!("{value:?}")),
                "expected quoted invalid value for {key}, got: {err}"
            );
        }
    }

    #[test]
    fn auto_discovery_prefers_project_secretspec_only_when_secret_is_declared()
    -> Result<(), AuthError> {
        let user_file = PathBuf::from("/example/home/.config/secretspec/github.toml");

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
        let home = Path::new("/example/home");
        let plan = AuthPlan::SecretSpec {
            file: PathBuf::from("/example/home/.config/secretspec/github.toml"),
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
            abbreviate_home(Path::new("/example/home2/file.toml"), Some(home)),
            "/example/home2/file.toml"
        );
    }

    #[test]
    fn mocked_runner_receives_exact_arguments_and_emits_notice() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/example/home")),
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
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
            PathBuf::from("/example/home/.config/secretspec/github.toml")
        );
        assert_eq!(calls[0].profile, "default");
        assert_eq!(calls[0].secret, "GITHUB_TOKEN");
        assert_eq!(calls[0].reason, "git-marshal sync owner/repo");
        Ok(())
    }

    #[test]
    fn quiet_suppresses_stderr_notice_and_errors_are_clear() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/example/home")),
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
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
    fn secretspec_reason_env_overrides_automatic_reason_when_non_empty() -> Result<(), AuthError> {
        let user_file = PathBuf::from("/example/home/.config/secretspec/github.toml");
        let base_inputs = AuthInputs {
            user_secretspec_path: Some(user_file.clone()),
            ..AuthInputs::default()
        };

        let override_inputs = AuthInputs {
            secretspec_reason_env: Some("  custom caller reason  ".to_owned()),
            ..base_inputs.clone()
        };
        let plan_override = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "git-marshal sync owner/repo",
            &override_inputs,
        )?;
        assert_eq!(
            plan_override,
            AuthPlan::SecretSpec {
                file: user_file.clone(),
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "custom caller reason".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );

        let blank_inputs = AuthInputs {
            secretspec_reason_env: Some("   ".to_owned()),
            ..base_inputs
        };
        let plan_default = plan_auth(
            AuthScope::Standard,
            &AuthFlags::default(),
            "git-marshal sync owner/repo",
            &blank_inputs,
        )?;
        assert_eq!(
            plan_default,
            AuthPlan::SecretSpec {
                file: user_file,
                profile: "default".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: "git-marshal sync owner/repo".to_owned(),
                source: AuthSource::UserAutoDiscovery,
            }
        );
        Ok(())
    }

    #[test]
    fn runner_failure_does_not_retry_and_errors_never_leak_token_bytes() -> Result<(), AuthError> {
        let inputs = AuthInputs {
            home_dir: Some(PathBuf::from("/example/home")),
            user_secretspec_path: Some(PathBuf::from(
                "/example/home/.config/secretspec/github.toml",
            )),
            ..AuthInputs::default()
        };
        let plan = plan_auth(
            AuthScope::Merge,
            &AuthFlags::default(),
            "git-marshal merge",
            &inputs,
        )?;
        let runner = MockRunner::returning_err(AuthError::SecretSpecFailed {
            file: PathBuf::from("/example/home/.config/secretspec/github.toml"),
            profile: "pull-request-merge".to_owned(),
            secret: "GITHUB_TOKEN".to_owned(),
            exit_code: Some(1),
            stderr: "biometric prompt cancelled".to_owned(),
        });
        let mut stderr_buf = Vec::new();

        let result = resolve_token_with_runner(
            AuthScope::Merge,
            &plan,
            &inputs,
            &runner,
            false,
            &mut stderr_buf,
        );
        assert!(matches!(result, Err(AuthError::SecretSpecFailed { .. })));
        assert_eq!(runner.recorded.borrow().len(), 1);
        assert!(!stderr_buf.is_empty());

        let err = match result {
            Err(err) => err,
            Ok(_) => return Ok(()),
        };
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(display.contains("biometric prompt cancelled"));
        assert!(!display.contains("ghp_"));
        assert!(!debug.contains("ghp_"));
        Ok(())
    }

    #[test]
    fn shipped_defaults_yaml_parses_and_matches_schema_keys() -> Result<(), AuthError> {
        let docs = YamlLoader::load_from_str(SHIPPED_DEFAULTS_YAML).map_err(|err| {
            AuthError::InvalidConfig {
                path: PathBuf::from("defaults.yaml"),
                detail: err.to_string(),
            }
        })?;
        assert_eq!(docs.len(), 1);
        let root_map = docs[0].as_hash().ok_or_else(|| AuthError::InvalidConfig {
            path: PathBuf::from("defaults.yaml"),
            detail: "expected mapping root".to_owned(),
        })?;
        let top_keys: Vec<&str> = root_map.keys().filter_map(Yaml::as_str).collect();
        assert_eq!(top_keys, vec!["auth"]);

        let auth_map = root_map
            .get(&Yaml::String("auth".to_owned()))
            .and_then(Yaml::as_hash)
            .ok_or_else(|| AuthError::InvalidConfig {
                path: PathBuf::from("defaults.yaml"),
                detail: "missing auth mapping".to_owned(),
            })?;
        let auth_keys: Vec<&str> = auth_map.keys().filter_map(Yaml::as_str).collect();
        assert_eq!(auth_keys, vec!["secretspec"]);

        let secretspec_map = auth_map
            .get(&Yaml::String("secretspec".to_owned()))
            .and_then(Yaml::as_hash)
            .ok_or_else(|| AuthError::InvalidConfig {
                path: PathBuf::from("defaults.yaml"),
                detail: "missing auth.secretspec mapping".to_owned(),
            })?;
        let mut key_names: Vec<&str> = secretspec_map.keys().filter_map(Yaml::as_str).collect();
        key_names.sort_unstable();
        assert_eq!(
            key_names,
            vec!["file", "merge_profile", "profile", "secret"]
        );

        let defaults = load_shipped_defaults()?;
        assert_eq!(defaults.file.value, None);
        assert_eq!(defaults.file.provenance, ConfigProvenance::defaults());
        assert_eq!(defaults.profile.value, "default");
        assert_eq!(defaults.merge_profile.value, "pull-request-merge");
        assert_eq!(defaults.secret.value, "GITHUB_TOKEN");
        Ok(())
    }

    #[test]
    fn shipped_defaults_yaml_has_doc_comment_above_every_key() {
        let lines: Vec<&str> = SHIPPED_DEFAULTS_YAML.lines().collect();
        let mut key_count = 0usize;
        for (idx, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim();
            if trimmed.is_empty()
                || trimmed.starts_with('#')
                || trimmed == "auth:"
                || trimmed == "secretspec:"
            {
                continue;
            }
            if trimmed.contains(':') {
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

    #[test]
    fn formats_effective_config_with_provenance_comments_and_home_abbreviation()
    -> Result<(), AuthError> {
        let home = PathBuf::from("/example/home");
        let user_path = home.join(".config/git-marshal/config.yaml");
        let project_path = PathBuf::from("/work/repo/.git-marshal.yaml");
        let inputs = ConfigInputs {
            home_dir: Some(home.clone()),
            user_config: Some((
                user_path,
                "auth:\n  secretspec:\n    file: ~/.config/secretspec/github.toml\n    profile: work\n"
                    .to_owned(),
            )),
            project_config: Some((
                project_path,
                "auth:\n  secretspec:\n    merge_profile: release-merge\n".to_owned(),
            )),
            env: ConfigEnvOverrides {
                secret: Some("CUSTOM_GH_TOKEN".to_owned()),
                ..ConfigEnvOverrides::default()
            },
            ..ConfigInputs::default()
        };

        let effective = resolve_effective_config(&inputs, &AuthFlags::default())?;
        let rendered = format_effective_config(&effective, Some(&home));
        assert_eq!(
            rendered,
            concat!(
                "auth.secretspec.file = \"~/.config/secretspec/github.toml\"  # user: ~/.config/git-marshal/config.yaml\n",
                "auth.secretspec.profile = \"work\"  # user: ~/.config/git-marshal/config.yaml\n",
                "auth.secretspec.merge_profile = \"release-merge\"  # project: /work/repo/.git-marshal.yaml\n",
                "auth.secretspec.secret = \"CUSTOM_GH_TOKEN\"  # env: GIT_MARSHAL_AUTH_SECRETSPEC_SECRET\n",
            )
        );

        let defaults = load_shipped_defaults()?;
        let rendered_defaults = format_effective_config(&defaults, Some(&home));
        assert_eq!(
            rendered_defaults,
            concat!(
                "auth.secretspec.file = \"\"  # defaults\n",
                "auth.secretspec.profile = \"default\"  # defaults\n",
                "auth.secretspec.merge_profile = \"pull-request-merge\"  # defaults\n",
                "auth.secretspec.secret = \"GITHUB_TOKEN\"  # defaults\n",
            )
        );
        Ok(())
    }

    #[test]
    fn yaml_config_supports_flat_and_nested_keys_and_xdg_precedence() -> Result<(), AuthError> {
        let home = PathBuf::from("/example/home");
        let xdg = PathBuf::from("/example/xdg");
        let user_yaml =
            user_config_path(Some(&xdg), Some(&home)).ok_or_else(|| AuthError::InvalidConfig {
                path: PathBuf::from("user_config_path"),
                detail: "expected Some path".to_owned(),
            })?;
        assert_eq!(
            user_yaml,
            PathBuf::from("/example/xdg/git-marshal/config.yaml")
        );

        let project_yaml = PathBuf::from("/work/repo/.git-marshal.yaml");
        let inputs = ConfigInputs {
            home_dir: Some(home),
            xdg_config_home: Some(xdg),
            user_config: Some((
                user_yaml.clone(),
                "secretspec_file: ~/.config/secretspec/from-yaml.toml\nsecretspec_profile: work\n"
                    .to_owned(),
            )),
            project_config: Some((
                project_yaml.clone(),
                "auth:\n  secretspec:\n    merge_profile: release-merge\n    secret: PROJ_TOKEN\n"
                    .to_owned(),
            )),
            ..ConfigInputs::default()
        };

        let resolved = resolve_effective_config(&inputs, &AuthFlags::default())?;
        assert_eq!(
            resolved.file.value,
            Some(PathBuf::from(
                "/example/home/.config/secretspec/from-yaml.toml"
            ))
        );
        assert_eq!(
            resolved.file.provenance,
            ConfigProvenance::from_file(ConfigLayer::User, &user_yaml)
        );
        assert_eq!(resolved.profile.value, "work");
        assert_eq!(resolved.merge_profile.value, "release-merge");
        assert_eq!(resolved.secret.value, "PROJ_TOKEN");

        // Env overrides YAML, and CLI overrides env.
        let with_env = ConfigInputs {
            env: ConfigEnvOverrides {
                file: Some("~/env-override.toml".to_owned()),
                ..ConfigEnvOverrides::default()
            },
            ..inputs
        };
        let resolved_env = resolve_effective_config(&with_env, &AuthFlags::default())?;
        assert_eq!(
            resolved_env.file.value,
            Some(PathBuf::from("/example/home/env-override.toml"))
        );
        assert_eq!(resolved_env.file.provenance, ConfigProvenance::env());

        let resolved_cli = resolve_effective_config(
            &with_env,
            &AuthFlags {
                secretspec_file: Some(PathBuf::from("~/cli-override.toml")),
                ..AuthFlags::default()
            },
        )?;
        assert_eq!(
            resolved_cli.file.value,
            Some(PathBuf::from("/example/home/cli-override.toml"))
        );
        assert_eq!(resolved_cli.file.provenance, ConfigProvenance::cli());

        // Null unsets file back to auto-discovery.
        let null_unset = ConfigInputs {
            user_config: Some((user_yaml.clone(), "secretspec_file: null\n".to_owned())),
            ..ConfigInputs::default()
        };
        assert_eq!(
            resolve_effective_config(&null_unset, &AuthFlags::default())?
                .file
                .value,
            None
        );

        // Conflicting flat and nested keys in the same YAML file fail validation.
        let conflict = ConfigInputs {
            user_config: Some((
                user_yaml.clone(),
                "secretspec_file: a.toml\nauth:\n  secretspec:\n    file: b.toml\n".to_owned(),
            )),
            ..ConfigInputs::default()
        };
        let conflict_err = resolve_effective_config(&conflict, &AuthFlags::default())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(conflict_err.contains("conflicting keys"));

        // Unknown YAML key suggests closest known key.
        let unknown = ConfigInputs {
            user_config: Some((user_yaml, "secretspec_fiel: a.toml\n".to_owned())),
            ..ConfigInputs::default()
        };
        let unknown_err = resolve_effective_config(&unknown, &AuthFlags::default())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(unknown_err.contains("did you mean \"secretspec_file\"?"));
        Ok(())
    }
}
