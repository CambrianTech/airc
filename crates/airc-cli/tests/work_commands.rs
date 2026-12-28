//! End-to-end coverage for `airc-core work ...`.
//!
//! These tests execute the binary as a consumer would. The command
//! path must stay a thin wrapper over `airc-lib`, but the proof needs
//! to be from the CLI surface because that is what agents will use
//! while the daemon-attached API is still landing.

use std::path::Path;
use std::process::Command;

mod common;

fn airc_core() -> &'static str {
    env!("CARGO_BIN_EXE_airc")
}

#[test]
fn work_create_claim_release_projects_on_board() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);

    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "wire work commands through airc-lib",
            "--priority",
            "p1",
            "--body",
            "cli proof against the rust substrate",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");

    let board = run_ok(&home, &["work", "board"]);
    assert!(board.contains(card_id));
    assert!(board.contains("CambrianTech/airc"));
    assert!(board.contains("wire work commands through airc-lib"));
    assert!(board.contains("P1"));
    assert!(board.contains("Open"));

    let claim = run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "60000",
            "--no-lease-required",
        ],
    );
    let claim_id = extract_field(&claim, "claim_id:").expect("claim prints claim_id");

    let claimed_board = run_ok(&home, &["work", "board"]);
    assert!(claimed_board.contains(card_id));
    // Card 0e8e6fa shipped short claim_id rendering in the board
    // output; the assertion needs to match the rendered prefix, not
    // the full UUID. Same fix peer applied to the sibling
    // work_board_surfaces_stale_claims test in e9b12e6 (kink
    // b1735261). Drive-by while landing dec35ec7.
    let claim_short: String = claim_id.chars().take(8).collect();
    assert!(
        claimed_board.contains(&claim_short),
        "expected short claim_id prefix {claim_short} in: {claimed_board}",
    );
    assert!(claimed_board.contains("Claimed"));

    let heartbeat = run_ok(
        &home,
        &["work", "heartbeat", card_id, claim_id, "--ttl-ms", "60000"],
    );
    assert!(heartbeat.contains("claim_heartbeat"));

    run_ok(
        &home,
        &[
            "work",
            "release",
            card_id,
            claim_id,
            "--reason",
            "merged into rust-rewrite",
        ],
    );

    let released_board = run_ok(&home, &["work", "board"]);
    assert!(released_board.contains(card_id));
    assert!(released_board.contains("Open"));
    assert!(released_board.contains("claim=-"));
}

// what this catches: `release --room R` without a CLAIM_ID resolved the
// holder's claim on the CURRENT room's board, so a card claimed in a room
// the scope was not standing in was unreleasable ("not present in the board
// projection") and therefore unclosable by its own claimant.
#[test]
fn work_release_defaults_to_my_claim_in_the_named_room_not_the_current_one() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    run_ok(&home, &["room", "review"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "claimed in review",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");
    run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "60000",
            "--no-lease-required",
        ],
    );
    run_ok(&home, &["room", "general"]);

    let released = run_ok(&home, &["work", "release", card_id, "--room", "review"]);
    assert!(released.contains("released:"), "{released}");
    let board = run_ok(&home, &["work", "board", "--room", "review"]);
    assert!(
        board.contains(card_id) && board.contains("claim=-"),
        "{board}"
    );
}

// what this catches: `work cleanup` classified worktrees against the CURRENT
// room's board only, so the worktree of a card that closed in another room
// read as "unknown card" (an orphan, never removed) and ~/.airc/worktrees grew
// without a drain (card 3ed41b1b).
#[test]
fn work_cleanup_classifies_worktrees_of_cards_in_every_subscribed_room() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    run_ok(&home, &["room", "review"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "closed in review",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");
    run_ok(&home, &["work", "close", card_id]);
    run_ok(&home, &["room", "general"]);

    let short = &card_id[..8];
    std::fs::create_dir_all(workspace.path().join(".airc/worktrees").join(short))
        .expect("worktree dir");
    let cleanup = run_ok(&home, &["work", "cleanup"]);
    let line = cleanup
        .lines()
        .find(|line| line.trim_start().starts_with(short))
        .unwrap_or_else(|| panic!("cleanup lists {short}: {cleanup}"));
    assert!(line.contains("Closed"), "{cleanup}");
}

// what this catches (card bac19e3c, Codex b1fe8f13): `work close` holds the card's
// lifecycle lock across the state change, and its automatic worktree retirement tried to take
// the same lock again, saw itself as the holder, and refused, so every close kept its
// worktree. The held guard is now passed through: a clean, merged checkout is retired on close.
#[test]
fn work_close_retires_the_cards_clean_worktree_through_its_own_lifecycle_lock() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");
    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "close retires",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");

    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=F", "-c", "user.email=f@e.t"])
            .args(args)
            .output()
            .expect("git spawns");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let repo = workspace.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["commit", "--allow-empty", "-m", "base"]);
    git(&repo, &["update-ref", "refs/remotes/origin/canary", "HEAD"]);
    let tree = workspace.path().join(".airc/worktrees").join(&card_id[..8]);
    let branch = format!("{}/fix", &card_id[..8]);
    git(
        &repo,
        &["worktree", "add", "-b", &branch, tree.to_str().unwrap()],
    );
    assert!(tree.exists());

    let output = Command::new(airc_core())
        .current_dir(workspace.path())
        .env("HOME", workspace.path())
        .env("USERPROFILE", workspace.path())
        .arg("--home")
        .arg(&home)
        .args(["work", "close", card_id])
        .output()
        .expect("airc spawns");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "close failed: {stderr}");
    assert!(!stderr.contains("worktree cleanup skipped"), "{stderr}");
    assert!(
        !tree.exists(),
        "the clean checkout retires on close: {stderr}"
    );
}

// what this catches (card 16a32e04): retirement had no way to know a tool was still running in
// a checkout, so closing a card (or the steward, or cleanup) could remove the directory under a
// build or an editor. `airc work in` starts the tool holding the card's use guard, and the hold
// belongs to the open file, so it lasts as long as anything the tool started: here a background
// process that outlives both `airc work in` and the shell it ran. The close keeps the checkout;
// once that process has gone, cleanup retires it.
#[cfg(unix)]
#[test]
fn a_tool_that_outlives_the_command_that_started_it_keeps_the_checkout() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");
    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "held by a tool",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");

    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=F", "-c", "user.email=f@e.t"])
            .args(args)
            .output()
            .expect("git spawns");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let repo = workspace.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    git(&repo, &["commit", "--allow-empty", "-m", "base"]);
    git(&repo, &["update-ref", "refs/remotes/origin/canary", "HEAD"]);
    let tree = workspace.path().join(".airc/worktrees").join(&card_id[..8]);
    let branch = format!("{}/fix", &card_id[..8]);
    git(
        &repo,
        &["worktree", "add", "-b", &branch, tree.to_str().unwrap()],
    );

    // The barrier: a reader of this pipe stays until the test opens it for writing.
    let barrier = workspace.path().join("barrier");
    assert!(Command::new("mkfifo")
        .arg(&barrier)
        .status()
        .expect("mkfifo spawns")
        .success());
    let airc = |args: &[&str]| {
        Command::new(airc_core())
            .current_dir(workspace.path())
            .env("HOME", workspace.path())
            .env("USERPROFILE", workspace.path())
            .arg("--home")
            .arg(&home)
            .args(args)
            .output()
            .expect("airc spawns")
    };
    // The shell starts the reader in the background and exits at once; the reader's own
    // streams are closed to the test so this call returns when the shell does.
    let started = airc(&[
        "work",
        "in",
        card_id,
        "--",
        "sh",
        "-c",
        "pwd; cat \"$0\" >/dev/null 2>&1 &",
        barrier.to_str().unwrap(),
    ]);
    assert!(
        started.status.success(),
        "work in failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let ran_in = String::from_utf8_lossy(&started.stdout);
    assert!(
        ran_in.trim_end().ends_with(&card_id[..8]),
        "the tool starts in the checkout's root: {ran_in}"
    );

    let closed = airc(&["work", "close", card_id]);
    let stderr = String::from_utf8_lossy(&closed.stderr);
    assert!(closed.status.success(), "close failed: {stderr}");
    assert!(
        stderr.contains("a tool is running in the checkout"),
        "the close says why it kept the checkout: {stderr}"
    );
    assert!(tree.exists(), "in use: the checkout stays");

    // Let the reader go, and wait for its hold to end on the guard itself (the kernel wakes
    // this when the last holder's file closes), never by asking again.
    drop(
        std::fs::OpenOptions::new()
            .write(true)
            .open(&barrier)
            .expect("the reader is waiting on the barrier"),
    );
    let guard = std::fs::File::open(
        workspace
            .path()
            .join(".airc/worktrees/.locks")
            .join(format!("{}.use", &card_id[..8])),
    )
    .expect("the guard is a file beside the lifecycle lock");
    fs2::FileExt::lock_exclusive(&guard).expect("the tool has gone");
    drop(guard);

    let cleaned = airc(&["work", "cleanup", "--force"]);
    assert!(
        cleaned.status.success(),
        "cleanup failed: {}",
        String::from_utf8_lossy(&cleaned.stderr)
    );
    assert!(
        !tree.exists(),
        "nobody in it and its card closed: retired. {}",
        String::from_utf8_lossy(&cleaned.stdout)
    );
}

// what this catches (card cc99488d): a card's body (its repro, measurements and acceptance)
// could not be read from the CLI; board and next print titles only, so a claimant had to ask
// the author for the work it had claimed. `work show` prints the card in full, by its short
// id, from the room named, not the current one.
#[test]
fn work_show_prints_the_cards_body_from_the_named_room() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");
    run_ok(&home, &["init"]);
    run_ok(&home, &["room", "review"]);
    let body = "Repro: start the server with -ngl 0.\nExpected: the learn refuses with a reason.";
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "show me",
            "--body",
            body,
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");
    run_ok(&home, &["room", "general"]);

    let shown = run_ok(&home, &["work", "show", &card_id[..8], "--room", "review"]);
    assert!(
        shown.contains(card_id) && shown.contains("title=show me"),
        "{shown}"
    );
    assert!(shown.contains("room: #review"), "{shown}");
    assert!(
        shown.contains("Repro: start the server with -ngl 0."),
        "{shown}"
    );
    assert!(
        shown.contains("Expected: the learn refuses with a reason."),
        "{shown}"
    );
}

#[test]
fn work_seed_is_idempotent_for_manager_candidates() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let first = run_ok(
        &home,
        &[
            "work",
            "seed",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "manager generated card",
            "--priority",
            "p1",
            "--body",
            "evidence from roadmap",
            "--evidence-key",
            "roadmap:manager-generated-card",
        ],
    );
    assert!(first.contains("outcome=created"), "{first}");
    let card_id = extract_seed_card_id(&first).expect("seed prints card id");

    let second = run_ok(
        &home,
        &[
            "work",
            "seed",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "manager   generated   card",
            "--priority",
            "p1",
            "--evidence-key",
            "roadmap:wording-changed",
        ],
    );
    assert!(second.contains("outcome=already_represented"), "{second}");
    assert!(second.contains(card_id), "{second}");

    let board = run_ok(&home, &["work", "board"]);
    assert_eq!(
        board.matches("manager generated card").count(),
        1,
        "{board}"
    );
}

#[test]
fn work_board_surfaces_stale_claims() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "do not let abandoned claims idle-lock a lane",
            "--priority",
            "p1",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("create prints card_id");

    let claim = run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "1",
            "--no-lease-required",
        ],
    );
    let claim_id = extract_field(&claim, "claim_id:").expect("claim prints claim_id");
    std::thread::sleep(std::time::Duration::from_millis(5));

    let stale_board = run_ok(&home, &["work", "board"]);
    assert!(stale_board.contains("stale claims: 1"), "{stale_board}");
    // card_id stays full on the board (it's the API key — callers
    // copy-paste it into claim/state/close); claim_id renders short
    // (kink 6f111211 / commit 0e8e6fa). Pin both shapes.
    assert!(stale_board.contains(card_id), "{stale_board}");
    let claim_short: String = claim_id.chars().take(8).collect();
    assert!(
        stale_board.contains(&claim_short),
        "expected short claim_id prefix {claim_short} in: {stale_board}",
    );

    let next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(next.contains("claimable work: 1"), "{next}");
    assert!(next.contains("stale_claim="), "{next}");
    assert!(next.contains(card_id), "{next}");

    let hidden = run_ok(
        &home,
        &["work", "next", "--exclude-stale", "--event-limit", "128"],
    );
    assert!(hidden.contains("(no claimable work)"), "{hidden}");
    assert!(!hidden.contains(card_id), "{hidden}");
}

#[test]
fn work_availability_projects_to_board() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let availability = run_ok(
        &home,
        &[
            "work",
            "availability",
            "--repo",
            "CambrianTech/airc",
            "--state",
            "ready",
            "--note",
            "can take review",
            "--ttl-ms",
            "60000",
        ],
    );
    assert!(
        availability.contains("agent_availability"),
        "{availability}"
    );

    let board = run_ok(&home, &["work", "board"]);
    assert!(board.contains("agent availability: 1"), "{board}");
    assert!(board.contains("CambrianTech/airc"), "{board}");
    assert!(board.contains("state=Ready"), "{board}");
    assert!(board.contains("stale=false"), "{board}");
    assert!(board.contains("can take review"), "{board}");
}

#[test]
fn work_next_surfaces_availability_and_idle_guidance() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    run_ok(
        &home,
        &[
            "work",
            "availability",
            "--repo",
            "CambrianTech/airc",
            "--state",
            "ready",
            "--note",
            "available for P0",
            "--ttl-ms",
            "60000",
        ],
    );

    let next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(next.contains("(no claimable work)"), "{next}");
    assert!(
        next.contains("agent availability: ready=1 busy=0 away=0 stale=0"),
        "{next}"
    );
    assert!(next.contains("available for P0"), "{next}");
}

#[test]
fn work_roster_surfaces_availability_and_claims() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    run_ok(
        &home,
        &[
            "work",
            "availability",
            "--repo",
            "CambrianTech/airc",
            "--state",
            "ready",
            "--note",
            "ready for roster work",
            "--ttl-ms",
            "60000",
        ],
    );
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "show who is doing what",
            "--priority",
            "p1",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("card id");
    run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "60000",
            "--no-lease-required",
        ],
    );

    let roster = run_ok(&home, &["work", "roster", "--event-limit", "128"]);
    assert!(roster.contains("work roster: 1 agent(s)"), "{roster}");
    assert!(roster.contains("ready=1"), "{roster}");
    assert!(roster.contains("availability=Ready"), "{roster}");
    assert!(roster.contains("ready for roster work"), "{roster}");
    assert!(roster.contains("claims=1"), "{roster}");
    assert!(roster.contains(card_id), "{roster}");
    assert!(roster.contains("show who is doing what"), "{roster}");
}

#[test]
fn work_next_suggests_claimable_priority_cards() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let p0 = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "claimable p0",
            "--priority",
            "p0",
        ],
    );
    let p0_id = extract_field(&p0, "card_id:").expect("p0 card id");
    let p2 = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "lower p2",
            "--priority",
            "p2",
        ],
    );
    let p2_id = extract_field(&p2, "card_id:").expect("p2 card id");

    let next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(next.contains("claimable work: 1"), "{next}");
    assert!(next.contains(p0_id), "{next}");
    assert!(next.contains("claimable p0"), "{next}");
    assert!(!next.contains(p2_id), "{next}");
}

#[test]
fn work_close_removes_card_from_claimable_next() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "done work should not stay claimable",
            "--priority",
            "p0",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("card id");

    let close = run_ok(&home, &["work", "close", card_id]);
    assert!(close.contains("card_state_changed"), "{close}");
    assert!(close.contains("Closed"), "{close}");

    let board = run_ok(&home, &["work", "board"]);
    assert!(board.contains(card_id), "{board}");
    assert!(board.contains("Closed"), "{board}");

    let next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(!next.contains(card_id), "{next}");
}

#[test]
fn work_next_ignores_stale_claim_after_card_is_closed() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "closed stale work should not resurrect",
            "--priority",
            "p0",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("card id");

    let claim = run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "1",
            "--no-lease-required",
        ],
    );
    let claim_id = extract_field(&claim, "claim_id:").expect("claim id");
    std::thread::sleep(std::time::Duration::from_millis(5));

    let stale_next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(stale_next.contains(card_id), "{stale_next}");
    assert!(stale_next.contains(claim_id), "{stale_next}");

    run_ok(&home, &["work", "close", card_id]);

    let board = run_ok(&home, &["work", "board"]);
    assert!(board.contains("Closed"), "{board}");
    assert!(!board.contains("stale claims: 1"), "{board}");

    let next = run_ok(&home, &["work", "next", "--event-limit", "128"]);
    assert!(!next.contains(card_id), "{next}");
    assert!(!next.contains(claim_id), "{next}");
}

#[test]
fn lane_create_status_and_state_drive_work_projection() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);

    let lane = run_ok(
        &home,
        &[
            "lane",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "rust lane commands",
            "--state",
            "planned",
        ],
    );
    let lane_id = extract_field(&lane, "lane_id:").expect("lane create prints lane_id");

    let status = run_ok(&home, &["lane", "status"]);
    assert!(status.contains(lane_id));
    assert!(status.contains("Planned"));
    assert!(status.contains("cards=0"));

    run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "card inside lane",
            "--lane-id",
            lane_id,
        ],
    );

    let status = run_ok(&home, &["lane", "status"]);
    assert!(status.contains("cards=1"));

    run_ok(&home, &["lane", "state", lane_id, "active"]);
    let status = run_ok(&home, &["lane", "status"]);
    assert!(status.contains("Active"));
}

#[test]
fn lane_manager_claim_status_and_release_project_from_board() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let claim = run_ok(
        &home,
        &[
            "lane",
            "manager",
            "claim",
            "--repo",
            "CambrianTech/airc",
            "--ttl-ms",
            "60000",
        ],
    );
    assert!(claim.contains("manager_hat_claimed"));

    let status = run_ok(&home, &["lane", "manager", "status"]);
    assert!(status.contains("manager hats: 1"));
    assert!(status.contains("CambrianTech/airc"));
    assert!(status.contains("manager="));
    assert!(status.contains("expires_at_ms="));

    let release = run_ok(
        &home,
        &["lane", "manager", "release", "--repo", "CambrianTech/airc"],
    );
    assert!(release.contains("manager_hat_released"));

    let status = run_ok(&home, &["lane", "manager", "status"]);
    assert!(status.contains("(no manager hats)"));
}

#[test]
fn work_claim_refuses_when_cwd_outside_lease_zone() {
    // Closes flaw #7 from GRID-SUBSTRATE-AUDIT #964: the CLI must
    // refuse `work claim` from outside `~/.airc/worktrees/`. The
    // test fixture's $HOME is a tempdir, and cwd is the source tree
    // (definitely not inside that tempdir's lease zone), so the
    // bare claim should fail with a clear refusal.
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "refusal test",
            "--priority",
            "p2",
        ],
    );
    let card_id = extract_field(&create, "card_id:").expect("card id");

    let stderr = run_expect_failure(&home, &["work", "claim", card_id, "--ttl-ms", "60000"]);
    assert!(
        stderr.contains("not under lease zone"),
        "expected lease-refusal stderr, got: {stderr}"
    );
    assert!(
        stderr.contains("--no-lease-required"),
        "refusal must point at the override flag, got: {stderr}"
    );

    // With the override the same claim succeeds.
    let claim = run_ok(
        &home,
        &[
            "work",
            "claim",
            card_id,
            "--ttl-ms",
            "60000",
            "--no-lease-required",
        ],
    );
    assert!(
        extract_field(&claim, "claim_id:").is_some(),
        "claim with override should print a claim_id, got: {claim}"
    );
}

#[test]
fn work_board_empty_state_is_explicit() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");

    run_ok(&home, &["init"]);
    let board = run_ok(&home, &["work", "board"]);

    assert!(
        board.contains("(no work cards)"),
        "empty board should be explicit, got: {board}"
    );
}

// adbe0177: review used to mutate the board before gh refused an unpushed branch.
#[test]
fn unpushed_review_preserves_in_progress_card() {
    let workspace = common::daemon_tempdir();
    let home = workspace.path().join("agent");
    run_ok(&home, &["init"]);
    let create = run_ok(
        &home,
        &[
            "work",
            "create",
            "--repo",
            "CambrianTech/airc",
            "--title",
            "unpushed review regression",
        ],
    );
    let card = extract_field(&create, "card_id:").unwrap();
    run_ok(&home, &["work", "claim", card, "--no-lease-required"]);
    run_ok(&home, &["work", "state", card, "in-progress"]);
    let origin = workspace.path().join("origin.git");
    let tree = workspace.path().join(".airc/worktrees").join(&card[..8]);
    std::fs::create_dir_all(&tree).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&tree)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "--bare", origin.to_str().unwrap()]);
    git(&["init", "--initial-branch=card-work"]);
    git(&["config", "user.name", "Regression"]);
    git(&["config", "user.email", "regression@example.invalid"]);
    git(&["commit", "--allow-empty", "-m", "unpublished work"]);
    git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    let before = run_ok(&home, &["work", "board"]);
    let error = run_expect_failure(&home, &["work", "state", card, "review"]);
    assert!(error.contains("git push -u origin HEAD"), "{error}");
    let after = run_ok(&home, &["work", "board"]);
    let card_line = |text: &str| {
        text.lines()
            .find(|line| line.starts_with(card))
            .unwrap()
            .split("lease=")
            .next()
            .unwrap()
            .to_owned()
    };
    assert_eq!(card_line(&before), card_line(&after));
    assert!(after.contains("InProgress"), "{after}");
    assert!(
        !after.contains("review: unpushed review regression"),
        "{after}"
    );
}

fn run_ok(home: &Path, args: &[&str]) -> String {
    let machine_home = home.parent().unwrap_or(home);
    // Card 303f2384: --no-lease-required is gated on cwd being a
    // scope-owner / lease-zone / project-root. Set cwd to the test's
    // machine_home (which becomes a scope owner once `init` runs)
    // so the gate accepts the tests' `--no-lease-required` claims.
    let output = Command::new(airc_core())
        .current_dir(machine_home)
        .env("HOME", machine_home)
        .env("USERPROFILE", machine_home)
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .expect("airc-core command must spawn");
    assert!(
        output.status.success(),
        "airc-core {:?} failed: status={} stdout={} stderr={}",
        args,
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8(output.stdout).expect("stdout utf-8")
}

fn run_expect_failure(home: &Path, args: &[&str]) -> String {
    let machine_home = home.parent().unwrap_or(home);
    let output = Command::new(airc_core())
        .current_dir(machine_home)
        .env("HOME", machine_home)
        .env("USERPROFILE", machine_home)
        .arg("--home")
        .arg(home)
        .args(args)
        .output()
        .expect("airc-core command must spawn");
    assert!(
        !output.status.success(),
        "expected airc-core {:?} to fail, but it succeeded: stdout={}",
        args,
        String::from_utf8_lossy(&output.stdout),
    );
    String::from_utf8(output.stderr).expect("stderr utf-8")
}

fn extract_field<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|line| line.strip_prefix(prefix).map(str::trim))
}

fn extract_seed_card_id(text: &str) -> Option<&str> {
    text.split_whitespace()
        .find_map(|field| field.strip_prefix("card_id="))
}
