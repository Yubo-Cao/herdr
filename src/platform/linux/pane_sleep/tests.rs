use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
};

#[test]
fn stat_handles_non_utf8_comm_and_counts_reaped_children() {
    let (state, member) =
        parse_stat(b"987 (co)m\xff ) S 66 67 68 0 0 0 1 2 3 4 15 16 17 18 19 20 21 22 23").unwrap();
    assert_eq!(state, b'S');
    assert_eq!(
        (member.parent, member.session, member.ticks, member.start),
        (66, 68, [15, 16, 17, 18], 23)
    );
}

// Fixture is a new session with its own controlling terminal. Pipes carry an
// independent acknowledgement so buffered terminal echo cannot satisfy a test.
struct Tree {
    child: Child,
    detached: u32,
    grandchild: u32,
    grandchild_fd: Arc<OwnedFd>,
    master: OwnedFd,
    output: BufReader<std::process::ChildStdout>,
}

impl Tree {
    fn spawn() -> Self {
        let mut master = -1;
        let mut slave = -1;
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave) };
        for fd in [&master, &slave] {
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let mut command = Command::new("sh");
        // A grandchild in a different session models MCP servers with job
        // control detached from the agent's foreground process group.
        command.args([
            "-c",
            r#"
            setsid sh -c 'sleep 25 & echo "$$ $!"; wait' &
            while IFS= read -r line; do
                if [ "$line" = burn ]; then
                    sh -c 'i=0; while [ "$i" -lt 90000 ]; do i=$((i+1)); done'
                fi
                echo "got:$line"
            done
            wait
        "#,
        ]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let fd = slave.as_raw_fd();
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(fd, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        let mut ids = ready.split_whitespace().map(|id| id.parse().unwrap());
        let detached = ids.next().unwrap();
        let grandchild = ids.next().unwrap();
        let grandchild_fd = Arc::new(pidfd(grandchild).unwrap());
        assert_eq!(
            stat(format!("/proc/{grandchild}/stat")).unwrap().1.parent,
            detached
        );
        assert_eq!(
            stat(format!("/proc/{detached}/stat")).unwrap().1.parent,
            child.id()
        );
        Self {
            child,
            detached,
            grandchild,
            grandchild_fd,
            master,
            output,
        }
    }

    fn sample(&self, tree: &PaneProcessTree) -> PaneCpuSample {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(sample) = tree.sample() {
                if sample.0.len() == 3 {
                    return sample;
                }
            }
            assert!(Instant::now() < deadline, "fixture did not become idle");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        // pidfds are opened while this fixture owns its process. Both helpers
        // naturally expire even if the test worker itself is interrupted.
        let _ = signal(&self.grandchild_fd, libc::SIGTERM);
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

#[test]
fn freezes_descendants_across_sessions_and_resumes_in_order() {
    let mut fixture = Tree::spawn();
    let tree = PaneProcessTree::open(fixture.child.id(), fixture.master.as_raw_fd()).unwrap();
    assert!(PaneProcessTree::open(fixture.detached, fixture.master.as_raw_fd()).is_err());
    let sample = fixture.sample(&tree);
    let mut frozen = tree.freeze(&sample, false).unwrap();
    for pid in [fixture.child.id(), fixture.detached, fixture.grandchild] {
        assert_eq!(stat(format!("/proc/{pid}/stat")).unwrap().0, b'T');
    }
    assert!(fixture.child.try_wait().unwrap().is_none());
    frozen.wake().unwrap();
    fixture
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"one\ntwo\n")
        .unwrap();
    let mut output = String::new();
    fixture.output.read_line(&mut output).unwrap();
    fixture.output.read_line(&mut output).unwrap();
    assert_eq!(output, "got:one\ngot:two\n");
    let sample = fixture.sample(&tree);
    drop(tree.freeze(&sample, false).unwrap());
    assert_ne!(
        stat(format!("/proc/{}/stat", fixture.child.id()))
            .unwrap()
            .0,
        b'T'
    );
}

#[test]
fn rejects_work_done_by_a_child_that_exited_between_samples() {
    let mut fixture = Tree::spawn();
    let tree = PaneProcessTree::open(fixture.child.id(), fixture.master.as_raw_fd()).unwrap();
    let before = fixture.sample(&tree);
    fixture
        .child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"burn\n")
        .unwrap();
    let mut line = String::new();
    fixture.output.read_line(&mut line).unwrap();
    assert_eq!(line, "got:burn\n");
    let after = fixture.sample(&tree);
    assert_ne!(
        before.0[&fixture.child.id()].ticks[2..],
        after.0[&fixture.child.id()].ticks[2..]
    );
    assert!(tree.freeze(&before, false).is_err());

    let fd = fixture.grandchild_fd.clone();
    signal(&fd, libc::SIGSTOP).unwrap();
    let mut cleanup = FrozenPaneProcesses::default();
    cleanup.stopped.push(Stopped {
        pid: fixture.grandchild,
        fd,
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !threads_in_state(fixture.grandchild, true).unwrap() {
        assert!(Instant::now() < deadline);
    }
    assert!(tree.freeze(&after, false).is_err());
    assert_eq!(
        stat(format!("/proc/{}/stat", fixture.grandchild))
            .unwrap()
            .0,
        b'T'
    );
}

#[test]
fn wakes_surviving_descendants_after_the_session_leader_is_reaped() {
    let mut fixture = Tree::spawn();
    let tree = PaneProcessTree::open(fixture.child.id(), fixture.master.as_raw_fd()).unwrap();
    let sample = fixture.sample(&tree);
    let mut frozen = tree.freeze(&sample, false).unwrap();
    fixture.child.kill().unwrap();
    fixture.child.wait().unwrap();
    assert!(tree.sample().is_err());
    frozen.wake().unwrap();
    for pid in [fixture.detached, fixture.grandchild] {
        assert_ne!(stat(format!("/proc/{pid}/stat")).unwrap().0, b'T');
    }
}
