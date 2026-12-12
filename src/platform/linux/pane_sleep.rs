//! Linux pane sleep. Only the PTY session leader can establish a root.
//! Every signal uses a pidfd. A partial stop owns its rollback from the first
//! successful SIGSTOP; losing a numeric PID can never redirect SIGCONT.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs, io,
    io::Read,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

mod pageout;
#[cfg(test)]
mod pty_tests;
#[cfg(test)]
mod tests;

#[derive(Debug)]
pub(crate) struct PaneProcessTree {
    pid: u32,
    root: OwnedFd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneCpuSample(BTreeMap<u32, Member>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Member {
    parent: u32,
    session: u32,
    start: u64,
    ticks: [u64; 4], // user, system, waited-for children's user and system
    zombie: bool,
}

#[derive(Debug)]
struct Stopped {
    pid: u32,
    fd: Arc<OwnedFd>,
}

#[derive(Debug, Default)]
pub(crate) struct FrozenPaneProcesses {
    stopped: Vec<Stopped>,
    cancel_pageout: Arc<AtomicBool>,
}

fn changed() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "pane process tree changed or is busy",
    )
}

fn parse_stat(bytes: &[u8]) -> Option<(u8, Member)> {
    // comm can contain parentheses, whitespace, newline, and non-UTF-8.
    let rest = &bytes[bytes.iter().rposition(|&b| b == b')')? + 1..];
    let mut fields = std::str::from_utf8(rest).ok()?.split_ascii_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let parent = fields.next()?.parse().ok()?;
    let session = fields.nth(1)?.parse().ok()?;
    let ticks = [
        fields.nth(7)?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
        fields.next()?.parse().ok()?,
    ];
    let start = fields.nth(4)?.parse().ok()?;
    Some((
        state,
        Member {
            parent,
            session,
            start,
            ticks,
            zombie: state == b'Z',
        },
    ))
}

fn stat(path: impl AsRef<std::path::Path>) -> io::Result<(u8, Member)> {
    parse_stat(&fs::read(path)?).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidData))
}

fn pidfd(pid: u32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

fn signal(fd: &OwnedFd, sig: libc::c_int) -> io::Result<()> {
    loop {
        let ret = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if ret == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

impl PaneProcessTree {
    pub(crate) fn open(pid: u32, master_fd: RawFd) -> io::Result<Self> {
        // A container may bind-mount an ancestor namespace's procfs.
        // Numeric task IDs from such a mount cannot be passed to pidfd_open.
        let self_status = fs::read_to_string("/proc/self/status")?;
        let proc_pid = self_status
            .lines()
            .find_map(|line| line.strip_prefix("NSpid:"));
        if proc_pid.and_then(|ids| ids.trim().parse::<u32>().ok()) != Some(std::process::id()) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "procfs PID namespace mismatch",
            ));
        }
        let root = pidfd(pid)?;
        let mut session: libc::pid_t = 0;
        if unsafe { libc::ioctl(master_fd, libc::TIOCGSID, &mut session) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if session <= 0 || session as u32 != pid {
            return Err(changed());
        }
        signal(&root, 0)?;
        Ok(Self { pid, root })
    }

    pub(crate) fn sample(&self) -> io::Result<PaneCpuSample> {
        self.scan(false)
    }

    fn scan(&self, stopped: bool) -> io::Result<PaneCpuSample> {
        signal(&self.root, 0)?;
        let mut pending = VecDeque::new();
        // Include session members reparented away from the original shell.
        // Only read /proc contents for the session and its descendants.
        for entry in fs::read_dir("/proc")? {
            let Some(pid) = super::numeric_file_name(&entry?) else {
                continue;
            };
            let sid = unsafe { libc::getsid(pid as libc::pid_t) };
            if sid == self.pid as libc::pid_t {
                if pending.len() >= super::FOREGROUND_TREE_SCAN_LIMIT {
                    return Err(changed());
                }
                pending.push_back((pid, None));
            } else if sid < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(err);
                }
            }
        }
        let mut members = BTreeMap::new();
        let mut task_budget = super::FOREGROUND_TASK_ENTRY_LIMIT;
        let mut child_budget = super::FOREGROUND_CHILD_BYTE_LIMIT;
        while let Some((pid, parent)) = pending.pop_front() {
            if members.contains_key(&pid) {
                continue;
            }
            if members.len() >= super::FOREGROUND_TREE_SCAN_LIMIT {
                return Err(changed());
            }
            let (state, member) = stat(format!("/proc/{pid}/stat"))?;
            if parent.map_or(member.session != self.pid, |ppid| member.parent != ppid)
                || !matches!(
                    (stopped, state),
                    (false, b'S' | b'I') | (true, b'T') | (_, b'Z')
                )
            {
                return Err(changed());
            }
            // Children of non-leader threads and descendants that called setsid()
            // both belong to the pane. A truncated walk cannot authorize sleep.
            for task in fs::read_dir(format!("/proc/{pid}/task"))? {
                task_budget = task_budget.checked_sub(1).ok_or_else(changed)?;
                let task = task?;
                // A thread-group leader can exit while its worker threads
                // remain alive. Never mistake those workers for a dead job.
                if member.zombie && !matches!(stat(task.path().join("stat"))?.0, b'Z' | b'X') {
                    return Err(changed());
                }
                let file = fs::File::open(task.path().join("children"))?;
                let mut children = String::new();
                file.take(child_budget as u64 + 1)
                    .read_to_string(&mut children)?;
                child_budget = child_budget
                    .checked_sub(children.len())
                    .ok_or_else(changed)?;
                for child in children.split_ascii_whitespace() {
                    pending.push_back((child.parse().map_err(|_| changed())?, Some(pid)));
                }
            }
            members.insert(pid, member);
        }
        if members.get(&self.pid).is_none_or(|root| root.zombie) {
            return Err(changed());
        }
        signal(&self.root, 0)?;
        Ok(PaneCpuSample(members))
    }

    pub(crate) fn freeze(
        &self,
        expected: &PaneCpuSample,
        pageout: bool,
    ) -> io::Result<FrozenPaneProcesses> {
        if self.sample()? != *expected {
            return Err(changed());
        }
        let mut frozen = FrozenPaneProcesses::default();
        let deadline = Instant::now() + Duration::from_millis(250);
        // Stop parents first, so a shell cannot interpret a stopped foreground
        // agent as a job-control return to its prompt. Wake in reverse order.
        let mut pending = expected.0.iter().collect::<Vec<_>>();
        let mut done = HashSet::new();
        while !pending.is_empty() {
            let before = pending.len();
            let mut deferred = Vec::new();
            for (pid_ref, member) in pending {
                let pid = *pid_ref;
                if expected.0.contains_key(&member.parent) && !done.contains(&member.parent) {
                    deferred.push((pid_ref, member));
                    continue;
                }
                if !member.zombie {
                    let fd = pidfd(pid)?;
                    let (state, current) = stat(format!("/proc/{pid}/stat"))?;
                    if &current != member
                        || !matches!(state, b'S' | b'I')
                        || !threads_in_state(pid, false)?
                    {
                        return Err(changed());
                    }
                    // Check that the original leader still exists just before
                    // signalling a descendant first identified by its numeric PID.
                    signal(&self.root, 0)?;
                    signal(&fd, libc::SIGSTOP)?;
                    frozen.stopped.push(Stopped {
                        pid,
                        fd: Arc::new(fd),
                    });
                    while !threads_in_state(pid, true)? {
                        if Instant::now() >= deadline {
                            return Err(changed());
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                done.insert(pid);
            }
            if deferred.len() == before {
                return Err(changed());
            }
            pending = deferred;
        }
        if self.scan(true)? != *expected {
            return Err(changed());
        }
        if pageout {
            pageout::start(&frozen);
        }
        Ok(frozen)
    }
}

fn threads_in_state(pid: u32, stopped: bool) -> io::Result<bool> {
    let mut count = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task"))? {
        count += 1;
        if count > super::FOREGROUND_TASK_ENTRY_LIMIT {
            return Err(changed());
        }
        let (state, _) = stat(task?.path().join("stat"))?;
        if !matches!((stopped, state), (true, b'T') | (false, b'S' | b'I')) {
            return Ok(false);
        }
    }
    Ok(count > 0)
}

impl FrozenPaneProcesses {
    pub(crate) fn wake(&mut self) -> io::Result<()> {
        self.cancel_pageout.store(true, Ordering::Release);
        let mut error = None;
        // Keep any still-live failed handles for a retry. ESRCH means that
        // exact process exited, even if another process now uses its PID.
        for index in (0..self.stopped.len()).rev() {
            let stopped = &self.stopped[index];
            match signal(&stopped.fd, libc::SIGCONT) {
                Err(err) if err.raw_os_error() != Some(libc::ESRCH) => error = Some(err),
                _ => {
                    self.stopped.remove(index);
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

impl Drop for FrozenPaneProcesses {
    fn drop(&mut self) {
        if let Err(err) = self.wake() {
            tracing::error!(%err, "could not resume stopped pane processes");
        }
    }
}
