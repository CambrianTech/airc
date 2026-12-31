use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::update_shutdown::{status as daemon_status, stop as stop_daemon};

/// Public setup already built and installed the binary. Reuse the updater's
/// guarded shutdown/start/verification instead of leaving an old daemon alive.
/// Explicit installation starts the service, including recovery from an
/// interrupted adoption. Ordinary `update` retains its stopped-state policy.
pub fn adopt_installed(home: &Path, socket: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let airc_exe = env::current_exe()?;
    adopt_installed_with_executable(home, &socket, &airc_exe)
}

fn adopt_installed_with_executable(
    home: &Path,
    socket: &Path,
    airc_exe: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = installed_binary_sha(airc_exe).ok_or("Cannot verify installed AIRC build")?;
    let maintenance = airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(home)?;
    maintenance.clear_operator_stop()?;
    if daemon_is_running(socket)? {
        if daemon_build_matches(airc_exe, home, socket, &expected)? {
            println!("daemon: installed build already running.");
            retire_legacy_endpoints(airc_exe, home, socket, &expected)?;
            return Ok(());
        }
        stop_daemon(socket)?;
    }
    restart_daemon(airc_exe, home, socket)?;
    wait_daemon_ready(home, socket)?;
    verify_daemon_build(airc_exe, home, socket, &expected)?;
    retire_legacy_endpoints(airc_exe, home, socket, &expected)?;
    println!("daemon: adopted installed build {expected} (verified).");
    Ok(())
}

fn retire_legacy_endpoints(
    airc_exe: &Path,
    home: &Path,
    canonical: &Path,
    expected: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    for endpoint in crate::update_legacy::verified_endpoints(home, canonical)? {
        stop_daemon(&endpoint)?;
        println!(
            "daemon: retired verified legacy endpoint {}",
            endpoint.display()
        );
    }
    verify_daemon_build(airc_exe, home, canonical, expected)
}

pub fn run_update(
    home: &Path,
    socket: PathBuf,
    revision: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = install_source_dir()?;
    validate_source_checkout(&source)?;
    let airc_exe = env::current_exe()?;
    // Fail before preparation for an unknown owner, but never carry this
    // observation across a build: maintenance re-reads current state and intent.
    daemon_is_running(&socket)?;

    let channel = update_channel();

    // ── The blackout window is the product, not a side effect ──────────────
    //
    // Incident 2026-08-08: a peer's daemon was down ~4 minutes during an
    // `airc update`, and every message sent to that node in the window was
    // LOST — not queued, not replayed. Replay resumes from the RECEIVER's
    // cursor against the RECEIVER's store, so a frame that never reached that
    // store cannot be recovered; the receiver cannot even know it missed one.
    // Generalized: every update costs the grid a coordination blackout on each
    // node as it rolls, and the traffic most likely to be in flight during an
    // update is the traffic coordinating it.
    //
    // Durable store-and-forward (#47) is the other half and is not this fix.
    // This one shrinks the window that makes #47 fire on a SCHEDULE rather
    // than by accident, by taking the daemon down only for what actually
    // requires it — replacing the binary — instead of for the git fetch and
    // the multi-minute rebuild that preceded it.
    //
    // Ordering below, in the order the reasons apply:
    //   1. fetch/checkout — a git op on a separate worktree, no daemon involved
    //   2. nothing-to-do  — return WITHOUT ever stopping the daemon
    //   3. prepare artifact — compile and verify while the node is still on the air
    //   4. stop → install → restart — the genuinely exclusive part
    let installed = installed_binary_sha(&airc_exe);
    let (build_dir, before, after) =
        match prepare_build_source(&source, &channel, revision, installed.as_deref())? {
            BuildSource::Ready(build_dir, before, after) => (build_dir, before, after),
            BuildSource::NothingNewer {
                installed,
                newest_published,
            } => {
                return nothing_newer(
                    (&airc_exe, home, &socket),
                    &channel,
                    &installed,
                    &newest_published,
                )
            }
        };

    // NOTHING TO DO → NO BLACKOUT.
    //
    // This condition already existed and decided only a println: the updater
    // learned the source had not moved, then stopped the daemon, ran the full
    // installer, and restarted anyway — so a node that was already current
    // paid the entire outage for a no-op, on every check. Auto-update runs on
    // a cadence, so those were recurring outages bought with nothing.
    //
    // Both halves are required. `before == after` says the SOURCE did not move
    // this run; it does NOT say the installed binary matches it (#354: a prior
    // install can have failed while the checkout stayed current). The smoke
    // test is what makes skipping safe — unchanged source AND a binary that
    // already reports it means there is genuinely nothing to do.
    if nothing_to_install(&before, &after, || smoke_test_new_binary(&airc_exe, &after)) {
        reconcile_current_daemon(&airc_exe, home, &socket, &after)?;
        println!("Already at {after} on channel {channel}; installed and daemon state verified.");
        return Ok(());
    }
    // The hold protects the build under test on the side that would actually be
    // replaced: ask the installed binary what it is (None = unknown — an old or
    // broken binary being exactly when a hold matters), fall back to the
    // channel's memory of `before`. A target-only comparison let the channel
    // move replace the held build anyway — the 2026-12-01 incident (card
    // 84b6fb9d review).
    let replaced = installed_binary_sha(&airc_exe).unwrap_or(before.clone());
    let hold_path = airc_deploy_hold::hold_path_in(home);
    if let Some(block) = airc_deploy_hold::check_hold_blocking(&hold_path, &replaced, &after)? {
        match block.side {
            airc_deploy_hold::HeldSide::InstalledBuild => println!(
                "Update blocked by active deploy hold — {} is installed and under test (held by {}); this update would replace it",
                block.hold.build, block.hold.holder
            ),
            airc_deploy_hold::HeldSide::TargetBuild => println!(
                "Update blocked by active deploy hold — {after} is under test (held by {})",
                block.hold.holder
            ),
        }
        return Ok(());
    }

    let prepared = crate::update_artifact::PreparedInstall::prepare(
        std::ffi::OsStr::new("bash"),
        &build_dir,
        &after,
        &airc_exe,
    )?;
    let installed = install_prepared_update(&prepared, &airc_exe, home, &socket, &after)?;
    println!(
        "{}",
        update_summary(Some(&installed.previous_build), &before, &after, &channel)
    );
    if installed.daemon_restarted {
        println!("daemon: restarted (build verified).");
    } else {
        println!("daemon: stopped (left stopped).");
    }
    Ok(())
}

/// The release channel this node's updates track — DURABLE per-machine config,
/// never the install checkout's whim. Resolution: `AIRC_UPDATE_CHANNEL` env →
/// `~/.airc/update-channel` file → `"canary"` (the rust-rewrite release branch).
///
/// Why this exists (task #288, incident 2026-08-01): the updater used to build
/// whatever branch the install-source checkout happened to have checked out.
/// On a dev checkout that branch can be a feature branch or a DELETED PR branch
/// — updates then either brick ("couldn't find remote ref …") or silently
/// strand the node off-channel, which is exactly how a peer's daemon misses a
/// committed transport fix for a day. The channel is the node's contract; the
/// checkout is just where the objects live.
pub(crate) const DEFAULT_UPDATE_CHANNEL: &str = "canary";

/// The channel this node contracts to track. `pub(crate)` so `doctor` asks THIS
/// function rather than re-deriving the answer — a second definition of "which
/// channel am I on" is how a node ends up diagnosing itself against a different
/// channel than the one it updates from.
pub(crate) fn update_channel() -> String {
    if let Some(ch) = env::var("AIRC_UPDATE_CHANNEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return ch;
    }
    machine_airc_home()
        .and_then(|d| channel_from_file(&d.join("update-channel")))
        .unwrap_or_else(|| DEFAULT_UPDATE_CHANNEL.to_string())
}

/// Read a channel name from the durable file; `None` on missing/empty/unreadable
/// so the caller falls through to the default. Pure over the path — unit-tested.
fn channel_from_file(path: &Path) -> Option<String> {
    let contents = std::fs::read_to_string(path).ok()?;
    let trimmed = contents.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The per-user `~/.airc` dir (same resolution as the gh guard state) — home for
/// the update channel file and the channel build worktree.
fn machine_airc_home() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".airc"))
}

/// What an update builds from, or that there is nothing to build.
enum BuildSource {
    /// A checkout at the target: its directory, the commit it was at, and the target.
    Ready(PathBuf, String, String),
    /// The installed build is the newest published commit of the channel or past it. An unpinned update never goes
    /// back: an older airc over a store a newer one has migrated is not a state to enter by default.
    NothingNewer {
        installed: String,
        newest_published: String,
    },
}

/// Prepare the directory the update BUILDS from, pinned to the release channel,
/// WITHOUT ever mutating a dev checkout's working tree. Returns
/// [`BuildSource::Ready`] `(build_dir, before_short_sha, after_short_sha)`, where
/// `before == after` is the caller's no-op signal, or [`BuildSource::NothingNewer`]
/// when `installed` is already the newest published build or past it.
///
/// - Checkout already ON the channel branch → fetch + ff-pull in place (the
///   pre-existing fast path, unchanged behavior for `~/.airc/src` installs).
/// - Checkout on ANY other branch, or detached (including a deleted PR branch —
///   the state that bricked `airc update` on 2026-08-01) → build from an
///   airc-owned worktree at `~/.airc/update-worktree` hard-reset to
///   `origin/<channel>`. The dev checkout is only ever `git fetch`ed; its
///   branch, index, and working tree are never touched. The worktree shares the
///   source repo's objects, so no re-clone.
fn prepare_build_source(
    source: &Path,
    channel: &str,
    revision: Option<&str>,
    installed: Option<&str>,
) -> Result<BuildSource, Box<dyn std::error::Error>> {
    if let Some(revision) = revision {
        validate_revision(revision)?;
    }
    run_checked(
        airc_core::process::background("git")
            .arg("-C")
            .arg(source)
            .args(["fetch", "--quiet", "origin", channel]),
        "git fetch (channel)",
    )?;
    let origin_ref = format!("origin/{channel}");
    let target = resolve_update_target(source, &origin_ref, revision)?;
    if let (None, Some(installed)) = (revision, installed) {
        if crate::update_target::at_or_ahead(source, installed, &target) {
            return Ok(BuildSource::NothingNewer {
                installed: installed.to_owned(),
                newest_published: target,
            });
        }
    }
    let branch = git_text(source, ["rev-parse", "--abbrev-ref", "HEAD"])?;
    if branch == channel && revision.is_none() {
        let before = git_text(source, ["rev-parse", "--short", "HEAD"])?;
        // Advance to the ref the fetch above ALREADY resolved, rather than
        // letting a bare `git pull` re-fetch and re-derive what to merge.
        //
        // `git pull --ff-only` with no argument runs its own fetch and then
        // merges whatever `FETCH_HEAD` marks for-merge. When more than one
        // entry carries that mark it aborts with
        //
        //     fatal: Cannot fast-forward to multiple branches.
        //
        // and the node silently stays on its old binary. Observed on the
        // Windows node 2026-08-13: `airc update` printed that line while
        // `git pull --ff-only` run by hand in the same directory succeeded,
        // so the condition depends on the state the preceding explicit fetch
        // leaves behind — which is exactly the kind of dependency a
        // self-update path must not have.
        //
        // `git merge --ff-only origin/<channel>` names its target, so it has
        // no branch to be ambiguous about. It is also strictly less work: the
        // fetch two statements up already did the network round trip, and the
        // bare pull was repeating it.
        run_checked(
            airc_core::process::background("git")
                .arg("-C")
                .arg(source)
                .args(["merge", "--ff-only", "--quiet", &target]),
            "git merge --ff-only (channel)",
        )?;
        // The checkout builds only when it IS the target. One already past it (a pull to a tip whose release is
        // still building) would ask for that tip's missing build: the owned worktree at the target serves instead.
        if git_text(source, ["rev-parse", "HEAD"])? == target {
            let after = git_text(source, ["rev-parse", "--short", "HEAD"])?;
            return Ok(BuildSource::Ready(source.to_path_buf(), before, after));
        }
    }

    let wt = machine_airc_home()
        .ok_or("HOME is not set; cannot place the update worktree")?
        .join("update-worktree");
    let (build_dir, before, after) = prepare_owned_worktree(source, &wt, &target)?;
    Ok(BuildSource::Ready(build_dir, before, after))
}

/// Nothing newer is published: say so, and leave the daemon verified on the build that is installed.
fn nothing_newer(
    daemon: (&Path, &Path, &Path),
    channel: &str,
    installed: &str,
    newest_published: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let (airc_exe, home, socket) = daemon;
    reconcile_current_daemon(airc_exe, home, socket, installed)?;
    println!(
        "Installed build {installed} is the newest published build of {channel} or ahead of it ({newest_published}); nothing to install."
    );
    Ok(())
}

fn validate_revision(revision: &str) -> Result<(), Box<dyn std::error::Error>> {
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("--revision requires an exact 40-character commit SHA".into());
    }
    Ok(())
}

/// A pin selects a channel commit, never an arbitrary ref, tag or Git option.
/// Resolve before touching the owned checkout or entering daemon maintenance.
fn resolve_update_target(
    source: &Path,
    channel_ref: &str,
    revision: Option<&str>,
) -> Result<String, Box<dyn std::error::Error>> {
    let target = match revision {
        Some(revision) => {
            validate_revision(revision)?;
            let commit = format!("{revision}^{{commit}}");
            let target = git_text(source, ["rev-parse", "--verify", &commit])?;
            run_checked(
                airc_core::process::background("git")
                    .arg("-C")
                    .arg(source)
                    .args(["merge-base", "--is-ancestor", &target, channel_ref]),
                "requested revision is not a proven ancestor of the configured channel",
            )?;
            target
        }
        None => {
            let selected = crate::update_target::select(source, channel_ref)?;
            if selected.behind_tip > 0 {
                println!(
                    "{channel_ref} is {} commit(s) ahead of its newest published build; installing {}.",
                    selected.behind_tip, selected.commit
                );
            }
            selected.commit
        }
    };
    Ok(target)
}

fn prepare_owned_worktree(
    source: &Path,
    wt: &Path,
    target: &str,
) -> Result<(PathBuf, String, String), Box<dyn std::error::Error>> {
    if wt.join(".git").exists() {
        // Reuse: `before` is what this node last built from the channel, so the
        // auto path's no-op compare stays meaningful across runs.
        let before = git_text(wt, ["rev-parse", "HEAD"]).unwrap_or_default();
        run_checked(
            airc_core::process::background("git")
                .arg("-C")
                .arg(wt)
                .args(["reset", "--hard", target]),
            "git reset --hard (update worktree)",
        )?;
        let after = git_text(wt, ["rev-parse", "HEAD"])?;
        Ok((wt.to_path_buf(), before, after))
    } else {
        if wt.exists() {
            // Half-created leftover (no .git link) — clear it and drop any stale
            // registration so `worktree add` can't refuse.
            std::fs::remove_dir_all(wt)?;
        }
        let _ = airc_core::process::background("git")
            .arg("-C")
            .arg(source)
            .args(["worktree", "prune"])
            .output();
        let wt_str = wt
            .to_str()
            .ok_or("update worktree path is not valid UTF-8")?
            .to_string();
        run_checked(
            airc_core::process::background("git")
                .arg("-C")
                .arg(source)
                .args(["worktree", "add", "--detach", &wt_str, target]),
            "git worktree add (update worktree)",
        )?;
        let after = git_text(wt, ["rev-parse", "HEAD"])?;
        // Empty `before` ≠ `after` → first channel build always proceeds.
        Ok((wt.to_path_buf(), String::new(), after))
    }
}

/// `airc update --auto` — self-update with a smoke-test and rollback.
///
/// The safe sibling of [`run_update`]: it backs up the live binary,
/// rebuilds, runs the new binary through a smoke-test, and ROLLS BACK to
/// the backup if the new build is broken. So an auto-update can never
/// leave a peer with a binary that compiles-but-doesn't-run.
///
/// Flow: fetch the channel; if source and installed binary are current, leave
/// a stopped daemon stopped or verify the running revision. A reachable stale
/// owner adopts the installed binary without rebuilding. Otherwise prepare a
/// verified artifact, retain the original in an owned transaction directory,
/// stop/install/restart, and smoke-test. Failure restores the original file
/// object without copying over the mapped executable.
///
/// A matching-current daemon must not restart on a no-op update. The old
/// stop-before-compare ordering caused recurring transport blackouts even when
/// nothing changed. Running-build reconciliation is necessary too: a replaced
/// file does not prove an already-running process adopted that file.
///
/// Windows rollback restores the original file object by rename. It must not
/// overwrite the executable from which this updater is still running.
pub fn run_update_auto(
    home: &Path,
    socket: PathBuf,
    revision: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    let source = install_source_dir()?;
    validate_source_checkout(&source)?;
    let airc_exe = env::current_exe()?;
    daemon_is_running(&socket)?;

    let channel = update_channel();
    // Channel-pinned build source: fetch/reset only ever touch the channel
    // worktree (or ff-pull a checkout that IS the channel) — never the running
    // binary and never a dev checkout's working tree.
    let installed = installed_binary_sha(&airc_exe);
    let (build_dir, before, after) =
        match prepare_build_source(&source, &channel, revision, installed.as_deref())? {
            BuildSource::Ready(build_dir, before, after) => (build_dir, before, after),
            BuildSource::NothingNewer {
                installed,
                newest_published,
            } => {
                return nothing_newer(
                    (&airc_exe, home, &socket),
                    &channel,
                    &installed,
                    &newest_published,
                )
            }
        };

    // BOTH halves, same as `airc update` (#354): unchanged SOURCE alone does not
    // mean the INSTALLED binary is current — a prior install can have failed or
    // been interrupted while the checkout stayed at the channel head. Astra,
    // 2026-09-15: `airc doctor` reported installed bef90b65 vs channel badefb6f
    // while `update --auto` said "Already at badefb6 — nothing to auto-update"
    // and left the stale daemon running on every cadence. The smoke test asks
    // the binary on disk what it is; only its answer makes skipping safe.
    if nothing_to_install(&before, &after, || smoke_test_new_binary(&airc_exe, &after)) {
        // The installed file is current; preserve a matching or stopped owner
        // and adopt only a reachable stale owner under maintenance.
        reconcile_current_daemon(&airc_exe, home, &socket, &after)?;
        println!("Already at {after} on channel {channel}; installed and daemon state verified.");
        return Ok(());
    }
    if before == after {
        println!(
            "Source is at {after} on channel {channel} but the installed binary does not report it — reinstalling."
        );
    }
    // The hold protects the build under test on the side that would actually be
    // replaced: ask the installed binary what it is (None = unknown), fall back
    // to the channel's memory of `before`. Target-only comparison let the
    // channel move replace the held build anyway — the incident this crate
    // exists for (card 84b6fb9d review).
    let replaced = installed_binary_sha(&airc_exe).unwrap_or(before.clone());
    let hold_path = airc_deploy_hold::hold_path_in(home);
    if let Some(block) = airc_deploy_hold::check_hold_blocking(&hold_path, &replaced, &after)? {
        match block.side {
            airc_deploy_hold::HeldSide::InstalledBuild => println!(
                "Auto-update blocked by active deploy hold — {} is installed and under test (held by {}); this update would replace it",
                block.hold.build, block.hold.holder
            ),
            airc_deploy_hold::HeldSide::TargetBuild => println!(
                "Auto-update blocked by active deploy hold — {after} is under test (held by {})",
                block.hold.holder
            ),
        }
        return Ok(());
    }

    let prepared = crate::update_artifact::PreparedInstall::prepare(
        std::ffi::OsStr::new("bash"),
        &build_dir,
        &after,
        &airc_exe,
    )?;
    let installed = install_prepared_update(&prepared, &airc_exe, home, &socket, &after)?;
    println!(
        "Auto-updated: {} -> {after} (binary verified; previous file at {}).",
        installed.previous_build,
        installed.previous_path.display()
    );
    if installed.daemon_restarted {
        println!("daemon: restarted (build verified).");
    } else {
        println!("daemon: stopped (left stopped).");
    }
    Ok(())
}

/// Failed update with a verified restored transport owner. Only an internal
/// owned session may use this typed outcome to preserve children on failure.
#[derive(Debug)]
struct RecoveredUpdateFailure(String);
impl std::fmt::Display for RecoveredUpdateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for RecoveredUpdateFailure {}
#[cfg(any(windows, test))]
pub(crate) fn restored_runtime_verified(error: &(dyn std::error::Error + 'static)) -> bool {
    error.downcast_ref::<RecoveredUpdateFailure>().is_some()
}

struct InstalledUpdate {
    previous_build: String,
    previous_path: PathBuf,
    daemon_restarted: bool,
}

/// Both public update modes publish the same verified artifact transaction.
/// Preparation remains outside the maintenance window; intentionally stopped
/// daemons stay stopped. A failed publication restores and verifies the owned
/// original before reporting the original installer failure.
fn install_prepared_update(
    prepared: &crate::update_artifact::PreparedInstall,
    airc_exe: &Path,
    home: &Path,
    socket: &Path,
    expected: &str,
) -> Result<InstalledUpdate, Box<dyn std::error::Error>> {
    let maintenance = airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(home)?;
    // Preparation can outlive an operator stop or resume. Decide from current
    // owner state only after acquiring maintenance, and retain that guard
    // through publication and recovery so no newer intent can be overwritten.
    let operator_stopped = maintenance.operator_stopped()?;
    let daemon_was_running = daemon_is_running(socket)?;
    let restart_owner = daemon_was_running && !operator_stopped;

    let previous_build = installed_binary_sha(airc_exe)
        .ok_or("cannot verify current binary before update; nothing displaced")?;
    let mut swap = None;
    let mut stopped = false;
    let installed = prepared.install_after(|| {
        if daemon_was_running {
            stop_daemon(socket)?;
            stopped = true;
        }
        swap = Some(crate::update_rollback::BinarySwap::displace(
            airc_exe,
            prepared.artifact(),
        )?);
        Ok(())
    });
    let Some(swap) = swap else {
        // A failed stop or displacement did not publish a candidate. Do not
        // overwrite the original with a backup or act on an unknown owner.
        if stopped && restart_owner {
            if let Err(ref failure) = installed {
                restart_daemon(airc_exe, home, socket).map_err(|error|
                    format!("update failed before displacement ({failure}); original daemon restart failed: {error}"))?;
                wait_daemon_ready(home, socket)
                    .and_then(|()| verify_daemon_build(airc_exe, home, socket, &previous_build))
                    .map_err(|error| format!("update failed before displacement ({failure}); original daemon recovery verification failed: {error}"))?;
                return Err(Box::new(RecoveredUpdateFailure(format!(
                    "update failed before displacement ({failure}); original daemon restored and verified"
                ))));
            }
        }
        installed?;
        return Err("installer returned without an owned binary transaction".into());
    };

    let failure = match installed {
        Err(error) => Some(format!("installer failed: {error}")),
        Ok(()) if !smoke_test_new_binary(airc_exe, expected) => Some(format!(
            "installed binary does not run and report expected build {expected}"
        )),
        Ok(()) => None,
    };
    if let Some(failure) = failure {
        eprintln!("Update failed ({failure}); restoring the owned previous binary.");
        swap.rollback().map_err(|error| {
            format!(
            "update failed ({failure}); rollback failed ({error}); previous binary retained at {}",
            swap.previous().display()
        )
        })?;
        if !smoke_test_new_binary(airc_exe, &previous_build) {
            return Err(format!("update failed ({failure}); original file restored but build {previous_build} could not be verified").into());
        }
        if restart_owner {
            restart_daemon(airc_exe, home, socket).map_err(|error| format!(
                "update failed ({failure}); original build restored, but daemon restart failed: {error}"
            ))?;
            wait_daemon_ready(home, socket)
                .and_then(|()| verify_daemon_build(airc_exe, home, socket, &previous_build))
                .map_err(|error| format!("update failed ({failure}); original build restored, but daemon recovery verification failed: {error}"))?;
            return Err(Box::new(RecoveredUpdateFailure(format!(
                "update failed ({failure}); previous binary {previous_build} and daemon restored and verified"
            ))));
        }
        return Err(format!(
            "update failed ({failure}); previous binary {previous_build} restored and verified"
        )
        .into());
    }

    if restart_owner {
        restart_daemon(airc_exe, home, socket)?;
        wait_daemon_ready(home, socket)?;
        verify_daemon_build(airc_exe, home, socket, expected)?;
    }
    Ok(InstalledUpdate {
        previous_build,
        previous_path: swap.previous().to_owned(),
        daemon_restarted: restart_owner,
    })
}

/// THE skip rule, one place for `airc update` and `airc update --auto` (#354, and
/// its 2026-09-15 recurrence on the `--auto` path): an update is a no-op only when
/// the SOURCE did not move this run AND the INSTALLED binary already reports that
/// sha. `installed_reports_after` is asked only when the source is unchanged (it
/// runs the binary), never on a real update.
fn nothing_to_install(
    before: &str,
    after: &str,
    installed_reports_after: impl FnOnce() -> bool,
) -> bool {
    before == after && installed_reports_after()
}

/// Run the freshly-installed binary's `version` and confirm it reports
/// the `expected_short` SHA we just pulled — proof the new binary RUNS
/// and is the build we intended. Any failure (won't run, wrong/old SHA,
/// unparseable) returns false → the caller rolls back.
fn smoke_test_new_binary(airc_exe: &Path, expected_short: &str) -> bool {
    let Ok(output) = airc_core::process::background(airc_exe)
        .arg("version")
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_build_sha(&stdout) {
        Some(sha) => smoke_sha_matches(&sha, expected_short),
        None => false,
    }
}

/// The SHA the CURRENTLY INSTALLED binary reports, read by running it. `None`
/// when it won't run or predates the `build:` banner — an old binary being
/// exactly the case where an update matters most, so callers must treat `None`
/// as "unknown", never as "unchanged".
fn installed_binary_sha(airc_exe: &Path) -> Option<String> {
    let output = airc_core::process::background(airc_exe)
        .arg("version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_build_sha(&String::from_utf8_lossy(&output.stdout))
}

/// The one line the operator reads. Speaks about the BINARY; mentions the
/// checkout only when it is the thing that did not move.
///
/// `binary_before` is `None` when the old binary could not report its SHA. That
/// is NOT "unchanged" — an unreportable binary is precisely the stale one — so
/// it renders as an installed-at statement rather than an "Already at" that
/// would claim a no-op we cannot substantiate.
///
/// Pure — unit-tested.
fn update_summary(
    binary_before: Option<&str>,
    source_before: &str,
    after: &str,
    channel: &str,
) -> String {
    match binary_before {
        Some(b) if smoke_sha_matches(b, after) => {
            // Binary already correct. Say whether the checkout moved under it,
            // because "nothing to do" and "the source advanced but the binary
            // was already built from it" are different facts to an operator
            // debugging a stale node.
            if source_before == after {
                format!("Already at {after} on channel {channel} (binary and source current).")
            } else {
                format!(
                    "Already at {after} on channel {channel} (binary current; source {source_before} -> {after})."
                )
            }
        }
        Some(b) => format!("Updated ({channel}): binary {b} -> {after}"),
        None => format!(
            "Installed ({channel}): binary now {after} (previous build unknown — it could not report one)"
        ),
    }
}

/// Parse the build SHA from `airc version` output (the token after the
/// `build:` label). Pure — unit-tested.
fn parse_build_sha(version_stdout: &str) -> Option<String> {
    for line in version_stdout.lines() {
        if let Some(rest) = line.trim().strip_prefix("build:") {
            return rest.split_whitespace().next().map(|s| s.to_string());
        }
    }
    None
}

/// Whether the installed binary's SHA matches the pulled short SHA.
/// Tolerant of differing short-SHA lengths (git `--short` vs the version
/// banner's 12-char form) via a prefix match either direction.
fn smoke_sha_matches(installed_sha: &str, expected_short: &str) -> bool {
    !installed_sha.is_empty()
        && !expected_short.is_empty()
        && (installed_sha.starts_with(expected_short) || expected_short.starts_with(installed_sha))
}

fn daemon_is_running(socket: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    Ok(daemon_status(socket)?.is_some())
}

/// A current installed file can coexist with an older running owner. Observe
/// again under maintenance before acting; a deliberately stopped owner stays
/// stopped, and a matching owner never pays a restart blackout.
fn reconcile_current_daemon(
    airc_exe: &Path,
    home: &Path,
    socket: &Path,
    expected: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let maintenance = airc_lib::daemon_lifecycle::DaemonLifecycleGuard::maintenance(home)?;
    let operator_stopped = maintenance.operator_stopped()?;
    if !daemon_is_running(socket)? {
        println!("daemon: stopped (left stopped).");
        return Ok(());
    }
    if operator_stopped {
        stop_daemon(socket)?;
        println!("daemon: stopped (operator stop retained).");
        return Ok(());
    }
    verify_daemon_build(airc_exe, home, socket, expected)?;
    println!("daemon: running build {expected} verified.");
    Ok(())
}

fn restart_daemon(
    airc_exe: &Path,
    home: &Path,
    socket: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    spawn_restarted_daemon(
        daemon_command(airc_exe, home, "daemon", socket),
        &airc_lib::daemon_log_path(home),
    )
}

fn spawn_restarted_daemon(command: Command, log: &Path) -> Result<(), Box<dyn std::error::Error>> {
    crate::daemon_drain::spawn(command, log)?;
    Ok(())
}

fn wait_daemon_ready(home: &Path, socket: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // what this catches: the same cold-start-too-short bug #1211 fixed
    // for `ensure_daemon_running` (5s → 20s). A freshly rebuilt daemon
    // re-runs SQLite migrations + identity load + substrate `Airc::open`
    // on boot before it binds its IPC socket; on a cold/slow machine
    // that exceeds 5s, so `airc update` reported "daemon did not become
    // ready" even though the daemon came up moments later — leaving the
    // node on the OLD build. 20s comfortably covers a cold boot while
    // still surfacing a genuinely dead daemon.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if daemon_is_running(socket)? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "daemon did not become ready after update: {}",
                home.display()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn daemon_command(airc_exe: &Path, home: &Path, subcommand: &str, socket: &Path) -> Command {
    // THE SECOND SPAWN SITE. `commands.rs::ensure_daemon_running` was fixed to
    // start the daemon under the home that OWNS the socket; this one was not,
    // and it is the path `airc update` uses to bring the daemon back after
    // replacing the binary.
    //
    // Measured immediately after the ownership guard landed on canary, running
    // `airc update` from a git-project scope:
    //
    //   Updated (canary): binary f5976b4 -> 6294c35
    //   airc: daemon did not become ready after update:
    //     \\?\C:\Users\joelt\development\continuum\.airc
    //
    // The guard did its job — that IS a foreign scope for the machine-account
    // socket — and the node went dark, because the updater had spawned the
    // daemon with the caller's project home. So updating from a project
    // directory took the node OFF the mesh, which is the failure the guard
    // exists to prevent, arriving through the door the guard could not watch.
    // Reproduced independently on the M5 twice within the hour, and it took
    // the SOS fallback down with it — the fallback rides this daemon.
    //
    // One rule, and now ONE IMPLEMENTATION of it: both spawn sites delegate to
    // `airc_lib::daemon_command`. Fixing it at both sites rather than relaxing
    // the guard — a guard that has to be weakened to accommodate a caller is a
    // guard that will be weakened again — and then removing the duplication
    // that let one site drift from the other in the first place.
    airc_lib::daemon_command(airc_exe, home, subcommand, socket)
}

pub(crate) fn install_source_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
    if let Some(path) = env::var_os("AIRC_DIR").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .ok_or("HOME is not set; cannot resolve the airc install source")?;
    let home = PathBuf::from(home);
    // install.sh / install.ps1 record the dir they actually installed
    // FROM in this marker. install.sh's _default_clone_dir installs from a
    // dev checkout (e.g. ~/work/airc) when run inside one — and
    // rust-rewrite currently ships ONLY as a dev checkout (no release
    // channel yet) — so the source is frequently NOT ~/.airc/src. Without
    // the marker, `airc update` died with "No git checkout at
    // ~/.airc/src" for every dev-checkout install (caught live
    // 2026-06-13). Honor the marker before falling back to the default.
    if let Some(recorded) = read_install_source_marker(&home) {
        return Ok(recorded);
    }
    Ok(home.join(".airc").join("src"))
}

/// Read the path recorded in `~/.airc/install-source`, if present and
/// non-empty. Returns `None` on any read error or blank content so the
/// caller falls back to the default location.
fn read_install_source_marker(home: &Path) -> Option<PathBuf> {
    let marker = home.join(".airc").join("install-source");
    let contents = std::fs::read_to_string(&marker).ok()?;
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(PathBuf::from(trimmed))
}

fn validate_source_checkout(source: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if !source.join(".git").exists() {
        return Err(format!(
            "No git checkout at {}. Reinstall airc from the install script.",
            source.display()
        )
        .into());
    }
    if !source.join("install.sh").is_file() {
        return Err(format!(
            "install source {} is missing install.sh; reinstall airc from the install script",
            source.display()
        )
        .into());
    }
    Ok(())
}

/// Confirm the running daemon is the build we just installed — and if it is
/// not, HEAL it rather than reporting a problem to a human.
///
/// `wait_daemon_ready` proves *a* daemon answers. It does not prove it is the
/// daemon we just built. A process that survived `stop_daemon` answers IPC
/// perfectly, so "daemon: restarted." was true and useless. That is the exact
/// drift `doctor.rs::check_daemon_build` was written for — after it went
/// undetected on a live node for hours — and it only runs under
/// `doctor --health`, which update never invokes.
///
/// Fail-loud is not the goal here. Per the self-healing mandate (#288, "heal
/// through flux and updates autonomously — no human ever runs the fix"), a
/// deploy path that *detects* staleness and hands it back to an operator has
/// only moved the work. The remedy for a stale daemon is known, safe, and
/// idempotent — stop it and start it again — so we do that ourselves, once.
///
/// Only when the second attempt ALSO comes back stale do we stop and say so,
/// naming both shas and what was already tried. One retry, not a loop: a
/// daemon that ignores two clean restarts has something wrong that another
/// restart will not fix, and hiding that behind retries is how a brittle
/// system looks healthy right up until it doesn't.
fn verify_daemon_build(
    airc_exe: &Path,
    home: &Path,
    socket: &Path,
    expected: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if daemon_build_matches(airc_exe, home, socket, expected)? {
        return Ok(());
    }

    eprintln!(
        "⚠ the daemon came back on a build that is not {expected} — restarting it \
         once more before reporting anything (a process that survived the stop \
         answers IPC just fine)."
    );
    stop_daemon(socket)?;
    restart_daemon(airc_exe, home, socket)?;
    wait_daemon_ready(home, socket)?;

    if daemon_build_matches(airc_exe, home, socket, expected)? {
        eprintln!("✓ self-healed: the daemon is now running {expected}.");
        return Ok(());
    }

    Err(format!(
        "the running daemon is NOT the build that was just installed ({expected}), \
         and a second clean restart did not change that. The binary on disk is \
         correct — something is holding an old daemon process alive. Check for a \
         stray `airc` process that did not exit, then `airc stop` and `airc join` \
         to re-establish the transport owner. Reporting rather than retrying \
         further: two restarts that both fail is not a timing problem."
    )
    .into())
}

/// IPC observation failures are errors, not stale-build signals authorizing
/// a restart. A reachable owner predating revision metadata needs adoption.
fn daemon_build_matches(
    _airc_exe: &Path,
    _home: &Path,
    socket: &Path,
    expected: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let status = daemon_status(socket)?.ok_or("daemon disappeared during build verification")?;
    // Older reachable daemons predate build metadata. They need adoption too;
    // unlike an IPC failure, a valid status response proves an owner exists.
    Ok(status
        .build_commit
        .as_deref()
        .is_some_and(|sha| smoke_sha_matches(sha, expected)))
}

fn git_text<const N: usize>(
    source: &Path,
    args: [&str; N],
) -> Result<String, Box<dyn std::error::Error>> {
    let output = airc_core::process::background("git")
        .arg("-C")
        .arg(source)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(command_error("git", &output).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn run_checked(
    command: &mut Command,
    label: &'static str,
) -> Result<(), Box<dyn std::error::Error>> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    Err(command_error(label, &output).into())
}

fn command_error(label: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit status {}", output.status)
    };
    format!("{label} failed: {detail}")
}

/// Take a deploy hold on the given build SHA. Writes the hold file inside the
/// given airc home with a default duration of 24 hours — and says where, so an
/// operator never believes a hold was taken when none was (review item 1).
pub fn take_deploy_hold(home: &Path, build: &str) -> Result<(), Box<dyn std::error::Error>> {
    let hold_path = airc_deploy_hold::hold_path_in(home);
    // Try to get the current identity name from the home directory
    let identity_name = resolve_identity_name(home).unwrap_or_else(|| "unknown".to_string());
    airc_deploy_hold::take_hold(&hold_path, build.to_string(), identity_name, 24 * 3600)?;
    println!(
        "Deploy hold taken: {build} (expires in 24h) at {}",
        hold_path.display()
    );
    Ok(())
}

/// Release any active deploy hold by deleting the hold file — and say what was
/// released, or that there was nothing to release. An unreadable hold is still
/// a file the operator wants gone: it is removed and named as corrupt (review
/// item 2), not surfaced as an error.
pub fn release_deploy_hold(home: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let hold_path = airc_deploy_hold::hold_path_in(home);
    match airc_deploy_hold::read_hold(&hold_path) {
        Ok(Some(hold)) => {
            airc_deploy_hold::release_hold(&hold_path)?;
            println!(
                "Deploy hold released: {} (held by {})",
                hold.build, hold.holder
            );
        }
        Ok(None) => println!(
            "No active deploy hold to release at {}",
            hold_path.display()
        ),
        Err(airc_deploy_hold::HoldError::InvalidFormat(reason)) => {
            airc_deploy_hold::release_hold(&hold_path)?;
            println!(
                "Removed an unreadable deploy hold at {} ({reason})",
                hold_path.display()
            );
        }
        Err(other) => return Err(other.into()),
    }
    Ok(())
}

/// Resolve the current identity name from the home directory.
pub fn resolve_identity_name(home: &Path) -> Option<String> {
    // Try reading from identity.json if it exists
    let identity_file = home.join("identity.json");
    if identity_file.exists() {
        if let Ok(contents) = std::fs::read_to_string(&identity_file) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&contents) {
                if let Some(name) = val.get("name").and_then(|v| v.as_str()) {
                    return Some(name.to_string());
                }
            }
        }
    }
    // Fallback to username
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
}
#[cfg(test)]
mod tests {
    #[test]
    fn published_revision_pin_survives_a_newer_channel_tip_without_mutating_source() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let worktree = temp.path().join("update-worktree");
        std::fs::create_dir(&source).unwrap();
        let git = |args: &[&str]| {
            let output = airc_core::process::background("git")
                .arg("-C")
                .arg(&source)
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-b", "canary"]);
        git(&["commit", "--allow-empty", "-m", "published"]);
        let published = git(&["rev-parse", "HEAD"]);
        git(&["commit", "--allow-empty", "-m", "publication pending"]);
        let tip = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/canary", &tip]);
        std::fs::write(source.join("owner-work"), "preserve").unwrap();

        let target =
            super::resolve_update_target(&source, "origin/canary", Some(&published)).unwrap();
        let (_, _, after) = super::prepare_owned_worktree(&source, &worktree, &target).unwrap();
        assert!(published.starts_with(&after));
        assert_eq!(git(&["rev-parse", "HEAD"]), tip);
        assert_eq!(
            std::fs::read_to_string(source.join("owner-work")).unwrap(),
            "preserve"
        );
        let (_, before, again) =
            super::prepare_owned_worktree(&source, &worktree, &target).unwrap();
        assert_eq!(before, again);
        // An unpinned update takes the newest PUBLISHED commit: the tip only once its release exists.
        let origin = source.to_string_lossy().into_owned();
        git(&["remote", "add", "origin", &origin]);
        assert!(super::resolve_update_target(&source, "origin/canary", None).is_err());
        git(&["tag", &format!("canary-{published}"), &published]);
        assert_eq!(
            super::resolve_update_target(&source, "origin/canary", None).unwrap(),
            published
        );
        // what this catches (Cormac on #1779): a node built from source at the tip is NEWER than the newest published
        // build; an unpinned update must leave it alone, never take it back to the published parent. A node behind
        // the published commit, or one whose build this checkout does not know, is not held back.
        assert!(crate::update_target::at_or_ahead(
            &source,
            &tip[..12],
            &published
        ));
        assert!(crate::update_target::at_or_ahead(
            &source, &published, &published
        ));
        assert!(!crate::update_target::at_or_ahead(
            &source, &published, &tip
        ));
        assert!(!crate::update_target::at_or_ahead(
            &source,
            "9999999999999999999999999999999999999999",
            &published
        ));
        let building = super::prepare_build_source(&source, "canary", None, Some(&tip[..12]));
        assert!(matches!(
            building,
            Ok(super::BuildSource::NothingNewer { .. })
        ));
        git(&["tag", &format!("canary-{tip}"), &tip]);
        assert_eq!(
            super::resolve_update_target(&source, "origin/canary", None).unwrap(),
            tip
        );

        git(&["checkout", "--orphan", "unrelated"]);
        git(&["commit", "--allow-empty", "-m", "not channel history"]);
        let unrelated = git(&["rev-parse", "HEAD"]);
        assert!(super::resolve_update_target(&source, "origin/canary", Some(&unrelated)).is_err());
        for invalid in [
            "HEAD",
            "--help",
            "abc1234",
            "0000000000000000000000000000000000000000",
        ] {
            assert!(super::resolve_update_target(&source, "origin/canary", Some(invalid)).is_err());
        }
        assert_eq!(
            super::git_text(&worktree, ["rev-parse", "HEAD"]).unwrap(),
            published
        );
    }

    #[test]
    fn update_revision_is_explicit_and_cannot_mix_with_adopt_installed() {
        use clap::Parser;
        let sha = "1234567890123456789012345678901234567890";
        for args in [
            vec!["airc", "update", "--revision", sha],
            vec!["airc", "update", "--auto", "--revision", sha],
        ] {
            let cli = crate::cli::Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, crate::cli::Command::Update { revision: Some(value), .. } if value == sha)
            );
        }
        assert!(crate::cli::Cli::try_parse_from([
            "airc",
            "update",
            "--adopt-installed",
            "--revision",
            sha
        ])
        .is_err());
    }

    #[test]
    fn restored_owner_handoff_requires_typed_verified_failure() {
        let error =
            super::RecoveredUpdateFailure("installer failed; daemon restored and verified".into());
        assert!(super::restored_runtime_verified(&error));
        assert_eq!(
            error.to_string(),
            "installer failed; daemon restored and verified"
        );
        let unverified: Box<dyn std::error::Error> = "daemon restored and verified".into();
        assert!(!super::restored_runtime_verified(unverified.as_ref()));
    }

    use super::*;

    #[test]
    fn restarted_daemon_does_not_hold_updater_output_open() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::mpsc;

        const MODE: &str = "AIRC_UPDATE_CAPTURE_FIXTURE_MODE";
        const FIXTURE_HOME: &str = "AIRC_UPDATE_CAPTURE_FIXTURE_HOME";
        const ADDRESS: &str = "AIRC_UPDATE_CAPTURE_FIXTURE_ADDRESS";
        const TEST: &str =
            "update_commands::tests::restarted_daemon_does_not_hold_updater_output_open";

        if env::var(MODE).as_deref() == Ok("daemon") {
            #[cfg(windows)]
            {
                assert!(env::var_os("CAMBRIAN_INSTALL_ELEVATION").is_none());
                assert!(env::var_os("AIRC_UPDATE_SESSION_OWNER").is_none());
            }
            assert_eq!(env::var("GH_TOKEN").as_deref(), Ok("fixture-daemon-token"));
            println!("fixture daemon stdout");
            eprintln!("fixture daemon stderr");
            std::io::stdout().flush().unwrap();
            std::io::stderr().flush().unwrap();
            let mut stream = TcpStream::connect(env::var(ADDRESS).unwrap()).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(15)))
                .unwrap();
            std::fs::write(
                Path::new(&env::var(FIXTURE_HOME).unwrap()).join("fixture.pid"),
                std::process::id().to_string(),
            )
            .unwrap();
            stream.write_all(b"R").unwrap();
            let mut command = [0];
            stream.read_exact(&mut command).unwrap();
            assert_eq!(command, *b"P");
            stream.write_all(b"p").unwrap();
            stream.read_exact(&mut command).unwrap();
            assert_eq!(command, *b"Q");
            stream.write_all(b"q").unwrap();
            return;
        }

        if env::var(MODE).as_deref() == Ok("launcher") {
            let mut command = airc_core::process::background(env::current_exe().unwrap());
            command
                .args(["--exact", TEST, "--nocapture"])
                .env(MODE, "daemon");
            let log = Path::new(&env::var(FIXTURE_HOME).unwrap()).join(airc_core::daemon_log::FILE);
            spawn_restarted_daemon(command, &log).unwrap();
            // Detachment changes only the runtime child's environment. The
            // installer retains its authority through publication/recovery.
            assert_eq!(
                env::var("CAMBRIAN_INSTALL_ELEVATION").as_deref(),
                Ok("fixture-session")
            );
            assert_eq!(
                env::var("AIRC_UPDATE_SESSION_OWNER").as_deref(),
                Ok("fixture-owner")
            );
            println!("fixture updater stdout");
            eprintln!("fixture updater stderr");
            return;
        }

        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut launcher = airc_core::process::background(env::current_exe().unwrap());
        launcher
            .args(["--exact", TEST, "--nocapture"])
            .env(MODE, "launcher")
            .env("CAMBRIAN_INSTALL_ELEVATION", "fixture-session")
            .env("AIRC_UPDATE_SESSION_OWNER", "fixture-owner")
            .env(FIXTURE_HOME, home.path())
            .env(ADDRESS, listener.local_addr().unwrap().to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // Hermetic credential: Windows exercises inherited env; Unix exercises
        // keyring extraction via an isolated gh stub, never the real keychain.
        launcher
            .env_remove("GITHUB_TOKEN")
            .env_remove("AIRC_NO_GH_TOKEN_INJECT");
        #[cfg(windows)]
        launcher.env("GH_TOKEN", "fixture-daemon-token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let gh = home.path().join("gh");
            std::fs::write(&gh, "#!/bin/sh\nprintf 'fixture-daemon-token\\n'\n").unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            launcher.env_remove("GH_TOKEN").env("AIRC_GH_BIN", gh);
        }
        let child = launcher.spawn().unwrap();
        let (output_tx, output_rx) = mpsc::channel();
        let collector = std::thread::spawn(move || {
            output_tx.send(child.wait_with_output()).unwrap();
        });
        // A hang guard on the fixture's START, not part of the claim (the claim is the EOF-
        // while-alive assertion below, which stays strict). The fixture re-executes this test
        // binary twice, and macOS can stall a freshly linked binary's launch: measured on
        // IntelMac 2026-10-19 under a full suite, the connect took 72,702 ms and 73,964 ms, with
        // the child sampled at `_dyld_start` (card 30d53b1b). 10 s failed every first run after
        // a rebuild. 180 s is ~2.4x the worst measured stall; a fixture that never starts still
        // fails here.
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut control = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        // The fixture daemon's own output is the evidence: on IntelMac under
                        // full-suite load it sat at _dyld_start past this deadline (card f4703abe).
                        let log = std::fs::read_to_string(home.path().join("airc-daemon.log"))
                            .unwrap_or_else(|error| format!("<no daemon log: {error}>"));
                        panic!("fixture daemon did not connect; its log:\n{log}");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture listener failed: {error}"),
            }
        };
        control.set_nonblocking(false).unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut response = [0];
        control.read_exact(&mut response).unwrap();
        assert_eq!(response, *b"R");
        #[cfg(windows)]
        let daemon_exit =
            crate::update_shutdown::DaemonExit::capture(&home.path().join("fixture.pid")).unwrap();
        let output = output_rx.recv_timeout(Duration::from_secs(5));
        // Prove the daemon is alive AFTER the caller's output should reach EOF.
        // Release this fixture before asserting EOF, including the broken path.
        control.write_all(b"P").unwrap();
        control.read_exact(&mut response).unwrap();
        assert_eq!(response, *b"p");
        control.write_all(b"Q").unwrap();
        control.read_exact(&mut response).unwrap();
        assert_eq!(response, *b"q");
        #[cfg(windows)]
        daemon_exit.wait(Duration::from_secs(10)).unwrap();
        collector.join().unwrap();
        let output = output
            .expect("updater output must close while its daemon remains alive")
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("fixture updater stdout"));
        assert!(String::from_utf8_lossy(&output.stderr).contains("fixture updater stderr"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("fixture daemon stdout"));
        let log = std::fs::read_to_string(home.path().join("airc-daemon.log")).unwrap();
        assert!(log.contains("fixture daemon stdout") && log.contains("fixture daemon stderr"));
    }

    /// what this catches (#354): the exact live shape that motivated wiring
    /// the smoke-test into the MANUAL update path. On 2026-08-07 a peer's
    /// source resolved to one commit while the binary on PATH still reported
    /// an older one, and `airc update` printed a success line anyway.
    ///
    /// The existing `smoke_sha_matches` tests cover the tolerant-prefix
    /// direction (a successful update must not read as a failure). This covers
    /// the other one: a genuinely stale binary must NOT slip through on a
    /// prefix coincidence, and an unparsed/empty value must never vacuously
    /// satisfy the check — a verification that passes on missing evidence is
    /// worse than none.
    #[test]
    fn a_stale_binary_does_not_satisfy_the_commit_the_source_reached() {
        assert!(!smoke_sha_matches("1e2f424aaaaa", "35d40b1"));
        assert!(!smoke_sha_matches("", "35d40b1"));
        assert!(!smoke_sha_matches("35d40b1468ee", ""));
    }

    // what this catches (#288 pin-to-channel): the durable channel file wins over
    // the default, and missing/empty files fall through to "canary" — the update
    // must NEVER derive its ref from the checkout's current branch again (the
    // deleted-PR-branch brick + off-channel-strand incident, 2026-08-01).
    #[test]
    fn channel_file_wins_missing_or_empty_falls_to_default() {
        let dir = std::env::temp_dir().join(format!("airc-chan-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("update-channel");

        std::fs::write(&file, "release-2\n").unwrap();
        assert_eq!(channel_from_file(&file).as_deref(), Some("release-2"));

        std::fs::write(&file, "   \n").unwrap();
        assert_eq!(channel_from_file(&file), None, "blank file falls through");

        let _ = std::fs::remove_file(&file);
        assert_eq!(channel_from_file(&file), None, "missing file falls through");
        assert_eq!(DEFAULT_UPDATE_CHANNEL, "canary");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_source_prefers_airc_dir() {
        temp_env::with_vars(
            [
                ("AIRC_DIR", Some("/tmp/custom-airc")),
                ("HOME", Some("/tmp/home")),
            ],
            || {
                assert_eq!(
                    install_source_dir().unwrap(),
                    PathBuf::from("/tmp/custom-airc")
                );
            },
        );
    }

    #[test]
    fn install_source_defaults_to_home_airc_src() {
        temp_env::with_vars(
            [
                ("AIRC_DIR", None::<&str>),
                ("HOME", Some("/tmp/home")),
                ("USERPROFILE", Some("/tmp/userprofile")),
            ],
            || {
                assert_eq!(
                    install_source_dir().unwrap(),
                    PathBuf::from("/tmp/home/.airc/src")
                );
            },
        );
    }

    #[test]
    fn install_source_reads_marker_when_no_env() {
        // what this catches: airc update finding a dev-checkout install
        // source recorded by install.sh, instead of dying on ~/.airc/src
        // (regression for the 2026-06-13 "No git checkout" dev-install bug).
        let temp = tempfile::TempDir::new().unwrap();
        let airc = temp.path().join(".airc");
        std::fs::create_dir_all(&airc).unwrap();
        std::fs::write(airc.join("install-source"), "/opt/dev/airc\n").unwrap();
        temp_env::with_vars(
            [
                ("AIRC_DIR", None::<&str>),
                ("HOME", Some(temp.path().to_str().unwrap())),
                ("USERPROFILE", None::<&str>),
            ],
            || {
                assert_eq!(
                    install_source_dir().unwrap(),
                    PathBuf::from("/opt/dev/airc")
                );
            },
        );
    }

    #[test]
    fn install_source_airc_dir_beats_marker() {
        // what this catches: explicit AIRC_DIR must still win over a
        // recorded marker (precedence order regression).
        let temp = tempfile::TempDir::new().unwrap();
        let airc = temp.path().join(".airc");
        std::fs::create_dir_all(&airc).unwrap();
        std::fs::write(airc.join("install-source"), "/opt/dev/airc\n").unwrap();
        temp_env::with_vars(
            [
                ("AIRC_DIR", Some("/explicit/override")),
                ("HOME", Some(temp.path().to_str().unwrap())),
            ],
            || {
                assert_eq!(
                    install_source_dir().unwrap(),
                    PathBuf::from("/explicit/override")
                );
            },
        );
    }

    #[test]
    fn install_source_blank_marker_falls_back_to_default() {
        // what this catches: a blank/whitespace marker must not resolve to
        // an empty path; fall through to ~/.airc/src.
        let temp = tempfile::TempDir::new().unwrap();
        let airc = temp.path().join(".airc");
        std::fs::create_dir_all(&airc).unwrap();
        std::fs::write(airc.join("install-source"), "  \n").unwrap();
        temp_env::with_vars(
            [
                ("AIRC_DIR", None::<&str>),
                ("HOME", Some(temp.path().to_str().unwrap())),
                ("USERPROFILE", None::<&str>),
            ],
            || {
                assert_eq!(
                    install_source_dir().unwrap(),
                    temp.path().join(".airc").join("src")
                );
            },
        );
    }

    #[test]
    fn validate_source_requires_git_checkout() {
        let temp = tempfile::TempDir::new().unwrap();
        let error = validate_source_checkout(temp.path())
            .unwrap_err()
            .to_string();
        assert!(error.contains("No git checkout"));
    }

    /// what this catches (2026-08-12, live): `airc update` spawned the
    /// daemon with the CALLER's project scope while #1347's guard —
    /// correctly — refuses a foreign socket, so every update killed the
    /// daemon and with it the SOS fallback it hosts. The daemon home
    /// must be the scope that OWNS the socket, and `machine_account_home`
    /// is idempotent, so a project scope must be lifted to its machine
    /// account here exactly as `ensure_daemon_running` does.
    #[test]
    fn daemon_command_spawns_the_owning_scope_never_the_caller_scope() {
        // Derives from HOME on both sides of the assertion; see `test_env`.
        let _home = crate::test_env::home_env_guard();
        let project_scope = Path::new("/tmp/home/some-project/.airc");
        let command = daemon_command(
            Path::new("/usr/local/bin/airc"),
            project_scope,
            "daemon",
            Path::new("/tmp/airc.sock"),
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let home_arg = PathBuf::from(&args[1]);
        assert_eq!(
            home_arg,
            airc_lib::machine_account_home(project_scope).into_path_buf(),
            "update must spawn the socket's OWNING scope, not the caller's"
        );
    }

    #[test]
    fn daemon_command_passes_home_subcommand_and_socket() {
        let command = daemon_command(
            Path::new("/bin/airc"),
            Path::new("/tmp/home/.airc"),
            "daemon",
            Path::new("/tmp/airc.sock"),
        );
        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            args,
            vec![
                "--home",
                "/tmp/home/.airc",
                "daemon",
                "--socket",
                "/tmp/airc.sock",
                "--log-file",
                &airc_lib::daemon_log_path(Path::new("/tmp/home/.airc")).to_string_lossy(),
            ]
        );
    }

    // what this catches: the smoke-test parses the build SHA from real
    // `airc version` output (the `build:` line), so a successful rebuild
    // can be verified to actually BE the build we pulled.
    #[test]
    fn parse_build_sha_reads_the_version_banner() {
        let out =
            "  airc 0.1.0\n  install: /home/u/.local/bin/airc\n  build:   9cc678fc0203 on canary\n";
        assert_eq!(parse_build_sha(out).as_deref(), Some("9cc678fc0203"));
        assert_eq!(parse_build_sha("no build line here"), None);
    }

    // what this catches: the summary must describe the BINARY, because the two
    // most different outcomes used to print the identical line. Regression for
    // the live BigMama case on 2026-08-07, immediately after #354: the checkout
    // was ALREADY at a08f3d3 (a manual pull had moved it) while the installed
    // binary was still 35d40b1, so `before == after` held, the binary was
    // genuinely replaced, and update printed "Already at" — which an operator
    // reads as "no work done" and acts on by not restarting anything.
    #[test]
    fn summary_reports_the_binary_transition_not_the_checkouts() {
        // THE live case: source already current, binary stale → an UPDATE.
        let s = update_summary(Some("35d40b1468ee"), "a08f3d3", "a08f3d3", "canary");
        assert!(
            s.starts_with("Updated (canary): binary 35d40b1468ee -> a08f3d3"),
            "a replaced binary must not read as a no-op: {s}"
        );
        assert!(!s.contains("Already at"), "the old wording is the bug: {s}");

        // Genuine no-op: binary already the pulled SHA and source did not move.
        let noop = update_summary(Some("a08f3d38145c"), "a08f3d3", "a08f3d3", "canary");
        assert!(noop.starts_with("Already at a08f3d3"), "{noop}");
        assert!(noop.contains("binary and source current"), "{noop}");

        // Source advanced but the binary was already built from the new tip —
        // distinct from a no-op for anyone debugging a stale node.
        let caught_up = update_summary(Some("a08f3d38145c"), "35d40b1", "a08f3d3", "canary");
        assert!(
            caught_up.contains("source 35d40b1 -> a08f3d3"),
            "{caught_up}"
        );

        // Unreportable previous build is UNKNOWN, never "unchanged" — an old
        // binary with no `build:` banner is exactly the one needing an update.
        let unknown = update_summary(None, "35d40b1", "a08f3d3", "canary");
        assert!(
            !unknown.contains("Already at"),
            "unknown != no-op: {unknown}"
        );
        assert!(unknown.contains("previous build unknown"), "{unknown}");

        // Short-vs-long SHA forms must still compare equal (same tolerance the
        // smoke test uses), or every update would report itself as a change.
        let mixed = update_summary(Some("a08f3d38145c"), "a08f3d3", "a08f3d3", "canary");
        assert!(
            mixed.starts_with("Already at"),
            "prefix match holds: {mixed}"
        );
    }

    // what this catches: the SHA match tolerates the differing short-SHA
    // lengths (git --short ~7 chars vs the 12-char version banner) via a
    // prefix match either direction — and rejects a mismatch (the
    // rollback trigger) and empties.
    #[test]
    fn smoke_sha_matches_tolerates_short_sha_lengths() {
        assert!(smoke_sha_matches("9cc678fc0203", "9cc678f")); // banner longer
        assert!(smoke_sha_matches("9cc678f", "9cc678fc0203")); // pulled longer
        assert!(smoke_sha_matches("abcd1234", "abcd1234"));
        assert!(!smoke_sha_matches("9cc678fc0203", "deadbeef")); // mismatch -> rollback
        assert!(!smoke_sha_matches("", "9cc678f"));
        assert!(!smoke_sha_matches("9cc678f", ""));
    }

    // what this catches: `--auto` skipping on "source unchanged" alone (Astra,
    // 2026-09-15: installed bef90b65, channel badefb6f, "Already at badefb6 — nothing
    // to auto-update" every cadence). Unchanged source with a binary that does NOT
    // report it is an install, not a no-op; a moved source never consults the binary.
    #[test]
    fn unchanged_source_is_a_no_op_only_when_the_installed_binary_reports_it() {
        assert!(nothing_to_install("badefb6", "badefb6", || true));
        assert!(
            !nothing_to_install("badefb6", "badefb6", || false),
            "stale binary → install"
        );
        let mut asked = false;
        assert!(!nothing_to_install("bef90b6", "badefb6", || {
            asked = true;
            true
        }));
        assert!(
            !asked,
            "a moved source never runs the smoke test before the build"
        );
    }
}
