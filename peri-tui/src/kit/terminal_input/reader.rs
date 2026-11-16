//! 终端输入读线程：进程内唯一的 stdin 读者。
//!
//! 读线程在取到事件的瞬间打时间戳，UI 再忙也不改变按键时刻；同时运行逃生通道的
//! 活性检查——UI 卡死时读线程仍在运行，这是它能可靠强退的前提。

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ratatui_kit::crossterm::event::{self, Event, KeyEventKind, MouseEventKind};
use tokio::sync::mpsc::UnboundedSender;

use super::escape::{Decision, EscapeWatch, Liveness};
use crate::kit::focus_router::{GlobalShortcut, classify_global_shortcut};

/// 终端原始事件来源；生产实现为 crossterm 全局读取器，测试注入脚本化来源。
pub(crate) trait RawEventSource: Send + 'static {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool>;
    fn read(&mut self) -> io::Result<Event>;
}

pub(crate) struct CrosstermSource;

impl RawEventSource for CrosstermSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        event::poll(timeout)
    }

    fn read(&mut self) -> io::Result<Event> {
        event::read()
    }
}

/// 逃生通道判定强退后的动作；只有赢得 `Active→Forcing` 的一方会被调用。
pub(crate) trait EscapeActions: Send + 'static {
    fn force_exit(&self);
}

#[derive(Debug)]
pub(crate) struct Stamped {
    pub(crate) seq: u64,
    pub(crate) at: Instant,
    pub(crate) event: Event,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReaderConfig {
    /// 无输入时的最长阻塞时长；决定停止与活性检查的响应延迟。
    pub(crate) poll_interval: Duration,
    pub(crate) escape_grace: Duration,
    /// UI 未取走的事件超过该数时丢弃无按键的鼠标移动。
    pub(crate) max_in_flight: usize,
}

impl Default for ReaderConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(100),
            escape_grace: super::escape::UNRESPONSIVE_GRACE,
            max_in_flight: 256,
        }
    }
}

/// 读线程与 UI 事件流共享的状态。
#[derive(Debug, Default)]
pub(crate) struct ReaderShared {
    stop: AtomicBool,
    pub(crate) in_flight: AtomicUsize,
    error: Mutex<Option<io::Error>>,
}

pub(crate) struct InputReader {
    shared: Arc<ReaderShared>,
    handle: Option<JoinHandle<()>>,
}

impl InputReader {
    pub(crate) fn spawn(
        source: impl RawEventSource,
        tx: UnboundedSender<Stamped>,
        liveness: Arc<Liveness>,
        actions: impl EscapeActions,
        config: ReaderConfig,
    ) -> io::Result<Self> {
        let shared = Arc::new(ReaderShared::default());
        let thread_shared = shared.clone();
        let handle = std::thread::Builder::new()
            .name("peri-input-reader".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let mut source = source;
                let result = run(
                    &mut source,
                    &tx,
                    &liveness,
                    &actions,
                    &thread_shared,
                    config,
                );
                if let Err(error) = result {
                    tracing::error!(%error, "terminal input reader stopped on error");
                    *thread_shared.error.lock() = Some(error);
                }
            })?;
        Ok(Self {
            shared,
            handle: Some(handle),
        })
    }

    pub(crate) fn shared(&self) -> Arc<ReaderShared> {
        self.shared.clone()
    }

    /// 停止并等待读线程退出，返回其读取错误或 panic。
    pub(crate) fn stop(&mut self) -> io::Result<()> {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take()
            && let Err(payload) = handle.join()
        {
            let message = payload
                .downcast_ref::<&str>()
                .map(|s| (*s).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "non-string panic payload".to_string());
            return Err(io::Error::other(format!(
                "terminal input reader panicked: {message}"
            )));
        }
        match self.shared.error.lock().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        // 两次 fullscreen 之间不得并存两个 stdin 读者；错误已由 stop 的调用方取走或在此记录。
        if self.handle.is_some()
            && let Err(error) = self.stop()
        {
            tracing::error!(%error, "terminal input reader failed");
        }
    }
}

fn run(
    source: &mut impl RawEventSource,
    tx: &UnboundedSender<Stamped>,
    liveness: &Liveness,
    actions: &impl EscapeActions,
    shared: &ReaderShared,
    config: ReaderConfig,
) -> io::Result<()> {
    let mut watch = EscapeWatch::new(config.escape_grace);
    let mut next_seq = 1u64;
    let mut warned_drop = false;
    let mut wait_until: Option<Instant> = None;
    while !shared.stop.load(Ordering::Acquire) {
        let timeout = match wait_until {
            Some(deadline) => deadline
                .saturating_duration_since(Instant::now())
                .min(config.poll_interval),
            None => config.poll_interval,
        };
        if source.poll(timeout)? {
            let event = source.read()?;
            // 读线程不在 tokio 上下文中，用 std 时钟；生产运行时两者同源。
            let at = Instant::now();
            let seq = next_seq;
            next_seq += 1;
            if is_ctrl_c_press(&event) {
                watch.on_ctrl_c(seq, at);
            }
            if is_droppable(&event)
                && shared.in_flight.load(Ordering::Acquire) >= config.max_in_flight
            {
                if !warned_drop {
                    warned_drop = true;
                    tracing::warn!(
                        in_flight = config.max_in_flight,
                        "UI is not draining terminal input; dropping mouse move events"
                    );
                }
            } else {
                shared.in_flight.fetch_add(1, Ordering::AcqRel);
                if tx.send(Stamped { seq, at, event }).is_err() {
                    // UI 端已结束事件流。
                    return Ok(());
                }
            }
        }
        wait_until = match watch.on_tick(Instant::now(), liveness.view()) {
            Decision::Idle => None,
            Decision::WaitUntil(deadline) => Some(deadline),
            Decision::ForceExit => {
                if liveness.try_begin_forcing() {
                    actions.force_exit();
                }
                return Ok(());
            }
        };
    }
    Ok(())
}

fn is_ctrl_c_press(event: &Event) -> bool {
    matches!(event, Event::Key(key)
        if key.kind == KeyEventKind::Press
            && classify_global_shortcut(key) == Some(GlobalShortcut::Quit))
}

/// 人类按键、粘贴、尺寸变化的速率有界，绝不丢弃；只有无按键移动可能成洪流。
fn is_droppable(event: &Event) -> bool {
    matches!(event, Event::Mouse(mouse) if mouse.kind == MouseEventKind::Moved)
}

#[cfg(test)]
#[path = "reader_test.rs"]
mod reader_tests;
