use super::*;

fn acquire(resource: &str, request_id: u128) -> LeaseAction {
    LeaseAction::Acquire {
        resource: resource.into(),
        holder_pid: std::process::id(),
        request_id: Some(Uuid::from_u128(request_id)),
    }
}

fn exit_code_of(result: Result<(), Box<dyn Error>>) -> Option<u8> {
    command_exit_code(result.expect_err("test: expected a refusal").as_ref())
}

// what this catches: the CLI contract a waiting caller scripts against. A resource a running process
// holds refuses a second request with exit 75 (try again later), while the same request sent twice
// is the same grant, not a refusal.
#[tokio::test]
async fn a_held_resource_exits_75_and_a_repeated_request_is_the_same_grant() {
    let store = airc_store::memory::InMemoryEventStore::new();
    run_on(&store, acquire("deploy:continuum", 1))
        .await
        .expect("granted");
    run_on(&store, acquire("deploy:continuum", 1))
        .await
        .expect("the same request is the same grant");
    assert_eq!(
        exit_code_of(run_on(&store, acquire("deploy:continuum", 2)).await),
        Some(HELD_EXIT)
    );
}

// what this catches: a request that does not hold the resource renewing or releasing it, reported
// as success; and a lease granted to a process that is not running.
#[tokio::test]
async fn only_the_holding_request_renews_or_releases_and_a_holder_must_be_alive() {
    let store = airc_store::memory::InMemoryEventStore::new();
    run_on(&store, acquire("gpu:0", 1)).await.expect("granted");
    let other = Uuid::from_u128(2);
    assert_eq!(
        exit_code_of(
            run_on(
                &store,
                LeaseAction::Renew {
                    resource: "gpu:0".into(),
                    request_id: other
                }
            )
            .await
        ),
        Some(1)
    );
    assert_eq!(
        exit_code_of(
            run_on(
                &store,
                LeaseAction::Release {
                    resource: "gpu:0".into(),
                    request_id: other
                }
            )
            .await
        ),
        Some(1)
    );
    let holder = Uuid::from_u128(1);
    run_on(
        &store,
        LeaseAction::Renew {
            resource: "gpu:0".into(),
            request_id: holder,
        },
    )
    .await
    .expect("the holder renews");
    run_on(
        &store,
        LeaseAction::Release {
            resource: "gpu:0".into(),
            request_id: holder,
        },
    )
    .await
    .expect("the holder releases");
    run_on(&store, acquire("gpu:0", 3))
        .await
        .expect("free again after release");
    let dead = LeaseAction::Acquire {
        resource: "port:31004".into(),
        holder_pid: u32::MAX,
        request_id: None,
    };
    assert_eq!(
        exit_code_of(run_on(&store, dead).await),
        Some(1),
        "no live process, no lease"
    );
}
