//! Pure `git push` refspec target resolution.

use std::collections::BTreeSet;

/// Parsed `git config push.default` strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PushDefault {
    Nothing,
    Current,
    Upstream,
    #[default]
    Simple,
    Matching,
}

impl PushDefault {
    /// Parses a `push.default` git config string, defaulting to
    /// [`PushDefault::Simple`].
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "nothing" => Self::Nothing,
            "current" => Self::Current,
            "upstream" | "tracking" => Self::Upstream,
            "matching" => Self::Matching,
            _ => Self::Simple,
        }
    }
}

/// Resolved destination branch target of a `git push` invocation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PushTarget {
    /// Push targeting a specific remote branch name (without `refs/heads/`).
    Branch(String),
    /// Push targeting all branches (`--all`, `--mirror`, or
    /// `push.default=matching`).
    AllBranches,
}

/// Result of resolving a `git push` argument list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPush {
    /// Explicit remote name or URL, if supplied on the command line.
    pub remote: Option<String>,
    /// Whether `--dry-run` / `-n` was passed (always allowed).
    pub dry_run: bool,
    /// Resolved remote branch targets (tag refspecs excluded).
    pub targets: Vec<PushTarget>,
}

/// Resolves the remote branch targets of `git push <args...>` purely from the
/// command-line arguments, current branch, upstream branch, and `push.default`.
///
/// Handles `src:dst`, `+src:dst`, `HEAD:dst`, `:dst`, `refs/heads/dst`, bare
/// names, `push.default`, `--all`, `--mirror`, and `--delete`, always allows
/// `--dry-run`, and ignores tag refspecs.
#[must_use]
pub fn resolve_push_targets(
    args: &[String],
    current_branch: Option<&str>,
    upstream_branch: Option<&str>,
    push_default: PushDefault,
) -> ResolvedPush {
    resolve_push_targets_with_tags(
        args,
        current_branch,
        upstream_branch,
        push_default,
        &BTreeSet::new(),
    )
}

/// Same as [`resolve_push_targets`], additionally ignoring bare refspecs whose
/// names appear in `known_tags`.
#[must_use]
pub fn resolve_push_targets_with_tags(
    args: &[String],
    current_branch: Option<&str>,
    upstream_branch: Option<&str>,
    push_default: PushDefault,
    known_tags: &BTreeSet<String>,
) -> ResolvedPush {
    let mut dry_run = false;
    let mut push_all = false;
    let mut push_tags = false;
    let mut is_delete = false;
    let mut repo_flag: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut after_double_dash = false;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if after_double_dash {
            positionals.push(arg.to_owned());
            idx += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if arg == "--dry-run" || arg == "-n" {
            dry_run = true;
            idx += 1;
        } else if arg == "--all" || arg == "--branches" || arg == "--mirror" {
            push_all = true;
            idx += 1;
        } else if arg == "--tags" {
            push_tags = true;
            idx += 1;
        } else if arg == "--delete" || arg == "-d" {
            is_delete = true;
            idx += 1;
        } else if let Some(val) = arg.strip_prefix("--repo=") {
            repo_flag = Some(val.to_owned());
            idx += 1;
        } else if arg == "--repo" {
            if let Some(val) = args.get(idx + 1) {
                repo_flag = Some(val.clone());
            }
            idx += 2;
        } else if matches!(arg, "-o" | "--push-option" | "--receive-pack" | "--exec") {
            idx += 2;
        } else if arg.starts_with('-') {
            idx += 1;
        } else {
            positionals.push(arg.to_owned());
            idx += 1;
        }
    }

    let (remote, refspecs) = if repo_flag.is_some() {
        (repo_flag, positionals.as_slice())
    } else if let Some((first, rest)) = positionals.split_first() {
        (Some(first.clone()), rest)
    } else {
        (None, &[][..])
    };

    if dry_run {
        return ResolvedPush {
            remote,
            dry_run: true,
            targets: Vec::new(),
        };
    }

    let mut targets = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_unique = |target: PushTarget| {
        if seen.insert(target.clone()) {
            targets.push(target);
        }
    };

    if push_all {
        push_unique(PushTarget::AllBranches);
    }

    for raw_spec in refspecs {
        let spec = raw_spec.strip_prefix('+').unwrap_or(raw_spec.as_str());
        if spec.is_empty() {
            continue;
        }
        if is_delete {
            if let Some(branch) = resolve_bare_branch(spec, current_branch, known_tags) {
                push_unique(PushTarget::Branch(branch));
            }
            continue;
        }
        if let Some((src, dst)) = spec.split_once(':') {
            if is_tag_ref(src) || is_tag_ref(dst) || dst.is_empty() {
                continue;
            }
            if let Some(branch) = resolve_destination_branch(dst, current_branch) {
                push_unique(PushTarget::Branch(branch));
            }
        } else if let Some(branch) = resolve_bare_branch(spec, current_branch, known_tags) {
            push_unique(PushTarget::Branch(branch));
        }
    }

    if refspecs.is_empty() && !push_all && !push_tags {
        match push_default {
            PushDefault::Nothing => {}
            PushDefault::Current => {
                if let Some(branch) = current_branch {
                    push_unique(PushTarget::Branch(branch.to_owned()));
                }
            }
            PushDefault::Upstream | PushDefault::Simple => {
                if let Some(branch) = upstream_branch.or(current_branch) {
                    push_unique(PushTarget::Branch(branch.to_owned()));
                }
            }
            PushDefault::Matching => {
                push_unique(PushTarget::AllBranches);
            }
        }
    }

    ResolvedPush {
        remote,
        dry_run: false,
        targets,
    }
}

fn resolve_destination_branch(dst: &str, current_branch: Option<&str>) -> Option<String> {
    if dst == "HEAD" {
        return current_branch.map(str::to_owned);
    }
    if dst.starts_with("refs/") {
        return dst.strip_prefix("refs/heads/").map(str::to_owned);
    }
    Some(dst.to_owned())
}

fn resolve_bare_branch(
    spec: &str,
    current_branch: Option<&str>,
    known_tags: &BTreeSet<String>,
) -> Option<String> {
    if is_tag_ref(spec) || known_tags.contains(spec) || looks_like_semver_tag(spec) {
        return None;
    }
    resolve_destination_branch(spec, current_branch)
}

fn is_tag_ref(refname: &str) -> bool {
    refname.starts_with("refs/tags/") || refname.starts_with("tags/")
}

fn looks_like_semver_tag(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('v') else {
        return false;
    };
    let Some((major, tail)) = rest.split_once('.') else {
        return false;
    };
    !major.is_empty()
        && major.bytes().all(|b| b.is_ascii_digit())
        && tail.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn resolves_explicit_refspecs_prefixes_deletes_and_dry_run() {
        assert_eq!(
            resolve_push_targets(
                &s(&["origin", "HEAD:master"]),
                Some("feat"),
                None,
                PushDefault::Simple
            ),
            ResolvedPush {
                remote: Some("origin".to_owned()),
                dry_run: false,
                targets: vec![PushTarget::Branch("master".to_owned())],
            }
        );

        assert_eq!(
            resolve_push_targets(
                &s(&["origin", "+HEAD:refs/heads/master"]),
                Some("feat"),
                None,
                PushDefault::Simple,
            ),
            ResolvedPush {
                remote: Some("origin".to_owned()),
                dry_run: false,
                targets: vec![PushTarget::Branch("master".to_owned())],
            }
        );

        assert_eq!(
            resolve_push_targets(
                &s(&["origin", ":master"]),
                Some("feat"),
                None,
                PushDefault::Simple
            ),
            ResolvedPush {
                remote: Some("origin".to_owned()),
                dry_run: false,
                targets: vec![PushTarget::Branch("master".to_owned())],
            }
        );

        assert_eq!(
            resolve_push_targets(
                &s(&["--dry-run", "origin", "master"]),
                Some("master"),
                None,
                PushDefault::Simple,
            ),
            ResolvedPush {
                remote: Some("origin".to_owned()),
                dry_run: true,
                targets: Vec::new(),
            }
        );

        assert_eq!(
            resolve_push_targets(
                &s(&["origin", "v1.2"]),
                Some("master"),
                None,
                PushDefault::Simple,
            ),
            ResolvedPush {
                remote: Some("origin".to_owned()),
                dry_run: false,
                targets: Vec::new(),
            }
        );

        assert_eq!(
            resolve_push_targets(&s(&["--all"]), Some("feat"), None, PushDefault::Simple).targets,
            vec![PushTarget::AllBranches]
        );
        assert_eq!(
            resolve_push_targets(&s(&["--mirror"]), Some("feat"), None, PushDefault::Simple)
                .targets,
            vec![PushTarget::AllBranches]
        );
        assert_eq!(
            resolve_push_targets(
                &s(&["origin", "--delete", "master"]),
                Some("feat"),
                None,
                PushDefault::Simple
            )
            .targets,
            vec![PushTarget::Branch("master".to_owned())]
        );
    }

    #[test]
    fn resolves_push_default_and_detached_head() {
        assert_eq!(
            resolve_push_targets(&s(&[]), Some("feat-x"), Some("master"), PushDefault::Simple)
                .targets,
            vec![PushTarget::Branch("master".to_owned())]
        );
        assert_eq!(
            resolve_push_targets(
                &s(&[]),
                Some("feat-x"),
                Some("master"),
                PushDefault::Current
            )
            .targets,
            vec![PushTarget::Branch("feat-x".to_owned())]
        );
        assert_eq!(
            resolve_push_targets(&s(&[]), Some("feat-x"), None, PushDefault::Matching).targets,
            vec![PushTarget::AllBranches]
        );
        assert_eq!(
            resolve_push_targets(&s(&[]), None, None, PushDefault::Simple).targets,
            Vec::new()
        );
    }
}
