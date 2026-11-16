use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::*;

const SHORT: Duration = Duration::from_millis(100);

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

fn cleanup_with<F>(rt: &tokio::runtime::Runtime, make: F) -> EmergencyCleanup
where
    F: FnOnce() -> CleanupFuture + Send + 'static,
{
    EmergencyCleanup {
        handle: rt.handle().clone(),
        run: Box::new(make),
    }
}

#[test]
fn test_all_steps_complete() {
    let rt = runtime();
    let cleaned = Arc::new(AtomicBool::new(false));
    let flag = cleaned.clone();
    let report = escape_sequence(
        || Ok(()),
        || Ok(()),
        || Ok(()),
        Some(cleanup_with(&rt, move || {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                flag.store(true, Ordering::Release);
            })
        })),
        SHORT,
        SHORT * 5,
    );
    assert_eq!(
        report,
        EscapeReport {
            restore: StepOutcome::Done,
            clear_status: StepOutcome::Done,
            notice: StepOutcome::Done,
            cleanup: StepOutcome::Done,
        }
    );
    assert!(cleaned.load(Ordering::Acquire));
}

#[test]
fn test_escape_notice_includes_captured_resume_hint() {
    let mut output = Vec::new();
    write_escape_notice_to(&mut output, "UI stalled", Some("Resume with peri -r abc")).unwrap();
    assert_eq!(output, b"UI stalled\nResume with peri -r abc\n");
}

#[test]
fn test_escape_status_clear_skips_non_tty_stdout() {
    clear_program_status(false).unwrap();
}

/// 恢复终端卡住（写终端阻塞）时不得拖住后续步骤与退出。
#[test]
fn test_blocked_restore_times_out_and_cleanup_still_runs() {
    let rt = runtime();
    let started = Instant::now();
    let report = escape_sequence(
        || {
            std::thread::sleep(Duration::from_secs(30));
            Ok(())
        },
        || Ok(()),
        || Ok(()),
        Some(cleanup_with(&rt, || Box::pin(async {}))),
        SHORT,
        SHORT * 5,
    );
    assert_eq!(report.restore, StepOutcome::TimedOut);
    assert_eq!(report.clear_status, StepOutcome::Done);
    assert_eq!(report.notice, StepOutcome::Done);
    assert_eq!(report.cleanup, StepOutcome::Done);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn test_hung_cleanup_is_bounded() {
    let rt = runtime();
    let started = Instant::now();
    let report = escape_sequence(
        || Ok(()),
        || Ok(()),
        || Ok(()),
        Some(cleanup_with(&rt, || Box::pin(std::future::pending()))),
        SHORT,
        SHORT * 2,
    );
    assert_eq!(report.cleanup, StepOutcome::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn test_step_errors_and_panics_are_reported() {
    let report = escape_sequence(
        || Err(io::Error::other("tty gone")),
        || Err(io::Error::other("status tty gone")),
        || panic!("notice exploded"),
        None,
        SHORT,
        SHORT,
    );
    assert_eq!(report.restore, StepOutcome::Failed("tty gone".into()));
    assert_eq!(
        report.clear_status,
        StepOutcome::Failed("status tty gone".into())
    );
    assert_eq!(
        report.notice,
        StepOutcome::Failed("notice step panicked".into())
    );
    assert_eq!(report.cleanup, StepOutcome::Skipped);
}

/// 渲染循环所在的 `block_on` 线程卡死时，清理仍由运行时 worker 推进完成。
#[test]
fn test_cleanup_progresses_while_block_on_thread_is_stuck() {
    let rt = Arc::new(runtime());
    let stuck_rt = rt.clone();
    let release = Arc::new(AtomicBool::new(false));
    let stuck_release = release.clone();
    let stuck = std::thread::spawn(move || {
        stuck_rt.block_on(async move {
            // 同步阻塞，模拟卡在一帧内的 UI。
            while !stuck_release.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    });
    let report = escape_sequence(
        || Ok(()),
        || Ok(()),
        || Ok(()),
        Some(cleanup_with(&rt, || {
            Box::pin(async {
                let worker =
                    tokio::spawn(async { tokio::time::sleep(Duration::from_millis(5)).await });
                worker.await.expect("worker task");
            })
        })),
        SHORT,
        Duration::from_secs(2),
    );
    release.store(true, Ordering::Release);
    stuck.join().expect("stuck thread");
    assert_eq!(report.cleanup, StepOutcome::Done);
}

#[test]
#[serial_test::serial]
fn test_clear_cleanup_removes_registration() {
    let rt = runtime();
    install_cleanup(cleanup_with(&rt, || Box::pin(async {})));
    clear_cleanup();
    assert!(CLEANUP.lock().is_none());
}
