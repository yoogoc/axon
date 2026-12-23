use axon_realmd::{RestartLimits, RestartPolicy, RestartStatus, Supervisor};

#[test]
fn retries_are_consumed_once_and_backoff_is_bounded() {
    let mut supervisor = Supervisor::default();
    let limits = RestartLimits {
        policy: RestartPolicy::OnFailure,
        max_retries: 3,
        initial_delay: 10,
        max_delay: 25,
    };
    let mut now = 0;
    for deadline in [10, 30, 55] {
        assert_eq!(
            supervisor.report_exit(true, now, limits),
            RestartStatus::Waiting { deadline }
        );
        assert_eq!(supervisor.take_due(deadline - 1), None);
        assert_eq!(supervisor.take_due(deadline), Some(limits));
        assert_eq!(supervisor.take_due(deadline), None);
        now = deadline;
    }
    assert_eq!(
        supervisor.report_exit(true, now, limits),
        RestartStatus::CircuitOpen
    );
    assert_eq!(supervisor.take_due(u64::MAX), None);
    assert_eq!(supervisor.attempts(), 3);
    assert_eq!(
        supervisor.report_exit(false, now, limits),
        RestartStatus::Idle
    );
    assert_eq!(supervisor.attempts(), 0);
}
