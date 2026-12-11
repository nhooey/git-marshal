//! Optional `resource-gate run --` wrapping for repository test commands.
//!
//! Pure planning logic decides whether a shell test command should be wrapped
//! with `resource-gate run -- sh -c <command>` or passed through directly to
//! `sh -c <command>`. Filesystem `PATH` probing and environment reads live in
//! thin edge helpers at the bottom of the module.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable that disables automatic `resource-gate` wrapping.
pub const RESOURCE_GATE_DISABLE_ENV: &str = "RESOURCE_GATE_DISABLE";

/// Executable name probed on `PATH`.
pub const RESOURCE_GATE_BIN: &str = "resource-gate";

/// Planned process invocation for executing a shell test command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCommandInvocation {
    /// Executable to spawn (`resource-gate` path when wrapped, otherwise `sh`).
    pub program: PathBuf,
    /// Arguments passed to `program`.
    pub args: Vec<String>,
    /// Whether the invocation wraps the command with `resource-gate run --`.
    pub wrapped: bool,
}

/// Returns whether a `RESOURCE_GATE_DISABLE` environment value disables wrapping.
#[must_use]
pub fn is_disabled_value(value: Option<&str>) -> bool {
    value.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Returns whether a shell command string already invokes `resource-gate` as its
/// leading executable (ignoring leading `exec`, `env`, and `NAME=VALUE`
/// assignments).
#[must_use]
pub fn is_already_wrapped(command: &str) -> bool {
    leading_executable(command)
        .and_then(|token| Path::new(strip_outer_quotes(token)).file_name())
        .is_some_and(|name| name == OsStr::new(RESOURCE_GATE_BIN))
}

/// Plans how to execute `command` given an optional resolved `resource-gate`
/// binary path and disable flag.
#[must_use]
pub fn plan_test_command(
    command: &str,
    resource_gate_bin: Option<&Path>,
    disabled: bool,
) -> TestCommandInvocation {
    match resource_gate_bin {
        Some(gate_bin) if !disabled && !is_already_wrapped(command) => TestCommandInvocation {
            program: gate_bin.to_path_buf(),
            args: vec![
                "run".to_owned(),
                "--".to_owned(),
                "sh".to_owned(),
                "-c".to_owned(),
                command.to_owned(),
            ],
            wrapped: true,
        },
        Some(_) | None => TestCommandInvocation {
            program: PathBuf::from("sh"),
            args: vec!["-c".to_owned(), command.to_owned()],
            wrapped: false,
        },
    }
}

/// Searches `path_var` for the first executable file named `binary`.
#[must_use]
pub fn find_in_path(binary: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let path_var = path_var?;
    std::env::split_paths(path_var)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable_file(candidate))
}

/// Builds a `std::process::Command` to run a repository test command in
/// `worktree_dir`, wrapping with `resource-gate run --` when `resource-gate` is
/// found on `PATH`, wrapping is not disabled, and the command is not already
/// wrapped.
#[must_use]
pub fn build_test_command(
    command: &str,
    worktree_dir: &Path,
    caller_path: Option<&str>,
) -> Command {
    let disabled = is_disabled_value(std::env::var(RESOURCE_GATE_DISABLE_ENV).ok().as_deref());
    build_test_command_with_disable(command, worktree_dir, caller_path, disabled)
}

/// Builds a `std::process::Command` with an explicit `disabled` flag (avoiding
/// ambient `RESOURCE_GATE_DISABLE` reads).
#[must_use]
pub fn build_test_command_with_disable(
    command: &str,
    worktree_dir: &Path,
    caller_path: Option<&str>,
    disabled: bool,
) -> Command {
    let effective_path = caller_path
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    let gate_bin = find_in_path(RESOURCE_GATE_BIN, effective_path.as_deref());
    let invocation = plan_test_command(command, gate_bin.as_deref(), disabled);

    let mut cmd = Command::new(&invocation.program);
    cmd.current_dir(worktree_dir).args(&invocation.args);
    if let Some(path) = caller_path {
        cmd.env("PATH", path);
    }
    cmd
}

fn leading_executable(command: &str) -> Option<&str> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    skip_shell_prefixes(&tokens, false)
}

fn skip_shell_prefixes<'a>(tokens: &[&'a str], in_env: bool) -> Option<&'a str> {
    let (&first, rest) = tokens.split_first()?;
    if is_env_assignment(first) {
        return skip_shell_prefixes(rest, in_env);
    }
    if in_env {
        if first == "--" {
            return skip_shell_prefixes(rest, false);
        }
        if first == "-u" || first == "--unset" {
            let remaining = rest.get(1..).unwrap_or_default();
            return skip_shell_prefixes(remaining, true);
        }
        if first.starts_with('-') {
            return skip_shell_prefixes(rest, true);
        }
    }
    match strip_outer_quotes(first) {
        "exec" => skip_shell_prefixes(rest, false),
        "env" => skip_shell_prefixes(rest, true),
        _ => Some(first),
    }
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _value)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn strip_outer_quotes(token: &str) -> &str {
    token
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .or_else(|| {
            token
                .strip_prefix('\'')
                .and_then(|inner| inner.strip_suffix('\''))
        })
        .unwrap_or(token)
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_command_when_resource_gate_present() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let invocation = plan_test_command("cargo test --workspace", Some(gate), false);

        assert!(invocation.wrapped);
        assert_eq!(invocation.program, gate);
        assert_eq!(
            invocation.args,
            vec!["run", "--", "sh", "-c", "cargo test --workspace"]
        );
    }

    #[test]
    fn passes_through_when_resource_gate_absent() {
        let invocation = plan_test_command("cargo test --workspace", None, false);

        assert!(!invocation.wrapped);
        assert_eq!(invocation.program, PathBuf::from("sh"));
        assert_eq!(invocation.args, vec!["-c", "cargo test --workspace"]);
    }

    #[test]
    fn passes_through_when_disabled() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let invocation = plan_test_command("cargo test --workspace", Some(gate), true);

        assert!(!invocation.wrapped);
        assert_eq!(invocation.program, PathBuf::from("sh"));
        assert_eq!(invocation.args, vec!["-c", "cargo test --workspace"]);
    }

    #[test]
    fn does_not_double_wrap_existing_resource_gate_commands() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let cases = [
            "resource-gate run -- cargo test",
            "  resource-gate run -- cargo test",
            "/nix/store/abc123-resource-gate/bin/resource-gate run -- cargo test",
            "RUST_LOG=debug FOO=1 resource-gate run -- cargo test",
            "exec resource-gate run -- cargo test",
            "env FOO=bar resource-gate run -- cargo test",
            "env -u BAR -- resource-gate run -- cargo test",
            "\"resource-gate\" run -- cargo test",
            "'/usr/local/bin/resource-gate' run -- cargo test",
        ];

        for command in cases {
            assert!(
                is_already_wrapped(command),
                "expected `{command}` to be detected as already wrapped"
            );
            let invocation = plan_test_command(command, Some(gate), false);
            assert!(
                !invocation.wrapped,
                "expected `{command}` not to be double-wrapped"
            );
            assert_eq!(invocation.program, PathBuf::from("sh"));
            assert_eq!(invocation.args, vec!["-c", command]);
        }
    }

    #[test]
    fn wraps_commands_that_only_mention_resource_gate_as_argument_or_prefix() {
        let gate = Path::new("/usr/local/bin/resource-gate");
        let cases = [
            "echo resource-gate",
            "cargo test -- resource-gate",
            "resource-gate-helper run -- cargo test",
            "FOO=resource-gate cargo test",
            "",
        ];

        for command in cases {
            assert!(
                !is_already_wrapped(command),
                "expected `{command}` not to be treated as already wrapped"
            );
            let invocation = plan_test_command(command, Some(gate), false);
            assert!(invocation.wrapped, "expected `{command}` to be wrapped");
            assert_eq!(invocation.program, gate);
        }
    }

    #[test]
    fn parses_disable_env_values() {
        assert!(!is_disabled_value(None));
        assert!(!is_disabled_value(Some("")));
        assert!(!is_disabled_value(Some("0")));
        assert!(!is_disabled_value(Some("false")));
        assert!(!is_disabled_value(Some("no")));
        assert!(is_disabled_value(Some("1")));
        assert!(is_disabled_value(Some(" 1 ")));
        assert!(is_disabled_value(Some("true")));
        assert!(is_disabled_value(Some("TRUE")));
        assert!(is_disabled_value(Some("yes")));
    }
}
