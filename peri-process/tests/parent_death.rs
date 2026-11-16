#![cfg(all(unix, any(target_os = "linux", target_os = "macos")))]
//! Crash-cleanup regressions: owner process death must not leave owned groups running.

use peri_process::ProcessTree;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(5);
const PIDS: &str = "PERI_PARENT_DEATH_PIDS";

#[test]
#[ignore = "subprocess entry point, invoked by sigkilled_owner_kills_group_and_grandchildren"]
fn parent_death_fixture_entry() {
    let path = PathBuf::from(std::env::var_os(PIDS).unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async move {
        let mut server_tree = ProcessTree::new().unwrap();
        let guard_pid =
            first_guard_child().expect("lifeline guard must be the first session child");

        // MCP-style stdio server whose descendant stays in the dedicated group.
        let mut server = tokio::process::Command::new("bash");
        server
            .args(["-c", "sleep 300 & echo $! > \"$0\"; exec cat", "grandchild"])
            .current_dir(path.parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        server_tree.prepare(&mut server);
        let server_child = server.spawn().unwrap();
        server_tree.attach(&server_child).unwrap();

        let mut detached = tokio::process::Command::new("sleep");
        detached.arg("300").stdin(Stdio::null());
        let mut detached_tree = ProcessTree::new().unwrap();
        detached_tree.prepare(&mut detached);
        let detached_child = detached.spawn().unwrap();
        detached_tree.attach(&detached_child).unwrap();
        detached_tree.disarm().unwrap();

        {
            // [回归测试] A replacement guard must inherit every still-owned process group.
            assert_eq!(unsafe { libc::kill(guard_pid, libc::SIGKILL) }, 0);
            let mut status = 0;
            assert_eq!(
                unsafe { libc::waitpid(guard_pid, &mut status, 0) },
                guard_pid
            );
            drop(ProcessTree::new().expect("a dead lifeline guard must be restarted"));
        }

        let grandchild = path.parent().unwrap().join("grandchild");
        let deadline = Instant::now() + LIMIT;
        while !grandchild.is_file() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let pids = format!(
            "{} {}",
            server_child.id().unwrap(),
            detached_child.id().unwrap()
        );
        std::fs::write(path.with_extension("tmp"), pids).unwrap();
        std::fs::rename(path.with_extension("tmp"), &path).unwrap();
        // Hold every owner; only the SIGKILL from the test ends this process.
        std::future::pending::<()>().await;
        drop((server_tree, server_child, detached_tree, detached_child));
    });
}

#[cfg(target_os = "macos")]
fn first_guard_child() -> Option<i32> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let own_pid = std::process::id() as i32;
    String::from_utf8(output.stdout)
        .ok()?
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse::<i32>().ok()?;
            let parent = fields.next()?.parse::<i32>().ok()?;
            // Only the guard exists before tool spawn; ps itself must be excluded.
            (parent == own_pid && unsafe { libc::getsid(pid) } == pid).then_some(pid)
        })
}

#[cfg(target_os = "linux")]
fn first_guard_child() -> Option<i32> {
    let task_dir = std::fs::read_dir("/proc/self/task").ok()?;
    for task in task_dir.flatten() {
        let children = std::fs::read_to_string(task.path().join("children")).ok()?;
        for child in children
            .split_whitespace()
            .filter_map(|pid| pid.parse::<i32>().ok())
        {
            let stat = std::fs::read_to_string(format!("/proc/{child}/stat")).ok()?;
            let fields = stat
                .rsplit_once(") ")?
                .1
                .split_whitespace()
                .collect::<Vec<_>>();
            let session = fields.get(3)?.parse::<i32>().ok()?;
            if session == child {
                return Some(child);
            }
        }
    }
    None
}

#[test]
fn sigkilled_owner_kills_group_and_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pids_path = dir.path().join("pids");
    let mut fixture = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "parent_death_fixture_entry",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(PIDS, &pids_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let pids = wait_for_file(&pids_path);
    let mut fields = pids.split_whitespace().map(|f| f.parse::<i32>().unwrap());
    let (leader, detached) = (fields.next().unwrap(), fields.next().unwrap());
    let grandchild: i32 = wait_for_file(&dir.path().join("grandchild"))
        .trim()
        .parse()
        .unwrap();
    assert!(exists(-leader) && exists(grandchild) && exists(-detached));

    unsafe { libc::kill(fixture.id() as i32, libc::SIGKILL) };
    fixture.wait().unwrap();

    let gone = wait_until(|| !exists(-leader) && !exists(grandchild));
    let detached_alive = exists(-detached);
    // Disarmed lifetime belongs to the test now; reclaim it before asserting.
    unsafe { libc::kill(-detached, libc::SIGKILL) };
    assert!(gone, "owned group or grandchild survived owner SIGKILL");
    assert!(
        detached_alive,
        "disarmed group must outlive its former owner"
    );
    assert!(wait_until(|| !exists(-detached)));
}

#[test]
fn spawning_thread_exit_does_not_kill_child() {
    let (tree, mut child) = std::thread::spawn(|| {
        let mut command = Command::new("sleep");
        command.arg("300").stdin(Stdio::null());
        let mut tree = ProcessTree::new().unwrap();
        tree.prepare_std(&mut command);
        let child = command.spawn().unwrap();
        tree.attach_pid(child.id()).unwrap();
        (tree, child)
    })
    .join()
    .unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let survived = child.try_wait().unwrap().is_none();
    tree.terminate();
    child.wait().unwrap();
    tree.wait_for_exit_blocking();
    assert!(survived, "child died when its spawning thread exited");
}

fn exists(target: i32) -> bool {
    unsafe { libc::kill(target, 0) == 0 }
}

fn wait_until(condition: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    condition()
}

fn wait_for_file(path: &Path) -> String {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Ok(contents) = std::fs::read_to_string(path) {
            if !contents.trim().is_empty() {
                return contents;
            }
        }
        assert!(Instant::now() < deadline, "fixture did not write {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
