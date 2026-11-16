//! Fallback cleanup of owned Unix process groups after Peri itself has died.
//! A forked guard holds the only read end of a CLOEXEC pipe; the kernel closes Peri's
//! write end on any exit (including SIGKILL), and the guard then kills registered groups.
//! PR_SET_PDEATHSIG is not used: it follows the spawning thread, not the process, and
//! only reaches the direct child, never descendants inside the dedicated group.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::sync::{Arc, Mutex, PoisonError};

const REGISTER: u8 = b'R';
const UNREGISTER: u8 = b'U';
const RECORD_LEN: usize = 5;
const CAPACITY: usize = 8192;
// Bounds how long a group that vanished unobserved stays a PGID-reuse candidate.
const PRUNE_INTERVAL_MS: libc::c_int = 1000;

static CURRENT: Mutex<Option<Arc<Lifeline>>> = Mutex::new(None);
// Parent-side ownership survives a guard crash so the replacement receives every live PGID.
static OWNED_GROUPS: Mutex<Vec<libc::pid_t>> = Mutex::new(Vec::new());

pub(super) struct Lifeline {
    writer: OwnedFd,
    guard_pid: libc::pid_t,
}

impl Lifeline {
    /// Shared guard for this process, restarted if it has died since the last use.
    pub(super) fn current() -> io::Result<Arc<Self>> {
        let mut current = CURRENT.lock().unwrap_or_else(PoisonError::into_inner);
        current_locked(&mut current)
    }

    fn start() -> io::Result<Self> {
        let (reader, writer) = cloexec_pipe()?;
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            guard_main(reader.as_raw_fd(), writer.as_raw_fd());
        }
        // Peri must not retain a read end, otherwise a dead guard would never yield EPIPE.
        drop(reader);
        Ok(Self {
            writer,
            guard_pid: pid,
        })
    }

    fn is_alive(&self) -> bool {
        let mut status = 0;
        // The guard is our child; a reaped or foreign-reaped guard can no longer protect anything.
        unsafe { libc::waitpid(self.guard_pid, &mut status, libc::WNOHANG) == 0 }
    }

    /// The child registers its own PGID before exec. Its inherited write end keeps the
    /// pipe open until exec, so Peri dying mid-spawn still delivers the record before EOF.
    pub(super) fn prepare_std(self: &Arc<Self>, command: &mut std::process::Command) {
        let lifeline = Arc::clone(self);
        unsafe {
            command.pre_exec(move || lifeline.register_current());
        }
    }

    fn register_current(&self) -> io::Result<()> {
        let record = encode(REGISTER, unsafe { libc::getpid() } as u32);
        let mut ignore: libc::sigaction = unsafe { std::mem::zeroed() };
        ignore.sa_sigaction = libc::SIG_IGN;
        let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
        // std resets SIGPIPE to default before pre_exec; a dead guard must fail the
        // spawn with EPIPE rather than silently killing the pre-exec child.
        if unsafe { libc::sigaction(libc::SIGPIPE, &ignore, &mut previous) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let written = write_record(self.writer.as_raw_fd(), &record);
        unsafe {
            libc::sigaction(libc::SIGPIPE, &previous, std::ptr::null_mut());
        }
        written
    }
}

/// Keep the parent-side set authoritative across guard replacement.
pub(super) fn register_group(pgid: u32) -> io::Result<()> {
    let pgid = libc::pid_t::try_from(pgid)
        .map_err(|_| io::Error::other("process group ID is out of range"))?;
    if pgid <= 1 {
        return Err(io::Error::other(
            "process group ID must be greater than one",
        ));
    }
    let mut current = CURRENT.lock().unwrap_or_else(PoisonError::into_inner);
    let lifeline = current_locked(&mut current)?;
    let mut groups = OWNED_GROUPS.lock().unwrap_or_else(PoisonError::into_inner);
    if !groups.contains(&pgid) && groups.len() == CAPACITY {
        return Err(io::Error::other("lifeline process-group capacity reached"));
    }
    write_record(lifeline.writer.as_raw_fd(), &encode(REGISTER, pgid as u32))?;
    if !groups.contains(&pgid) {
        groups.push(pgid);
    }
    Ok(())
}

pub(super) fn unregister_group(pgid: u32) -> io::Result<()> {
    let pgid = libc::pid_t::try_from(pgid)
        .map_err(|_| io::Error::other("process group ID is out of range"))?;
    let mut current = CURRENT.lock().unwrap_or_else(PoisonError::into_inner);
    remove_owned_group(pgid);
    let lifeline = current_locked(&mut current)?;
    write_record(
        lifeline.writer.as_raw_fd(),
        &encode(UNREGISTER, pgid as u32),
    )
}

fn current_locked(current: &mut Option<Arc<Lifeline>>) -> io::Result<Arc<Lifeline>> {
    if let Some(lifeline) = current.as_ref().filter(|lifeline| lifeline.is_alive()) {
        return Ok(Arc::clone(lifeline));
    }
    let lifeline = Arc::new(Lifeline::start()?);
    let groups = OWNED_GROUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for pgid in groups {
        if group_exists(pgid) {
            write_record(lifeline.writer.as_raw_fd(), &encode(REGISTER, pgid as u32))?;
        } else {
            remove_owned_group(pgid);
        }
    }
    *current = Some(Arc::clone(&lifeline));
    Ok(lifeline)
}

fn remove_owned_group(pgid: libc::pid_t) {
    OWNED_GROUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|&known| known != pgid);
}

fn cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let created = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let created = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if created == -1 {
        return Err(io::Error::last_os_error());
    }
    let pipe = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    for fd in [pipe.0.as_raw_fd(), pipe.1.as_raw_fd()] {
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(pipe)
}

fn encode(op: u8, pid: u32) -> [u8; RECORD_LEN] {
    let pid = pid.to_le_bytes();
    [op, pid[0], pid[1], pid[2], pid[3]]
}

/// Pipe writes up to PIPE_BUF are atomic, so concurrent records never interleave.
fn write_record(fd: RawFd, record: &[u8; RECORD_LEN]) -> io::Result<()> {
    loop {
        let count = unsafe { libc::write(fd, record.as_ptr().cast(), RECORD_LEN) };
        if count == RECORD_LEN as isize {
            return Ok(());
        }
        if count == -1 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
}

/// Runs in a forked child of a multithreaded process: async-signal-safe syscalls only,
/// no allocation, no return.
fn guard_main(reader: RawFd, writer: RawFd) -> ! {
    unsafe {
        // A private session keeps terminal job-control signals and SIGHUP away from the guard.
        libc::setsid();
        for signal in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGPIPE,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
        ] {
            let mut ignore: libc::sigaction = std::mem::zeroed();
            ignore.sa_sigaction = libc::SIG_IGN;
            libc::sigaction(signal, &ignore, std::ptr::null_mut());
        }
        libc::close(writer);
        // Inherited copies of Peri's pipes and sockets would otherwise suppress EOF/FIN.
        close_all_except(reader);
    }
    let mut registry = Registry::new();
    let mut buffer = [0_u8; 4096];
    let mut pending = 0_usize;
    loop {
        let mut poll = libc::pollfd {
            fd: reader,
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, PRUNE_INTERVAL_MS) } == 0 {
            registry.prune(group_exists);
            continue;
        }
        let free = &mut buffer[pending..];
        let count = unsafe { libc::read(reader, free.as_mut_ptr().cast(), free.len()) };
        if count == 0 {
            break;
        }
        if count < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            // Monitoring is lost while Peri may still be alive; killing live tools here
            // would be worse. Peri restarts a dead guard on the next ProcessTree.
            unsafe { libc::_exit(1) };
        }
        let filled = pending + count as usize;
        let complete = filled - filled % RECORD_LEN;
        for record in buffer[..complete].as_chunks::<RECORD_LEN>().0 {
            registry.apply(record, group_exists);
        }
        buffer.copy_within(complete..filled, 0);
        pending = filled - complete;
    }
    for &pgid in registry.groups() {
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    unsafe { libc::_exit(0) }
}

unsafe fn close_all_except(keep: RawFd) {
    #[cfg(target_os = "linux")]
    {
        let below = if keep > 0 {
            libc::syscall(libc::SYS_close_range, 0_u32, (keep - 1) as u32, 0_u32)
        } else {
            0
        };
        let above = libc::syscall(libc::SYS_close_range, (keep + 1) as u32, u32::MAX, 0_u32);
        if below == 0 && above == 0 {
            return;
        }
    }
    let mut limit: libc::rlimit = std::mem::zeroed();
    let limit = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
        limit.rlim_cur.min(1 << 20) as RawFd
    } else {
        65_536
    };
    for fd in 0..limit.max(keep + 1) {
        if fd != keep {
            libc::close(fd);
        }
    }
}

fn group_exists(pgid: libc::pid_t) -> bool {
    // EPERM means the PGID now belongs to another user: no longer ours to kill.
    unsafe { libc::kill(-pgid, 0) == 0 }
}

/// Fixed-capacity PGID set; the guard cannot allocate after fork.
pub(super) struct Registry {
    groups: [libc::pid_t; CAPACITY],
    len: usize,
}

impl Registry {
    pub(super) fn new() -> Self {
        Self {
            groups: [0; CAPACITY],
            len: 0,
        }
    }

    pub(super) fn groups(&self) -> &[libc::pid_t] {
        &self.groups[..self.len]
    }

    pub(super) fn apply(
        &mut self,
        &[op, a, b, c, d]: &[u8; RECORD_LEN],
        exists: impl Fn(libc::pid_t) -> bool,
    ) {
        let Ok(pgid) = libc::pid_t::try_from(u32::from_le_bytes([a, b, c, d])) else {
            return;
        };
        if pgid <= 1 {
            return;
        }
        let position = self.groups().iter().position(|&known| known == pgid);
        match (op, position) {
            (REGISTER, None) => {
                if self.len == CAPACITY {
                    self.prune(exists);
                }
                // A full table of live groups cannot record more; normal cleanup still applies.
                if self.len < CAPACITY {
                    self.groups[self.len] = pgid;
                    self.len += 1;
                }
            }
            (UNREGISTER, Some(index)) => self.remove(index),
            _ => {}
        }
    }

    pub(super) fn prune(&mut self, exists: impl Fn(libc::pid_t) -> bool) {
        let mut index = 0;
        while index < self.len {
            if exists(self.groups[index]) {
                index += 1;
            } else {
                self.remove(index);
            }
        }
    }

    fn remove(&mut self, index: usize) {
        self.len -= 1;
        self.groups[index] = self.groups[self.len];
    }
}

#[cfg(test)]
#[path = "lifeline_test.rs"]
mod tests;
