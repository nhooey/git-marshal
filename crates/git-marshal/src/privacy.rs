//! Repository visibility resolution and runtime privacy-policy wiring for
//! public-repository commit and pull-request checks (`PublicPrivacyLeak`).
//!
//! Pure precedence logic lives in [`resolve_effective_public_privacy`]; thin
//! filesystem, cache, and environment edges sit below it.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use git_marshal_core::commit::PublicPrivacyConfig;
use git_marshal_core::forge::auth::{PrivacyConfig, PrivacyVisibility};
use git_marshal_core::forge::{Forge, RepoId, RepoVisibility};

use crate::git::LocalRepo;

/// Convenience environment variable accepting comma-, semicolon-, or
/// whitespace/newline-separated private repository names or `owner/name` slugs
/// in addition to `config.yaml` and `GIT_MARSHAL__PRIVACY__PRIVATE_REPOSITORIES`.
pub const PRIVATE_REPOS_ENV: &str = "GIT_MARSHAL_PRIVATE_REPOS";

/// Pure inputs for resolving whether public-repository privacy blocking applies
/// and which [`PublicPrivacyConfig`] to enforce.
#[derive(Debug, Clone)]
pub struct PrivacyResolutionInput<'a> {
    /// Layered `privacy:` configuration from `GitMarshalConfig`.
    pub config: &'a PrivacyConfig,
    /// Target repository slug, when known (`origin` remote or `--repo`).
    pub repo: Option<&'a RepoId>,
    /// Local git config override (`git config git-marshal.visibility`).
    pub local_git_visibility: Option<PrivacyVisibility>,
    /// Locally cached forge visibility from previous online commands.
    pub cached_visibility: Option<RepoVisibility>,
    /// Authoritative live forge visibility (`isPrivate` on GitHub or `facts.json`).
    pub forge_visibility: Option<RepoVisibility>,
    /// Additional runtime private repository slugs supplied via [`PRIVATE_REPOS_ENV`].
    pub extra_private_repos: &'a BTreeSet<String>,
    /// Optional non-standard local home directory prefix (for example `/var/home/<name>`)
    /// derived from runtime `$HOME`.
    pub local_home_prefix: Option<&'a str>,
}

/// Purely resolves the effective [`PublicPrivacyConfig`] for a repository.
///
/// Returns `Some(config)` when public-repository privacy blocking must be
/// enforced, or `None` when checks are explicitly disabled (`off`) or the target
/// repository is confirmed private and not staged for public release.
///
/// Precedence rules (fail-closed on unknown visibility):
/// 1. `config.visibility == Off` -> exempt (`None`).
/// 2. `config.visibility == Public` -> enforce (`Some`).
/// 3. `repo` matches `config.staged_public_repositories` -> enforce (`Some`),
///    even when private on the forge or listed in `private-repositories`.
/// 4. Live `forge_visibility == Some(Public)` -> enforce (`Some`), overriding
///    any local `private` claim.
/// 5. Live `forge_visibility == Some(Private)` -> exempt (`None`).
/// 6. Offline (`forge_visibility == None`):
///    - `config.visibility == Private` -> exempt (`None`).
///    - `local_git_visibility` (`public` -> enforce; `private` / `off` -> exempt).
///    - `repo` matches combined `private_repositories` -> exempt (`None`).
///    - `cached_visibility == Some(Private)` -> exempt (`None`).
///    - Otherwise (`Public` or `Unknown`) -> fail closed and enforce (`Some`).
#[must_use]
pub fn resolve_effective_public_privacy(
    input: &PrivacyResolutionInput<'_>,
) -> Option<PublicPrivacyConfig> {
    if input.config.visibility == PrivacyVisibility::Off {
        return None;
    }

    let combined_private_repos: BTreeSet<String> = input
        .config
        .private_repositories
        .iter()
        .chain(input.extra_private_repos.iter())
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();

    let staged_public_repos: BTreeSet<String> = input
        .config
        .staged_public_repositories
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();

    let build_policy = || {
        // Exclude the target repository itself from its own private-repo
        // denylist so staged-public or newly-public repos can still reference
        // their own name and auto-linkified `https://github.com/<owner>/<repo>`
        // blob URLs while continuing to block all *other* private repos.
        let filtered_private_repos = combined_private_repos
            .iter()
            .filter(|entry| {
                !input
                    .repo
                    .is_some_and(|repo| repo_matches_single_slug(repo, entry))
            })
            .cloned();

        let mut policy = input
            .config
            .to_public_privacy_config()
            .with_private_repositories(filtered_private_repos);
        if input.config.check_home_paths
            && let Some(prefix) = input.local_home_prefix
            && !prefix.trim().is_empty()
        {
            policy.forbidden_home_prefixes.insert(prefix.to_owned());
        }
        policy
    };

    if input.config.visibility == PrivacyVisibility::Public {
        return Some(build_policy());
    }

    if input
        .repo
        .is_some_and(|repo| repo_matches_slugs(repo, &staged_public_repos))
    {
        return Some(build_policy());
    }

    match input.forge_visibility {
        Some(RepoVisibility::Public) => return Some(build_policy()),
        Some(RepoVisibility::Private) => return None,
        None => {}
    }

    if input.config.visibility == PrivacyVisibility::Private {
        return None;
    }

    match input.local_git_visibility {
        Some(PrivacyVisibility::Public) => return Some(build_policy()),
        Some(PrivacyVisibility::Private | PrivacyVisibility::Off) => return None,
        Some(PrivacyVisibility::Auto) | None => {}
    }

    if input
        .repo
        .is_some_and(|repo| repo_matches_slugs(repo, &combined_private_repos))
    {
        return None;
    }

    if input.cached_visibility == Some(RepoVisibility::Private) {
        return None;
    }

    Some(build_policy())
}

/// Returns `true` when `repo` matches any entry in `entries` either by exact
/// `owner/name` slug or by bare `name` (ASCII case-insensitive).
#[must_use]
pub fn repo_matches_slugs(repo: &RepoId, entries: &BTreeSet<String>) -> bool {
    entries
        .iter()
        .any(|entry| repo_matches_single_slug(repo, entry))
}

fn repo_matches_single_slug(repo: &RepoId, entry: &str) -> bool {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('/') {
        trimmed.eq_ignore_ascii_case(&repo.to_string())
    } else {
        trimmed.eq_ignore_ascii_case(&repo.name)
    }
}

/// Parses a visibility setting string (`auto`, `public`, `staged-public`,
/// `private`, or `off`) case-insensitively.
#[must_use]
pub fn parse_visibility_setting(raw: &str) -> Option<PrivacyVisibility> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(PrivacyVisibility::Auto),
        "public" | "staged-public" | "staged_public" => Some(PrivacyVisibility::Public),
        "private" => Some(PrivacyVisibility::Private),
        "off" | "disabled" => Some(PrivacyVisibility::Off),
        _ => None,
    }
}

/// Splits [`PRIVATE_REPOS_ENV`] on commas, semicolons, and whitespace into a
/// deterministic set of non-empty repository names/slugs.
#[must_use]
pub fn parse_private_repos_env(raw: &str) -> BTreeSet<String> {
    raw.split(|ch: char| ch == ',' || ch == ';' || ch.is_whitespace())
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Extracts a non-standard real user home directory prefix from `$HOME`
/// (specifically `/var/home/<name>` on immutable Linux desktops).
///
/// Standard `/Users/<name>` and `/home/<name>` paths are already handled with
/// placeholder allowlisting by `PublicPrivacyConfig::check_home_paths`, while
/// temporary/sandbox directories (`/tmp/...`, `/var/folders/...`, etc.) return
/// `None`.
#[must_use]
pub fn extract_local_home_prefix(home: &str) -> Option<String> {
    let trimmed = home.trim().trim_end_matches(['/', '\\']);
    let rest = trimmed.strip_prefix("/var/home/")?;
    (!rest.is_empty() && !rest.contains('/') && !rest.contains('\\')).then(|| trimmed.to_owned())
}

// ---- thin I/O edges

/// Reads optional runtime private repository names/slugs from [`PRIVATE_REPOS_ENV`].
#[must_use]
pub fn read_private_repos_from_env() -> BTreeSet<String> {
    std::env::var(PRIVATE_REPOS_ENV)
        .ok()
        .map(|raw| parse_private_repos_env(&raw))
        .unwrap_or_default()
}

/// Reads an optional non-standard local home prefix from `$HOME`.
#[must_use]
pub fn read_local_home_prefix_from_env() -> Option<String> {
    std::env::var("HOME")
        .ok()
        .and_then(|home| extract_local_home_prefix(&home))
}

/// Resolves the XDG cache file path used to persist observed forge repository
/// visibility for offline hooks (`${XDG_CACHE_HOME:-$HOME/.cache}/git-marshal/repo-visibility.json`).
#[must_use]
pub fn visibility_cache_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(xdg)
                .join("git-marshal")
                .join("repo-visibility.json"),
        );
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".cache")
            .join("git-marshal")
            .join("repo-visibility.json"),
    )
}

/// Reads cached [`RepoVisibility`] for `repo` from the local XDG cache file,
/// returning `None` when absent or unreadable.
#[must_use]
pub fn read_cached_visibility(repo: &RepoId) -> Option<RepoVisibility> {
    let path = visibility_cache_path()?;
    read_cached_visibility_from_path(&path, repo)
}

/// Best-effort update of the local XDG repository visibility cache after a live
/// forge lookup. Never fails the caller if the cache cannot be written.
pub fn write_cached_visibility(repo: &RepoId, visibility: RepoVisibility) {
    let Some(path) = visibility_cache_path() else {
        return;
    };
    let _ = write_cached_visibility_to_path(&path, repo, visibility);
}

fn read_cached_visibility_from_path(path: &Path, repo: &RepoId) -> Option<RepoVisibility> {
    let text = std::fs::read_to_string(path).ok()?;
    let map: BTreeMap<String, RepoVisibility> = serde_json::from_str(&text).ok()?;
    let key = repo.to_string().to_ascii_lowercase();
    map.get(&key).copied()
}

fn write_cached_visibility_to_path(
    path: &Path,
    repo: &RepoId,
    visibility: RepoVisibility,
) -> std::io::Result<()> {
    let mut map: BTreeMap<String, RepoVisibility> = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    map.insert(repo.to_string().to_ascii_lowercase(), visibility);

    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let json =
        serde_json::to_string_pretty(&map).map_err(|err| std::io::Error::other(err.to_string()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(format!("{json}\n").as_bytes())?;
    tmp.flush()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Resolves the effective [`PublicPrivacyConfig`] offline for `commit-msg`,
/// `check-commits`, `render`, and `stack build`.
#[must_use]
pub fn resolve_offline_public_privacy(
    config: &PrivacyConfig,
    repo: Option<&RepoId>,
    local_git_visibility: Option<PrivacyVisibility>,
) -> Option<PublicPrivacyConfig> {
    let extra_private_repos = read_private_repos_from_env();
    let local_home_prefix = read_local_home_prefix_from_env();
    let cached_visibility = repo.and_then(read_cached_visibility);

    resolve_effective_public_privacy(&PrivacyResolutionInput {
        config,
        repo,
        local_git_visibility,
        cached_visibility,
        forge_visibility: None,
        extra_private_repos: &extra_private_repos,
        local_home_prefix: local_home_prefix.as_deref(),
    })
}

/// Queries `forge` for `repo`'s live visibility (updating the local visibility
/// cache on success and failing closed on forge error) and resolves the
/// effective [`PublicPrivacyConfig`] for `sync`, `check`, `rewrite`,
/// `stack publish`, and `post-tool-use`.
#[must_use]
pub fn resolve_forge_public_privacy<F: Forge>(
    forge: &F,
    repo: &RepoId,
    config: &PrivacyConfig,
    local_git_visibility: Option<PrivacyVisibility>,
) -> Option<PublicPrivacyConfig> {
    let cache_path = visibility_cache_path();
    let extra_private_repos = read_private_repos_from_env();
    let local_home_prefix = read_local_home_prefix_from_env();
    resolve_forge_public_privacy_with(
        forge,
        repo,
        config,
        local_git_visibility,
        cache_path.as_deref(),
        &extra_private_repos,
        local_home_prefix.as_deref(),
    )
}

/// Deterministic, host-isolated variant of [`resolve_forge_public_privacy`]
/// taking an explicit optional cache path, runtime private-repository set, and
/// optional local home prefix.
///
/// Short-circuits before querying `forge` when `config.visibility` is
/// [`PrivacyVisibility::Off`].
#[must_use]
pub fn resolve_forge_public_privacy_with<F: Forge>(
    forge: &F,
    repo: &RepoId,
    config: &PrivacyConfig,
    local_git_visibility: Option<PrivacyVisibility>,
    cache_path: Option<&Path>,
    extra_private_repos: &BTreeSet<String>,
    local_home_prefix: Option<&str>,
) -> Option<PublicPrivacyConfig> {
    if config.visibility == PrivacyVisibility::Off {
        return None;
    }

    let forge_visibility = match forge.get_repository_visibility(repo) {
        Ok(vis) => {
            if let Some(path) = cache_path {
                let _ = write_cached_visibility_to_path(path, repo, vis);
            }
            Some(vis)
        }
        Err(_) => None,
    };

    resolve_effective_public_privacy(&PrivacyResolutionInput {
        config,
        repo: Some(repo),
        local_git_visibility,
        cached_visibility: None,
        forge_visibility,
        extra_private_repos,
        local_home_prefix,
    })
}

/// Resolves the effective [`PublicPrivacyConfig`] for one repository entry in
/// `git-marshal merge plan`, honoring explicit forge visibility recorded in
/// `RepoFacts` (`is_private` / `visibility`), optional local checkout git config,
/// user `privacy:` config, and local visibility cache, failing closed when
/// visibility is unknown.
#[must_use]
pub fn resolve_merge_repo_public_privacy(
    config: &PrivacyConfig,
    repo_slug: &str,
    repo_facts_visibility: Option<RepoVisibility>,
    checkout: Option<&Path>,
    extra_private_repos: &BTreeSet<String>,
    local_home_prefix: Option<&str>,
) -> Option<PublicPrivacyConfig> {
    let parsed_repo = RepoId::parse(repo_slug).ok();
    let local_git_visibility = checkout
        .and_then(|dir| LocalRepo::discover(dir).ok())
        .and_then(|local| local.local_visibility_override())
        .and_then(|raw| parse_visibility_setting(&raw));
    let cached_visibility = if repo_facts_visibility.is_none() {
        parsed_repo.as_ref().and_then(read_cached_visibility)
    } else {
        None
    };

    resolve_effective_public_privacy(&PrivacyResolutionInput {
        config,
        repo: parsed_repo.as_ref(),
        local_git_visibility,
        cached_visibility,
        forge_visibility: repo_facts_visibility,
        extra_private_repos,
        local_home_prefix,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config(
        visibility: PrivacyVisibility,
        private_repos: &[&str],
        staged_public: &[&str],
    ) -> PrivacyConfig {
        PrivacyConfig {
            visibility,
            check_home_paths: true,
            allowed_home_names: PrivacyConfig::default().allowed_home_names,
            private_repositories: private_repos.iter().map(|s| (*s).to_owned()).collect(),
            staged_public_repositories: staged_public.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    #[test]
    fn fails_closed_on_unknown_visibility_and_enforces_private_repo_denylist()
    -> Result<(), Box<dyn std::error::Error>> {
        let public_repo = RepoId::parse("acme/public-cli")?;
        let cfg = sample_config(PrivacyVisibility::Auto, &["acme-private-ops"], &[]);
        let extra = BTreeSet::from(["acme/secret-infra".to_owned()]);

        let resolved = resolve_effective_public_privacy(&PrivacyResolutionInput {
            config: &cfg,
            repo: Some(&public_repo),
            local_git_visibility: None,
            cached_visibility: None,
            forge_visibility: None,
            extra_private_repos: &extra,
            local_home_prefix: Some("/var/home/alice"),
        })
        .ok_or("expected fail-closed PublicPrivacyConfig")?;

        assert!(resolved.check_home_paths);
        assert!(resolved.private_repositories.contains("acme-private-ops"));
        assert!(resolved.private_repositories.contains("acme/secret-infra"));
        assert!(resolved.forbidden_home_prefixes.contains("/var/home/alice"));
        Ok(())
    }

    #[test]
    fn exempts_confirmed_private_repo_via_denylist_cache_git_config_or_forge()
    -> Result<(), Box<dyn std::error::Error>> {
        let private_repo = RepoId::parse("acme/acme-private-ops")?;
        let cfg = sample_config(PrivacyVisibility::Auto, &["acme-private-ops"], &[]);
        let empty = BTreeSet::new();

        // 1. Offline match against `private-repositories` confirms private.
        assert_eq!(
            resolve_effective_public_privacy(&PrivacyResolutionInput {
                config: &cfg,
                repo: Some(&private_repo),
                local_git_visibility: None,
                cached_visibility: None,
                forge_visibility: None,
                extra_private_repos: &empty,
                local_home_prefix: None,
            }),
            None
        );

        // 2. Offline cached visibility confirms private even if not in denylist.
        let other_private = RepoId::parse("acme/other-private")?;
        assert_eq!(
            resolve_effective_public_privacy(&PrivacyResolutionInput {
                config: &cfg,
                repo: Some(&other_private),
                local_git_visibility: None,
                cached_visibility: Some(RepoVisibility::Private),
                forge_visibility: None,
                extra_private_repos: &empty,
                local_home_prefix: None,
            }),
            None
        );

        // 3. Offline local git config confirms private.
        assert_eq!(
            resolve_effective_public_privacy(&PrivacyResolutionInput {
                config: &cfg,
                repo: Some(&other_private),
                local_git_visibility: Some(PrivacyVisibility::Private),
                cached_visibility: None,
                forge_visibility: None,
                extra_private_repos: &empty,
                local_home_prefix: None,
            }),
            None
        );

        // 4. Authoritative forge `Private` confirms private.
        assert_eq!(
            resolve_effective_public_privacy(&PrivacyResolutionInput {
                config: &cfg,
                repo: Some(&other_private),
                local_git_visibility: None,
                cached_visibility: Some(RepoVisibility::Public),
                forge_visibility: Some(RepoVisibility::Private),
                extra_private_repos: &empty,
                local_home_prefix: None,
            }),
            None
        );
        Ok(())
    }

    #[test]
    fn staged_public_and_forge_public_override_private_exemptions()
    -> Result<(), Box<dyn std::error::Error>> {
        let staged_repo = RepoId::parse("acme/future-oss")?;
        let cfg = sample_config(
            PrivacyVisibility::Auto,
            &["acme/future-oss", "acme-private-ops"],
            &["acme/future-oss"],
        );
        let empty = BTreeSet::new();

        // Staged-public repo stays public-clean even when forge reports Private,
        // excludes itself from its own private-repo denylist, and still blocks
        // all other private repositories.
        let staged_policy = resolve_effective_public_privacy(&PrivacyResolutionInput {
            config: &cfg,
            repo: Some(&staged_repo),
            local_git_visibility: Some(PrivacyVisibility::Private),
            cached_visibility: Some(RepoVisibility::Private),
            forge_visibility: Some(RepoVisibility::Private),
            extra_private_repos: &empty,
            local_home_prefix: None,
        })
        .ok_or("expected public privacy policy on staged-public repo")?;
        assert!(
            !staged_policy
                .private_repositories
                .contains("acme/future-oss")
        );
        assert!(
            staged_policy
                .private_repositories
                .contains("acme-private-ops")
        );

        // When `check_home_paths` is disabled, `local_home_prefix` is not injected.
        let mut no_home_cfg = sample_config(PrivacyVisibility::Public, &[], &[]);
        no_home_cfg.check_home_paths = false;
        let no_home_policy = resolve_effective_public_privacy(&PrivacyResolutionInput {
            config: &no_home_cfg,
            repo: Some(&staged_repo),
            local_git_visibility: None,
            cached_visibility: None,
            forge_visibility: None,
            extra_private_repos: &empty,
            local_home_prefix: Some("/var/home/alice"),
        })
        .ok_or("expected policy when visibility is public")?;
        assert!(no_home_policy.forbidden_home_prefixes.is_empty());

        // Live forge `Public` overrides a local `privacy.visibility = private` claim.
        let public_repo = RepoId::parse("acme/public-cli")?;
        let private_claim = sample_config(PrivacyVisibility::Private, &["acme-private-ops"], &[]);
        assert!(
            resolve_effective_public_privacy(&PrivacyResolutionInput {
                config: &private_claim,
                repo: Some(&public_repo),
                local_git_visibility: Some(PrivacyVisibility::Private),
                cached_visibility: Some(RepoVisibility::Private),
                forge_visibility: Some(RepoVisibility::Public),
                extra_private_repos: &empty,
                local_home_prefix: None,
            })
            .is_some()
        );
        Ok(())
    }

    #[test]
    fn parses_env_lists_visibility_settings_and_home_prefixes()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            parse_private_repos_env("acme-private-ops, acme/secret-infra;\n  other-private  "),
            BTreeSet::from([
                "acme-private-ops".to_owned(),
                "acme/secret-infra".to_owned(),
                "other-private".to_owned(),
            ])
        );
        assert_eq!(
            parse_visibility_setting("staged-public"),
            Some(PrivacyVisibility::Public)
        );
        assert_eq!(
            parse_visibility_setting("PRIVATE"),
            Some(PrivacyVisibility::Private)
        );
        assert_eq!(
            extract_local_home_prefix("/var/home/alice/"),
            Some("/var/home/alice".to_owned())
        );
        assert_eq!(extract_local_home_prefix("/Users/alice"), None);
        assert_eq!(extract_local_home_prefix("/home/bob"), None);
        assert_eq!(extract_local_home_prefix("/tmp/test-home"), None);
        assert_eq!(
            extract_local_home_prefix("/private/var/folders/xx/yy/T/home"),
            None
        );

        // Cache round-trip in isolated tempdir.
        let dir = tempfile::tempdir()?;
        let cache_file = dir.path().join("repo-visibility.json");
        let repo = RepoId::parse("Acme/Private-Ops")?;
        write_cached_visibility_to_path(&cache_file, &repo, RepoVisibility::Private)?;
        assert_eq!(
            read_cached_visibility_from_path(&cache_file, &RepoId::parse("acme/private-ops")?),
            Some(RepoVisibility::Private)
        );
        Ok(())
    }
}
