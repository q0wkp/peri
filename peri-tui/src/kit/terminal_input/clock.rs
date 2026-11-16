//! 正在分发的终端事件的按键时刻。
//!
//! 只由 [`super::PeriTerminal`] 的事件流在交出事件时写入，handler 在同一次分发内读取；
//! 补丁后的 ratatui-kit 渲染循环保证「取出一个事件即分发，不预取」，故槽内恒为当前事件。
//! 用进程级锁而不是 `thread_local`：渲染循环所在任务可能在运行时线程间迁移。

use std::time::Instant;

use parking_lot::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    /// 读线程分配的事件序号，从 1 开始单调递增。
    pub(crate) seq: u64,
    /// 读线程从终端取到该事件的时刻。
    pub(crate) at: Instant,
}

static CURRENT: Mutex<Option<Stamp>> = Mutex::new(None);

pub(super) fn set_current(stamp: Option<Stamp>) {
    *CURRENT.lock() = stamp;
}

pub(crate) fn current() -> Option<Stamp> {
    *CURRENT.lock()
}
