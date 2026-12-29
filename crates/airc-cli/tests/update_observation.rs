//! Public updater against isolated IPC owners, without the account mesh or LAN.
mod common;
use airc_ipc::{
    codec::{read_frame, write_frame},
    request::Request,
    response::{Response, StatusResponse},
    transport::{IpcListener, IpcStream},
};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

fn hidden(command: &mut Command) -> &mut Command {
    airc_core::process::configure_background(command);
    command
}

#[cfg(windows)]
#[test]
fn elevated_recovery_refuses_unverified_owner_without_stop() {
    let temp = tempfile::tempdir().unwrap();
    let account = temp.path().join("account");
    std::fs::create_dir_all(account.join(".airc")).unwrap();
    let endpoint = cli(&account, temp.path(), &["ipc-endpoint"]);
    assert!(endpoint.status.success());
    let socket = PathBuf::from(String::from_utf8(endpoint.stdout).unwrap().trim());
    let mut owner = fixture(&socket, &temp.path().join("ready"), "stale", "8eaa592");
    let output = cli(
        &account,
        temp.path(),
        &[
            "setup-recover-elevated-owner",
            "--endpoint",
            socket.to_str().unwrap(),
            "--caller-sid",
            "S-1-0-0",
            "--installed-binary",
            env!("CARGO_BIN_EXE_airc"),
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("account SID"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        owner.child.try_wait().unwrap().is_none(),
        "refusal must not stop owner"
    );
    let probe = cli(
        &account,
        temp.path(),
        &[
            "setup-recover-elevated-owner",
            "--probe",
            "--endpoint",
            socket.to_str().unwrap(),
            "--caller-sid",
            "S-1-0-0",
            "--installed-binary",
            env!("CARGO_BIN_EXE_airc"),
        ],
    );
    assert!(
        probe.status.success(),
        "accessible owner probe must remain read-only"
    );
    assert!(owner.child.try_wait().unwrap().is_none());
}

// The real owner/ancestry/Job wrappers run, but these isolated IPC fixtures
// never acquire credentials or touch a user's existing gsudo cache.
fn isolated_windows_owner(source: &Path) {
    #[cfg(windows)]
    {
        let originals = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../windows");
        let windows = source.join("windows");
        std::fs::create_dir_all(&windows).unwrap();
        for name in [
            "install-session.ps1",
            "setup-entrypoint.ps1",
            "setup-artifacts.lock.json",
            "shared-setup.ps1",
        ] {
            std::fs::copy(originals.join(name), windows.join(name)).unwrap();
        }
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(windows.join("shared-setup.ps1"))
                .unwrap(),
            "\nfunction Test-IsAdmin {{ $true }}\n"
        )
        .unwrap();
    }
    #[cfg(not(windows))]
    let _ = source;
}

fn cli(account: &Path, source: &Path, args: &[&str]) -> Output {
    cli_with_isolation(account, source, args, true)
}
fn cli_with_isolation(account: &Path, source: &Path, args: &[&str], explicit: bool) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_airc"));
    if explicit {
        command.env("AIRC_DISABLE_ACCOUNT_REGISTRY", "1");
    } else {
        command.env_remove("AIRC_DISABLE_ACCOUNT_REGISTRY");
    }
    hidden(&mut command)
        .args(["--home"])
        .arg(account.join(".airc"))
        .args(args)
        .env("HOME", account)
        .env("USERPROFILE", account)
        .env("LOCALAPPDATA", account.join("local-appdata"))
        .env(
            "PSModuleAnalysisCachePath",
            account.join("powershell-module-cache"),
        )
        .env("AIRC_DIR", source)
        .env("AIRC_RUNTIME_DIR", account.join(".airc/runtime"))
        .env("AIRC_UPDATE_CHANNEL", "canary")
        .env("AIRC_NO_STALENESS", "1")
        .output()
        .unwrap()
}
fn git(source: &Path, args: &[&str]) {
    let out = hidden(&mut Command::new("git"))
        .arg("-C")
        .arg(source)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
/// Mark the fixture checkout's HEAD as a published build: the channel release tag an unpinned update selects by.
fn publish_head(source: &Path) {
    let head = hidden(&mut Command::new("git"))
        .arg("-C")
        .arg(source)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    let tag = format!("canary-{}", String::from_utf8(head.stdout).unwrap().trim());
    git(source, &["tag", &tag, "HEAD"]);
}

struct Fixture {
    child: Child,
}

/// Hold the actual post-update endpoint connection through assertions. Teardown
/// stops this connected, test-scoped owner even when a later assertion panics.
struct RestoredOwner {
    runtime: tokio::runtime::Runtime,
    stream: IpcStream,
    socket: PathBuf,
}
impl RestoredOwner {
    fn connect(socket: &Path) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stream = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(5), IpcStream::connect(socket))
                    .await
                    .expect("restored owner connection timed out")
            })
            .expect("restored owner must already exist; no spawn/ensure command is used");
        Self {
            runtime,
            stream,
            socket: socket.to_owned(),
        }
    }
    fn status(&mut self) -> StatusResponse {
        self.runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                // The protocol serves one request per connection. Retain the
                // first connection for Drop, and prove this status connection
                // belongs to the same native owner before consuming it.
                let mut status_stream = IpcStream::connect(&self.socket).await.unwrap();
                #[cfg(windows)]
                assert_eq!(
                    status_stream.server_process_id().unwrap(),
                    self.stream.server_process_id().unwrap()
                );
                write_frame(&mut status_stream, &Request::Status)
                    .await
                    .unwrap();
                match read_frame::<_, Response>(&mut status_stream).await.unwrap() {
                    Some(Response::Status(status)) => status,
                    other => panic!("unexpected direct owner response: {other:?}"),
                }
            })
            .await
            .expect("restored owner status timed out")
        })
    }
}
impl Drop for RestoredOwner {
    fn drop(&mut self) {
        self.runtime.block_on(async {
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                if write_frame(&mut self.stream, &Request::Stop).await.is_ok() {
                    let _ = read_frame::<_, Response>(&mut self.stream).await;
                }
            })
            .await;
        });
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn fixture(socket: &Path, ready: &Path, mode: &str, sha: &str) -> Fixture {
    let log_path = ready.with_extension("log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = hidden(&mut Command::new(std::env::current_exe().unwrap()))
        .args(["--exact", "ipc_owner_fixture", "--nocapture"])
        .env("UPDATE_FIXTURE_SOCKET", socket)
        .env("UPDATE_FIXTURE_READY", ready)
        .env("UPDATE_FIXTURE_MODE", mode)
        .env("UPDATE_FIXTURE_SHA", sha)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    let mut fixture = Fixture { child };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        let exited = fixture.child.try_wait().unwrap();
        assert!(
            exited.is_none() && Instant::now() < deadline,
            "IPC fixture did not bind ({exited:?}): {}",
            std::fs::read_to_string(&log_path).unwrap()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    fixture
}
#[test]
fn ipc_owner_fixture() {
    let Some(socket) = std::env::var_os("UPDATE_FIXTURE_SOCKET") else {
        return;
    };
    let mode = std::env::var("UPDATE_FIXTURE_MODE").unwrap();
    let sha = std::env::var("UPDATE_FIXTURE_SHA").unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = IpcListener::bind(&PathBuf::from(socket)).await.unwrap();
            #[cfg(windows)]
            if mode == "access-denied" {
                let IpcListener::Windows { ref pipe_name, .. } = listener;
                let name = pipe_name.clone();
                drop(listener);
                // An outbound-only server rejects the client's duplex open with
                // ERROR_ACCESS_DENIED. No ACL or machine security is modified.
                let _pipe = tokio::net::windows::named_pipe::ServerOptions::new()
                    .access_inbound(false)
                    .access_outbound(true)
                    .first_pipe_instance(true)
                    .create(name)
                    .unwrap();
                std::fs::write(std::env::var_os("UPDATE_FIXTURE_READY").unwrap(), "ready").unwrap();
                std::future::pending::<()>().await;
                return;
            }
            std::fs::write(std::env::var_os("UPDATE_FIXTURE_READY").unwrap(), "ready").unwrap();
            loop {
                let Ok(mut stream) = listener.accept().await else {
                    continue;
                };
                let Ok(Some(request)) = read_frame::<_, Request>(&mut stream).await else {
                    continue;
                };
                if mode == "timeout" {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    continue;
                }
                let response = if mode == "wrong-response" {
                    Response::Pong
                } else {
                    match request {
                        Request::Status => Response::Status(StatusResponse {
                            peer_id: "fixture".into(),
                            uptime_seconds: 100,
                            ipc_protocol_version: Some(1),
                            build_commit: Some(sha.clone()),
                            build_branch: Some("canary".into()),
                            executable: None,
                            live_peers: Some(airc_ipc::LivePeers::default()),
                            connections: None,
                            channel_count: None,
                            ring_entries_total: None,
                            ring_bytes_total: None,
                            ring_pinned_total: None,
                            write_behind_queued: None,
                            subscriber_queue_depth_total: None,
                            subscriber_queue_depth_max: None,
                            attach_channel_sets: false,
                        }),
                        Request::Stop if mode == "stale" => {
                            let _ = write_frame(&mut stream, &Response::Ok).await;
                            #[cfg(unix)]
                            {
                                // A real Unix daemon can accept one final status
                                // probe while its listener is closing. Drop that
                                // response deterministically: it is not absence,
                                // and the updater must observe again before
                                // publishing or starting a replacement.
                                let mut closing =
                                    tokio::time::timeout(Duration::from_secs(5), listener.accept())
                                        .await
                                        .unwrap()
                                        .unwrap();
                                assert!(matches!(
                                    read_frame::<_, Request>(&mut closing).await.unwrap(),
                                    Some(Request::Status)
                                ));
                                drop(closing);
                            }
                            listener.cleanup();
                            return;
                        }
                        // A current owner must never receive stop or a mutating request.
                        _ => panic!("unexpected updater mutation: {request:?}"),
                    }
                };
                let _ = write_frame(&mut stream, &response).await;
            }
        });
}
#[test]
fn public_update_verifies_current_owner_and_preserves_stopped_state() {
    let temp = common::daemon_tempdir();
    let account = temp.path().join("account");
    std::fs::create_dir_all(account.join(".airc")).unwrap();
    let source = temp.path().join("source");
    let version = cli(&account, &source, &["version"]);
    assert!(version.status.success());
    let text = String::from_utf8(version.stdout).unwrap();
    let sha = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("build:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let head = hidden(&mut Command::new("git"))
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    assert!(
        String::from_utf8_lossy(&head.stdout)
            .trim()
            .starts_with(sha),
        "refusing stale integration binary: {text}"
    );
    println!("Testing freshly built updater: {text}");
    let out = hidden(&mut Command::new("git"))
        .args(["clone", "--shared", "--no-checkout"])
        .arg(&repo)
        .arg(&source)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    git(&source, &["checkout", "-B", "canary", sha]);
    publish_head(&source);
    isolated_windows_owner(&source);
    git(
        &source,
        &["remote", "set-url", "origin", source.to_str().unwrap()],
    );
    let endpoint = cli(&account, &source, &["ipc-endpoint"]);
    assert!(endpoint.status.success());
    let socket = PathBuf::from(String::from_utf8(endpoint.stdout).unwrap().trim());
    // A stop remains deliberate even when no owner was running at the time.
    assert!(cli(&account, &source, &["stop"]).status.success());
    for args in [&["update"][..], &["update", "--auto"][..]] {
        let out = cli(&account, &source, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("left stopped"));
        assert!(!cli(&account, &source, &["ping"]).status.success());
        assert!(!cli(&account, &source, &["join", "--ensure"])
            .status
            .success());
    }
    airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(&account.join(".airc"))
        .unwrap()
        .clear_operator_stop()
        .unwrap();
    let ready = temp.path().join("ready");
    let mut owner = fixture(&socket, &ready, "current", sha);
    for args in [
        &["update"][..],
        &["update", "--auto"][..],
        &["update", "--adopt-installed"][..],
    ] {
        let out = cli(&account, &source, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            owner.child.try_wait().unwrap().is_none(),
            "healthy owner was replaced"
        );
    }
    drop(owner);
    for args in [&["update"][..], &["update", "--auto"][..]] {
        // Fixture setup models an allowed running owner for each update mode.
        airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(&account.join(".airc"))
            .unwrap()
            .clear_operator_stop()
            .unwrap();
        #[cfg(unix)]
        let _ = std::fs::remove_file(&socket);
        std::fs::remove_file(&ready).unwrap();
        std::fs::write(account.join(".airc/airc-daemon.log"), "").unwrap();
        let mut stale = fixture(&socket, &ready, "stale", "000000000000");
        // Exercise both established isolation contracts: explicit disable and
        // temp-home alone. Neither may open a LAN listener during adoption.
        let out = cli_with_isolation(&account, &source, args, args.len() == 1);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stale.child.try_wait().unwrap().is_some(),
            "stale owner survived adoption"
        );
        let status = cli(&account, &source, &["status"]);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        assert!(String::from_utf8_lossy(&status.stdout).contains(sha));
        let log_path = account.join(".airc/airc-daemon.log");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            let reason = if args.len() == 1 {
                "AIRC_DISABLE_ACCOUNT_REGISTRY"
            } else {
                "temp-rooted"
            };
            if log.contains("automatic listener acquisition disabled") && log.contains(reason) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "isolated owner did not acknowledge route isolation: {log}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        #[cfg(windows)]
        {
            let pid = std::fs::read_to_string(account.join(".airc/daemon.pid")).unwrap();
            let output = hidden(&mut Command::new("netstat"))
                .args(["-ano"])
                .output()
                .unwrap();
            assert!(output.status.success());
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                assert_ne!(
                    line.split_whitespace().last(),
                    Some(pid.trim()),
                    "isolated owner unexpectedly opened a network socket: {line}"
                );
            }
        }
        assert!(cli(&account, &source, &["stop"]).status.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        while cli(&account, &source, &["ping"]).status.success() {
            assert!(Instant::now() < deadline, "isolated owner failed to stop");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    // Explicit installation still starts an absent owner and is idempotent.
    for _ in 0..2 {
        let out = cli(&account, &source, &["update", "--adopt-installed"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(cli(&account, &source, &["join", "--ensure"])
            .status
            .success());
    }
    assert!(cli(&account, &source, &["stop"]).status.success());
}
#[test]
fn public_update_refuses_unknown_ipc_without_installing_or_starting() {
    let modes = if cfg!(windows) {
        vec!["wrong-response", "timeout", "access-denied"]
    } else {
        vec!["wrong-response", "timeout"]
    };
    for mode in modes {
        let temp = tempfile::tempdir().unwrap();
        let account = temp.path().join("account");
        std::fs::create_dir_all(account.join(".airc")).unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        git(&source, &["init"]);
        std::fs::write(source.join("install.sh"), "exit 98").unwrap();
        isolated_windows_owner(&source);
        let endpoint = cli(&account, &source, &["ipc-endpoint"]);
        let socket = PathBuf::from(String::from_utf8(endpoint.stdout).unwrap().trim());
        let mut owner = fixture(&socket, &temp.path().join("ready"), mode, "old");
        let observed = cli(&account, &source, &["status", "--json"]);
        assert!(!observed.status.success(), "{mode} must remain unknown");
        let json: serde_json::Value = serde_json::from_slice(&observed.stdout).unwrap();
        assert_eq!(json["schema_version"], 1);
        assert_eq!(json["state"], "unknown");
        assert!(json["daemon"].is_null());
        assert!(json["error"]
            .as_str()
            .unwrap()
            .contains("refusing to treat an unknown owner as absent"));
        assert_eq!(
            json["endpoint"],
            airc_ipc::transport::native_endpoint(&socket)
        );
        let out = cli(&account, &source, &["update"]);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(
            error.contains("Cannot establish daemon state"),
            "{mode}: {error}"
        );
        if mode == "access-denied" {
            assert!(
                error.contains("os error 5"),
                "expected Windows AccessDenied: {error}"
            );
        }
        assert!(owner.child.try_wait().unwrap().is_none());
        assert!(!account.join(".airc/daemon.pid").exists());
    }
}

/// Retention is opt-in and failure-only; ordinary cleanup stays the default.
#[test]
fn failure_artifacts_are_opt_in_and_success_still_cleans() {
    for (preserve, fail) in [(false, true), (true, false), (true, true)] {
        let mut path = PathBuf::new();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let temp = common::daemon_tempdir();
            let temp = if preserve {
                temp.preserve_on_panic()
            } else {
                temp
            };
            path = temp.path().to_owned();
            std::fs::write(path.join("receipt"), "isolated evidence").unwrap();
            assert!(!fail, "controlled fixture assertion");
        }));
        assert_eq!(result.is_err(), fail);
        assert_eq!(path.exists(), preserve && fail);
        if path.exists() {
            assert_eq!(
                std::fs::read(path.join("receipt")).unwrap(),
                b"isolated evidence"
            );
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}

/// Real public manual/automatic updater, with a local installer fixture that
/// fails after copying its candidate. No package acquisition, UAC, or LAN.
#[test]
fn both_update_modes_restore_the_executing_binary_after_publication_failure() {
    let temp = common::daemon_tempdir().preserve_on_panic();
    let account = temp.path().join("account");
    std::fs::create_dir_all(account.join(".airc")).unwrap();
    let source = temp.path().join("source");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let original = Path::new(env!("CARGO_BIN_EXE_airc"));
    let version = hidden(&mut Command::new(original))
        .arg("version")
        .output()
        .unwrap();
    assert!(version.status.success());
    let text = String::from_utf8(version.stdout).unwrap();
    let sha = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("build:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let head = hidden(&mut Command::new("git"))
        .arg("-C")
        .arg(&repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(head.status.success());
    assert!(
        String::from_utf8_lossy(&head.stdout)
            .trim()
            .starts_with(sha),
        "stale test binary: {text}"
    );
    println!("Testing publication rollback with {text}");
    let clone = hidden(&mut Command::new("git"))
        .args(["clone", "--shared", "--no-checkout"])
        .arg(&repo)
        .arg(&source)
        .output()
        .unwrap();
    assert!(clone.status.success());
    git(&source, &["checkout", "-B", "canary", sha]);
    isolated_windows_owner(&source);
    git(
        &source,
        &["remote", "set-url", "origin", source.to_str().unwrap()],
    );
    std::fs::write(
        source.join("install.sh"),
        r#"#!/usr/bin/env bash
set -eu
case "$1" in
  --prepare-artifact)
    if [ "$UPDATE_TEST_STOP_DURING_PREPARE" = 1 ]; then
      "$UPDATE_TEST_ORIGINAL" --home "$UPDATE_TEST_HOME" stop
    fi
    cp "$UPDATE_TEST_ORIGINAL" "$2" ;;
  --prebuilt)
    # Publish as install.sh does: a sibling, then a rename. Writing over the file a process
    # is executing makes macOS kill that process (the updater here), with no exit code and
    # no output: this case failed that way on canary 2026-12-27 and twice on #1775.
    cp "$2" "$UPDATE_TEST_CURRENT.new"
    mv -f "$UPDATE_TEST_CURRENT.new" "$UPDATE_TEST_CURRENT"
    echo 'fixture installer failed after publication' >&2
    exit 23 ;;
  *) exit 91 ;;
esac
"#,
    )
    .unwrap();
    #[cfg(windows)]
    std::fs::write(source.join("install.ps1"), r#"
param([string]$PrepareArtifact,[string]$PrebuiltArtifact,[string]$ExpectedBuild)
$ErrorActionPreference='Stop'
if($PrepareArtifact){
  if($env:UPDATE_TEST_STOP_DURING_PREPARE -eq '1'){
    $start=New-Object Diagnostics.ProcessStartInfo
    $start.FileName=$env:UPDATE_TEST_ORIGINAL
    $start.Arguments='--home "'+$env:UPDATE_TEST_HOME+'" stop'
    $start.UseShellExecute=$false;$start.CreateNoWindow=$true
    $child=[Diagnostics.Process]::Start($start)
    try{$child.WaitForExit();if($child.ExitCode -ne 0){exit $child.ExitCode}}finally{$child.Dispose()}
  }
  Copy-Item -LiteralPath $env:UPDATE_TEST_ORIGINAL -Destination $PrepareArtifact
}elseif($PrebuiltArtifact){
  Copy-Item -LiteralPath $PrebuiltArtifact -Destination $env:UPDATE_TEST_CURRENT
  [Console]::Error.WriteLine('fixture installer failed after publication')
  exit 23
}else{exit 91}
"#).unwrap();
    git(&source, &["add", "install.sh", "install.ps1"]);
    git(
        &source,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "isolated failing installer",
        ],
    );
    publish_head(&source);
    let current = temp
        .path()
        .join(format!("current{}", std::env::consts::EXE_SUFFIX));
    let endpoint = cli(&account, &source, &["ipc-endpoint"]);
    assert!(endpoint.status.success());
    let socket = PathBuf::from(String::from_utf8(endpoint.stdout).unwrap().trim());
    for (running, stop_during_prepare) in [(false, false), (true, false), (true, true)] {
        for args in [&["update"][..], &["update", "--auto"][..]] {
            println!("Publication case: running={running}, stop_during_prepare={stop_during_prepare}, args={args:?}");
            // Reuse this account/installer for absence, transient maintenance,
            // and a newer operator stop issued inside artifact preparation.
            let lifecycle = airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(
                &account.join(".airc"),
            )
            .unwrap();
            lifecycle.clear_operator_stop().unwrap();
            if !running {
                lifecycle.record_operator_stop().unwrap();
            }
            drop(lifecycle);
            // A fresh file moved into place, never bytes written over `current`: the previous
            // case executed it, and its restored owner may still be exiting from it. macOS
            // kills a process started from an executable that was rewritten in place while
            // mapped (the updater then exits with no code: the failure this test showed on
            // macOS runners, always in a case that follows one with a running owner).
            let arriving = current.with_extension("arriving");
            std::fs::copy(original, &arriving).unwrap();
            std::fs::rename(&arriving, &current).unwrap();
            let ready = temp.path().join(format!(
                "rollback-owner-{running}-{stop_during_prepare}-{}",
                args.len()
            ));
            let mut previous_owner = running.then(|| fixture(&socket, &ready, "stale", sha));
            let updater = hidden(&mut Command::new(&current))
                .arg("--home")
                .arg(account.join(".airc"))
                .args(args)
                .env("HOME", &account)
                .env("USERPROFILE", &account)
                .env("LOCALAPPDATA", account.join("local-appdata"))
                .env(
                    "PSModuleAnalysisCachePath",
                    account.join("powershell-module-cache"),
                )
                .env("AIRC_DIR", &source)
                .env("AIRC_RUNTIME_DIR", account.join(".airc/runtime"))
                .env("AIRC_UPDATE_CHANNEL", "canary")
                .env("AIRC_NO_STALENESS", "1")
                .env("AIRC_DISABLE_ACCOUNT_REGISTRY", "1")
                .env("AIRC_UPDATE_DIAGNOSTICS", "1")
                .env("UPDATE_TEST_ORIGINAL", original)
                .env("UPDATE_TEST_CURRENT", &current)
                .env("UPDATE_TEST_HOME", account.join(".airc"))
                .env(
                    "UPDATE_TEST_STOP_DURING_PREPARE",
                    if stop_during_prepare { "1" } else { "0" },
                )
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let updater_pid = updater.id();
            let result = updater.wait_with_output().unwrap();
            // Own the test-scoped recovered endpoint BEFORE fallible receipt
            // writes or assertions: neither may leak the recovered process.
            // This is a direct IPC connection, never an ensure/start command.
            let mut recovered_owner =
                (running && !stop_during_prepare).then(|| RestoredOwner::connect(&socket));
            // Fixed-size last-case receipts survive only on failure. No host
            // process scan or account data is captured; these are owned children.
            let previous_exit = previous_owner.as_mut().map(|owner| owner.child.try_wait());
            let receipt = format!(
                "running={running} stop_during_prepare={stop_during_prepare} args={args:?}\nupdater_pid={updater_pid} previous_fixture_pid={:?} exit={:?}\ncurrent={}\nprevious_fixture_exit={previous_exit:?}\n",
                previous_owner.as_ref().map(|owner| owner.child.id()),
                result.status, current.display()
            );
            std::fs::write(temp.path().join("last-update.txt"), &receipt).unwrap();
            for (name, bytes) in [
                ("last-update.stdout", &result.stdout),
                ("last-update.stderr", &result.stderr),
            ] {
                std::fs::write(temp.path().join(name), &bytes[..bytes.len().min(64 * 1024)])
                    .unwrap();
            }
            if !String::from_utf8_lossy(&result.stderr).contains("restored and verified") {
                eprintln!("unexpected recovery outcome: {receipt}");
                // Export only bounded receipts, not binaries, account state or source.
                if let Some(directory) = std::env::var_os("AIRC_UPDATE_TEST_RECEIPTS") {
                    let directory =
                        PathBuf::from(directory).join(format!("rollback-{}", std::process::id()));
                    let export = (|| -> std::io::Result<()> {
                        use std::io::Read;
                        std::fs::create_dir_all(&directory)?;
                        for name in [
                            "last-update.txt",
                            "last-update.stdout",
                            "last-update.stderr",
                        ] {
                            let mut data = Vec::new();
                            std::fs::File::open(temp.path().join(name))?
                                .take(64 * 1024)
                                .read_to_end(&mut data)?;
                            std::fs::write(directory.join(name), data)?;
                        }
                        if running {
                            let mut data = Vec::new();
                            std::fs::File::open(ready.with_extension("log"))?
                                .take(64 * 1024)
                                .read_to_end(&mut data)?;
                            std::fs::write(directory.join("previous-fixture.log"), data)?;
                        }
                        Ok(())
                    })();
                    // Diagnostic export must never replace the original assertion failure.
                    if let Err(error) = export {
                        eprintln!("rollback receipt export failed: {error}");
                    }
                }
            }
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                !result.status.success(),
                "failed installer must remain failure"
            );
            assert!(
                stderr.contains("fixture installer failed after publication"),
                "{stderr}"
            );
            assert!(stderr.contains("restored and verified"), "{stderr}");
            assert!(!stderr.contains("os error 32"), "{stderr}");
            assert_eq!(
                std::fs::read(&current).unwrap(),
                std::fs::read(original).unwrap()
            );
            let restored = hidden(&mut Command::new(&current))
                .arg("version")
                .output()
                .unwrap();
            assert!(restored.status.success());
            assert!(String::from_utf8_lossy(&restored.stdout).contains(sha));
            if let Some(ref mut owner) = previous_owner {
                assert!(
                    owner.child.try_wait().unwrap().is_some(),
                    "previous owner was not stopped"
                );
            }
            if running && !stop_during_prepare {
                assert!(
                    cli(&account, &source, &["join", "--ensure"])
                        .status
                        .success(),
                    "transient update shutdown must not record operator stop"
                );
                let mut restored_owner =
                    recovered_owner.take().expect("running case owns recovery");
                #[cfg(windows)]
                let restored_pid = restored_owner.stream.server_process_id().unwrap();
                #[cfg(windows)]
                assert_ne!(
                    restored_pid,
                    previous_owner.as_ref().unwrap().child.id(),
                    "restoration must have started a new owner"
                );
                let status = restored_owner.status();
                assert!(status
                    .build_commit
                    .as_deref()
                    .is_some_and(|build| build.starts_with(sha)));
                assert_eq!(
                    result.status.code(),
                    Some(1),
                    "internal recovery code escaped public wrapper"
                );
                drop(restored_owner);
                #[cfg(unix)]
                {
                    // Stop acknowledges shutdown before the detached process
                    // necessarily exits. Prove its original executable inode
                    // is no longer mapped before the next case copies to it.
                    // Opening writable without truncate/write changes no bytes.
                    let deadline = Instant::now() + Duration::from_secs(10);
                    loop {
                        match std::fs::OpenOptions::new().write(true).open(&current) {
                            Ok(file) => {
                                drop(file);
                                break;
                            }
                            Err(error)
                                if error.kind() == std::io::ErrorKind::ExecutableFileBusy =>
                            {
                                assert!(
                                    Instant::now() < deadline,
                                    "test-owned restored executable still running after Stop: {}: {error}",
                                    current.display()
                                );
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            Err(error) => panic!(
                                "cannot verify restored executable shutdown: {}: {error}",
                                current.display()
                            ),
                        }
                    }
                }
                #[cfg(windows)]
                assert!(
                    common::wait_pid_gone(restored_pid, Duration::from_secs(5)),
                    "test-owned restored process did not stop"
                );
            } else {
                assert!(
                    !cli(&account, &source, &["ping"]).status.success(),
                    "stopped daemon must stay stopped"
                );
                let refused = cli(&account, &source, &["join", "--ensure"]);
                assert!(!refused.status.success());
                assert!(String::from_utf8_lossy(&refused.stderr).contains("intentionally stopped"));
            }
        }
    }
}
