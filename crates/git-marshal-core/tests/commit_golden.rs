#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use git_marshal_core::commit::{
    CommitLintPolicy, CommitViolation, PrivacyLeakKind, PublicPrivacyConfig, ViolationSeverity,
    lint_commit_message,
};

fn fixture_dir(sub: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("commit")
        .join(sub)
}

fn read_fixtures(sub: &str) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    let dir = fixture_dir(sub);
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("txt"))
        .collect();
    entries.sort();

    if entries.is_empty() {
        return Err(format!("no .txt fixtures found in {}", dir.display()).into());
    }

    entries
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_owned();
            let text = std::fs::read_to_string(&path)?;
            Ok((name, text))
        })
        .collect()
}

#[test]
fn golden_ok_fixtures_pass_skill_policy_with_reminders() -> Result<(), Box<dyn std::error::Error>> {
    let policy = CommitLintPolicy::skill().with_reminders(true);
    for (name, content) in read_fixtures("ok")? {
        let violations = lint_commit_message(&content, &policy);
        assert_eq!(
            violations,
            Vec::new(),
            "expected ok fixture `{name}` to pass cleanly"
        );
    }
    Ok(())
}

#[test]
fn golden_bad_fixtures_block_with_uniform_message_format() -> Result<(), Box<dyn std::error::Error>>
{
    let policy = CommitLintPolicy::skill();
    for (name, content) in read_fixtures("bad")? {
        let violations = lint_commit_message(&content, &policy);
        let blocking: Vec<&CommitViolation> = violations
            .iter()
            .filter(|v| v.severity(&policy) == ViolationSeverity::Block)
            .collect();
        assert!(
            !blocking.is_empty(),
            "expected bad fixture `{name}` to produce at least one blocking violation"
        );
        for violation in &violations {
            let formatted = violation.format_skill_message();
            assert!(
                formatted.starts_with("commit-msg (`git-hygiene-and-workflows`): "),
                "unexpected format for `{name}`: {formatted}"
            );
            assert!(
                formatted.contains("; "),
                "expected `<finding>; <why>. <Do instead>.` in `{name}`: {formatted}"
            );
        }
    }
    Ok(())
}

#[test]
fn golden_remind_fixture_emits_only_reminders() -> Result<(), Box<dyn std::error::Error>> {
    let policy = CommitLintPolicy::skill().with_reminders(true);
    let fixtures = read_fixtures("remind")?;
    for (name, content) in fixtures {
        let violations = lint_commit_message(&content, &policy);
        assert!(
            violations
                .iter()
                .all(|v| v.severity(&policy) == ViolationSeverity::Remind),
            "expected remind fixture `{name}` to have no blocking violations: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::LowercaseSubject),
            "expected LowercaseSubject in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::BareCodeToken {
                token: "crates/git-marshal/src/cli.rs".to_owned(),
            }),
            "expected bare path token in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::BareCodeToken {
                token: "--range".to_owned(),
            }),
            "expected bare flag token in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::BareCodeToken {
                token: "detect_hard_wrapped_lines".to_owned(),
            }),
            "expected bare snake_case token in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::BareCodeToken {
                token: "commitMsg".to_owned(),
            }),
            "expected bare camelCase token in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::NarrationFiller {
                phrase: "this commit".to_owned(),
            }),
            "expected narration filler in `{name}`: {violations:?}"
        );
        assert!(
            violations.contains(&CommitViolation::NarrationFiller {
                phrase: "as requested".to_owned(),
            }),
            "expected narration filler in `{name}`: {violations:?}"
        );
    }
    Ok(())
}

#[test]
fn golden_conventional_bad_fixture_blocks_when_enabled() -> Result<(), Box<dyn std::error::Error>> {
    let relaxed = CommitLintPolicy::skill();
    let strict_conv = CommitLintPolicy::skill().with_conventional_commits(true);
    for (name, content) in read_fixtures("conventional_bad")? {
        assert_eq!(
            lint_commit_message(&content, &relaxed),
            Vec::new(),
            "expected `{name}` to pass when conventional commits are off"
        );
        let violations = lint_commit_message(&content, &strict_conv);
        assert_eq!(
            violations,
            vec![CommitViolation::InvalidConventionalSubject],
            "expected `{name}` to block when conventional commits are on"
        );
        assert_eq!(
            violations[0].severity(&strict_conv),
            ViolationSeverity::Block
        );
    }
    Ok(())
}

#[test]
fn fixup_prefix_is_remind_at_commit_and_block_at_pre_push() -> Result<(), Box<dyn std::error::Error>>
{
    let content = std::fs::read_to_string(fixture_dir("bad").join("fixup-prefix.txt"))?;
    let at_commit = CommitLintPolicy::skill().with_fixup_severity(ViolationSeverity::Remind);
    let at_push = CommitLintPolicy::skill().with_fixup_severity(ViolationSeverity::Block);

    let commit_violations = lint_commit_message(&content, &at_commit);
    assert_eq!(commit_violations.len(), 1);
    assert_eq!(
        commit_violations[0].severity(&at_commit),
        ViolationSeverity::Remind
    );

    let push_violations = lint_commit_message(&content, &at_push);
    assert_eq!(push_violations.len(), 1);
    assert_eq!(
        push_violations[0].severity(&at_push),
        ViolationSeverity::Block
    );
    Ok(())
}

#[test]
fn golden_public_privacy_home_fixtures_report_exact_leaks_and_pass_in_private_mode()
-> Result<(), Box<dyn std::error::Error>> {
    let public_policy = CommitLintPolicy::skill();
    let private_policy = CommitLintPolicy::skill().without_public_privacy();

    type ExpectedLeak = (PrivacyLeakKind, &'static str, usize);
    let cases: &[(&str, &[ExpectedLeak])] = &[
        (
            "public-privacy-macos-home.txt",
            &[(PrivacyLeakKind::LocalHomePath, "/Users/alice", 3)],
        ),
        (
            "public-privacy-linux-home.txt",
            &[
                (PrivacyLeakKind::LocalHomePath, "/home/bob", 1),
                (PrivacyLeakKind::LocalHomePath, "/home/bob", 3),
            ],
        ),
        (
            "public-privacy-fenced-and-trailer.txt",
            &[
                (PrivacyLeakKind::LocalHomePath, "/Users/alice", 6),
                (PrivacyLeakKind::LocalHomePath, "/home/bob", 10),
            ],
        ),
        (
            "public-privacy-windows-home.txt",
            &[(PrivacyLeakKind::LocalHomePath, "C:\\Users\\alice", 3)],
        ),
    ];

    for (name, expected_leaks) in cases {
        let content = std::fs::read_to_string(fixture_dir("bad").join(name))?;
        let violations = lint_commit_message(&content, &public_policy);
        let expected: Vec<CommitViolation> = expected_leaks
            .iter()
            .map(|(kind, matched, line)| CommitViolation::PublicPrivacyLeak {
                kind: *kind,
                matched: (*matched).to_owned(),
                line: *line,
            })
            .collect();
        assert_eq!(
            violations, expected,
            "unexpected violations for bad fixture `{name}`"
        );
        assert!(
            violations
                .iter()
                .all(|v| v.severity(&public_policy) == ViolationSeverity::Block)
        );

        assert_eq!(
            lint_commit_message(&content, &private_policy),
            Vec::new(),
            "expected confirmed private-repo mode to exempt `{name}`"
        );
    }
    Ok(())
}

#[test]
fn golden_private_repo_fixtures_block_in_public_mode_and_pass_in_private_mode()
-> Result<(), Box<dyn std::error::Error>> {
    let privacy = PublicPrivacyConfig::default()
        .with_private_repositories(["acme-private-ops", "acme/secret-infra"]);
    let public_policy = CommitLintPolicy::skill().with_public_privacy(Some(privacy));
    let private_policy = CommitLintPolicy::skill().without_public_privacy();

    for (name, content) in read_fixtures("privacy_bad")? {
        let violations = lint_commit_message(&content, &public_policy);
        assert_eq!(
            violations,
            vec![
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme-private-ops".to_owned(),
                    line: 1,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme/secret-infra".to_owned(),
                    line: 4,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme/secret-infra".to_owned(),
                    line: 5,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme-private-ops".to_owned(),
                    line: 7,
                },
            ],
            "unexpected private-repo violations for `{name}`"
        );
        for violation in &violations {
            assert_eq!(violation.severity(&public_policy), ViolationSeverity::Block);
            let formatted = violation.format_skill_message();
            assert!(formatted.starts_with("commit-msg (`git-hygiene-and-workflows`): "));
            assert!(formatted.contains("; "));
        }

        assert_eq!(
            lint_commit_message(&content, &private_policy),
            Vec::new(),
            "expected confirmed private-repo mode to allow `{name}`"
        );
    }

    for (name, content) in read_fixtures("privacy_ok")? {
        assert_eq!(
            lint_commit_message(&content, &public_policy),
            Vec::new(),
            "expected word-boundary ok fixture `{name}` to pass cleanly"
        );
    }
    Ok(())
}
