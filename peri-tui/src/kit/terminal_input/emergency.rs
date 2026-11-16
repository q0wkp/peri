//! 逃生通道的强制退出流程，以及收尾阶段的 Ctrl+C 处理。
//!
//! 每一步都放在独立线程并限时：UI 卡在写终端（如终端流控暂停）时，恢复序列本身也可能
//! 阻塞，任何一步都不能拖住退出。未完成的步骤记录到 tracing，不掩盖。

use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::mpsc;
use std::time::Duration;

use parking_lot::Mutex;
use ratatui_kit::crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, DisableFocusChange, DisableMouseCapture},
    execute,
    terminal::{LeaveAlternateScreen, disable_raw_mode},
};

/// 恢复终端与提示用户各自的时限。
pub(crate) const RESTORE_BUDGET: Duration = Duration::from_millis(500);
/// 与正常退出相同的清理（取消后台任务 + teardown）的总时限。
pub(crate) const CLEANUP_BUDGET: Duration = Duration::from_secs(3);
/// 被 Ctrl+C 中断的进程按惯例以 128 + SIGINT 退出。
pub(crate) const INTERRUPTED_EXIT_CODE: i32 = 130;

pub(crate) type CleanupFuture = Pin<Box<dyn Future<Output = ()>>>;

/// 与正常退出相同的清理。闭包在专用线程上构造 future，并经 `handle.block_on` 驱动：
/// UI 线程（`block_on` 主线程）卡死不影响它，future 本身也无需 `Send`。
pub(crate) struct EmergencyCleanup {
    pub(crate) handle: tokio::runtime::Handle,
    pub(crate) run: Box<dyn FnOnce() -> CleanupFuture + Send>,
}

static CLEANUP: Mutex<Option<EmergencyCleanup>> = Mutex::new(None);

pub(crate) fn install_cleanup(cleanup: EmergencyCleanup) {
    *CLEANUP.lock() = Some(cleanup);
}

/// 正常退出路径取回清理闭包，避免与逃生通道重复执行。
pub(crate) fn clear_cleanup() {
    CLEANUP.lock().take();
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StepOutcome {
    Done,
    Failed(String),
    TimedOut,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EscapeReport {
    pub(crate) restore: StepOutcome,
    pub(crate) clear_status: StepOutcome,
    pub(crate) notice: StepOutcome,
    pub(crate) cleanup: StepOutcome,
}

impl EscapeReport {
    fn log(&self) {
        for (step, outcome) in [
            ("restore_terminal", &self.restore),
            ("clear_program_status", &self.clear_status),
            ("notify_user", &self.notice),
            ("cleanup", &self.cleanup),
        ] {
            if *outcome != StepOutcome::Done {
                tracing::error!(step, ?outcome, "forced exit step did not complete");
            }
        }
    }
}

/// 在独立线程执行 `step`，最多等待 `budget`；超时后线程继续留在后台直到进程退出。
pub(crate) fn run_bounded<F>(name: &'static str, budget: Duration, step: F) -> StepOutcome
where
    F: FnOnce() -> io::Result<()> + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(format!("peri-escape-{name}"))
        .spawn(move || {
            let _ = tx.send(step());
        });
    if let Err(error) = spawned {
        return StepOutcome::Failed(error.to_string());
    }
    match rx.recv_timeout(budget) {
        Ok(Ok(())) => StepOutcome::Done,
        Ok(Err(error)) => StepOutcome::Failed(error.to_string()),
        Err(mpsc::RecvTimeoutError::Timeout) => StepOutcome::TimedOut,
        // 步骤线程 panic：发送端随栈展开被丢弃。
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            StepOutcome::Failed(format!("{name} step panicked"))
        }
    }
}

/// 强退步骤依次恢复终端、清状态、提示并清理；每步独立限时，失败不阻止后续步骤。
pub(crate) fn escape_sequence<R, S, N>(
    restore: R,
    clear_status: S,
    notice: N,
    cleanup: Option<EmergencyCleanup>,
    restore_budget: Duration,
    cleanup_budget: Duration,
) -> EscapeReport
where
    R: FnOnce() -> io::Result<()> + Send + 'static,
    S: FnOnce() -> io::Result<()> + Send + 'static,
    N: FnOnce() -> io::Result<()> + Send + 'static,
{
    let restore = run_bounded("restore", restore_budget, restore);
    let clear_status = run_bounded("clear-status", restore_budget, clear_status);
    let notice = run_bounded("notice", restore_budget, notice);
    let cleanup = match cleanup {
        Some(EmergencyCleanup { handle, run }) => {
            run_bounded("cleanup", cleanup_budget, move || {
                handle.block_on(run());
                Ok(())
            })
        }
        None => StepOutcome::Skipped,
    };
    EscapeReport {
        restore,
        clear_status,
        notice,
        cleanup,
    }
}

/// 恢复终端到 shell 可用状态。幂等：与 ratatui-kit 的正常恢复重复执行无害。
///
/// raw mode 先关：它不经 stdout，写终端被流控卡住时也能生效。随后持有 stdout 锁直到
/// 进程退出，阻止仍在运行的 UI 线程再把帧画回已恢复的终端。
pub(crate) fn restore_terminal() -> io::Result<()> {
    let raw = disable_raw_mode();
    let mut out = io::stdout().lock();
    let sequences = execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen,
        Show
    );
    std::mem::forget(out);
    raw.and(sequences)
}

fn write_notice(message: String) -> io::Result<()> {
    let mut err = io::stderr().lock();
    writeln!(err, "{message}")?;
    err.flush()
}

fn clear_program_status(is_tty: bool) -> io::Result<()> {
    if !is_tty {
        return Ok(());
    }
    #[cfg(unix)]
    let path = "/dev/tty";
    #[cfg(windows)]
    let path = "CONOUT$";
    let mut terminal = std::fs::OpenOptions::new().write(true).open(path)?;
    clear_program_status_to(&mut terminal, is_tty)
}

fn clear_program_status_to(writer: &mut impl Write, is_tty: bool) -> io::Result<()> {
    crate::kit::program_status::clear_to(writer, is_tty)
}

fn write_escape_notice_to(
    writer: &mut impl Write,
    message: &str,
    resume_hint: Option<&str>,
) -> io::Result<()> {
    writeln!(writer, "{message}")?;
    if let Some(hint) = resume_hint {
        writeln!(writer, "{hint}")?;
    }
    writer.flush()
}

fn write_escape_notice(message: String, resume_hint: Option<String>) -> io::Result<()> {
    let mut err = io::stderr().lock();
    write_escape_notice_to(&mut err, &message, resume_hint.as_deref())
}

/// UI 卡死时由读线程调用：恢复终端、提示、限时清理，然后退出进程。
pub(crate) fn force_exit_process(
    notice: String,
    resume_hint: Option<String>,
    stdout_is_tty: bool,
) -> ! {
    tracing::error!("UI unresponsive after double Ctrl+C; forcing exit");
    let cleanup = CLEANUP.lock().take();
    let report = escape_sequence(
        restore_terminal,
        move || clear_program_status(stdout_is_tty),
        move || write_escape_notice(notice, resume_hint),
        cleanup,
        RESTORE_BUDGET,
        CLEANUP_BUDGET,
    );
    report.log();
    std::process::exit(INTERRUPTED_EXIT_CODE)
}

/// 正常 teardown 期间（终端已恢复，Ctrl+C 恢复为 SIGINT）让 Ctrl+C 生效。
///
/// 第一次 SIGINT 给正在进行的清理 [`CLEANUP_BUDGET`] 时限，到期退出；第二次立即退出。
/// 进程级 SIGINT 处置一经 tokio 接管无法还原，故在这里显式实现中断语义。
pub(crate) fn spawn_teardown_interrupt_guard(notice: String) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to listen for SIGINT during teardown");
            return;
        }
        tracing::warn!("SIGINT during teardown; bounding cleanup");
        if let Err(error) = write_notice(notice) {
            tracing::warn!(%error, "failed to print teardown interrupt notice");
        }
        let deadline = std::thread::Builder::new()
            .name("peri-teardown-deadline".into())
            .spawn(|| {
                std::thread::sleep(CLEANUP_BUDGET);
                tracing::error!("teardown did not finish within budget after SIGINT; exiting");
                std::process::exit(INTERRUPTED_EXIT_CODE);
            });
        if let Err(error) = deadline {
            tracing::error!(%error, "failed to arm teardown deadline; exiting now");
            std::process::exit(INTERRUPTED_EXIT_CODE);
        }
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "failed to listen for second SIGINT during teardown");
            return;
        }
        tracing::error!("second SIGINT during teardown; exiting without waiting for cleanup");
        std::process::exit(INTERRUPTED_EXIT_CODE);
    })
}

#[cfg(test)]
#[path = "emergency_test.rs"]
mod emergency_tests;
