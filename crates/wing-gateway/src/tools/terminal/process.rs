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
        collections::BTreeSet,
        os::{
            fd::{AsRawFd, OwnedFd, RawFd},
            unix::process::ExitStatusExt,
        },
        process::{ExitStatus, Stdio},
    };
    use tokio::{
        io::unix::AsyncFd,
        process::{Child, Command},
        time::sleep,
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
                if self.status()?.is_some() && session_groups(self.pid, false).await?.is_empty() {
                    return Ok(());
                }
                sleep(GRACE).await;
                let groups = session_groups(self.pid, self.status()?.is_none()).await?;
                for group in groups {
                    signal_group(group, signal)?;
                }
            }
            Ok(())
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
        use nix::{
            fcntl::{FcntlArg, FdFlag, OFlag, fcntl},
            pty::openpty,
        };
        let pair = openpty(Some(size), None)?;
        fcntl(&pair.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pair.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&pair.master, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
        Ok((pair.master, pair.slave))
    }

    fn exit_status(status: ExitStatus) -> Exit {
        Exit {
            code: status.code(),
            signal: status.signal(),
        }
    }

    async fn session_groups(sid: i32, leader_alive: bool) -> io::Result<BTreeSet<i32>> {
        tokio::task::spawn_blocking(move || {
            let mut groups = BTreeSet::new();
            if leader_alive {
                groups.insert(sid);
            }
            // Check membership immediately before collecting a group. The shell's PID remains reserved.
            let mut consider = |pid| {
                if pid != sid && unsafe { libc::getsid(pid) } == sid {
                    let group = unsafe { libc::getpgid(pid) };
                    if group > 0 {
                        groups.insert(group);
                    }
                }
            };
            #[cfg(target_os = "linux")]
            for entry in std::fs::read_dir("/proc")? {
                if let Some(pid) = entry?
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse().ok())
                {
                    consider(pid);
                }
            }
            #[cfg(target_os = "macos")]
            {
                let output = std::process::Command::new("/bin/ps")
                    .args(["-ax", "-o", "pid="])
                    .output()?;
                if !output.status.success() {
                    return Err(io::Error::other("ps did not list PTY process groups"));
                }
                for pid in String::from_utf8_lossy(&output.stdout)
                    .split_ascii_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                {
                    consider(pid);
                }
            }
            Ok(groups)
        })
        .await
        .map_err(io::Error::other)?
    }

    fn signal_group(group: i32, signal: i32) -> io::Result<()> {
        if unsafe { libc::kill(-group, signal) } == -1 {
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
