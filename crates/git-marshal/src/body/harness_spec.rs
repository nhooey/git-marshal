//! Data-driven harness hook envelope and discovery metadata aligned to
//! `agent-harness-specs` (`canonical/{lifecycle,discovery}.yaml` and
//! `harnesses/*`).

use std::path::{Path, PathBuf};

use crate::body::guard::HookHarness;

/// Wire envelope style for `PreToolUse` stdout JSON responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeStyle {
    /// Claude Code (`hookSpecificOutput` with `permissionDecision` / `additionalContext`).
    ClaudeHookSpecific,
    /// Antigravity CLI native protojson (`{"decision": "allow"|"deny"|"ask", "reason": "..."}`).
    AntigravityProtojson,
    /// OpenAI Codex CLI (`hookSpecificOutput`; `ask` falls back to `deny`).
    CodexHookSpecific,
    /// Grok Build (`hookSpecificOutput` with `deny` / `ask` / `additionalContext`).
    GrokHookSpecific,
}

impl EnvelopeStyle {
    /// Canonical `wire_schema.envelope_style` identifier from `agent-harness-specs`.
    #[must_use]
    pub const fn as_spec_str(self) -> &'static str {
        match self {
            Self::ClaudeHookSpecific => "claude_hook_specific",
            Self::AntigravityProtojson => "antigravity_protojson",
            Self::CodexHookSpecific => "codex_hook_specific",
            Self::GrokHookSpecific => "grok_hook_specific",
        }
    }
}

/// How a harness encodes an interactive `ask` decision on `PreToolUse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskBehavior {
    /// Emits `hookSpecificOutput.permissionDecision = "ask"`.
    ClaudeAsk,
    /// Emits `{"decision": "ask", "reason": "..."}`.
    AntigravityAsk,
    /// Harness rejects `ask` at runtime (`wire_schema.ask_fallback = "deny"`).
    FallbackDeny,
}

/// Static per-harness hook and discovery descriptor derived from
/// `agent-harness-specs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessHookSpec {
    pub harness: HookHarness,
    /// Canonical `harnesses/<id>` name in `agent-harness-specs`.
    pub spec_id: &'static str,
    /// Short debug-log / attribution harness label.
    pub debug_label: &'static str,
    pub envelope_style: EnvelopeStyle,
    pub ask_behavior: AskBehavior,
    /// Shell tool names accepted in `PreToolUse` / `PostToolUse` payloads.
    pub shell_tools: &'static [&'static str],
    /// Key inside `tool_input` / `toolCall.args` holding the command line.
    pub command_arg_key: &'static str,
    /// Environment variable overriding the personal config root, if any.
    pub root_env_override: Option<&'static str>,
    /// Default personal config path relative to `$HOME`.
    pub default_config_rel: &'static str,
}

/// Authoritative harness hook and discovery table aligned to
/// `agent-harness-specs` (`canonical/{lifecycle,discovery}.yaml` and
/// `harnesses/{claude-code,antigravity-cli,codex,grok-build}`).
pub const HARNESS_HOOK_SPECS: &[HarnessHookSpec] = &[
    HarnessHookSpec {
        harness: HookHarness::ClaudeCode,
        spec_id: "claude-code",
        debug_label: "claude-code",
        envelope_style: EnvelopeStyle::ClaudeHookSpecific,
        ask_behavior: AskBehavior::ClaudeAsk,
        shell_tools: &["Bash", "PowerShell"],
        command_arg_key: "command",
        root_env_override: Some("CLAUDE_CONFIG_DIR"),
        default_config_rel: ".claude",
    },
    HarnessHookSpec {
        harness: HookHarness::Antigravity,
        spec_id: "antigravity-cli",
        debug_label: "antigravity",
        envelope_style: EnvelopeStyle::AntigravityProtojson,
        ask_behavior: AskBehavior::AntigravityAsk,
        shell_tools: &["run_command"],
        command_arg_key: "CommandLine",
        root_env_override: None,
        default_config_rel: ".gemini/config",
    },
    HarnessHookSpec {
        harness: HookHarness::Codex,
        spec_id: "codex",
        debug_label: "codex",
        envelope_style: EnvelopeStyle::CodexHookSpecific,
        ask_behavior: AskBehavior::FallbackDeny,
        shell_tools: &["Bash"],
        command_arg_key: "command",
        root_env_override: Some("CODEX_HOME"),
        default_config_rel: ".codex",
    },
    HarnessHookSpec {
        harness: HookHarness::GrokBuild,
        spec_id: "grok-build",
        debug_label: "grok-build",
        envelope_style: EnvelopeStyle::GrokHookSpecific,
        ask_behavior: AskBehavior::ClaudeAsk,
        shell_tools: &["run_terminal_command", "Bash"],
        command_arg_key: "command",
        root_env_override: Some("GROK_HOME"),
        default_config_rel: ".grok",
    },
];

/// Personal config-root discovery descriptors from `canonical/discovery.yaml`
/// `root_env_overrides`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryRootSpec {
    pub harness: &'static str,
    pub env_override: &'static str,
    pub default_home_rel: Option<&'static str>,
    pub default_xdg_config_rel: Option<&'static str>,
}

pub const DISCOVERY_ROOT_SPECS: &[DiscoveryRootSpec] = &[
    DiscoveryRootSpec {
        harness: "claude-code",
        env_override: "CLAUDE_CONFIG_DIR",
        default_home_rel: Some(".claude"),
        default_xdg_config_rel: None,
    },
    DiscoveryRootSpec {
        harness: "codex",
        env_override: "CODEX_HOME",
        default_home_rel: Some(".codex"),
        default_xdg_config_rel: None,
    },
    DiscoveryRootSpec {
        harness: "grok-build",
        env_override: "GROK_HOME",
        default_home_rel: Some(".grok"),
        default_xdg_config_rel: None,
    },
    DiscoveryRootSpec {
        harness: "opencode",
        env_override: "OPENCODE_CONFIG_DIR",
        default_home_rel: None,
        default_xdg_config_rel: Some("opencode"),
    },
];

/// Returns the [`HarnessHookSpec`] entry for `harness`.
#[must_use]
pub fn spec_for_harness(harness: HookHarness) -> &'static HarnessHookSpec {
    match harness {
        HookHarness::ClaudeCode => &HARNESS_HOOK_SPECS[0],
        HookHarness::Antigravity => &HARNESS_HOOK_SPECS[1],
        HookHarness::Codex => &HARNESS_HOOK_SPECS[2],
        HookHarness::GrokBuild => &HARNESS_HOOK_SPECS[3],
    }
}

/// Resolves a harness's personal config root using `env_var`, honoring
/// `canonical/discovery.yaml` `root_env_overrides`.
#[must_use]
pub fn resolve_discovery_root_with<F>(spec: &DiscoveryRootSpec, env_var: &F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(override_dir) = env_var(spec.env_override)
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
    {
        return Some(PathBuf::from(override_dir));
    }

    if let Some(rel) = spec.default_home_rel {
        return env_var("HOME")
            .map(|val| val.trim().to_owned())
            .filter(|val| !val.is_empty())
            .map(|home| PathBuf::from(home).join(rel));
    }

    if let Some(xdg_rel) = spec.default_xdg_config_rel {
        return env_var("XDG_CONFIG_HOME")
            .map(|val| val.trim().to_owned())
            .filter(|val| !val.is_empty())
            .map(|xdg| PathBuf::from(xdg).join(xdg_rel))
            .or_else(|| {
                env_var("HOME")
                    .map(|val| val.trim().to_owned())
                    .filter(|val| !val.is_empty())
                    .map(|home| PathBuf::from(home).join(".config").join(xdg_rel))
            });
    }

    None
}

/// Resolves ordered candidate paths for `<skill>.preferences.md` across
/// harness personal roots (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`,
/// `OPENCODE_CONFIG_DIR`), `~/.agents/skills`, and the project's
/// `.agents/skills` directory.
#[must_use]
pub fn resolve_skill_preference_paths_with<F>(
    skill: &str,
    project_dir: &Path,
    env_var: &F,
) -> Vec<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let filename = format!("{skill}.preferences.md");
    let personal_harness_paths = DISCOVERY_ROOT_SPECS
        .iter()
        .filter_map(|spec| resolve_discovery_root_with(spec, env_var))
        .map(|root| root.join("skills").join(&filename));

    let user_agents_path = env_var("HOME")
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".agents")
                .join("skills")
                .join(&filename)
        });

    let effective_project_dir = env_var("CLAUDE_PROJECT_DIR")
        .or_else(|| env_var("GROK_WORKSPACE_ROOT"))
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
        .map_or_else(|| project_dir.to_path_buf(), PathBuf::from);
    let project_path = effective_project_dir
        .join(".agents")
        .join("skills")
        .join(&filename);

    personal_harness_paths
        .chain(user_agents_path)
        .chain(std::iter::once(project_path))
        .collect()
}
