use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;

use ratatui_kit::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use tokio::sync::mpsc;

use super::*;

enum Item {
    Event(Event),
    Error(io::ErrorKind),
    Panic,
}

/// 按脚本吐事件；脚本耗尽后表现为无输入的终端。
struct FakeSource(VecDeque<Item>);

impl RawEventSource for FakeSource {
    fn poll(&mut self, timeout: Duration) -> io::Result<bool> {
        if self.0.is_empty() {
            std::thread::sleep(timeout.min(Duration::from_millis(5)));
            return Ok(false);
        }
        Ok(true)
    }

    fn read(&mut self) -> io::Result<Event> {
        match self.0.pop_front().expect("poll reported ready") {
            Item::Event(event) => Ok(event),
            Item::Error(kind) => Err(io::Error::new(kind, "scripted read failure")),
            Item::Panic => panic!("scripted reader panic"),
        }
    }
}

#[derive(Clone, Default)]
struct CountingActions(Arc<AtomicUsize>);

impl EscapeActions for CountingActions {
    fn force_exit(&self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Item {
    Item::Event(Event::Key(KeyEvent::new(code, modifiers)))
}

fn ctrl_c() -> Item {
    key(KeyCode::Char('c'), KeyModifiers::CONTROL)
}

fn moved() -> Item {
    Item::Event(Event::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    }))
}

fn config(grace: Duration) -> ReaderConfig {
    ReaderConfig {
        poll_interval: Duration::from_millis(10),
        escape_grace: grace,
        max_in_flight: 4,
    }
}

fn spawn(
    items: Vec<Item>,
    liveness: Arc<Liveness>,
    actions: CountingActions,
    config: ReaderConfig,
) -> (InputReader, mpsc::UnboundedReceiver<Stamped>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let reader = InputReader::spawn(FakeSource(items.into()), tx, liveness, actions, config)
        .expect("spawn reader");
    (reader, rx)
}

fn recv_n(rx: &mut mpsc::UnboundedReceiver<Stamped>, n: usize) -> Vec<Stamped> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut out = Vec::new();
    while out.len() < n {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {n} events"
        );
        match rx.try_recv() {
            Ok(stamped) => out.push(stamped),
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
    out
}

#[test]
fn test_stamps_are_sequential_and_monotonic() {
    let items = vec![
        key(KeyCode::Char('a'), KeyModifiers::NONE),
        key(KeyCode::Char('b'), KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::NONE),
    ];
    let (mut reader, mut rx) = spawn(
        items,
        Arc::default(),
        CountingActions::default(),
        config(Duration::from_secs(2)),
    );
    let got = recv_n(&mut rx, 3);
    assert_eq!(got.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
    assert!(got.windows(2).all(|w| w[0].at <= w[1].at));
    reader.stop().expect("clean stop");
}

/// UI 不取事件时只丢无按键的鼠标移动，按键一个不丢。
#[test]
fn test_backpressure_drops_only_mouse_moves() {
    let mut items: Vec<Item> = (0..10).map(|_| moved()).collect();
    items.push(ctrl_c());
    items.push(key(KeyCode::Char('x'), KeyModifiers::NONE));
    let (mut reader, mut rx) = spawn(
        items,
        Arc::default(),
        CountingActions::default(),
        config(Duration::from_secs(2)),
    );
    // in_flight 上限 4：4 个移动 + 2 个按键。
    let got = recv_n(&mut rx, 6);
    reader.stop().expect("clean stop");
    assert!(
        rx.try_recv().is_err(),
        "dropped moves must not be delivered"
    );
    let keys = got
        .iter()
        .filter(|s| matches!(s.event, Event::Key(_)))
        .count();
    assert_eq!(keys, 2);
}

#[test]
fn test_read_error_is_surfaced_on_stop() {
    let (mut reader, mut rx) = spawn(
        vec![
            key(KeyCode::Char('a'), KeyModifiers::NONE),
            Item::Error(io::ErrorKind::BrokenPipe),
        ],
        Arc::default(),
        CountingActions::default(),
        config(Duration::from_secs(2)),
    );
    recv_n(&mut rx, 1);
    // 读线程出错退出后 sender 被丢弃，事件流结束。
    let deadline = Instant::now() + Duration::from_secs(5);
    while !matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)) {
        assert!(
            Instant::now() < deadline,
            "stream did not close after error"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let err = reader.stop().expect_err("error must surface");
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(err.to_string(), "scripted read failure");
}

#[test]
fn test_reader_panic_is_surfaced_on_stop() {
    let (mut reader, _rx) = spawn(
        vec![Item::Panic],
        Arc::default(),
        CountingActions::default(),
        config(Duration::from_secs(2)),
    );
    // 先让读线程执行到 panic，否则 stop 可能抢在第一次读取之前生效。
    let deadline = Instant::now() + Duration::from_secs(5);
    while !reader.handle.as_ref().is_some_and(|h| h.is_finished()) {
        assert!(Instant::now() < deadline, "reader never panicked");
        std::thread::sleep(Duration::from_millis(2));
    }
    let err = reader.stop().expect_err("panic must surface");
    assert!(
        err.to_string().contains("scripted reader panic"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_stop_joins_promptly() {
    let (mut reader, _rx) = spawn(
        Vec::new(),
        Arc::default(),
        CountingActions::default(),
        ReaderConfig {
            poll_interval: Duration::from_millis(100),
            ..config(Duration::from_secs(2))
        },
    );
    let started = Instant::now();
    reader.stop().expect("clean stop");
    assert!(started.elapsed() < Duration::from_millis(150));
}

/// UI 一直不确认第二次 Ctrl+C：宽限期后强退恰好一次。
#[test]
fn test_unresponsive_ui_triggers_force_exit_once() {
    let liveness = Arc::new(Liveness::default());
    let actions = CountingActions::default();
    let (mut reader, _rx) = spawn(
        vec![ctrl_c(), ctrl_c()],
        liveness.clone(),
        actions.clone(),
        config(Duration::from_millis(50)),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while actions.0.load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "escape never fired");
        std::thread::sleep(Duration::from_millis(5));
    }
    reader.stop().expect("clean stop");
    assert_eq!(actions.0.load(Ordering::Acquire), 1);
    assert!(!liveness.try_finish_ui(), "forcing must own the phase");
}

/// UI 已确认两次按键：不强退。
#[test]
fn test_responsive_ui_never_forces_exit() {
    let liveness = Arc::new(Liveness::default());
    let actions = CountingActions::default();
    let (mut reader, mut rx) = spawn(
        vec![ctrl_c(), ctrl_c()],
        liveness.clone(),
        actions.clone(),
        config(Duration::from_millis(50)),
    );
    for stamped in recv_n(&mut rx, 2) {
        liveness.ack(stamped.seq);
    }
    std::thread::sleep(Duration::from_millis(200));
    reader.stop().expect("clean stop");
    assert_eq!(actions.0.load(Ordering::Acquire), 0);
}

/// UI 已正常结束：即使武装也不再强退。
#[test]
fn test_finished_ui_wins_over_escape() {
    let liveness = Arc::new(Liveness::default());
    assert!(liveness.try_finish_ui());
    let actions = CountingActions::default();
    let (mut reader, _rx) = spawn(
        vec![ctrl_c(), ctrl_c()],
        liveness,
        actions.clone(),
        config(Duration::from_millis(20)),
    );
    std::thread::sleep(Duration::from_millis(150));
    reader.stop().expect("clean stop");
    assert_eq!(actions.0.load(Ordering::Acquire), 0);
}
