#![forbid(unsafe_code)]

use std::path::Path;

use git_marshal_core::shell_words::{
    DEFAULT_MAX_DEPTH, Heredoc, Redirection, SimpleCommand, parse_commands,
};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct ParityCase {
    id: String,
    command: String,
    cwd: String,
    #[serde(default)]
    home: String,
    #[serde(default = "default_max_depth")]
    max_depth: usize,
    expect_commands: Vec<ExpectedCommand>,
    expect_heredocs: Option<Vec<Heredoc>>,
}

const fn default_max_depth() -> usize {
    DEFAULT_MAX_DEPTH
}

#[derive(Debug, Deserialize)]
struct ExpectedCommand {
    words: Vec<String>,
    wrappers: Option<Vec<String>>,
    env: Option<Vec<(String, String)>>,
    redirections: Option<Vec<Redirection>>,
    cwd: Option<String>,
    depth: Option<usize>,
    operator_before: Option<String>,
}

fn assert_command_matches(
    case_id: &str,
    index: usize,
    actual: &SimpleCommand,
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
        assert_eq!(
            &actual.redirections, redirs,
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
        .join("fixtures")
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
        let actual = parse_commands(&case.command, &case.cwd, &case.home, case.max_depth);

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
            assert_eq!(
                actual.heredocs, expected_heredocs,
                "case `{}` heredocs mismatch",
                case.id
            );
        }

        count += 1;
    }

    assert_eq!(count, 26, "expected 26 parity cases in cases.jsonl");
    Ok(())
}

#[test]
fn arithmetic_expansion_is_not_command_substitution() {
    let parsed = parse_commands("echo $((1 + 2))", "/work", "/home/user", DEFAULT_MAX_DEPTH);
    assert_eq!(parsed.commands.len(), 1);
    assert_eq!(parsed.commands[0].words, vec!["echo", "$((1 + 2))"]);
    assert_eq!(parsed.commands[0].depth, 0);
}

#[test]
fn subst_inherits_cwd_at_point_of_call() {
    let parsed = parse_commands(
        "echo $(pwd); cd /tmp; echo $(pwd)",
        "/work",
        "/home/user",
        DEFAULT_MAX_DEPTH,
    );
    let pwd_cwds: Vec<&str> = parsed
        .commands
        .iter()
        .filter(|c| c.argv0() == "pwd")
        .map(|c| c.cwd.as_str())
        .collect();
    assert_eq!(pwd_cwds, vec!["/work", "/tmp"]);
}
