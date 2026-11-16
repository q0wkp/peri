//! Tests

use std::time::{Duration, Instant};

use super::*;
use crate::kit::atoms::{ACTIVE_PANEL, OPEN_PANELS};

fn setup_atoms() {
    crate::kit::atoms::init_atoms();
    *OPEN_PANELS.state().write() = Vec::new();
    *ACTIVE_PANEL.state().write() = None;
}

#[test]
#[serial_test::serial]
fn test_setup_atoms_initializes_empty() {
    setup_atoms();
    assert!(OPEN_PANELS.state().read().is_empty());
    assert!(ACTIVE_PANEL.state().read().is_none());
}

// ── apply_ctrl_c 测试（读写 atom 的完整迁移；纯判定见 ctrl_c_test.rs）──────

fn reset_ctrl_c_state() {
    crate::kit::atoms::init_atoms();
    *QUIT_PENDING_SINCE.state().write() = None;
    ACP_STATE.state().write().is_loading = false;
}

/// [回归测试] 两次 Ctrl+C 间隔 50ms 必须退出。
///
/// 历史背景：曾以处理时刻做 200ms 防重入，输入积压后两次真实按键在同一 tick 内
/// 被处理，第二次被当作「重复分发」吞掉，表现为双击偶发不退出。
#[test]
#[serial_test::serial]
fn test_ctrl_c_rapid_double_press_quits() {
    reset_ctrl_c_state();
    let t0 = Instant::now();
    assert_eq!(apply_ctrl_c(t0), CtrlCAction::FirstQuit);
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_millis(50)),
        CtrlCAction::Quit
    );
}

#[test]
#[serial_test::serial]
fn test_ctrl_c_presses_beyond_window_rearm() {
    reset_ctrl_c_state();
    let t0 = Instant::now();
    assert_eq!(apply_ctrl_c(t0), CtrlCAction::FirstQuit);
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_millis(1200)),
        CtrlCAction::FirstQuit
    );
}

/// loading 语义 B：取消 → 再按进入退出确认 → 再按退出。
#[test]
#[serial_test::serial]
fn test_ctrl_c_loading_cancel_then_double_press_quits() {
    reset_ctrl_c_state();
    // 用 push_acp_state 的同一入口开启新 loading 周期，避免继承旧周期的取消记录。
    crate::kit::ctrl_c::observe_loading(false, true);
    ACP_STATE.state().write().is_loading = true;
    let t0 = Instant::now();
    assert_eq!(apply_ctrl_c(t0), CtrlCAction::Cancel);
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_millis(100)),
        CtrlCAction::FirstQuit
    );
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_millis(200)),
        CtrlCAction::Quit
    );
}

/// 新一轮 loading 重置：上一轮已取消不影响本轮第一次 Ctrl+C。
#[test]
#[serial_test::serial]
fn test_ctrl_c_new_loading_cycle_cancels_again() {
    reset_ctrl_c_state();
    crate::kit::ctrl_c::observe_loading(false, true);
    ACP_STATE.state().write().is_loading = true;
    let t0 = Instant::now();
    assert_eq!(apply_ctrl_c(t0), CtrlCAction::Cancel);
    crate::kit::ctrl_c::observe_loading(true, false);
    crate::kit::ctrl_c::observe_loading(false, true);
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_secs(5)),
        CtrlCAction::Cancel
    );
}

/// Issue 2026-08-05 验收：transport 死亡且 notifier 兜底复位后
/// （is_loading=false），Ctrl+C 退出链路恢复可达。
#[test]
#[serial_test::serial]
fn test_disconnected_recovery_makes_ctrl_c_quit_reachable() {
    reset_ctrl_c_state();
    let t0 = Instant::now();
    assert_eq!(apply_ctrl_c(t0), CtrlCAction::FirstQuit);
    assert_eq!(
        apply_ctrl_c(t0 + Duration::from_millis(500)),
        CtrlCAction::Quit
    );
}
