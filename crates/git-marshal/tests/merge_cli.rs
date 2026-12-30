#![forbid(unsafe_code)]

mod common;

use std::path::Path;
use std::process::{Command, Stdio};

use common::run_git;
use git_marshal::merge::plan::model::{
    MergePlan, PlannedPr, PlannedRepo, PrOutcome, PrRef, PrState, Unit, UnitKind,
};
use git_marshal::merge::progress_sidecar::{AGENT_RUNS_SUBDIR, TOOL_NAME};
use jiff::Timestamp;

#[test]
fn merge_plan_decide_and_journal_subcommands_run_offline() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let facts_path = dir.path().join("facts.json");
    std::fs::write(
        &facts_path,
        r#"{
  "owner": "octocat",
  "after": [],
  "repositories": [
    {
      "repository": "octocat/demo",
      "default_branch": "master",
      "default_tip": "0000000",
      "checkout": "/tmp/demo",
      "checkout_error": null
    }
  ],
  "pull_requests": [
    {
      "repository": "octocat/demo",
      "number": 1,
      "title": "Add feature",
      "selected": true,
      "state": "open",
      "draft": false,
      "head_branch": "feat",
      "head_commit": "1111111",
      "base_branch": "master",
      "stack": null,
      "mergeable": "mergeable",
      "checks": "passing",
      "depends_on": [],
      "changed_files": ["src/lib.rs"],
      "locked_inputs": [],
      "commits": [
        {
          "commit": "1111111",
          "message": "Add feature\n\nExplain why."
        }
      ]
    }
  ]
}"#,
    )?;

    let plan_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["merge", "plan", "--facts"])
        .arg(&facts_path)
        .output()?;
    assert!(
        plan_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );
    let plan_json = String::from_utf8(plan_out.stdout)?;
    assert!(plan_json.contains("\"outcome\": \"ready\""));

    let plan_path = dir.path().join("plan.json");
    std::fs::write(&plan_path, &plan_json)?;

    let results_path = dir.path().join("results.json");
    std::fs::write(
        &results_path,
        r#"{
  "repositories": [
    {
      "repository": "octocat/demo",
      "default_tip": "0000000",
      "combined": ["octocat/demo#1"],
      "combined_commit": "2222222",
      "test": "passed",
      "test_failed": [],
      "conflicts": [],
      "tested_heads": [
        {
          "pull_request": "octocat/demo#1",
          "head_commit": "1111111"
        }
      ]
    }
  ]
}"#,
    )?;

    let decide_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["merge", "decide", "--plan"])
        .arg(&plan_path)
        .arg("--results")
        .arg(&results_path)
        .output()?;
    assert!(
        decide_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&decide_out.stderr)
    );
    let decide_json = String::from_utf8(decide_out.stdout)?;
    assert!(decide_json.contains("\"outcome\": \"merges\""));

    let journal_path = dir.path().join("journal.jsonl");
    std::fs::write(
        &journal_path,
        "{\"event\":\"departure\",\"pull_request\":\"octocat/demo#1\",\"cause\":\"closed\",\"detail\":null,\"recorded_at\":\"1970-01-01T00:00:00Z\"}\n{\"event\":\"truncated",
    )?;

    let status_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["merge", "journal", "status", "--file"])
        .arg(&journal_path)
        .output()?;
    assert!(
        status_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_stderr = String::from_utf8_lossy(&status_out.stderr);
    assert!(
        status_stderr.contains("git-marshal merge journal recover"),
        "unexpected stderr: {status_stderr}"
    );

    let recover_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["merge", "journal", "recover", "--file"])
        .arg(&journal_path)
        .output()?;
    assert!(
        recover_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&recover_out.stderr)
    );
    assert!(String::from_utf8_lossy(&recover_out.stdout).contains("recovered"));
    Ok(())
}

#[test]
fn merge_test_enforces_secretspec_preflight_unless_dry_run()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let plan_path = dir.path().join("plan.json");
    std::fs::write(
        &plan_path,
        r#"{
  "owner": "octocat",
  "repositories": [],
  "units": [],
  "edges": [],
  "pull_requests": [],
  "unlisted_pull_requests": []
}"#,
    )?;

    let without_secretspec = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["merge", "test", "--plan"])
        .arg(&plan_path)
        .args(["--test", "true"])
        .output()?;
    assert_eq!(without_secretspec.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&without_secretspec.stderr).contains("secretspec.toml not found")
    );

    let dry_run = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["merge", "test", "--plan"])
        .arg(&plan_path)
        .args(["--test", "true", "--dry-run"])
        .output()?;
    assert!(
        dry_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    Ok(())
}

fn git_head_sha(dir: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn init_test_repo_with_ready_pr(
    dir: &Path,
    marker: &str,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    run_git(dir, &["init", "-b", "master"])?;
    std::fs::write(dir.join("repo-marker.txt"), format!("{marker}\n"))?;
    run_git(dir, &["add", "repo-marker.txt"])?;
    run_git(dir, &["commit", "-m", "Initial commit"])?;
    let base_sha = git_head_sha(dir)?;
    run_git(
        dir,
        &["update-ref", "refs/remotes/origin/master", &base_sha],
    )?;

    run_git(dir, &["checkout", "-b", "feat-1"])?;
    std::fs::write(dir.join("feature.txt"), format!("feature for {marker}\n"))?;
    run_git(dir, &["add", "feature.txt"])?;
    run_git(dir, &["commit", "-m", "Add feature"])?;
    let head_sha = git_head_sha(dir)?;
    run_git(dir, &["checkout", "master"])?;
    Ok((base_sha, head_sha))
}

fn build_ready_plan(
    entries: &[(&str, &Path, &str, &str)],
) -> Result<MergePlan, Box<dyn std::error::Error>> {
    let mut repositories = Vec::new();
    let mut units = Vec::new();
    let mut pull_requests = Vec::new();

    for &(repo_slug, checkout, base_sha, head_sha) in entries {
        let pr_ref = PrRef {
            repository: repo_slug.to_owned(),
            number: 1,
        };
        repositories.push(PlannedRepo {
            repository: repo_slug.to_owned(),
            default_branch: Some("master".to_owned()),
            default_tip: Some(base_sha.to_owned()),
            checkout: Some(checkout.to_string_lossy().into_owned()),
            checkout_error: None,
            units: vec![pr_ref.clone()],
        });
        units.push(Unit {
            unit: pr_ref.clone(),
            kind: UnitKind::Single,
            repository: repo_slug.to_owned(),
            stack_id: None,
            pull_requests: vec![pr_ref.clone()],
            cut_at: None,
            below_cut: vec![pr_ref.clone()],
        });
        pull_requests.push(PlannedPr {
            pull_request: pr_ref.clone(),
            repository: repo_slug.to_owned(),
            number: 1,
            title: "Add feature".to_owned(),
            state: PrState::Open,
            head_branch: "feat-1".to_owned(),
            head_commit: head_sha.to_owned(),
            base_branch: "master".to_owned(),
            stack: None,
            unit: Some(pr_ref),
            gates: Vec::new(),
            outcome: PrOutcome::Ready,
            waits_on: Vec::new(),
        });
    }

    Ok(MergePlan {
        owner: "octocat".to_owned(),
        repositories,
        units,
        edges: Vec::new(),
        pull_requests,
        unlisted_pull_requests: Vec::new(),
    })
}

#[test]
fn merge_test_emits_live_progress_sidecar_and_cleans_up_on_exit()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let repo_a_dir = root.path().join("repo-a");
    let repo_b_dir = root.path().join("repo-b");
    let home_dir = root.path().join("home");
    let xdg_state_dir = root.path().join("xdg-state");
    let capture_dir = root.path().join("captured");
    let tmp_dir = root.path().join("tmp");
    for d in [
        &repo_a_dir,
        &repo_b_dir,
        &home_dir,
        &xdg_state_dir,
        &capture_dir,
        &tmp_dir,
    ] {
        std::fs::create_dir_all(d)?;
    }

    let (base_a, head_a) = init_test_repo_with_ready_pr(&repo_a_dir, "repo-a")?;
    let (base_b, head_b) = init_test_repo_with_ready_pr(&repo_b_dir, "repo-b")?;

    let plan = build_ready_plan(&[
        ("octocat/repo-a", &repo_a_dir, &base_a, &head_a),
        ("octocat/repo-b", &repo_b_dir, &base_b, &head_b),
    ])?;
    let plan_path = root.path().join("plan.json");
    std::fs::write(&plan_path, serde_json::to_vec_pretty(&plan)?)?;

    let path_env = std::env::var_os("PATH").ok_or("PATH must be set")?;
    let capture_cmd = r#"marker=$(cat repo-marker.txt) && ls -A "$XDG_STATE_HOME/agent-runs" > "$CAPTURE_DIR/$marker.ls" && cp "$XDG_STATE_HOME"/agent-runs/merge-test-*.json "$CAPTURE_DIR/$marker.json""#;

    let child = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(root.path())
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &home_dir)
        .env("XDG_STATE_HOME", &xdg_state_dir)
        .env("TMPDIR", &tmp_dir)
        .env("RESOURCE_GATE_DISABLE", "1")
        .env("CAPTURE_DIR", &capture_dir)
        .args(["merge", "test", "--plan"])
        .arg(&plan_path)
        .args(["--test", capture_cmd, "--dry-run"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let expected_pid = child.id();
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let expected_run_id = format!("merge-test-{expected_pid}");
    let expected_filename = format!("{expected_run_id}.json");

    let mut started_at_first = String::new();
    for (marker, expected_repo, expected_completed) in [
        ("repo-a", "octocat/repo-a", 0u64),
        ("repo-b", "octocat/repo-b", 1u64),
    ] {
        let listing = std::fs::read_to_string(capture_dir.join(format!("{marker}.ls")))?;
        let entries: Vec<&str> = listing.lines().collect();
        assert_eq!(
            entries,
            vec![expected_filename.as_str()],
            "expected only the sidecar JSON with no stray temp files during `{marker}`"
        );

        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            capture_dir.join(format!("{marker}.json")),
        )?)?;
        let obj = raw.as_object().ok_or("expected sidecar JSON object")?;
        assert_eq!(
            obj.get("run_id").and_then(serde_json::Value::as_str),
            Some(expected_run_id.as_str())
        );
        assert_eq!(
            obj.get("tool").and_then(serde_json::Value::as_str),
            Some(TOOL_NAME)
        );
        assert_eq!(
            obj.get("repo").and_then(serde_json::Value::as_str),
            Some(expected_repo)
        );
        assert_eq!(
            obj.get("step").and_then(serde_json::Value::as_str),
            Some("test")
        );
        assert_eq!(
            obj.get("pid").and_then(serde_json::Value::as_u64),
            Some(u64::from(expected_pid))
        );
        let started_at = obj
            .get("started_at")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing started_at")?;
        let _: Timestamp = started_at.parse()?;
        if started_at_first.is_empty() {
            started_at_first = started_at.to_owned();
        } else {
            assert_eq!(started_at, started_at_first);
        }
        assert!(
            obj.contains_key("deadline_at"),
            "deadline_at key must be explicitly present"
        );
        assert_eq!(obj.get("deadline_at"), Some(&serde_json::Value::Null));
        assert_eq!(
            obj.get("completed").and_then(serde_json::Value::as_u64),
            Some(expected_completed)
        );
        assert_eq!(
            obj.get("total").and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert_eq!(
            obj.get("status").and_then(serde_json::Value::as_str),
            Some("running")
        );
    }

    // Sidecar file must be removed automatically after `merge test` exits.
    let agent_runs_dir = xdg_state_dir.join(AGENT_RUNS_SUBDIR);
    assert!(
        !agent_runs_dir.join(&expected_filename).exists(),
        "expected sidecar file to be removed after exit"
    );
    let remaining: Vec<_> = std::fs::read_dir(&agent_runs_dir)?.collect::<Result<Vec<_>, _>>()?;
    assert!(
        remaining.is_empty(),
        "expected empty agent-runs dir after exit, found {remaining:?}"
    );
    Ok(())
}

#[test]
fn merge_test_uses_home_local_state_fallback_and_survives_unwritable_state_dir()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let repo_dir = root.path().join("repo-a");
    let home_dir = root.path().join("home");
    let capture_dir = root.path().join("captured");
    let tmp_dir = root.path().join("tmp");
    for d in [&repo_dir, &home_dir, &capture_dir, &tmp_dir] {
        std::fs::create_dir_all(d)?;
    }

    let (base_sha, head_sha) = init_test_repo_with_ready_pr(&repo_dir, "repo-a")?;
    let plan = build_ready_plan(&[("octocat/repo-a", &repo_dir, &base_sha, &head_sha)])?;
    let plan_path = root.path().join("plan.json");
    std::fs::write(&plan_path, serde_json::to_vec_pretty(&plan)?)?;

    let path_env = std::env::var_os("PATH").ok_or("PATH must be set")?;

    // 1. Without XDG_STATE_HOME, POSIX fallback `$HOME/.local/state/agent-runs` is used even on macOS.
    let fallback_capture =
        r#"cp "$HOME"/.local/state/agent-runs/merge-test-*.json "$CAPTURE_DIR/fallback.json""#;
    let fallback_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(root.path())
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &home_dir)
        .env("TMPDIR", &tmp_dir)
        .env("RESOURCE_GATE_DISABLE", "1")
        .env("CAPTURE_DIR", &capture_dir)
        .args(["merge", "test", "--plan"])
        .arg(&plan_path)
        .args(["--test", fallback_capture, "--dry-run"])
        .output()?;
    assert!(
        fallback_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fallback_out.stderr)
    );
    let captured: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(capture_dir.join("fallback.json"))?)?;
    assert_eq!(
        captured.get("repo").and_then(serde_json::Value::as_str),
        Some("octocat/repo-a")
    );
    let fallback_runs_dir = home_dir
        .join(".local")
        .join("state")
        .join(AGENT_RUNS_SUBDIR);
    let remaining: Vec<_> =
        std::fs::read_dir(&fallback_runs_dir)?.collect::<Result<Vec<_>, _>>()?;
    assert!(remaining.is_empty());

    // 2. Unwritable XDG_STATE_HOME (pointing to a regular file) must not abort `merge test`.
    let blocking_file = root.path().join("not-a-dir");
    std::fs::write(&blocking_file, "blocker")?;
    let unwritable_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(root.path())
        .env_clear()
        .env("PATH", &path_env)
        .env("HOME", &home_dir)
        .env("XDG_STATE_HOME", &blocking_file)
        .env("TMPDIR", &tmp_dir)
        .env("RESOURCE_GATE_DISABLE", "1")
        .args(["merge", "test", "--plan"])
        .arg(&plan_path)
        .args(["--test", "true", "--dry-run"])
        .output()?;
    assert!(
        unwritable_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&unwritable_out.stderr)
    );
    Ok(())
}
