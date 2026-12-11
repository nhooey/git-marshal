#![forbid(unsafe_code)]

use std::process::Command;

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
