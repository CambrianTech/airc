use super::*;

fn request(resource: &str, holder: Incarnation, id: u128) -> LeaseRequest {
    LeaseRequest {
        resource: resource.into(),
        holder,
        request_id: Uuid::from_u128(id),
    }
}

fn me() -> Incarnation {
    Incarnation::current().expect("test: this process has an incarnation")
}

// what this catches: a running holder's exclusive resource handed to a second request.
#[tokio::test]
async fn a_running_holder_keeps_its_lease() {
    let store = airc_store::memory::InMemoryEventStore::new();
    assert_eq!(
        acquire(&store, &OsProbe, &request("deploy:continuum", me(), 1), 10)
            .await
            .unwrap(),
        Acquired::Granted
    );
    match acquire(&store, &OsProbe, &request("deploy:continuum", me(), 2), 20)
        .await
        .unwrap()
    {
        Acquired::Held(held) => assert_eq!(
            held.request_id,
            Uuid::from_u128(1),
            "the running holder keeps it"
        ),
        other => panic!("test: expected Held, got {other:?}"),
    }
}

// what this catches (Codex on #1703: PID reuse, a dead holder): a lease kept forever by a holder that
// ended, or by a pid the OS reused for another process. A holder whose incarnation is not running is
// taken over, typed HolderExited, and its late renewal is refused.
#[tokio::test]
async fn a_holder_that_ended_is_taken_over_and_cannot_renew() {
    let store = airc_store::memory::InMemoryEventStore::new();
    let gone = Incarnation {
        pid: me().pid,
        started: me().started.wrapping_sub(1),
    }; // the same pid, another process
    assert_eq!(
        acquire(&store, &OsProbe, &request("gpu:0", gone, 1), 10)
            .await
            .unwrap(),
        Acquired::Granted
    );
    match acquire(&store, &OsProbe, &request("gpu:0", me(), 2), 20)
        .await
        .unwrap()
    {
        Acquired::TookOver { from, by } => {
            assert_eq!(
                (from.request_id, by),
                (Uuid::from_u128(1), ReleasedBy::HolderExited)
            );
        }
        other => panic!("test: expected TookOver, got {other:?}"),
    }
    assert!(
        !renew(&store, "gpu:0", Uuid::from_u128(1), 30)
            .await
            .unwrap(),
        "the taken-over holder cannot renew"
    );
    assert!(
        renew(&store, "gpu:0", Uuid::from_u128(2), 30)
            .await
            .unwrap(),
        "the new holder renews"
    );
    assert!(release(&store, "gpu:0", Uuid::from_u128(2)).await.unwrap());
    assert!(
        list(&store, &OsProbe, 10).await.unwrap().is_empty(),
        "released, nothing is held"
    );
}

/// Every read of a pid answers `observed`.
struct Answers(Observed);

impl HolderProbe for Answers {
    fn observe(&self, _pid: u32) -> Observed {
        self.0.clone()
    }
}

// what this catches (Codex on #1705): a holder whose pid could not be read (access denied, a
// failed query) taken for one that exited, and its lease handed over. The lease stays, typed, and
// list says Unknown; the same lease passes on a confirmed exit, and on a pid now another process's.
#[tokio::test]
async fn an_unobservable_holder_keeps_its_lease_and_a_confirmed_exit_passes_it() {
    let store = airc_store::memory::InMemoryEventStore::new();
    let holder = me();
    assert_eq!(
        acquire(&store, &OsProbe, &request("deploy:x", holder, 1), 10)
            .await
            .unwrap(),
        Acquired::Granted
    );
    let denied = Unobservable {
        pid: holder.pid,
        reason: "access denied".into(),
    };
    match acquire(
        &store,
        &Answers(Observed::Unobservable(denied.clone())),
        &request("deploy:x", holder, 2),
        20,
    )
    .await
    .unwrap()
    {
        Acquired::HeldUnobserved {
            lease,
            unobservable,
        } => {
            assert_eq!(
                (lease.request_id, unobservable),
                (Uuid::from_u128(1), denied.clone())
            );
        }
        other => panic!("test: expected HeldUnobserved, got {other:?}"),
    }
    let listed = list(&store, &Answers(Observed::Unobservable(denied.clone())), 10)
        .await
        .unwrap();
    assert_eq!(listed[0].1, Liveness::Unknown(denied));

    let reused = Incarnation {
        pid: holder.pid,
        started: holder.started.wrapping_add(1),
    };
    match acquire(
        &store,
        &Answers(Observed::Running(reused)),
        &request("deploy:x", holder, 3),
        30,
    )
    .await
    .unwrap()
    {
        Acquired::TookOver { from, by } => assert_eq!(
            (from.request_id, by),
            (Uuid::from_u128(1), ReleasedBy::HolderExited)
        ),
        other => panic!("test: expected TookOver on a reused pid, got {other:?}"),
    }
    match acquire(
        &store,
        &Answers(Observed::Gone),
        &request("deploy:x", holder, 4),
        40,
    )
    .await
    .unwrap()
    {
        Acquired::TookOver { from, .. } => assert_eq!(
            from.request_id,
            Uuid::from_u128(3),
            "a confirmed exit passes it on"
        ),
        other => panic!("test: expected TookOver on a gone pid, got {other:?}"),
    }
}

// what this catches (Codex on #1705): a retry of one request id from another live process taken
// as the same grant while the lease still names the first process.
#[tokio::test]
async fn the_same_request_id_from_another_holder_is_refused() {
    let store = airc_store::memory::InMemoryEventStore::new();
    let holder = me();
    assert_eq!(
        acquire(&store, &OsProbe, &request("gpu:1", holder, 1), 10)
            .await
            .unwrap(),
        Acquired::Granted
    );
    let other = Incarnation {
        pid: holder.pid.wrapping_add(1),
        started: holder.started,
    };
    match acquire(&store, &OsProbe, &request("gpu:1", other, 1), 20)
        .await
        .unwrap()
    {
        Acquired::Conflicting(lease) => assert_eq!(
            (lease.holder_pid, lease.holder_started),
            (holder.pid, holder.started)
        ),
        other => panic!("test: expected Conflicting, got {other:?}"),
    }
}
