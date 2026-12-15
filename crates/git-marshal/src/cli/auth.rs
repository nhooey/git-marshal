//! CLI handlers for `auth` and `config` subcommands.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::{Subcommand, ValueEnum};
use git_marshal_core::forge::auth::{
    AuthRequest, AuthRuntime, CommandSpec, EnvDelta, ProcessEffects, Reason, SHIPPED_DEFAULTS_YAML,
    Scope, collect_auth_env, command_from_spec, load_config_xdg,
};

use crate::cli::common::CliAuthOverrides;
use crate::git::LocalRepo;

#[derive(Debug, Subcommand)]
pub(crate) enum AuthCommand {
    /// Resolve a GitHub token and run `<command>` with `GITHUB_TOKEN` in its child environment.
    Exec {
        /// Token scope (`standard` honors GH_TOKEN/GITHUB_TOKEN; `merge` requires SecretSpec elevation).
        #[arg(long, value_enum, default_value_t = AuthScopeArg::Standard)]
        scope: AuthScopeArg,

        /// Human-readable reason passed to SecretSpec (overrides automatic command reason).
        #[arg(long)]
        reason: Option<String>,

        /// Suppress the `auth:` transparency notice on stderr.
        #[arg(long)]
        quiet: bool,

        /// Command and arguments to execute after `--`.
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum AuthScopeArg {
    Standard,
    Merge,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ConfigCommand {
    /// Print effective YAML configuration without reading credentials.
    Show {
        /// Explicit YAML configuration file path instead of XDG discovery.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Validate YAML configuration and exit 0 on success or 2 on error.
    Check {
        /// Explicit YAML configuration file path instead of XDG discovery.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Print the shipped defaults.yaml file verbatim with doc comments.
    PrintDefault,
}

pub(crate) fn run_auth_exec(
    scope_arg: AuthScopeArg,
    reason: Option<&str>,
    quiet: bool,
    command: &[OsString],
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let Some((program, args)) = command.split_first() else {
        eprintln!("auth exec requires a command after `--`");
        return 2;
    };

    let scope = match scope_arg {
        AuthScopeArg::Standard => Scope::Standard,
        AuthScopeArg::Merge => Scope::Merge,
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = LocalRepo::discover(&cwd)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or(cwd);

    let effective_reason = reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || format!("git-marshal auth exec {}", Path::new(program).display()),
            str::to_owned,
        );

    let parsed_reason = match Reason::new(&effective_reason) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let loaded = match load_config_xdg(None, Some(&project_dir), &auth_overrides.cli_sets) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let runtime =
        match AuthRuntime::from_config(&loaded.value, auth_overrides.merge_profile_from_cli) {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        };
    let env = collect_auth_env(Some(&project_dir));
    let req = AuthRequest {
        scope,
        reason: parsed_reason,
    };
    let mut fx = ProcessEffects::new(quiet);

    let base_spec = CommandSpec {
        program: program.clone(),
        args: args.to_vec(),
        env: EnvDelta::default(),
        cwd: None,
    };

    let resolved_spec = match scope {
        Scope::Standard => match runtime.resolve_child_credentials(&req, &env, &mut fx) {
            Ok(delta) => CommandSpec {
                env: delta,
                ..base_spec
            },
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
        Scope::Merge => match runtime.open_command_elevation(&req, &env, &mut fx) {
            Ok(session) => session.wrap(base_spec),
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
    };

    let mut child = command_from_spec(&resolved_spec);

    match child.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!(
                "failed to execute `{}`: {err}",
                Path::new(&resolved_spec.program).display()
            );
            if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                1
            }
        }
    }
}

fn discover_project_dir_for_config(explicit_config: Option<&Path>) -> Option<PathBuf> {
    if explicit_config.is_some() {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Some(
        LocalRepo::discover(&cwd)
            .ok()
            .and_then(|local| local.workdir().map(Path::to_path_buf))
            .unwrap_or(cwd),
    )
}

pub(crate) fn run_config_show(
    explicit_config: Option<&Path>,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let project_dir = discover_project_dir_for_config(explicit_config);
    match load_config_xdg(
        explicit_config,
        project_dir.as_deref(),
        &auth_overrides.cli_sets,
    )
    .and_then(|loaded| loaded.value.to_yaml())
    {
        Ok(yaml) => {
            print!("{yaml}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

pub(crate) fn run_config_check(
    explicit_config: Option<&Path>,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let project_dir = discover_project_dir_for_config(explicit_config);
    match load_config_xdg(
        explicit_config,
        project_dir.as_deref(),
        &auth_overrides.cli_sets,
    ) {
        Ok(_) => 0,
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

pub(crate) fn run_config_print_default() -> i32 {
    print!("{SHIPPED_DEFAULTS_YAML}");
    0
}
