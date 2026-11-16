//! Ctrl+C 判定的共享规则：双击窗口与 loading 周期内的取消记录。
//!
//! UI handler（语义：Cancel / FirstQuit / Quit）与输入读线程（活性：逃生通道）
//! 共用 [`DOUBLE_PRESS_WINDOW`]，两侧对「双击」的理解必须一致。

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// 两次 Ctrl+C 被视为一次「双击」的最大按键间隔。
pub(crate) const DOUBLE_PRESS_WINDOW: Duration = Duration::from_secs(1);

/// 每次 loading false→true 递增；取消记录按周期失效，避免上一轮的取消影响下一轮。
static LOADING_EPOCH: AtomicU64 = AtomicU64::new(0);
/// 已发送取消的 loading 周期。
static CANCEL_SENT_EPOCH: Mutex<Option<u64>> = Mutex::new(None);

/// Ctrl+C 的行为由状态纯函数决定，确保可测试。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum CtrlCAction {
    /// 发送取消请求给 agent（本轮 loading 首次按下）
    Cancel,
    /// 启动或重置退出倒计时
    FirstQuit,
    /// 窗口内双击——立即退出
    Quit,
}

/// 根据 loading、本轮是否已取消及退出计时器决定 Ctrl+C 的行为。
///
/// loading 时第一次按下取消 agent；取消已发出后再按进入退出确认，
/// 这样 agent 卡住不响应取消时用户仍能通过 Ctrl+C 退出。
pub(crate) fn determine_ctrl_c_action(
    loading: bool,
    cancel_sent: bool,
    quit_pending: Option<Instant>,
    pressed_at: Instant,
) -> CtrlCAction {
    if loading && !cancel_sent {
        return CtrlCAction::Cancel;
    }
    match quit_pending {
        Some(t) if pressed_at.saturating_duration_since(t) < DOUBLE_PRESS_WINDOW => {
            CtrlCAction::Quit
        }
        _ => CtrlCAction::FirstQuit,
    }
}

/// 在 `ACP_STATE.is_loading` 的唯一 true 写入点调用，记录 loading 周期边界。
pub(crate) fn observe_loading(was_loading: bool, is_loading: bool) {
    if starts_loading_cycle(was_loading, is_loading) {
        LOADING_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

fn starts_loading_cycle(was_loading: bool, is_loading: bool) -> bool {
    !was_loading && is_loading
}

pub(crate) fn loading_epoch() -> u64 {
    LOADING_EPOCH.load(Ordering::Acquire)
}

pub(crate) fn cancel_sent_in(epoch: u64) -> bool {
    *CANCEL_SENT_EPOCH.lock() == Some(epoch)
}

pub(crate) fn mark_cancel_sent(epoch: u64) {
    *CANCEL_SENT_EPOCH.lock() = Some(epoch);
}

#[cfg(test)]
#[path = "ctrl_c_test.rs"]
mod ctrl_c_tests;
