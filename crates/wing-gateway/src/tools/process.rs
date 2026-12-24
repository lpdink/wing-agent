use std::{io, time::Duration};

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

pub(super) enum Scan {
    Count(usize),
    Changed,
}

pub(super) async fn live_members(owner: Members, signal: Option<i32>) -> io::Result<usize> {
    scan_until_stable(move || scan_members(owner, signal)).await
}

async fn scan_until_stable(
    scan: impl Fn() -> io::Result<Scan> + Send + Sync + 'static,
) -> io::Result<usize> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let scan = std::sync::Arc::new(scan);
    loop {
        let check = scan.clone();
        let scan = tokio::task::spawn_blocking(move || check())
            .await
            .map_err(io::Error::other)??;
        match scan {
            Scan::Count(live) => return Ok(live),
            Scan::Changed if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Scan::Changed => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "processes started during membership checks",
                ));
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn confirm_empty(
    live: usize,
    generation: u64,
    after: impl FnOnce() -> io::Result<u64>,
) -> io::Result<Scan> {
    if live != 0 || generation == after()? {
        Ok(Scan::Count(live))
    } else {
        Ok(Scan::Changed)
    }
}

#[cfg(target_os = "linux")]
pub(super) fn fork_count() -> io::Result<u64> {
    let stat = std::fs::read_to_string("/proc/stat").map_err(|error| {
        io::Error::new(error.kind(), format!("cannot read /proc/stat: {error}"))
    })?;
    parse_fork_count(&stat)
}

#[cfg(target_os = "linux")]
fn parse_fork_count(stat: &str) -> io::Result<u64> {
    stat.lines()
        .find_map(|line| line.strip_prefix("processes "))
        .and_then(|count| count.parse().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing Linux process creation counter",
            )
        })
}

#[cfg(target_os = "linux")]
fn verify_proc_view() -> io::Result<()> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    verify_pid_namespace(&status, std::process::id())?;
    let proc_root = std::fs::File::open("/proc")?;
    let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", proc_root.as_raw_fd()))?;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    verify_proc_mount(&fdinfo, &mounts)
}

#[cfg(target_os = "linux")]
fn verify_pid_namespace(status: &str, pid: u32) -> io::Result<()> {
    let namespace_pid = status.lines().find_map(|line| line.strip_prefix("NSpid:"));
    let mut pids = namespace_pid.unwrap_or_default().split_ascii_whitespace();
    if pids.next().and_then(|pid| pid.parse().ok()) != Some(pid) || pids.next().is_some() {
        return Err(io::Error::other(
            "/proc does not match the gateway PID namespace",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn verify_proc_mount(fdinfo: &str, mounts: &str) -> io::Result<()> {
    let mount_id = fdinfo
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .map(str::trim);
    let visible = mounts.lines().any(|record| {
        let mut options = record.split_ascii_whitespace();
        let id = options.next();
        let fs = options.by_ref().skip_while(|field| *field != "-").nth(1);
        id.is_some()
            && id == mount_id
            && fs == Some("proc")
            && options.nth(1).is_some_and(|values| {
                !values
                    .split(',')
                    .any(|v| v.starts_with("hidepid=") && !matches!(v, "hidepid=0" | "hidepid=off"))
            })
    });
    if !visible {
        return Err(io::Error::other(
            "/proc does not provide an unrestricted process view",
        ));
    }
    Ok(())
}

pub(super) fn verify_membership(owner: Members) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        verify_proc_view()?;
        fork_count()?;
        if matches!(owner, Members::Session(_)) {
            let pid = std::process::id() as i32;
            signal_member(pid, Members::Group(unsafe { libc::getpgrp() }), 0)?;
        }
    }
    #[cfg(target_os = "macos")]
    if matches!(owner, Members::Session(_)) {
        darwin::verify_signalling()?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = owner;
    Ok(())
}

#[cfg(target_os = "linux")]
fn scan_members(owner: Members, signal: Option<i32>) -> io::Result<Scan> {
    verify_proc_view()?;
    // Taking a second fork count prevents a parent exit from hiding a newly born child.
    let generation = fork_count()?;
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
    confirm_empty(live, generation, fork_count)
}

#[cfg(target_os = "linux")]
fn scan_anchored_group(id: i32, handle: &OwnedFd) -> io::Result<Scan> {
    if !signal_fd(handle, 0, PIDFD_SIGNAL_PROCESS_GROUP)? {
        return Ok(Scan::Count(0));
    }
    verify_proc_view()?;
    let proc = std::fs::File::open("/proc")?;
    let mut entries = [0u8; 32 * 1024];
    let generation = fork_count()?;
    loop {
        let size = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                proc.as_raw_fd(),
                entries.as_mut_ptr(),
                entries.len(),
            )
        };
        if size < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if size == 0 {
            break;
        }
        if group_in_entries(&entries[..size as usize], id)? {
            return Ok(Scan::Count(1));
        }
    }
    if !signal_fd(handle, 0, PIDFD_SIGNAL_PROCESS_GROUP)? {
        return Ok(Scan::Count(0));
    }
    confirm_empty(0, generation, fork_count)
}

#[cfg(target_os = "linux")]
fn group_in_entries(mut entries: &[u8], id: i32) -> io::Result<bool> {
    // linux_dirent64 stores reclen at byte 16 and its NUL-terminated name at byte 19.
    while let Some([lo, hi, _]) = entries.get(16..19) {
        let size = u16::from_ne_bytes([*lo, *hi]) as usize;
        if size <= 19 || size > entries.len() {
            return Err(bad_stat());
        }
        let name = &entries[19..size];
        let name = name.split(|byte| *byte == 0).next();
        if let Ok(pid) = proc_number(name)
            && linux_member(pid, Members::Group(id))?
        {
            return Ok(true);
        }
        entries = &entries[size..];
    }
    if !entries.is_empty() {
        return Err(bad_stat());
    }
    Ok(false)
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
fn pidfd(pid: i32) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as RawFd) })
}

#[cfg(target_os = "linux")]
fn signal_fd(process: &OwnedFd, signal: i32, flags: u32) -> io::Result<bool> {
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            process.as_raw_fd(),
            signal,
            std::ptr::null::<libc::siginfo_t>(),
            flags,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(false)
    } else {
        Err(error)
    }
}

#[cfg(target_os = "linux")]
fn signal_member(pid: i32, owner: Members, signal: i32) -> io::Result<()> {
    let process = match pidfd(pid) {
        Ok(process) => process,
        Err(error) if vanished(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    // A PID may disappear between enumeration and opening a stable handle.
    if linux_member(pid, owner)? {
        signal_fd(&process, signal, 0)?;
    }
    Ok(())
}

pub(super) struct Group {
    id: i32,
    #[cfg(target_os = "linux")]
    handle: Option<OwnedFd>,
}

#[cfg(target_os = "linux")]
const PIDFD_SIGNAL_PROCESS_GROUP: u32 = 1 << 2;

impl Group {
    pub(super) fn new(id: i32) -> Self {
        Self {
            id,
            #[cfg(target_os = "linux")]
            handle: pidfd(id)
                .ok()
                .filter(|handle| signal_fd(handle, 0, PIDFD_SIGNAL_PROCESS_GROUP).is_ok()),
        }
    }

    /// A group pidfd can still refer to the original process group once its leader is reaped.
    pub(super) fn survives_leader_reap(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.handle.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    pub(super) fn signal(&self, signal: i32) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.handle {
            return signal_fd(handle, signal, PIDFD_SIGNAL_PROCESS_GROUP).map(|_| ());
        }
        signal_group(self.id, signal)
    }

    pub(super) async fn is_empty(&self) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        if let Some(handle) = &self.handle {
            let id = self.id;
            let handle = handle.try_clone()?;
            return scan_until_stable(move || scan_anchored_group(id, &handle))
                .await
                .map(|count| count == 0);
        }
        live_members(Members::Group(self.id), None)
            .await
            .map(|count| count == 0)
    }
}

#[cfg(target_os = "macos")]
#[path = "process_darwin.rs"]
mod darwin;
#[cfg(target_os = "macos")]
use darwin::scan_members;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn scan_members(owner: Members, _signal: Option<i32>) -> io::Result<Scan> {
    let output = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=", "-o", "s="])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other("ps did not list subprocesses"));
    }
    Ok(Scan::Count(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                let mut fields = line.split_ascii_whitespace();
                let pid = fields.next().and_then(|field| field.parse::<i32>().ok());
                pid.is_some_and(|pid| owner.includes(pid))
                    && fields.next().is_some_and(|state| state != "Z")
            })
            .count(),
    ))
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

#[cfg(all(test, target_os = "linux"))]
mod tests;
