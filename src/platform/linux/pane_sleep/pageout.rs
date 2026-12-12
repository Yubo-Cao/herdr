use super::{FrozenPaneProcesses, Ordering};
use std::{
    fs::File,
    io::{self, BufRead, BufReader},
    os::fd::{AsRawFd, OwnedFd},
    sync::atomic::AtomicBool,
};

pub(super) fn start(frozen: &FrozenPaneProcesses) {
    let targets: Vec<_> = frozen
        .stopped
        .iter()
        .map(|p| (p.pid, p.fd.clone()))
        .collect();
    let cancel = frozen.cancel_pageout.clone();
    // A cold mapping can take time to reclaim. Input can wake immediately
    // without waiting behind memory reclaim. Only one bounded request may
    // still be in flight after cancellation.
    if let Err(err) = std::thread::Builder::new()
        .name("pane-pageout".into())
        .spawn(move || {
            for (pid, fd) in targets {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = advise(pid, &fd, &cancel) {
                    if err.raw_os_error() != Some(libc::EPERM) {
                        tracing::debug!(pid, %err, "could not page out pane process");
                    }
                }
            }
        })
    {
        tracing::debug!(%err, "could not start pane pageout");
    }
}

fn advise(pid: u32, fd: &OwnedFd, cancel: &AtomicBool) -> io::Result<()> {
    const CHUNK: usize = 8 * 1024 * 1024;
    let maps = BufReader::new(File::open(format!("/proc/{pid}/maps"))?);
    for line in maps.split(b'\n') {
        let line = line?;
        let mut fields = line.split(|&b| b == b' ');
        let range = fields.next().unwrap_or_default();
        let perms = fields.next().unwrap_or_default();
        // Focus on private readable memory. Skip shared mappings and the
        // large untouched PROT_NONE reservations common in JS runtimes.
        if perms.first() != Some(&b'r') || perms.get(3) != Some(&b'p') {
            continue;
        }
        let range = std::str::from_utf8(range).map_err(io::Error::other)?;
        let (start, end) = range.split_once('-').ok_or(io::ErrorKind::InvalidData)?;
        let mut addr = usize::from_str_radix(start, 16).map_err(io::Error::other)?;
        let end = usize::from_str_radix(end, 16).map_err(io::Error::other)?;
        while addr < end {
            if cancel.load(Ordering::Acquire) {
                return Ok(());
            }
            let len = CHUNK.min(end - addr);
            let iov = libc::iovec {
                iov_base: addr as *mut libc::c_void,
                iov_len: len,
            };
            let ret = unsafe {
                libc::syscall(
                    libc::SYS_process_madvise,
                    fd.as_raw_fd(),
                    &iov,
                    1usize,
                    libc::MADV_PAGEOUT,
                    0u32,
                )
            };
            if ret == 0 {
                break;
            }
            if ret < 0 {
                let err = io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EINVAL | libc::ENOMEM | libc::EFAULT)
                ) {
                    // Special or locked mappings cannot accept this advice.
                    break;
                }
                return Err(err);
            }
            addr += ret as usize;
        }
    }
    Ok(())
}
