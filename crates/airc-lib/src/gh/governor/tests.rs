use super::*;

const NOW: f64 = 1_000_000.0;

fn gist_args() -> Vec<String> {
    vec!["api".into(), "/gists/x".into()]
}

/// A budget whose count GitHub already gave: 1,250 left (1,200 above the floor) for an hour, a
/// pace of 20 a window and a share of 4 per class. Never asks the real GitHub.
fn paced_at_twenty(dir: &std::path::Path) -> GhBudget {
    GhBudget::at(dir).with_count(1_250, NOW + 3_600.0)
}

fn admitted(b: &GhBudget, class: GhClass, at: f64) -> usize {
    std::iter::from_fn(|| {
        b.reserve_class(&gist_args(), at, class)
            .expect("reserve")
            .allowed()
            .then_some(())
    })
    .count()
}

/// what this catches: a pace from a constant instead of GitHub's count (a fixed 30 a minute
/// refused the mesh's own registry while GitHub reported 4,764 of 5,000 left), and a spent count
/// read as a pace.
#[test]
fn the_pace_is_githubs_count_spread_to_its_reset() {
    assert_eq!(
        Pace::at((4_764, NOW + 2_547.0), NOW),
        Pace::Spendable(112),
        "4,714 above the floor over 2,547 s"
    );
    assert_eq!(
        Pace::at((1_250, NOW + 30.0), NOW),
        Pace::Spendable(1_200),
        "a count resetting within the window is spendable in it"
    );
    assert_eq!(
        Pace::at((QUOTA_FLOOR, NOW + 90.0), NOW),
        Pace::Exhausted { until: NOW + 90.0 }
    );
}

/// what this catches: one busy class taking every slot, so another class's requests wait
/// forever (the registry at 24 of 24 starved every one-shot; beacons once starved the registry for
/// days, 33k failures, 2026-08-01).
#[test]
fn every_class_keeps_its_share_however_busy_the_others_are() {
    let dir = tempfile::tempdir().expect("tmp");
    let b = paced_at_twenty(dir.path());
    assert_eq!(
        admitted(&b, GhClass::Registry, NOW),
        8,
        "its share of 4, and the 4 no share holds"
    );
    for class in [GhClass::Recovery, GhClass::Beacon, GhClass::Interactive] {
        assert_eq!(
            admitted(&b, class, NOW),
            4,
            "{class:?} keeps its share after the registry borrowed"
        );
    }
    assert_eq!(b.snapshot(NOW).expect("snapshot").sent, 20);
}

/// what this catches: pacing failing a request whose slot frees within the window (its caller
/// loops or gives up), and GitHub's own limit being slept out inside one call (a hang).
#[test]
fn admit_waits_out_pacing_and_returns_githubs_limit() {
    let dir = tempfile::tempdir().expect("tmp");
    let b = paced_at_twenty(dir.path());
    assert_eq!(admitted(&b, GhClass::Interactive, NOW), 8);
    let clock = std::cell::Cell::new(NOW);
    let mut waited = Duration::ZERO;
    let admission = b
        .admit_on(
            &gist_args(),
            GhClass::Interactive,
            || clock.get(),
            |d| {
                waited += d;
                clock.set(clock.get() + d.as_secs_f64());
            },
        )
        .expect("admit");
    assert_eq!(admission, Admission::Admitted);
    assert_eq!(
        waited,
        Duration::from_secs(60),
        "waits exactly until the window frees"
    );

    fs::write(
        dir.path().join("backoff-until"),
        (clock.get() + 900.0).to_string(),
    )
    .expect("backoff");
    let limited = b
        .admit_on(
            &gist_args(),
            GhClass::Recovery,
            || clock.get(),
            |_| panic!("GitHub's limit is never slept out inside a call"),
        )
        .expect("admit");
    assert!(
        matches!(
            limited,
            Admission::Limited {
                retry_after_secs: 900,
                ..
            }
        ),
        "{limited:?}"
    );
}

/// what this catches: a paced class arming the shared backoff, which froze every class for a
/// minute each time one caller was busy.
#[test]
fn pacing_one_class_never_arms_the_shared_backoff() {
    let dir = tempfile::tempdir().expect("tmp");
    let b = paced_at_twenty(dir.path());
    admitted(&b, GhClass::Beacon, NOW);
    assert!(matches!(
        b.reserve_class(&gist_args(), NOW, GhClass::Beacon)
            .expect("reserve"),
        Reservation::Paced { .. }
    ));
    assert_eq!(b.backoff_wait_secs(NOW), 0);
    assert!(b
        .reserve_class(&gist_args(), NOW, GhClass::Registry)
        .expect("reserve")
        .allowed());
}

#[test]
fn every_call_to_github_is_quota_relevant_and_local_ones_are_not() {
    // what this catches (card 73e67eb6, 2026-11-30): a pr/run/issue/workflow call passing
    // unbudgeted (the account hit its limit on unguarded `pr checks` loops), or a free local
    // command (--version, config, auth token) spending budget.
    let args = |line: &str| {
        line.split_whitespace()
            .map(String::from)
            .collect::<Vec<_>>()
    };
    for spends in [
        "api /gists",
        "gist edit",
        "auth status",
        "pr view 6322",
        "pr checks 6322",
        "pr list",
        "pr merge 6322",
        "run view 1",
        "run list",
        "issue view 5",
        "workflow run ci",
        "repo view",
        "release list",
        "search prs x",
    ] {
        assert!(is_quota_relevant(&args(spends)), "{spends} talks to GitHub");
    }
    for free in [
        "--version",
        "version",
        "help",
        "config get git_protocol",
        "alias list",
        "completion -s bash",
        "auth token",
        "auth login",
        "auth refresh",
    ] {
        assert!(!is_quota_relevant(&args(free)), "{free} is local");
    }
    assert!(!is_quota_relevant(&[]), "no command spends nothing");
}

#[test]
fn non_quota_command_never_consumes_budget() {
    // what this catches: spamming `gh --version` can't exhaust the budget.
    let dir = tempfile::tempdir().expect("tmp");
    let b = paced_at_twenty(dir.path());
    for _ in 0..100 {
        assert!(b
            .reserve_class(&["--version".to_string()], NOW, GhClass::Interactive)
            .expect("reserve")
            .allowed());
    }
    assert_eq!(b.snapshot(NOW).expect("snapshot").sent, 0);
}

#[test]
fn githubs_count_at_the_floor_limits_every_class_until_reset() {
    // what this catches: the governor spending the account's last requests, which a person's own
    // gh use needs; GitHub's count, not ours, decides.
    let dir = tempfile::tempdir().expect("tmp");
    let b = GhBudget::at(dir.path());
    let reset = now_seconds() + 600.0;
    b.note_rate_limit(&format!(
        "x-ratelimit-remaining: 40\nx-ratelimit-reset: {}\n",
        reset as i64
    ));
    assert_eq!(b.quota_snapshot().map(|(r, _)| r), Some(40));
    for class in GhClass::ALL {
        assert!(matches!(
            b.reserve_class(&gist_args(), now_seconds(), class)
                .expect("reserve"),
            Reservation::Limited { .. }
        ));
    }

    let roomy = tempfile::tempdir().expect("tmp");
    let b2 = GhBudget::at(roomy.path());
    b2.note_rate_limit(&format!(
        "x-ratelimit-remaining: 4900\nx-ratelimit-reset: {}\n",
        reset as i64
    ));
    assert!(b2
        .reserve_class(&gist_args(), now_seconds(), GhClass::Interactive)
        .expect("reserve")
        .allowed());
}

#[test]
fn note_rate_limit_honors_retry_after_seconds() {
    // what this catches: secondary-limit `retry-after` header.
    let dir = tempfile::tempdir().expect("tmp");
    let b = GhBudget::at(dir.path());
    b.note_rate_limit("retry-after: 120\n");
    assert!(b.backoff_wait_secs(now_seconds()) >= 100);
}

#[test]
fn split_include_separates_headers_from_body() {
    let (h, body) = split_include_output("HTTP/2 200\nx-ratelimit-remaining: 9\n\n{\"ok\":1}");
    assert!(h.contains("x-ratelimit-remaining: 9"));
    assert_eq!(body, "{\"ok\":1}");
}
