use std::time::{Duration, Instant};

use super::*;

const GRACE: Duration = Duration::from_secs(2);

fn alive(completed_seq: u64) -> LivenessView {
    LivenessView {
        completed_seq,
        exit_committed: false,
        ui_done: false,
    }
}

fn armed_watch(t0: Instant) -> EscapeWatch {
    let mut watch = EscapeWatch::new(GRACE);
    watch.on_ctrl_c(1, t0);
    watch.on_ctrl_c(2, t0 + Duration::from_millis(50));
    watch
}

#[test]
fn test_single_press_does_not_arm() {
    let t0 = Instant::now();
    let mut watch = EscapeWatch::new(GRACE);
    watch.on_ctrl_c(1, t0);
    assert_eq!(watch.on_tick(t0 + GRACE * 2, alive(0)), Decision::Idle);
}

#[test]
fn test_presses_beyond_window_do_not_arm() {
    let t0 = Instant::now();
    let mut watch = EscapeWatch::new(GRACE);
    watch.on_ctrl_c(1, t0);
    watch.on_ctrl_c(2, t0 + Duration::from_millis(1100));
    assert_eq!(watch.on_tick(t0 + GRACE * 3, alive(0)), Decision::Idle);
}

#[test]
fn test_double_press_waits_until_deadline() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    let deadline = t0 + Duration::from_millis(50) + GRACE;
    assert_eq!(
        watch.on_tick(t0 + Duration::from_millis(100), alive(1)),
        Decision::WaitUntil(deadline)
    );
}

#[test]
fn test_unacknowledged_double_press_forces_exit() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    assert_eq!(watch.on_tick(t0 + GRACE * 2, alive(1)), Decision::ForceExit);
}

#[test]
fn test_ui_ack_disarms() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    assert_eq!(watch.on_tick(t0 + GRACE * 2, alive(2)), Decision::Idle);
    // 解除后不会因旧期限再触发。
    assert_eq!(watch.on_tick(t0 + GRACE * 3, alive(2)), Decision::Idle);
}

#[test]
fn test_committed_exit_still_forces_when_ui_never_finishes() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    let view = LivenessView {
        completed_seq: 2,
        exit_committed: true,
        ui_done: false,
    };
    assert_eq!(watch.on_tick(t0 + GRACE * 2, view), Decision::ForceExit);
}

#[test]
fn test_ui_done_disarms() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    let view = LivenessView {
        completed_seq: 0,
        exit_committed: true,
        ui_done: true,
    };
    assert_eq!(watch.on_tick(t0 + GRACE * 2, view), Decision::Idle);
}

#[test]
fn test_mashing_does_not_extend_deadline() {
    let t0 = Instant::now();
    let mut watch = armed_watch(t0);
    watch.on_ctrl_c(3, t0 + Duration::from_millis(900));
    watch.on_ctrl_c(4, t0 + Duration::from_millis(1700));
    assert_eq!(
        watch.on_tick(t0 + Duration::from_millis(50) + GRACE, alive(1)),
        Decision::ForceExit
    );
}

#[test]
fn test_liveness_phase_is_exclusive() {
    let liveness = Liveness::default();
    assert!(liveness.try_finish_ui());
    assert!(!liveness.try_begin_forcing());
    assert!(liveness.view().ui_done);

    let liveness = Liveness::default();
    assert!(liveness.try_begin_forcing());
    assert!(!liveness.try_finish_ui());
}

#[test]
fn test_liveness_ack_is_monotonic() {
    let liveness = Liveness::default();
    liveness.ack(5);
    liveness.ack(3);
    assert_eq!(liveness.view().completed_seq, 5);
}
