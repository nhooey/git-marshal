//! Fixture-driven tests validating `git-marshal`'s hook envelopes, harness
//! metadata, and discovery root overrides against pinned `agent-harness-specs`
//! schemas (`canonical/{lifecycle,discovery}.yaml` and `harnesses/*`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use git_marshal::body::guard::{
    GuardMode, HookHarness, evaluate_hook_payload, extract_hook_command, extract_hook_cwd,
    format_hook_ask_or_remind, format_hook_output_for_harness,
};
use git_marshal::body::harness_spec::{
    DISCOVERY_ROOT_SPECS, HARNESS_HOOK_SPECS, resolve_discovery_root_with,
    resolve_skill_preference_paths_with,
};
use git_marshal::guard::post_tool_use::{ToolOutcome, parse_post_tool_use_payload};
use git_marshal_core::attribution::{Attribution, model_rank};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct PinnedSpecsFixture {
    schema_version: u32,
    hook_modes: Vec<String>,
    root_env_overrides: BTreeMap<String, RootEnvOverride>,
    harnesses: BTreeMap<String, HarnessFixture>,
}

#[derive(Debug, Deserialize)]
struct RootEnvOverride {
    harness: String,
    replaces: String,
}

#[derive(Debug, Deserialize)]
struct HarnessFixture {
    envelope_style: String,
    ask_fallback: Option<String>,
    shell_tools: Vec<String>,
    command_arg_key: String,
    pre_tool_use: PreToolUseFixture,
}

#[derive(Debug, Deserialize)]
struct PreToolUseFixture {
    deny_envelope: serde_json::Value,
    ask_envelope: serde_json::Value,
    remind_envelope: serde_json::Value,
}

fn load_pinned_specs() -> Result<PinnedSpecsFixture, Box<dyn std::error::Error>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("agent-harness-specs")
        .join("hooks-and-discovery.yaml");
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_yaml_ng::from_str(&raw)?)
}

fn json_subset_matches(actual: &serde_json::Value, expected_shape: &serde_json::Value) -> bool {
    match (actual, expected_shape) {
        (serde_json::Value::Object(act), serde_json::Value::Object(exp)) => {
            exp.iter().all(|(k, exp_v)| {
                act.get(k).is_some_and(|act_v| {
                    if exp_v.as_str() == Some("") {
                        act_v.as_str().is_some_and(|s| !s.is_empty())
                    } else {
                        json_subset_matches(act_v, exp_v)
                    }
                })
            })
        }
        _ => actual == expected_shape,
    }
}

#[test]
fn runtime_harness_table_and_emitted_envelopes_match_pinned_agent_harness_specs()
-> Result<(), Box<dyn std::error::Error>> {
    let pinned = load_pinned_specs()?;
    assert_eq!(pinned.schema_version, 1);
    assert_eq!(pinned.hook_modes, vec!["off", "remind", "block"]);

    for spec in HARNESS_HOOK_SPECS {
        let fixture = pinned
            .harnesses
            .get(spec.spec_id)
            .ok_or_else(|| format!("missing pinned harness `{}`", spec.spec_id))?;

        assert_eq!(spec.envelope_style.as_spec_str(), fixture.envelope_style);
        assert_eq!(
            spec.shell_tools
                .iter()
                .map(|s| (*s).to_owned())
                .collect::<Vec<_>>(),
            fixture.shell_tools
        );
        assert_eq!(spec.command_arg_key, fixture.command_arg_key);

        if fixture.ask_fallback.as_deref() == Some("deny") {
            let ask_json = format_hook_ask_or_remind(spec.harness, "confirm push".to_owned())
                .ok_or("expected ask fallback output")?;
            let ask_val: serde_json::Value = serde_json::from_str(&ask_json)?;
            assert!(
                json_subset_matches(&ask_val, &fixture.pre_tool_use.ask_envelope),
                "ask envelope mismatch for `{}`: {ask_json}",
                spec.spec_id
            );
        } else {
            let ask_json = format_hook_ask_or_remind(spec.harness, "confirm push".to_owned())
                .ok_or("expected ask output")?;
            let ask_val: serde_json::Value = serde_json::from_str(&ask_json)?;
            assert!(
                json_subset_matches(&ask_val, &fixture.pre_tool_use.ask_envelope),
                "ask envelope mismatch for `{}`: {ask_json}",
                spec.spec_id
            );
        }

        let deny_json =
            format_hook_output_for_harness(spec.harness, GuardMode::Block, "blocked".to_owned())
                .ok_or("expected deny output")?;
        let deny_val: serde_json::Value = serde_json::from_str(&deny_json)?;
        assert!(
            json_subset_matches(&deny_val, &fixture.pre_tool_use.deny_envelope),
            "deny envelope mismatch for `{}`: {deny_json}",
            spec.spec_id
        );

        let remind_json =
            format_hook_output_for_harness(spec.harness, GuardMode::Remind, "reminder".to_owned())
                .ok_or("expected remind output")?;
        let remind_val: serde_json::Value = serde_json::from_str(&remind_json)?;
        assert!(
            json_subset_matches(&remind_val, &fixture.pre_tool_use.remind_envelope),
            "remind envelope mismatch for `{}`: {remind_json}",
            spec.spec_id
        );

        assert_eq!(
            format_hook_output_for_harness(spec.harness, GuardMode::Off, "ignored".to_owned()),
            None
        );
    }

    Ok(())
}

#[test]
fn parses_native_antigravity_codex_grok_and_claude_pre_and_post_tool_payloads()
-> Result<(), Box<dyn std::error::Error>> {
    // 1. Native Antigravity CLI protojson PreToolUse (`toolCall.name` + `toolCall.args.CommandLine`).
    let agy_native = r#"{
        "hookEventName": "PreToolUse",
        "conversationId": "conv-abc",
        "workspacePaths": ["/tmp/agy-ws"],
        "toolCall": {
            "id": "call-1",
            "name": "run_command",
            "args": { "CommandLine": "gh pr create --fill" }
        }
    }"#;
    let parsed_agy = extract_hook_command(agy_native).ok_or("expected antigravity command")?;
    assert_eq!(parsed_agy.harness, HookHarness::Antigravity);
    assert_eq!(parsed_agy.cwd.as_deref(), Some("/tmp/agy-ws"));
    assert_eq!(extract_hook_cwd(agy_native).as_deref(), Some("/tmp/agy-ws"));
    let agy_out = evaluate_hook_payload(agy_native, GuardMode::Block, Some("master"))
        .ok_or("expected antigravity deny")?;
    let agy_json: serde_json::Value = serde_json::from_str(&agy_out)?;
    assert_eq!(agy_json["decision"], "deny");
    assert!(agy_json.get("hookSpecificOutput").is_none());

    // 2. Native Antigravity CLI protojson PostToolUse (`result` + `error`).
    let agy_post_err = r#"{
        "hookEventName": "PostToolUse",
        "conversationId": "conv-abc",
        "cwd": "/tmp/agy-ws",
        "toolCall": {
            "id": "call-2",
            "name": "run_command",
            "args": { "CommandLine": "git push origin feat" }
        },
        "result": "",
        "error": "remote rejected"
    }"#;
    let post_agy = parse_post_tool_use_payload(agy_post_err, Path::new("."))
        .ok_or("expected parsed antigravity PostToolUse")?;
    assert_eq!(post_agy.harness, HookHarness::Antigravity);
    assert_eq!(post_agy.session_id.as_deref(), Some("conv-abc"));
    assert_eq!(post_agy.outcome, ToolOutcome::Failed);
    assert!(post_agy.is_push);

    // 3. Codex CLI PreToolUse (`Bash` + `turn_id`) falls back from `ask` to `deny`.
    let codex_payload = r#"{
        "hook_event_name": "PreToolUse",
        "session_id": "codex-1",
        "turn_id": "turn-1",
        "cwd": "/tmp/codex-ws",
        "tool_name": "Bash",
        "tool_input": { "command": "gh pr create --fill" }
    }"#;
    let parsed_codex = extract_hook_command(codex_payload).ok_or("expected codex command")?;
    assert_eq!(parsed_codex.harness, HookHarness::Codex);
    let codex_ask = format_hook_ask_or_remind(parsed_codex.harness, "confirm".to_owned())
        .ok_or("expected codex fallback deny")?;
    assert!(codex_ask.contains("\"permissionDecision\":\"deny\""));

    // 4. Grok Build PreToolUse (`run_terminal_command` + `workspaceRoot`) and PostToolUse.
    let grok_payload = r#"{
        "hookEventName": "PreToolUse",
        "sessionId": "grok-1",
        "workspaceRoot": "/tmp/grok-ws",
        "tool_name": "run_terminal_command",
        "tool_input": { "command": "git push origin feat" },
        "toolResult": { "exit_code": 0 }
    }"#;
    let parsed_grok = extract_hook_command(grok_payload).ok_or("expected grok command")?;
    assert_eq!(parsed_grok.harness, HookHarness::GrokBuild);
    assert_eq!(parsed_grok.cwd.as_deref(), Some("/tmp/grok-ws"));
    let post_grok = parse_post_tool_use_payload(grok_payload, Path::new("."))
        .ok_or("expected parsed grok PostToolUse")?;
    assert_eq!(post_grok.harness, HookHarness::GrokBuild);
    assert_eq!(post_grok.session_id.as_deref(), Some("grok-1"));
    assert_eq!(post_grok.outcome, ToolOutcome::Ok);

    // 5. Claude Code PowerShell tool alias.
    let ps_payload = r#"{
        "tool_name": "PowerShell",
        "cwd": "/tmp/ps-ws",
        "tool_input": { "command": "gh pr create --fill" }
    }"#;
    let parsed_ps = extract_hook_command(ps_payload).ok_or("expected PowerShell command")?;
    assert_eq!(parsed_ps.harness, HookHarness::ClaudeCode);

    Ok(())
}

#[test]
fn discovery_root_overrides_and_attribution_align_to_pinned_specs()
-> Result<(), Box<dyn std::error::Error>> {
    let pinned = load_pinned_specs()?;

    // Every canonical root_env_override is represented in DISCOVERY_ROOT_SPECS.
    for (env_var, override_spec) in &pinned.root_env_overrides {
        let matching = DISCOVERY_ROOT_SPECS
            .iter()
            .find(|spec| spec.env_override == env_var)
            .ok_or_else(|| format!("missing discovery override `{env_var}`"))?;
        assert_eq!(matching.harness, override_spec.harness);

        let override_env = BTreeMap::from([(env_var.clone(), format!("/custom/{env_var}"))]);
        assert_eq!(
            resolve_discovery_root_with(matching, &|k| override_env.get(k).cloned()),
            Some(PathBuf::from(format!("/custom/{env_var}")))
        );

        let home_env = BTreeMap::from([
            ("HOME".to_owned(), "/home/alice".to_owned()),
            ("XDG_CONFIG_HOME".to_owned(), "/home/alice/.xdg".to_owned()),
        ]);
        let expected_default = override_spec
            .replaces
            .replace("$HOME", "/home/alice")
            .replace("$XDG_CONFIG_HOME", "/home/alice/.xdg");
        assert_eq!(
            resolve_discovery_root_with(matching, &|k| home_env.get(k).cloned()),
            Some(PathBuf::from(expected_default))
        );
    }

    let env = BTreeMap::from([
        ("HOME".to_owned(), "/home/alice".to_owned()),
        ("CODEX_HOME".to_owned(), "/opt/codex".to_owned()),
        ("GROK_HOME".to_owned(), "/opt/grok".to_owned()),
    ]);
    let pref_paths =
        resolve_skill_preference_paths_with("github-pull-requests", Path::new("/repo"), &|k| {
            env.get(k).cloned()
        });
    assert!(pref_paths.contains(&PathBuf::from(
        "/opt/codex/skills/github-pull-requests.preferences.md"
    )));
    assert!(pref_paths.contains(&PathBuf::from(
        "/opt/grok/skills/github-pull-requests.preferences.md"
    )));
    assert!(pref_paths.contains(&PathBuf::from(
        "/repo/.agents/skills/github-pull-requests.preferences.md"
    )));

    // Attribution collapses `antigravity-cli` to `antigravity` and ranks Grok models.
    assert_eq!(
        Attribution::new("antigravity-cli", "gemini-4-carbon"),
        Some(Attribution {
            harness: "antigravity".to_owned(),
            model: "gemini-4-carbon".to_owned(),
        })
    );
    assert!(model_rank("grok-4-heavy") > model_rank("grok-4"));
    assert!(model_rank("grok-4") > model_rank("grok-4-mini"));
    Ok(())
}
