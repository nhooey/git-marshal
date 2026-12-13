#![forbid(unsafe_code)]

use std::path::Path;

use git_marshal_core::shell_words::{
    ParsedCommand, ParsedHeredoc, Redirection, parse_shell_commands,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct ParityCase {
    id: String,
    command: String,
    cwd: String,
    home: Option<String>,
    expect_commands: Vec<ExpectedCommand>,
    expect_heredocs: Option<Vec<ExpectedHeredoc>>,
}

#[derive(Debug, Deserialize)]
struct ExpectedCommand {
    words: Vec<String>,
    wrappers: Option<Vec<String>>,
    env: Option<Vec<(String, String)>>,
    redirections: Option<Vec<ExpectedRedirection>>,
    cwd: Option<String>,
    depth: Option<usize>,
    operator_before: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExpectedRedirection {
    op: String,
    target: String,
}

#[derive(Debug, Deserialize)]
struct ExpectedHeredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
    body: String,
}

fn assert_command_matches(
    case_id: &str,
    index: usize,
    actual: &ParsedCommand,
    expected: &ExpectedCommand,
) {
    assert_eq!(
        actual.words, expected.words,
        "case `{case_id}` cmd[{index}] words mismatch"
    );
    if let Some(ref wrappers) = expected.wrappers {
        assert_eq!(
            &actual.wrappers, wrappers,
            "case `{case_id}` cmd[{index}] wrappers mismatch"
        );
    }
    if let Some(ref env) = expected.env {
        assert_eq!(
            &actual.env, env,
            "case `{case_id}` cmd[{index}] env mismatch"
        );
    }
    if let Some(ref redirs) = expected.redirections {
        let expected_redirs: Vec<Redirection> = redirs
            .iter()
            .map(|r| Redirection {
                op: r.op.clone(),
                target: r.target.clone(),
            })
            .collect();
        assert_eq!(
            actual.redirections, expected_redirs,
            "case `{case_id}` cmd[{index}] redirections mismatch"
        );
    }
    if let Some(ref cwd) = expected.cwd {
        assert_eq!(
            &actual.cwd, cwd,
            "case `{case_id}` cmd[{index}] cwd mismatch"
        );
    }
    if let Some(depth) = expected.depth {
        assert_eq!(
            actual.depth, depth,
            "case `{case_id}` cmd[{index}] depth mismatch"
        );
    }
    if let Some(ref op) = expected.operator_before {
        assert_eq!(
            &actual.operator_before, op,
            "case `{case_id}` cmd[{index}] operator_before mismatch"
        );
    }
}

#[test]
fn shell_words_matches_all_shared_library_parity_cases() -> Result<(), Box<dyn std::error::Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("shell_words")
        .join("cases.jsonl");
    let content = std::fs::read_to_string(&path)?;

    let mut count = 0usize;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let case: ParityCase = serde_json::from_str(trimmed)?;
        let actual = parse_shell_commands(&case.command, &case.cwd, case.home.as_deref());

        assert_eq!(
            actual.commands.len(),
            case.expect_commands.len(),
            "case `{}` command count mismatch:\nactual: {:?}\nexpected: {:?}",
            case.id,
            actual.commands,
            case.expect_commands
        );

        for (idx, (act, exp)) in actual
            .commands
            .iter()
            .zip(case.expect_commands.iter())
            .enumerate()
        {
            assert_command_matches(&case.id, idx, act, exp);
        }

        if let Some(expected_heredocs) = case.expect_heredocs {
            let expected: Vec<ParsedHeredoc> = expected_heredocs
                .into_iter()
                .map(|h| ParsedHeredoc {
                    delimiter: h.delimiter,
                    strip_tabs: h.strip_tabs,
                    quoted: h.quoted,
                    body: h.body,
                })
                .collect();
            assert_eq!(
                actual.heredocs, expected,
                "case `{}` heredocs mismatch",
                case.id
            );
        }

        count += 1;
    }

    assert_eq!(count, 26, "expected 26 parity cases in cases.jsonl");
    Ok(())
}
