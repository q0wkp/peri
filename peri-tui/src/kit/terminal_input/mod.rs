//! 终端输入子系统：独立读线程、按键时刻与 UI 卡死时的逃生通道。
//!
//! 读线程（[`reader`]）是进程内唯一的 stdin 读者，规则见 `docs/standards/tui.md`
//! 的 TUI-INPUT-001。[`PeriTerminal`] 把它接到补丁后的 ratatui-kit 渲染循环上。

pub(crate) mod clock;
pub(crate) mod emergency;
pub(crate) mod escape;
pub(crate) mod pacer;
pub(crate) mod reader;

use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::{Duration, Instant};

use futures::{FutureExt, StreamExt, future::BoxFuture, stream::BoxStream};
use parking_lot::Mutex;
use ratatui_kit::crossterm::event::Event;
use ratatui_kit::ratatui::{Frame, buffer::Buffer};
use ratatui_kit::{CrossTerminal, TerminalImpl};
use tokio::sync::mpsc;

pub(crate) use emergency::{
    EmergencyCleanup, clear_cleanup, install_cleanup, spawn_teardown_interrupt_guard,
};
use escape::Liveness;
use reader::{
    CrosstermSource, EscapeActions, InputReader, RawEventSource, ReaderConfig, ReaderShared,
    Stamped,
};

/// 当前 fullscreen pass 的活性信号；handler 经此告知逃生通道 UI 仍存活。
static CURRENT_LIVENESS: Mutex<Option<Arc<Liveness>>> = Mutex::new(None);

/// 正在分发的事件被读线程取到的时刻；非终端输入路径（无当前事件）返回 `None`。
pub(crate) fn event_instant() -> Option<Instant> {
    clock::current().map(|stamp| stamp.at)
}

/// 当前事件的语义已裁决。早于下一次取事件确认，避免慢帧被误判为卡死。
pub(crate) fn ack_current_event() {
    if let (Some(liveness), Some(stamp)) = (CURRENT_LIVENESS.lock().clone(), clock::current()) {
        liveness.ack(stamp.seq);
    }
}

/// UI 已决定退出（Ctrl+C 双击或 /exit）；退出帧卡住时逃生通道仍会接管。
pub(crate) fn mark_exit_committed() {
    if let Some(liveness) = CURRENT_LIVENESS.lock().clone() {
        liveness.commit_exit();
    }
}

/// 读线程的错误或 panic，在 fullscreen 返回后由调用方取出并上抛。
#[derive(Clone, Default)]
pub(crate) struct ReaderOutcome(Arc<Mutex<Option<io::Error>>>);

impl ReaderOutcome {
    pub(crate) fn take(&self) -> io::Result<()> {
        match self.0.lock().take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

struct ProcessEscape {
    notice: String,
    resume_hint: Option<String>,
    stdout_is_tty: bool,
}

impl EscapeActions for ProcessEscape {
    fn force_exit(&self) {
        emergency::force_exit_process(
            self.notice.clone(),
            self.resume_hint.clone(),
            self.stdout_is_tty,
        );
    }
}

/// ratatui-kit 终端实现：绘制委托 `screen`，输入来自独立读线程。
///
/// `Drop` 晚于 ratatui-kit 的终端恢复执行，此时标记 UI 结束并停止读线程。
pub(crate) struct PeriTerminal<S: TerminalImpl<Event = Event> = CrossTerminal> {
    screen: S,
    rx: Option<mpsc::UnboundedReceiver<Stamped>>,
    reader: InputReader,
    shared: Arc<ReaderShared>,
    liveness: Arc<Liveness>,
    frame_interval: Option<Duration>,
    outcome: ReaderOutcome,
}

impl PeriTerminal<CrossTerminal> {
    /// 进入 raw mode 与 alternate screen 后启动读线程。
    ///
    /// `escape_notice` 在 UI 线程预先翻译：i18n 状态是线程局部的。
    pub(crate) fn new(escape_notice: String) -> io::Result<(Self, ReaderOutcome)> {
        let screen = CrossTerminal::new()?;
        Self::with_parts(
            screen,
            CrosstermSource,
            ProcessEscape {
                notice: escape_notice,
                resume_hint: crate::kit::exit_hint::current_resume_hint(),
                stdout_is_tty: std::io::stdout().is_terminal(),
            },
            ReaderConfig::default(),
            pacer::frame_interval(),
        )
        .inspect_err(|_| {
            // 渲染循环未启动，其恢复守卫不存在：由这里退出 raw mode 与 alternate screen。
            ratatui_kit::ratatui::restore();
        })
    }
}

impl<S: TerminalImpl<Event = Event>> PeriTerminal<S> {
    pub(crate) fn with_parts(
        screen: S,
        source: impl RawEventSource,
        actions: impl EscapeActions,
        config: ReaderConfig,
        frame_interval: Option<Duration>,
    ) -> io::Result<(Self, ReaderOutcome)> {
        let liveness = Arc::new(Liveness::default());
        let (tx, rx) = mpsc::unbounded_channel();
        let reader = InputReader::spawn(source, tx, liveness.clone(), actions, config)?;
        clock::set_current(None);
        *CURRENT_LIVENESS.lock() = Some(liveness.clone());
        let outcome = ReaderOutcome::default();
        Ok((
            Self {
                screen,
                rx: Some(rx),
                shared: reader.shared(),
                reader,
                liveness,
                frame_interval,
                outcome: outcome.clone(),
            },
            outcome,
        ))
    }
}

impl<S: TerminalImpl<Event = Event>> TerminalImpl for PeriTerminal<S> {
    type Event = Event;

    fn event_stream(&mut self) -> io::Result<BoxStream<'static, Event>> {
        let mut rx = self
            .rx
            .take()
            .ok_or_else(|| io::Error::other("terminal input stream already taken"))?;
        let shared = self.shared.clone();
        let liveness = self.liveness.clone();
        let mut delivered: Option<u64> = None;
        Ok(futures::stream::poll_fn(move |cx| {
            // 渲染循环分发完一个事件才会再取下一个：这里即为上一事件的完成确认。
            if let Some(seq) = delivered.take() {
                liveness.ack(seq);
            }
            match rx.poll_recv(cx) {
                Poll::Ready(Some(stamped)) => {
                    shared.in_flight.fetch_sub(1, Ordering::AcqRel);
                    clock::set_current(Some(clock::Stamp {
                        seq: stamped.seq,
                        at: stamped.at,
                    }));
                    delivered = Some(stamped.seq);
                    Poll::Ready(Some(stamped.event))
                }
                Poll::Ready(None) => {
                    clock::set_current(None);
                    Poll::Ready(None)
                }
                Poll::Pending => {
                    clock::set_current(None);
                    Poll::Pending
                }
            }
        })
        .boxed())
    }

    fn received_ctrl_c(event: Event) -> bool {
        CrossTerminal::received_ctrl_c(event)
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        self.screen.draw(f)
    }

    fn insert_before<F>(&mut self, height: u16, draw_fn: F) -> io::Result<()>
    where
        F: FnOnce(&mut Buffer),
    {
        self.screen.insert_before(height, draw_fn)
    }

    fn enable_any_motion(&mut self) -> io::Result<()> {
        self.screen.enable_any_motion()
    }

    fn frame_pacer(&mut self, since_last_draw: Duration) -> Option<BoxFuture<'static, ()>> {
        let wait = pacer::remaining(self.frame_interval, since_last_draw)?;
        Some(peri_time::sleep(wait).boxed())
    }
}

impl<S: TerminalImpl<Event = Event>> Drop for PeriTerminal<S> {
    fn drop(&mut self) {
        // 失败表示逃生通道已接管退出；读线程随进程退出，这里的 join 不会返回。
        if !self.liveness.try_finish_ui() {
            tracing::warn!("terminal dropped after forced exit began");
        }
        if let Err(error) = self.reader.stop() {
            *self.outcome.0.lock() = Some(error);
        }
        let mut current = CURRENT_LIVENESS.lock();
        if current
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(live, &self.liveness))
        {
            *current = None;
        }
        clock::set_current(None);
    }
}

#[cfg(test)]
#[path = "integration_test.rs"]
mod integration_tests;
