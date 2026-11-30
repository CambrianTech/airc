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
        other => panic!("test: the child is seen while it starts, got {other:?}"),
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
