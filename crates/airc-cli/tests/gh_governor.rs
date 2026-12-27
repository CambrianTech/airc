//! The governor holds every GitHub call while the account's budget says wait (card 73e67eb6).
#![cfg(unix)]
mod common;

use std::os::unix::fs::PermissionsExt;

// what this catches (card 73e67eb6, 2026-11-30: unguarded `pr checks` loops emptied the account's
// limit): a `pr` call passing the governor while a backoff is active, or a held call exiting with a
// generic failure instead of 75; and a local command (`--version`) held for a budget it never spends.
#[test]
fn a_pr_call_is_held_with_exit_75_while_a_local_command_runs() {
    let temp = common::daemon_tempdir();
    let home = temp.path().join("account");
    let gh_state = home.join(".airc").join("gh");
    std::fs::create_dir_all(&gh_state).unwrap();
    let ran = temp.path().join("gh-ran");
    let fake_gh = temp.path().join("gh");
    std::fs::write(
        &fake_gh,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\necho 'gh version fixture'\n",
            ran.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    // GitHub said wait: a backoff an hour out
    let until = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 3600;
    std::fs::write(gh_state.join("backoff-until"), until.to_string()).unwrap();
    let run = |args: &[&str]| {
        airc_core::process::background(env!("CARGO_BIN_EXE_airc"))
            .arg("--home")
            .arg(&home)
            .args(args)
            .env("HOME", &home)
            .env("AIRC_GH_BIN", &fake_gh)
            .env("AIRC_GH_AUDIT_LOG", temp.path().join("gh-audit.jsonl"))
            .env("AIRC_DISABLE_STALENESS_CHECK", "1")
            .env_remove("AIRC_GH_GUARD_DISABLE")
            .output()
            .unwrap()
    };

    let held = run(&["gh", "run", "--", "pr", "checks", "6322"]);
    assert_eq!(
        held.status.code(),
        Some(75),
        "held: {}",
        String::from_utf8_lossy(&held.stderr)
    );
    assert!(!ran.exists(), "a held call never reaches gh");

    let local = run(&["gh", "run", "--", "--version"]);
    assert!(
        local.status.success(),
        "a local command runs: {}",
        String::from_utf8_lossy(&local.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap().trim(),
        "--version",
        "only the local command ran gh"
    );
}
