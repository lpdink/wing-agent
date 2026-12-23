use std::{io, path::Path, time::Duration};

use bytes::Bytes;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
pub(super) struct Exit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Clone, Copy)]
pub(super) struct Size {
    pub cols: u16,
    pub rows: u16,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use super::*;
    use nix::pty::Winsize;
    use std::{
        os::{
            fd::{AsRawFd, OwnedFd, RawFd},
            unix::process::ExitStatusExt,
        },
        process::{ExitStatus, Stdio},
    };
    use tokio::{
        io::unix::AsyncFd,
        process::{Child, Command},
        time::{Instant, sleep},
    };

    const GRACE: Duration = Duration::from_secs(1);
    const CHUNK: usize = 64 * 1024;

    pub(in crate::tools::terminal) struct Pty {
        pub master: Option<AsyncFd<OwnedFd>>,
        child: Child,
        pid: i32,
        reaped: bool,
    }

    impl Pty {
        pub fn spawn(
            shell: &str,
            cwd: &Path,
            session_id: Option<&str>,
            size: Size,
        ) -> io::Result<Self> {
            let win = Winsize {
                ws_row: size.rows,
                ws_col: size.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let (master, slave) = open_pair(&win)?;
            // The owned master is nonblocking and no duplicate can register the same FD.
            let master = unsafe { AsyncFd::register(master)? };
            let mut cmd = Command::new(shell);
            cmd.args(["-l", "-i"])
                .current_dir(cwd)
                .env("TERM", "xterm-256color")
                .env("COLORTERM", "truecolor")
                .kill_on_drop(true);
            for key in ["LANG", "LC_ALL"] {
                if std::env::var_os(key).is_none() {
                    cmd.env(key, "en_US.UTF-8");
                }
            }
            if let Some(id) = session_id {
                cmd.env("WING_SESSION_ID", id);
            } else {
                cmd.env_remove("WING_SESSION_ID");
            }
            cmd.stdin(Stdio::from(slave.try_clone()?))
                .stdout(Stdio::from(slave.try_clone()?))
                .stderr(Stdio::from(slave));
            // The stdio dup is complete in pre_exec, and only async-signal-safe calls run there.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1
                        || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            let pid = child.id().expect("spawned child has a PID") as i32;
            Ok(Self {
                master: Some(master),
                child,
                pid,
                reaped: false,
            })
        }

        pub fn pid(&self) -> u32 {
            self.pid as u32
        }

        pub fn status(&self) -> io::Result<Option<Exit>> {
            // Leave the leader unreaped until cleanup is done, so its session ID cannot be reused.
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.pid as libc::id_t,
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
            if unsafe { info.si_pid() } == 0 {
                return Ok(None);
            }
            let status = unsafe { info.si_status() };
            Ok(Some(if info.si_code == libc::CLD_EXITED {
                Exit {
                    code: Some(status),
                    signal: None,
                }
            } else {
                Exit {
                    code: None,
                    signal: Some(status),
                }
            }))
        }

        pub fn resize(&self, size: Size, redraw: bool) -> io::Result<()> {
            let Some(master) = &self.master else {
                return Ok(());
            };
            let fd = master.as_raw_fd();
            let win = Winsize {
                ws_row: size.rows,
                ws_col: size.cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &win) } == -1 {
                return Err(io::Error::last_os_error());
            }
            if redraw {
                let foreground = unsafe { libc::tcgetpgrp(fd) };
                if foreground > 0 {
                    signal_group(foreground, libc::SIGWINCH)?;
                }
            }
            Ok(())
        }

        pub async fn stop(&mut self, shutdown: bool) -> io::Result<Exit> {
            self.master.take();
            let result = if shutdown {
                self.stop_shell().await
            } else {
                self.stop_jobs().await
            };
            if result.is_err() {
                let _ = self.child.start_kill();
            }
            let status = self.child.wait().await?;
            self.reaped = true;
            result?;
            Ok(exit_status(status))
        }

        async fn stop_shell(&self) -> io::Result<()> {
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                let finished = tokio::time::timeout(GRACE, async {
                    while self.status()?.is_none() {
                        sleep(Duration::from_millis(10)).await;
                    }
                    Ok::<_, io::Error>(())
                })
                .await;
                if let Ok(result) = finished {
                    return result;
                }
                signal_group(self.pid, signal)?;
            }
            Ok(())
        }

        async fn stop_jobs(&self) -> io::Result<()> {
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                if self.wait_for_jobs(None).await? {
                    return Ok(());
                }
                session_members(self.pid, Some(signal)).await?;
            }
            if self.wait_for_jobs(Some(libc::SIGKILL)).await? {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "terminal session still has live processes after SIGKILL",
            ))
        }

        async fn wait_for_jobs(&self, signal: Option<i32>) -> io::Result<bool> {
            let deadline = Instant::now() + GRACE;
            loop {
                if session_members(self.pid, signal).await? == 0 {
                    return Ok(true);
                }
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                sleep(Duration::from_millis(40)).await;
            }
        }
    }

    impl Drop for Pty {
        fn drop(&mut self) {
            if !self.reaped {
                let _ = signal_group(self.pid, libc::SIGKILL);
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn open_pair(size: &Winsize) -> io::Result<(OwnedFd, OwnedFd)> {
        use nix::{
            fcntl::{OFlag, open},
            pty::{grantpt, posix_openpt, ptsname_r, unlockpt},
            sys::stat::Mode,
        };
        let common = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
        let master = posix_openpt(common | OFlag::O_NONBLOCK)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let slave = open(ptsname_r(&master)?.as_str(), common, Mode::empty())?;
        if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok((master.into(), slave))
    }

    #[cfg(target_os = "macos")]
    fn open_pair(size: &Winsize) -> io::Result<(OwnedFd, OwnedFd)> {
        use std::{
            ffi::{CStr, OsStr},
            fs::OpenOptions,
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        };
        let flags = libc::O_NOCTTY | libc::O_CLOEXEC;
        let master: OwnedFd = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags | libc::O_NONBLOCK)
            .open("/dev/ptmx")?
            .into();
        let fd = master.as_raw_fd();
        let mut name = [0u8; 128];
        // Darwin's TIOCPTYGNAME writes the slave pathname into a caller-owned buffer.
        if unsafe { libc::grantpt(fd) } == -1
            || unsafe { libc::unlockpt(fd) } == -1
            || unsafe { libc::ioctl(fd, libc::TIOCPTYGNAME as libc::c_ulong, name.as_mut_ptr()) }
                == -1
        {
            return Err(io::Error::last_os_error());
        }
        let name = CStr::from_bytes_until_nul(&name).map_err(io::Error::other)?;
        let slave: OwnedFd = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(flags)
            .open(Path::new(OsStr::from_bytes(name.to_bytes())))?
            .into();
        if unsafe { libc::ioctl(slave.as_raw_fd(), libc::TIOCSWINSZ, size) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok((master, slave))
    }

    fn exit_status(status: ExitStatus) -> Exit {
        Exit {
            code: status.code(),
            signal: status.signal(),
        }
    }

    async fn session_members(sid: i32, signal: Option<i32>) -> io::Result<usize> {
        tokio::task::spawn_blocking(move || scan_members(sid, signal))
            .await
            .map_err(io::Error::other)?
    }

    #[cfg(target_os = "linux")]
    fn scan_members(sid: i32, signal: Option<i32>) -> io::Result<usize> {
        let mut live = 0;
        for entry in std::fs::read_dir("/proc")? {
            let Some(pid) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
            else {
                continue;
            };
            if !linux_member(pid, sid)? {
                continue;
            }
            if let Some(signal) = signal {
                signal_member(pid, sid, signal)?;
            }
            live += 1;
        }
        Ok(live)
    }

    #[cfg(target_os = "linux")]
    fn linux_member(pid: i32, sid: i32) -> io::Result<bool> {
        if unsafe { libc::getsid(pid) } != sid {
            return Ok(false);
        }
        let stat = match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(end) = stat.iter().rposition(|&byte| byte == b')') else {
            return Ok(false);
        };
        let mut fields = stat[end + 1..]
            .split(|byte| byte.is_ascii_whitespace())
            .filter(|field| !field.is_empty());
        let alive = !matches!(fields.next(), None | Some(b"Z" | b"X"));
        let session = fields
            .nth(2)
            .and_then(|field| std::str::from_utf8(field).ok())
            .and_then(|field| field.parse().ok());
        Ok(alive && session == Some(sid))
    }

    #[cfg(target_os = "linux")]
    fn signal_member(pid: i32, sid: i32, signal: i32) -> io::Result<()> {
        use std::os::fd::FromRawFd;
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd == -1 {
            return signal_result(-1);
        }
        // Check membership after opening a stable process handle, then signal through that handle.
        let process = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        if linux_member(pid, sid)? {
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
    fn scan_members(sid: i32, signal: Option<i32>) -> io::Result<usize> {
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
            if unsafe { libc::getsid(pid) } != sid {
                continue;
            }
            let Some(stamp) = mac_identity(pid) else {
                continue;
            };
            if let Some(signal) = signal
                && mac_identity(pid) == Some(stamp)
                && unsafe { libc::getsid(pid) } == sid
            {
                signal_result(unsafe { libc::kill(pid, signal) })?;
            }
            live += 1;
        }
        Ok(live)
    }

    #[cfg(target_os = "macos")]
    fn mac_identity(pid: i32) -> Option<(u64, u64)> {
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
            return None;
        }
        let info = unsafe { info.assume_init() };
        const SZOMB: u32 = 5;
        (info.pbi_status != SZOMB).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }

    fn signal_group(group: i32, signal: i32) -> io::Result<()> {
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

    pub(in crate::tools::terminal) async fn write(
        master: &AsyncFd<OwnedFd>,
        data: &[u8],
    ) -> io::Result<usize> {
        loop {
            let mut ready = master.writable().await?;
            match ready.try_io(|io| {
                count(unsafe { libc::write(io.as_raw_fd(), data.as_ptr().cast(), data.len()) })
            }) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    pub(in crate::tools::terminal) async fn read(master: &AsyncFd<OwnedFd>) -> io::Result<Bytes> {
        loop {
            let mut ready = master.readable().await?;
            match ready.try_io(|io| read_once(io.as_raw_fd())) {
                Ok(result) => return result,
                Err(_would_block) => continue,
            }
        }
    }

    pub(in crate::tools::terminal) fn drain(master: &AsyncFd<OwnedFd>) -> io::Result<Bytes> {
        read_once(master.as_raw_fd())
    }

    fn read_once(fd: RawFd) -> io::Result<Bytes> {
        let mut buffer = Vec::<u8>::with_capacity(CHUNK);
        let spare = buffer.spare_capacity_mut();
        let read = count(unsafe { libc::read(fd, spare.as_mut_ptr().cast(), spare.len()) });
        let n = match read {
            Err(error) if error.raw_os_error() == Some(libc::EIO) => 0,
            other => other?,
        };
        // read initialized exactly n bytes in the spare capacity.
        unsafe { buffer.set_len(n) };
        Ok(buffer.into())
    }

    fn count(n: isize) -> io::Result<usize> {
        usize::try_from(n).map_err(|_| io::Error::last_os_error())
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use unix::{Pty, drain, read, write};
