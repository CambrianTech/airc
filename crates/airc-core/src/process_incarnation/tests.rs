use super::*;

// what this catches: a process read as some other incarnation of itself (a start time that changes
// between reads), which would make every holder look dead to its own next check.
#[test]
fn this_process_is_one_running_incarnation() {
    let me = Incarnation::current().expect("test: this process has an incarnation");
    assert_eq!(me.pid, std::process::id());
    assert_eq!(
        me.liveness(),
        Liveness::Running,
        "this process is running as itself"
    );
    assert_eq!(
        Incarnation::observe(me.pid),
        Observed::Running(me),
        "read twice, the same incarnation"
    );
}

// what this catches (card ff5d9be8, Codex on #1703: PID reuse): a holder recorded with one start
// time taken for the process now holding its pid, which would let a reused pid keep a dead
// holder's lease.
#[test]
fn a_reused_pid_is_not_the_incarnation_that_held_it() {
    let me = Incarnation::current().expect("test: this process has an incarnation");
    let earlier = Incarnation {
        pid: me.pid,
        started: me.started.wrapping_sub(1),
    };
    assert_eq!(
        earlier.liveness(),
        Liveness::Ended,
        "the same pid with another start time is a different process"
    );
}

// what this catches: a process that ended still read as running, or read as unobservable (which
// would keep its leases forever).
#[test]
fn an_exited_child_has_ended() {
    let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "true" })
        .args(if cfg!(windows) {
            vec!["/C", "exit"]
        } else {
            Vec::new()
        })
        .spawn()
        .expect("test: spawns a child");
    let incarnation = match Incarnation::observe(child.id()) {
        Observed::Running(incarnation) => incarnation,
        other @ (Observed::Gone | Observed::Unobservable(_)) => {
            panic!("test: the child is seen while it starts, got {other:?}")
        }
    };
    child.wait().expect("test: the child exits");
    assert_eq!(
        incarnation.liveness(),
        Liveness::Ended,
        "an exited (and reaped) child is gone"
    );
}

// what this catches (Codex on #1705): a read that could not tell (access denied) concluded as an
// exit. It is Unknown, never Ended.
#[test]
fn an_unobservable_read_is_unknown_not_ended() {
    let me = Incarnation::current().expect("test: this process has an incarnation");
    let denied = Unobservable {
        pid: me.pid,
        reason: "access denied".into(),
    };
    assert_eq!(
        me.liveness_from(Observed::Unobservable(denied.clone())),
        Liveness::Unknown(denied)
    );
}

// what this catches: a wait for a process's end that returns while it still runs (a holder released
// early), or never returns once it exits (a wake that outlives its session: the M5, 2026-11-29 to
// 12-01, a Claude wake orphaned for 36 hours still holding its lock).
#[test]
fn waiting_for_an_end_returns_when_the_process_exits_and_not_before() {
    let mut child = std::process::Command::new(if cfg!(windows) { "findstr" } else { "cat" })
        .args(if cfg!(windows) { vec!["x"] } else { Vec::new() })
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("test: spawns a child that runs until its input closes");
    let incarnation = match Incarnation::observe(child.id()) {
        Observed::Running(incarnation) => incarnation,
        other @ (Observed::Gone | Observed::Unobservable(_)) => {
            panic!("test: the child is seen while it runs, got {other:?}")
        }
    };
    let (ended, waited) = std::sync::mpsc::channel();
    std::thread::spawn(move || ended.send(incarnation.wait_ended()));
    assert!(
        waited.try_recv().is_err(),
        "the wait is still open while the child runs"
    );
    drop(child.stdin.take());
    let result = waited
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("test: the wait returns once the child exits");
    assert_eq!(result, Ok(()));
    child.wait().expect("test: the child is reaped");
    assert_eq!(
        incarnation.wait_ended(),
        Ok(()),
        "a process already gone has ended at once"
    );
}

// what this catches: a process that cannot name the one that started it, so a wake could never
// end with its session.
#[test]
fn this_process_has_a_running_parent() {
    match Incarnation::parent() {
        Observed::Running(parent) => assert!(!parent.adopted(), "the test runner started this"),
        other @ (Observed::Gone | Observed::Unobservable(_)) => {
            panic!("test: the parent is running, got {other:?}")
        }
    }
}

// what this catches (Cormac on #1723): Windows never reparents an orphan, so a wake whose shell exited
// reads the dead shell's pid, and if the OS reused it the wake would wait on a stranger. A recorded parent
// that started after this process is not its parent: it reads as gone, so the wake never arms on it. A
// parent that started first is kept, and a gone or unobservable read passes through unchanged.
#[test]
fn a_parent_that_started_after_its_child_is_a_stranger() {
    let me = Incarnation {
        pid: 4242,
        started: 1_000,
    };
    let stranger = Incarnation {
        pid: 17,
        started: 1_001,
    };
    let parent = Incarnation {
        pid: 17,
        started: 999,
    };
    assert_eq!(
        Incarnation::parent_of(&me, Observed::Running(stranger)),
        Observed::Gone
    );
    assert_eq!(
        Incarnation::parent_of(&me, Observed::Running(parent)),
        Observed::Running(parent)
    );
    assert_eq!(Incarnation::parent_of(&me, Observed::Gone), Observed::Gone);
    let unknown = Observed::Unobservable(Unobservable {
        pid: 17,
        reason: "denied".into(),
    });
    assert_eq!(Incarnation::parent_of(&me, unknown.clone()), unknown);
}
