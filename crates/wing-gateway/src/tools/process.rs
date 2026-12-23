use std::io;

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

#[derive(Clone, Copy)]
pub(super) enum Members {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Session(i32),
    Group(i32),
}

impl Members {
    fn includes(self, pid: i32) -> bool {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Session(sid) => (unsafe { libc::getsid(pid) }) == sid,
            Self::Group(pgid) => (unsafe { libc::getpgid(pid) }) == pgid,
        }
    }
}

pub(super) fn exited(pid: i32) -> io::Result<Option<libc::siginfo_t>> {
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // WNOWAIT keeps the leader's PID reserved until all applicable groups are settled.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result == -1 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let info = unsafe { info.assume_init() };
    Ok((unsafe { info.si_pid() } != 0).then_some(info))
}

#[cfg(target_os = "linux")]
fn bad_stat() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid process status")
}

#[cfg(target_os = "linux")]
fn vanished(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
}

pub(super) async fn live_members(owner: Members, signal: Option<i32>) -> io::Result<usize> {
    tokio::task::spawn_blocking(move || scan_members(owner, signal))
        .await
        .map_err(io::Error::other)?
}

#[cfg(target_os = "linux")]
fn scan_members(owner: Members, signal: Option<i32>) -> io::Result<usize> {
    let mut live = 0;
    for entry in std::fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if !linux_member(pid, owner)? {
            continue;
        }
        if let Some(signal) = signal {
            signal_member(pid, owner, signal)?;
        }
        live += 1;
    }
    Ok(live)
}

#[cfg(target_os = "linux")]
fn linux_member(pid: i32, owner: Members) -> io::Result<bool> {
    if !owner.includes(pid) {
        return Ok(false);
    }
    let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if vanished(&error) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    linux_stat_member(&stat, owner)
}

#[cfg(target_os = "linux")]
pub(super) fn linux_stat_member(stat: &[u8], owner: Members) -> io::Result<bool> {
    let end = stat
        .iter()
        .rposition(|&byte| byte == b')')
        .ok_or_else(bad_stat)?;
    let mut fields = stat[end + 1..]
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let state = fields.next().ok_or_else(bad_stat)?;
    let (position, leader) = match owner {
        Members::Group(id) => (1, id),
        Members::Session(id) => (2, id),
    };
    let member = proc_number(fields.clone().nth(position))?;
    if member != leader {
        return Ok(false);
    }
    // A dead thread-group leader can still have live threads in the applicable process group.
    Ok(!matches!(state, b"Z" | b"X" | b"x") || proc_number(fields.nth(16))? > 1)
}

#[cfg(target_os = "linux")]
fn proc_number(field: Option<&[u8]>) -> io::Result<i32> {
    field
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.parse().ok())
        .ok_or_else(bad_stat)
}

#[cfg(target_os = "linux")]
fn signal_member(pid: i32, owner: Members, signal: i32) -> io::Result<()> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd == -1 {
        return signal_result(-1);
    }
    // Check membership after opening a stable process handle, then signal through that handle.
    let process = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    if linux_member(pid, owner)? {
        let result = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                process.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        signal_result(result as i32)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn scan_members(owner: Members, signal: Option<i32>) -> io::Result<usize> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-ax", "-o", "pid="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps did not list PTY processes"));
    }
    let mut live = 0;
    for pid in String::from_utf8_lossy(&output.stdout)
        .split_ascii_whitespace()
        .filter_map(|pid| pid.parse::<i32>().ok())
    {
        if !owner.includes(pid) {
            continue;
        }
        let Some(stamp) = mac_identity(pid, owner)? else {
            continue;
        };
        if let Some(signal) = signal
            && mac_identity(pid, owner)? == Some(stamp)
            && owner.includes(pid)
        {
            signal_result(unsafe { libc::kill(pid, signal) })?;
        }
        live += 1;
    }
    Ok(live)
}

#[cfg(target_os = "macos")]
fn mac_identity(pid: i32, owner: Members) -> io::Result<Option<(u64, u64)>> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let result = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if result != size {
        let error = io::Error::last_os_error();
        return if owner.includes(pid) {
            Err(error)
        } else {
            Ok(None)
        };
    }
    let info = unsafe { info.assume_init() };
    const SZOMB: u32 = 5;
    Ok((info.pbi_status != SZOMB).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn scan_members(owner: Members, _signal: Option<i32>) -> io::Result<usize> {
    let output = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "s="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps did not list subprocesses"));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| {
            let mut fields = line.split_ascii_whitespace();
            let pid = fields.next().and_then(|field| field.parse::<i32>().ok());
            pid.is_some_and(|pid| owner.includes(pid))
                && fields.next().is_some_and(|state| state != "Z")
        })
        .count())
}

pub(super) fn signal_group(group: i32, signal: i32) -> io::Result<()> {
    signal_result(unsafe { libc::kill(-group, signal) })
}

fn signal_result(result: i32) -> io::Result<()> {
    if result == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    Ok(())
}
