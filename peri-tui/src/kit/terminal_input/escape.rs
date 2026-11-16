//! 逃生通道的活性判定：UI 是否在第二次 Ctrl+C 后及时作出响应。
//!
//! 单一权威：Ctrl+C 的语义（取消 / 退出确认 / 退出）只由 UI handler 裁决；
//! 这里只判断 UI 是否还活着。读线程按键时刻戳与 UI 共用 [`DOUBLE_PRESS_WINDOW`]。

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::kit::ctrl_c::DOUBLE_PRESS_WINDOW;

/// 第二次 Ctrl+C 后 UI 未响应多久判定为卡死。
pub(crate) const UNRESPONSIVE_GRACE: Duration = Duration::from_secs(2);

const PHASE_ACTIVE: u8 = 0;
const PHASE_UI_DONE: u8 = 1;
const PHASE_FORCING: u8 = 2;

/// UI 与读线程共享的活性信号。每个 fullscreen pass 新建一份。
#[derive(Debug, Default)]
pub(crate) struct Liveness {
    /// UI 已完成分发的最大事件序号。
    completed_seq: AtomicU64,
    /// UI 已决定退出（Ctrl+C 双击或 /exit）。
    exit_committed: AtomicBool,
    phase: AtomicU8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LivenessView {
    pub(crate) completed_seq: u64,
    pub(crate) exit_committed: bool,
    pub(crate) ui_done: bool,
}

impl Liveness {
    pub(crate) fn ack(&self, seq: u64) {
        self.completed_seq.fetch_max(seq, Ordering::AcqRel);
    }

    pub(crate) fn commit_exit(&self) {
        self.exit_committed.store(true, Ordering::Release);
    }

    /// 渲染循环已退出并恢复终端。与 [`Self::try_begin_forcing`] 互斥，只有一方成功。
    pub(crate) fn try_finish_ui(&self) -> bool {
        self.transition(PHASE_UI_DONE)
    }

    /// 逃生通道接管退出。失败表示 UI 已正常结束或另一方已在强退。
    pub(crate) fn try_begin_forcing(&self) -> bool {
        self.transition(PHASE_FORCING)
    }

    fn transition(&self, to: u8) -> bool {
        self.phase
            .compare_exchange(PHASE_ACTIVE, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn view(&self) -> LivenessView {
        LivenessView {
            completed_seq: self.completed_seq.load(Ordering::Acquire),
            exit_committed: self.exit_committed.load(Ordering::Acquire),
            ui_done: self.phase.load(Ordering::Acquire) != PHASE_ACTIVE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    Idle,
    /// 尚在宽限期内，最晚此刻再检查一次。
    WaitUntil(Instant),
    ForceExit,
}

#[derive(Debug, Clone, Copy)]
struct Armed {
    seq: u64,
    deadline: Instant,
}

/// 纯状态机：双击 Ctrl+C 武装，UI 确认后解除，超时判定强退。
#[derive(Debug)]
pub(crate) struct EscapeWatch {
    grace: Duration,
    last_press: Option<Instant>,
    armed: Option<Armed>,
}

impl EscapeWatch {
    pub(crate) fn new(grace: Duration) -> Self {
        Self {
            grace,
            last_press: None,
            armed: None,
        }
    }

    pub(crate) fn on_ctrl_c(&mut self, seq: u64, at: Instant) {
        let is_double = self
            .last_press
            .is_some_and(|last| at.saturating_duration_since(last) < DOUBLE_PRESS_WINDOW);
        // 已武装时不顺延期限：UI 卡死时用户连按不应无限推迟逃生。
        if is_double && self.armed.is_none() {
            self.armed = Some(Armed {
                seq,
                deadline: at + self.grace,
            });
        }
        self.last_press = Some(at);
    }

    pub(crate) fn on_tick(&mut self, now: Instant, view: LivenessView) -> Decision {
        let Some(armed) = self.armed else {
            return Decision::Idle;
        };
        if view.ui_done || (view.completed_seq >= armed.seq && !view.exit_committed) {
            self.armed = None;
            return Decision::Idle;
        }
        // 已决定退出时即使确认过按键也要等到 UI 真正结束：退出帧本身可能卡住。
        if now >= armed.deadline {
            Decision::ForceExit
        } else {
            Decision::WaitUntil(armed.deadline)
        }
    }
}

#[cfg(test)]
#[path = "escape_test.rs"]
mod escape_tests;
