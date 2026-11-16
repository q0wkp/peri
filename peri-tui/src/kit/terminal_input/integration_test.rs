//! 脚本化终端集成测试：真实读线程 + 补丁后的 ratatui-kit 渲染循环 + 生产 Ctrl+C handler。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use ratatui_kit::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_kit::prelude::*;

use super::*;
use crate::kit::atoms::{ACP_STATE, POPUP_KIND, QUIT_PENDING_SINCE};
use crate::kit::event_handlers;

/// 每个事件在上一个事件被读取 `delay` 后才就绪，模拟真实按键节奏。
struct TimedSource {
    items: VecDeque<(Duration, Event)>,
    ready_at: Instant,
}

impl TimedSource {
    fn new(items: Vec<(Duration, Event)>) -> Self {
        let first = items.first().map_or(Duration::ZERO, |(delay, _)| *delay);
        Self {
            items: items.into(),
            ready_at: Instant::now() + first,
        }
    }
}

impl RawEventSource for TimedSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        if self.items.is_empty() {
            std::thread::sleep(timeout);
            return Ok(false);
        }
        let wait = self.ready_at.saturating_duration_since(Instant::now());
        if wait > timeout {
            std::thread::sleep(timeout);
            return Ok(false);
        }
        std::thread::sleep(wait);
        Ok(true)
    }

    fn read(&mut self) -> io::Result<Event> {
        let (_, event) = self.items.pop_front().expect("poll reported ready");
        let next = self
            .items
            .front()
            .map_or(Duration::ZERO, |(delay, _)| *delay);
        self.ready_at = Instant::now() + next;
        Ok(event)
    }
}

#[derive(Clone, Default)]
struct CountingActions(Arc<AtomicUsize>);

impl EscapeActions for CountingActions {
    fn force_exit(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

/// 绘制不落到真实终端。
struct NullScreen;

impl TerminalImpl for NullScreen {
    type Event = Event;

    fn event_stream(&mut self) -> io::Result<BoxStream<'static, Event>> {
        Err(io::Error::other("NullScreen has no input"))
    }

    fn received_ctrl_c(event: Event) -> bool {
        CrossTerminal::received_ctrl_c(event)
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        let mut terminal = ratatui_kit::ratatui::Terminal::new(
            ratatui_kit::ratatui::backend::TestBackend::new(20, 4),
        )
        .expect("test backend");
        match terminal.draw(f) {
            Ok(_) => Ok(()),
            Err(never) => match never {},
        }
    }

    fn insert_before<F>(&mut self, _height: u16, _draw_fn: F) -> io::Result<()>
    where
        F: FnOnce(&mut Buffer),
    {
        Ok(())
    }
}

#[derive(Default, Props)]
struct ProbeProps {
    /// 模拟流式输出：组件状态持续变更。
    busy: bool,
    /// 第一次 Ctrl+C 后的那一帧同步阻塞这么久，模拟 UI 卡顿导致的投递延迟。
    stall: Option<Duration>,
    stalled: Arc<AtomicBool>,
}

#[component]
fn Probe(props: &ProbeProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    {
        let mut ctx = hooks.use_context_mut::<SystemContext>();
        ctx.set_auto_quit_on_ctrl_c(false);
    }
    let mut ticks = hooks.use_state(|| 0u64);
    let busy = props.busy;
    hooks.use_future(async move {
        if busy {
            loop {
                ticks.set(ticks.get().wrapping_add(1));
                tokio::task::yield_now().await;
            }
        }
    });
    let exit = Arc::new(Mutex::new(Some(hooks.use_exit())));
    event_handlers::register_global_handlers(
        &mut hooks,
        Handler::from(move |_: ()| {
            if let Some(mut exit) = exit.lock().take() {
                mark_exit_committed();
                exit();
            }
        }),
    );
    let quit_pending = hooks.use_atom(&QUIT_PENDING_SINCE);
    if let Some(stall) = props.stall
        && quit_pending.read().is_some()
        && !props.stalled.swap(true, Ordering::AcqRel)
    {
        std::thread::sleep(stall);
    }
    element!(Text(text: "probe"))
}

fn ctrl_c() -> Event {
    Event::Key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
}

fn reset_ui_state() {
    crate::kit::atoms::init_atoms();
    *QUIT_PENDING_SINCE.state().write() = None;
    *POPUP_KIND.state().write() = None;
    ACP_STATE.state().write().is_loading = false;
}

/// 运行一个 fullscreen pass；`budget` 内渲染循环未返回则视为未退出。
async fn run_probe(
    props: ProbeProps,
    items: Vec<(Duration, Event)>,
    budget: Duration,
) -> (bool, CountingActions) {
    let actions = CountingActions::default();
    let (terminal, outcome) = PeriTerminal::with_parts(
        NullScreen,
        TimedSource::new(items),
        actions.clone(),
        ReaderConfig {
            poll_interval: Duration::from_millis(10),
            ..ReaderConfig::default()
        },
        pacer::frame_interval_from(None),
    )
    .expect("terminal");
    let terminal = ratatui_kit::Terminal::new(terminal).expect("wrap terminal");
    let mut element = element!(Probe(busy: props.busy, stall: props.stall, stalled: props.stalled));
    let exited = tokio::time::timeout(
        budget,
        element.fullscreen_with_terminal(terminal, RunOptions::default()),
    )
    .await;
    let exited = match exited {
        Ok(result) => {
            result.expect("render loop");
            true
        }
        Err(_) => false,
    };
    outcome.take().expect("reader outcome");
    (exited, actions)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn test_double_press_50ms_exits_render_loop() {
    reset_ui_state();
    let (exited, actions) = run_probe(
        ProbeProps::default(),
        vec![
            (Duration::from_millis(20), ctrl_c()),
            (Duration::from_millis(50), ctrl_c()),
        ],
        Duration::from_secs(3),
    )
    .await;
    assert!(exited, "double Ctrl+C 50ms apart must quit");
    assert_eq!(actions.0.load(Ordering::Acquire), 0);
}

/// UI 卡顿 1.5s 使第二次按键晚到，但两次按键只隔 300ms：按按键时刻判 Quit。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn test_stamped_time_wins_over_delivery_delay() {
    reset_ui_state();
    let (exited, actions) = run_probe(
        ProbeProps {
            stall: Some(Duration::from_millis(1500)),
            ..ProbeProps::default()
        },
        vec![
            (Duration::from_millis(20), ctrl_c()),
            (Duration::from_millis(300), ctrl_c()),
        ],
        Duration::from_secs(4),
    )
    .await;
    assert!(
        exited,
        "presses 300ms apart must quit despite late delivery"
    );
    assert_eq!(actions.0.load(Ordering::Acquire), 0);
}

/// 两次按键隔 1.2s：超出双击窗口，不退出。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn test_presses_beyond_window_do_not_exit() {
    reset_ui_state();
    let (exited, _) = run_probe(
        ProbeProps::default(),
        vec![
            (Duration::from_millis(20), ctrl_c()),
            (Duration::from_millis(1200), ctrl_c()),
        ],
        Duration::from_millis(1800),
    )
    .await;
    assert!(!exited);
}

/// 组件状态持续写入（流式输出）时输入不被饿死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn test_input_not_starved_by_continuous_state_writes() {
    reset_ui_state();
    let (exited, actions) = run_probe(
        ProbeProps {
            busy: true,
            ..ProbeProps::default()
        },
        vec![
            (Duration::from_millis(50), ctrl_c()),
            (Duration::from_millis(50), ctrl_c()),
        ],
        Duration::from_secs(3),
    )
    .await;
    assert!(exited, "input starved by state wakes");
    assert_eq!(actions.0.load(Ordering::Acquire), 0);
}

/// 已武装且 UI 卡死超过宽限期：逃生通道接管，且之后 UI 结束不再重复恢复。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial_test::serial]
async fn test_stuck_ui_hands_over_to_escape() {
    reset_ui_state();
    let actions = CountingActions::default();
    let (terminal, outcome) = PeriTerminal::with_parts(
        NullScreen,
        TimedSource::new(vec![
            (Duration::from_millis(10), ctrl_c()),
            (Duration::from_millis(50), ctrl_c()),
        ]),
        actions.clone(),
        ReaderConfig {
            poll_interval: Duration::from_millis(10),
            escape_grace: Duration::from_millis(100),
            ..ReaderConfig::default()
        },
        None,
    )
    .expect("terminal");
    // 不运行渲染循环：事件永远不被取走，等价于 UI 卡死。
    let deadline = Instant::now() + Duration::from_secs(3);
    while actions.0.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "escape never fired");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!terminal.liveness.try_finish_ui());
    drop(terminal);
    outcome.take().expect("reader outcome");
    assert_eq!(actions.0.load(Ordering::Acquire), 1);
}

// ---- 帧节流基准（手动运行，选 `pacer::DEFAULT_MAX_FPS` 的依据）----
//
// ./scripts/cargo-rmcp-patched.sh test --locked -p peri-tui --release --lib -- \
//     kit::terminal_input::integration_tests::bench_state_wake_frame_cap --ignored --nocapture

#[cfg(target_os = "linux")]
#[derive(Default, Props)]
struct BenchProps {
    wake_every: Duration,
    draws: Arc<AtomicUsize>,
}

#[cfg(target_os = "linux")]
#[component]
fn BenchProbe(props: &BenchProps, mut hooks: Hooks) -> impl Into<AnyElement<'static>> {
    let mut ticks = hooks.use_state(|| 0u64);
    let wake_every = props.wake_every;
    hooks.use_future(async move {
        loop {
            tokio::time::sleep(wake_every).await;
            ticks.set(ticks.get().wrapping_add(1));
        }
    });
    props.draws.fetch_add(1, Ordering::Relaxed);
    let tick = ticks.get();
    let body: String = (0..60)
        .map(|row| format!("{row:>3} {}\n", "streamed token ".repeat(12)) + &tick.to_string())
        .collect();
    element!(Text(text: body))
}

/// 200x60 离屏终端：保留真实的 diff 与缓冲区开销。
#[cfg(target_os = "linux")]
struct BenchScreen(ratatui_kit::ratatui::Terminal<ratatui_kit::ratatui::backend::TestBackend>);

#[cfg(target_os = "linux")]
impl TerminalImpl for BenchScreen {
    type Event = Event;

    fn event_stream(&mut self) -> io::Result<BoxStream<'static, Event>> {
        Err(io::Error::other("BenchScreen has no input"))
    }

    fn received_ctrl_c(event: Event) -> bool {
        CrossTerminal::received_ctrl_c(event)
    }

    fn draw<F>(&mut self, f: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        match self.0.draw(f) {
            Ok(_) => Ok(()),
            Err(never) => match never {},
        }
    }

    fn insert_before<F>(&mut self, _height: u16, _draw_fn: F) -> io::Result<()>
    where
        F: FnOnce(&mut Buffer),
    {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn process_cpu_ticks() -> u64 {
    let stat = std::fs::read_to_string("/proc/self/stat").expect("proc stat");
    let fields: Vec<&str> = stat
        .rsplit_once(") ")
        .expect("stat format")
        .1
        .split(' ')
        .collect();
    fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark; run manually with --ignored --nocapture"]
async fn bench_state_wake_frame_cap() {
    const RUN: Duration = Duration::from_secs(4);
    for wake_ms in [2u64, 20] {
        for fps in ["0", "120", "60", "30"] {
            let draws = Arc::new(AtomicUsize::new(0));
            let (terminal, _outcome) = PeriTerminal::with_parts(
                BenchScreen(
                    ratatui_kit::ratatui::Terminal::new(
                        ratatui_kit::ratatui::backend::TestBackend::new(200, 60),
                    )
                    .unwrap(),
                ),
                TimedSource::new(Vec::new()),
                CountingActions::default(),
                ReaderConfig::default(),
                pacer::frame_interval_from(Some(fps)),
            )
            .unwrap();
            let terminal = ratatui_kit::Terminal::new(terminal).unwrap();
            let mut element = element!(BenchProbe(
                wake_every: Duration::from_millis(wake_ms),
                draws: draws.clone(),
            ));
            let cpu_before = process_cpu_ticks();
            let _ = tokio::time::timeout(
                RUN,
                element.fullscreen_with_terminal(terminal, RunOptions::default()),
            )
            .await;
            let cpu_ticks = process_cpu_ticks() - cpu_before;
            // /proc 以 USER_HZ（Linux 恒为 100）计时。
            let cpu_pct = cpu_ticks as f64 / RUN.as_secs_f64();
            let fps_seen = draws.load(Ordering::Relaxed) as f64 / RUN.as_secs_f64();
            println!(
                "wake={wake_ms:>2}ms cap={fps:>3} renders/s={fps_seen:>7.1} cpu={cpu_pct:>5.1}%"
            );
        }
    }
}
