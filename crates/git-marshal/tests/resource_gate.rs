#![forbid(unsafe_code)]

use std::ffi::OsStr;
use std::path::Path;

use git_marshal::resource_gate::{
    RESOURCE_GATE_BIN, build_test_command_with_disable, build_test_command_with_options,
    find_in_path,
};

#[cfg(unix)]
fn write_executable(path: &Path, contents: &str) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, contents)?;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn find_in_path_skips_non_executable_and_finds_executable() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let first_dir = dir.path().join("first");
    let second_dir = dir.path().join("second");
    std::fs::create_dir_all(&first_dir)?;
    std::fs::create_dir_all(&second_dir)?;

    // Non-executable file in first_dir must be skipped.
    std::fs::write(first_dir.join(RESOURCE_GATE_BIN), "#!/bin/sh\n")?;
    let expected = second_dir.join(RESOURCE_GATE_BIN);
    write_executable(&expected, "#!/bin/sh\nexit 0\n")?;

    let joined = std::env::join_paths([&first_dir, &second_dir])?;
    assert_eq!(
        find_in_path(RESOURCE_GATE_BIN, Some(joined.as_os_str())),
        Some(expected)
    );
    assert_eq!(
        find_in_path(RESOURCE_GATE_BIN, Some(first_dir.as_os_str())),
        None
    );
    assert_eq!(find_in_path(RESOURCE_GATE_BIN, None), None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn build_test_command_wraps_passthrough_and_avoids_double_wrap()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let bin_dir = dir.path().join("bin");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&work_dir)?;

    let log_file = dir.path().join("gate.log");
    let fake_gate = bin_dir.join(RESOURCE_GATE_BIN);
    write_executable(
        &fake_gate,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"--\" ]; then\n  shift 2\n  exec \"$@\"\nfi\nexit 99\n",
            log_file.display()
        ),
    )?;

    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_with_gate = format!("{}:{system_path}", bin_dir.display());
    let path_without_gate = "/usr/bin:/bin";

    // 1. Present on PATH: wraps with `resource-gate run -- sh -c <cmd>`.
    let wrapped_out = build_test_command_with_disable(
        "printf wrapped-ok",
        &work_dir,
        Some(&path_with_gate),
        false,
    )
    .output()?;
    assert!(wrapped_out.status.success());
    assert_eq!(String::from_utf8(wrapped_out.stdout)?, "wrapped-ok");
    let log_contents = std::fs::read_to_string(&log_file)?;
    assert_eq!(log_contents.lines().count(), 1);
    assert_eq!(
        log_contents.trim(),
        "run -- sh -c printf wrapped-ok",
        "unexpected fake gate invocation log"
    );

    // 2. Absent from PATH: passes through directly to `sh -c`.
    let passthrough_out = build_test_command_with_disable(
        "printf direct-ok",
        &work_dir,
        Some(path_without_gate),
        false,
    )
    .output()?;
    assert!(passthrough_out.status.success());
    assert_eq!(String::from_utf8(passthrough_out.stdout)?, "direct-ok");
    assert_eq!(
        std::fs::read_to_string(&log_file)?.lines().count(),
        1,
        "gate should not have been called when absent from PATH"
    );

    // 3. Disabled explicitly: passes through directly to `sh -c` even when present on PATH.
    let disabled_out = build_test_command_with_disable(
        "printf disabled-ok",
        &work_dir,
        Some(&path_with_gate),
        true,
    )
    .output()?;
    assert!(disabled_out.status.success());
    assert_eq!(String::from_utf8(disabled_out.stdout)?, "disabled-ok");
    assert_eq!(
        std::fs::read_to_string(&log_file)?.lines().count(),
        1,
        "gate should not have been called when disabled"
    );

    // 4. Already wrapped: does not double-wrap (fake gate invoked only once).
    let already_wrapped_out = build_test_command_with_disable(
        "resource-gate run -- sh -c 'printf single-wrap'",
        &work_dir,
        Some(&path_with_gate),
        false,
    )
    .output()?;
    assert!(already_wrapped_out.status.success());
    assert_eq!(
        String::from_utf8(already_wrapped_out.stdout)?,
        "single-wrap"
    );
    let log_after = std::fs::read_to_string(&log_file)?;
    let lines: Vec<&str> = log_after.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected exactly one additional gate invocation, got: {lines:?}"
    );
    assert_eq!(lines[1], "run -- sh -c printf single-wrap");

    // Sanity check that `find_in_path` agrees on the empty PATH edge case.
    assert_eq!(find_in_path(RESOURCE_GATE_BIN, Some(OsStr::new(""))), None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn build_test_command_preserves_task_epoch_across_invocations()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let bin_dir = dir.path().join("bin");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&work_dir)?;

    let fake_gate = bin_dir.join(RESOURCE_GATE_BIN);
    write_executable(
        &fake_gate,
        "#!/bin/sh\nif [ \"$1\" = \"run\" ] && [ \"$2\" = \"--\" ]; then\n  shift 2\n  exec \"$@\"\nfi\nexit 99\n",
    )?;

    let system_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_with_gate = format!("{}:{system_path}", bin_dir.display());
    let epoch = 1_700_000_777_888_u64;

    for iter in 0..2 {
        let out = build_test_command_with_options(
            "printf '%s' \"$RESOURCE_GATE_TASK_EPOCH\"",
            &work_dir,
            Some(&path_with_gate),
            false,
            Some(epoch),
        )
        .output()?;
        assert!(out.status.success(), "iteration {iter} failed");
        assert_eq!(String::from_utf8(out.stdout)?, epoch.to_string());
    }

    Ok(())
}
