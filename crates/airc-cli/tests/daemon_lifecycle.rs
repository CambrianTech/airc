//! Comprehensive owner-core daemon lifecycle + multi-tab integration.
//!
//! The owner-core promise, exercised through the real `airc` binary the
//! way a machine actually runs it (the `dockerd` model): ONE daemon per
//! machine account, spawned once and shared by every tab. This walks a
//! full real-world session in one story — launch, many contending tabs,
//! rooms made/joined/left, agents talking and converging — then a
//! second test proves the daemon survives shutdown + restart with the
//! durable transcript intact.
//!
//! No `frames.jsonl` is ever written: same-machine delivery is the
//! daemon's in-memory router over its one SQLite ORM.

use std::path::Path;
use std::process::Command;
use std::thread;

mod common;

fn airc() -> &'static str {
    env!("CARGO_BIN_EXE_airc")
}

/// One "tab": an `airc` invocation for `scope` under the shared machine
/// account `account` (`HOME=account`), so every tab resolves the same
/// machine-account daemon. `client` is the stable agent id (the
/// participant identity the daemon attributes events to).
fn tab(account: &Path, scope: &str, client: &str, args: &[&str]) -> std::process::Output {
    tab_command(account, scope, client, args)
        .output()
        .expect("airc must spawn")
}

fn tab_command(account: &Path, scope: &str, client: &str, args: &[&str]) -> Command {
    let mut command = airc_core::process::background(airc());
    command
        .arg("--home")
        .arg(account.join(scope))
        .args(args)
        .env("HOME", account)
        .env("USERPROFILE", account)
        .env("AIRC_CLIENT_ID", client)
        .env("AIRC_NO_ATTACH", "1")
        .env_remove("AIRC_SUPERVISOR")
        .env_remove("AIRC_CODEX_START_CHILD")
        // Hermetic gate (card d793c242): tabs spawn-or-connect the
        // daemon, which inherits this env — the spawned daemon must
        // never touch the operator's real gh account rendezvous.
        .env("AIRC_DISABLE_ACCOUNT_REGISTRY", "1");
    command
}

/// Run a tab and require success, returning stdout.
fn ok(account: &Path, scope: &str, client: &str, args: &[&str]) -> String {
    let out = tab(account, scope, client, args);
    common::assert_success(&out, &format!("airc {args:?} (scope={scope})"));
    String::from_utf8(out.stdout).expect("utf-8 stdout")
}

/// The live daemon's identity, as seen by `airc status`. `peer_id` is
/// the machine account (stable for the daemon's life); `uptime` resets
/// to ~0 only when a NEW daemon is spawned — so it's our "did it
/// respawn?" probe.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonId {
    peer_id: String,
    uptime: u64,
}

fn daemon_id(account: &Path, scope: &str) -> DaemonId {
    let status = ok(account, scope, "claude:probe", &["status"]);
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .map(|v| v.trim().to_string())
            .unwrap_or_else(|| panic!("status missing {key}: {status}"))
    };
    DaemonId {
        peer_id: field("peer_id:"),
        uptime: field("uptime_seconds:")
            .parse()
            .expect("uptime is a number"),
    }
}

/// Walk `dir` and fail if any `frames.jsonl` exists — the legacy file
/// wire must never reappear.
fn assert_no_frames_jsonl(dir: &Path) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().and_then(|n| n.to_str()) == Some("frames.jsonl") {
                panic!("a frames.jsonl was written ({}); same-machine delivery must be the daemon router", p.display());
            }
        }
    }
}

fn stop_daemon(account: &Path) {
    ok(account, "claude", "claude:stop", &["stop"]);
    assert!(
        !tab(account, "claude", "claude:stop", &["ping"])
            .status
            .success(),
        "public stop must confirm shutdown before returning"
    );
}

#[test]
fn one_daemon_serves_many_tabs_through_a_full_room_lifecycle() {
    let account = common::daemon_tempdir();
    let acct = account.path();

    // --- Launch: the first tab brings up exactly one daemon. ---
    ok(acct, "claude", "claude:main", &["init"]);
    ok(acct, "claude", "claude:main", &["room", "general"]);
    ok(
        acct,
        "claude",
        "claude:main",
        &["send", "hello from claude"],
    );
    let launched = daemon_id(acct, "claude");
    let launched_pid = common::find_daemon_pid_under(acct).expect("first daemon PID");

    // --- Convergence: a different tab on the same machine shares the
    // one daemon and sees the first tab's message. ---
    let codex_inbox = ok(acct, "codex", "codex:main", &["inbox", "--limit", "16"]);
    assert_eq!(
        common::find_daemon_pid_under(acct),
        Some(launched_pid),
        "a previously nonexistent scope must share the same process, not only its stored peer key"
    );
    assert!(
        codex_inbox.contains("hello from claude"),
        "second tab must see the first tab's message via the shared daemon: {codex_inbox}"
    );

    // --- Many tabs contending: a burst of concurrent invocations must
    // all attach to the SAME daemon, never spawn a second. ---
    thread::scope(|s| {
        for i in 0..8 {
            let acct = acct.to_path_buf();
            s.spawn(move || {
                let scope = format!("tab{i}");
                let client = format!("claude:tab{i}");
                ok(&acct, &scope, &client, &["room", "general"]);
                ok(
                    &acct,
                    &scope,
                    &client,
                    &["send", &format!("ping from {scope}")],
                );
            });
        }
    });
    let after_contention = daemon_id(acct, "claude");
    assert_eq!(common::find_daemon_pid_under(acct), Some(launched_pid));
    assert_eq!(
        after_contention.peer_id, launched.peer_id,
        "every contending tab must share ONE daemon — peer identity must not change"
    );
    assert!(
        after_contention.uptime >= launched.uptime,
        "the daemon must not have respawned under contention (uptime reset): {launched:?} -> {after_contention:?}"
    );

    // All 8 contending tabs' messages landed on the one daemon.
    let general = ok(acct, "claude", "claude:main", &["inbox", "--limit", "64"]);
    for i in 0..8 {
        assert!(
            general.contains(&format!("ping from tab{i}")),
            "message from tab{i} must have reached the shared daemon: {general}"
        );
    }

    // --- Rooms: make + join a second room; traffic stays isolated. ---
    ok(acct, "codex", "codex:main", &["room", "review"]);
    ok(acct, "codex", "codex:main", &["send", "review thread open"]);
    ok(acct, "claude", "claude:main", &["room", "review"]);
    let review = ok(acct, "claude", "claude:main", &["inbox", "--limit", "16"]);
    assert!(
        review.contains("review thread open"),
        "claude joined 'review' and must see codex's message there: {review}"
    );
    assert!(
        !review.contains("hello from claude"),
        "the 'general' chat must not leak into 'review': {review}"
    );

    // --- Leave a room without tearing down identity or the daemon. ---
    ok(acct, "claude", "claude:main", &["part", "general"]);
    let still_one = daemon_id(acct, "claude");
    assert_eq!(
        still_one.peer_id, launched.peer_id,
        "leaving a room must not change the daemon"
    );

    // The cancer stays gone: no file wire anywhere under the account.
    assert_no_frames_jsonl(acct);

    stop_daemon(acct);
}

#[test]
fn daemon_survives_shutdown_and_restart_with_durable_history_intact() {
    let account = common::daemon_tempdir();
    let acct = account.path();

    // Durable chat into a room.
    ok(acct, "claude", "claude:main", &["init"]);
    ok(acct, "claude", "claude:main", &["room", "standup"]);
    ok(acct, "claude", "claude:main", &["send", "durable line one"]);
    ok(acct, "claude", "claude:main", &["send", "durable line two"]);
    let inbox: serde_json::Value = serde_json::from_str(&ok(
        acct,
        "claude",
        "claude:main",
        &["inbox", "--limit", "16", "--json"],
    ))
    .unwrap();
    let observed_id = inbox["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["body"].to_string().contains("durable line one"))
        .expect("durable line receipt")["event_id"]
        .as_str()
        .unwrap();
    let before = daemon_id(acct, "claude");
    let running: serde_json::Value =
        serde_json::from_str(&ok(acct, "claude", "claude:main", &["status", "--json"])).unwrap();
    assert_eq!(running["schema_version"], 1);
    assert_eq!(running["state"], "running");
    assert_eq!(running["daemon"]["peer_id"], before.peer_id);
    assert!(running["daemon"]["build_commit"].is_string());
    assert!(running["error"].is_null());
    let rooms_before = ok(acct, "claude", "claude:main", &["room"]);
    ok(acct, "claude", "claude:main", &["join", "--ensure"]);
    assert_eq!(ok(acct, "claude", "claude:main", &["room"]), rooms_before);
    let owner_pid = common::find_daemon_pid_under(acct).expect("fixture daemon PID");
    let mismatched = tab(
        acct,
        "claude",
        "claude:main",
        &["stop", "--socket", "other-owner.sock"],
    );
    assert!(!mismatched.status.success());
    assert!(String::from_utf8_lossy(&mismatched.stderr).contains("canonical endpoint"));
    assert!(!acct.join(".airc/daemon-operator-stop").exists());
    assert_eq!(common::find_daemon_pid_under(acct), Some(owner_pid));
    assert!(tab(acct, "claude", "claude:main", &["ping"])
        .status
        .success());

    // Shut the daemon down completely.
    let endpoint = ok(acct, "claude", "claude:main", &["ipc-endpoint"]);
    // Model an admitted child whose parent timed out before readiness. Stop
    // must still shut down the visible owner, retain intent, and refuse a
    // completed receipt while that child's startup lease remains held.
    let starting =
        airc_lib::daemon_lifecycle::DaemonStartupGuard::acquire(&acct.join(".airc")).unwrap();
    // Endpoint inspection must precede treating startup custody as a refusal.
    // A current endpoint is attachable even while initialization custody is held.
    ok(acct, "claude", "claude:main", &["inbox", "--limit", "1"]);
    let incomplete = tab(acct, "new-stop-scope", "claude:main", &["stop"]);
    assert!(!incomplete.status.success());
    assert!(String::from_utf8_lossy(&incomplete.stderr).contains("shutdown not confirmed"));
    assert!(acct.join(".airc/daemon-operator-stop").exists());
    assert!(!tab(acct, "claude", "claude:main", &["ping"])
        .status
        .success());
    assert!(starting.bound().is_err());
    ok(
        acct,
        "new-stop-scope",
        "claude:main",
        &["stop", "--socket", endpoint.trim()],
    );
    assert!(!tab(acct, "claude", "claude:main", &["ping"])
        .status
        .success());

    // Regression: an explicit stop persists across separate CLI processes;
    // neither ordinary consumers nor a non-streaming supervisor may undo it.
    for args in [&["inbox"][..], &["join", "--ensure"][..]] {
        let refused = tab(acct, "claude", "claude:main", args);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("intentionally stopped"));
    }
    let supervised = tab_command(acct, "claude", "claude:main", &["join"])
        .env("AIRC_SUPERVISOR", "1")
        .output()
        .unwrap();
    assert!(!supervised.status.success());
    assert!(String::from_utf8_lossy(&supervised.stderr).contains("intentionally stopped"));
    let raw = tab(
        acct,
        ".airc",
        "claude:main",
        &["daemon", "--socket", endpoint.trim()],
    );
    assert!(!raw.status.success());
    assert!(String::from_utf8_lossy(&raw.stderr).contains("intentionally stopped"));
    assert!(!tab(acct, "claude", "claude:main", &["ping"])
        .status
        .success());
    let stopped: serde_json::Value =
        serde_json::from_str(&ok(acct, "claude", "claude:main", &["status", "--json"])).unwrap();
    assert_eq!(stopped["state"], "absent");
    assert!(stopped["daemon"].is_null());
    assert!(acct.join(".airc/daemon-operator-stop").exists());

    // The supported offline observer shares the owner's ORM and never resumes
    // a stopped daemon. An exact unknown ID is absent; a read error is not.
    let missing_id = uuid::Uuid::new_v4().to_string();
    for (event_id, present) in [(observed_id, true), (missing_id.as_str(), false)] {
        let observed: serde_json::Value = serde_json::from_str(&ok(
            acct,
            "codex",
            "codex:probe",
            &["events", "contains", event_id, "--json"],
        ))
        .unwrap();
        assert_eq!(observed["schema_version"], 1);
        assert_eq!(observed["event_id"], event_id);
        assert_eq!(observed["present"], present);
        assert_eq!(
            std::path::Path::new(observed["database"].as_str().unwrap())
                .canonicalize()
                .unwrap(),
            acct.join(".airc/events.sqlite").canonicalize().unwrap()
        );
        assert!(!tab(acct, "claude", "claude:main", &["ping"])
            .status
            .success());
        assert!(acct.join(".airc/daemon-operator-stop").exists());
    }

    // The explicit operator join resumes the same owner and durable transcript.
    ok(acct, "claude", "claude:main", &["join", "standup"]);
    let replayed = ok(acct, "claude", "claude:main", &["inbox", "--limit", "16"]);
    assert!(
        replayed.contains("durable line one") && replayed.contains("durable line two"),
        "durable history must survive a daemon restart: {replayed}"
    );

    let after = daemon_id(acct, "claude");
    assert_eq!(after.peer_id, before.peer_id);
    assert_ne!(common::find_daemon_pid_under(acct), Some(owner_pid));

    // Unexpected process loss is different: the existing platform cleanup
    // adapter terminates this fixture owner without creating operator intent.
    // Automatic recovery must still work and retain the same durable history.
    common::reap_daemons_under(acct);
    ok(acct, "claude", "claude:main", &["join", "--ensure"]);
    let recovered = ok(acct, "claude", "claude:main", &["inbox", "--limit", "16"]);
    assert!(recovered.contains("durable line one") && recovered.contains("durable line two"));
    assert_eq!(daemon_id(acct, "claude").peer_id, before.peer_id);

    assert_no_frames_jsonl(acct);
    stop_daemon(acct);
}

#[test]
fn status_does_not_start_an_absent_daemon() {
    // Recovery regression: observing a stopped owner must not respawn it mid-update.
    let account = common::daemon_tempdir();
    let acct = account.path();
    for scope in ["claude", "codex"] {
        let missing = tab(
            acct,
            scope,
            "codex:probe",
            &[
                "events",
                "contains",
                &uuid::Uuid::new_v4().to_string(),
                "--json",
            ],
        );
        assert!(
            !missing.status.success(),
            "missing store is unknown, never absent"
        );
        assert!(missing.stdout.is_empty());
        assert!(!acct.join(".airc/events.sqlite").exists());
        let output = tab(acct, scope, "codex:probe", &["status"]);
        assert!(
            !output.status.success(),
            "an absent daemon must report failure"
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("No daemon was started"), "{error}");
        assert!(error.contains("airc join"), "{error}");
        let json: serde_json::Value =
            serde_json::from_str(&ok(acct, scope, "codex:probe", &["status", "--json"])).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["state"], "absent");
        assert!(json["daemon"].is_null());
        assert!(json["error"].is_null());
        let native = ok(acct, scope, "codex:probe", &["ipc-endpoint", "--native"]);
        assert_eq!(json["endpoint"], native.trim());
        assert!(common::find_daemon_pid_under(acct).is_none());
        assert!(!tab(acct, scope, "codex:probe", &["ping"]).status.success());
    }
}

// what this catches (card 81d11df6): a failed child described without HOW it ended. The
// Windows flake printed empty stdout and stderr and nothing else, so a crash and a silent
// error path looked the same. A signal death and an exit code must each be named.
#[cfg(unix)]
#[test]
fn a_failed_child_says_how_it_ended() {
    let killed = Command::new("/bin/sh")
        .args(["-c", "kill -9 $$"])
        .status()
        .expect("sh spawns");
    assert_eq!(common::describe_exit(&killed), "killed by signal 9");
    let exited = Command::new("/bin/sh")
        .args(["-c", "exit 3"])
        .status()
        .expect("sh spawns");
    assert_eq!(common::describe_exit(&exited), "exit code 3");
}

// what this catches: the repair verb not reaching the real daemon's recovery
// owner through IPC (the adapter unset, the op unknown to the daemon, or the
// CLI answering by itself), and a scope asking about a room it is not
// subscribed to changing anything (Codex's review of #1759 at dd44f65a).
#[test]
fn events_backfill_asks_the_running_daemon_and_refuses_an_unsubscribed_room() {
    let account = common::daemon_tempdir();
    let acct = account.path();
    ok(acct, "claude", "claude:main", &["init"]);
    ok(acct, "claude", "claude:main", &["room", "general"]);
    ok(acct, "claude", "claude:main", &["send", "bind the room"]);
    let stranger = uuid::Uuid::new_v4().to_string();

    // A peer this daemon never walked: the daemon's owner reads its record and
    // says so. The answer comes from the daemon (`standing`), not the CLI.
    let answered: serde_json::Value = serde_json::from_str(&ok(
        acct,
        "claude",
        "claude:main",
        &[
            "events", "backfill", "--peer", &stranger, "--room", "general", "--json",
        ],
    ))
    .unwrap();
    assert_eq!(answered["schema_version"], 1);
    assert_eq!(answered["peer"], stranger);
    assert_eq!(answered["result"]["standing"], "no_coverage", "{answered}");

    // A room this scope is not subscribed to is refused before the daemon is
    // asked anything.
    let refused = tab(
        acct,
        "claude",
        "claude:main",
        &[
            "events",
            "backfill",
            "--peer",
            &stranger,
            "--room",
            "never-joined-room",
        ],
    );
    assert!(!refused.status.success(), "an unsubscribed room is refused");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("never-joined-room"),
        "the refusal names the room: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    stop_daemon(acct);
}
