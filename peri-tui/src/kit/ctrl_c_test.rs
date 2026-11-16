use std::time::{Duration, Instant};

use super::*;

#[test]
fn test_loading_first_press_cancels() {
    let now = Instant::now();
    assert_eq!(
        determine_ctrl_c_action(true, false, Some(now), now),
        CtrlCAction::Cancel
    );
}

#[test]
fn test_loading_after_cancel_enters_quit_confirmation() {
    let now = Instant::now();
    assert_eq!(
        determine_ctrl_c_action(true, true, None, now),
        CtrlCAction::FirstQuit
    );
}

#[test]
fn test_loading_after_cancel_double_press_quits() {
    let now = Instant::now();
    assert_eq!(
        determine_ctrl_c_action(true, true, Some(now), now + Duration::from_millis(300)),
        CtrlCAction::Quit
    );
}

#[test]
fn test_window_boundary_is_exclusive() {
    let now = Instant::now();
    assert_eq!(
        determine_ctrl_c_action(false, false, Some(now), now + DOUBLE_PRESS_WINDOW),
        CtrlCAction::FirstQuit
    );
}

/// 按键时间戳早于记录（读线程乱序或时钟回退）不得 panic，按窗口内处理。
#[test]
fn test_press_before_pending_is_saturated() {
    let now = Instant::now();
    assert_eq!(
        determine_ctrl_c_action(false, false, Some(now + Duration::from_millis(5)), now),
        CtrlCAction::Quit
    );
}

/// 取消记录只对发送时的 loading 周期有效。
#[test]
#[serial_test::serial]
fn test_cancel_record_expires_with_new_loading_epoch() {
    let epoch = loading_epoch();
    mark_cancel_sent(epoch);
    assert!(cancel_sent_in(epoch));
    assert!(!cancel_sent_in(epoch.wrapping_add(1)));
}

#[test]
fn test_only_false_to_true_starts_cycle() {
    assert!(starts_loading_cycle(false, true));
    assert!(!starts_loading_cycle(true, true));
    assert!(!starts_loading_cycle(true, false));
    assert!(!starts_loading_cycle(false, false));
}
