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

#[cfg(target_os = "linux")]
mod supervisor;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    #[cfg(target_os = "linux")]
    use super::supervisor;
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::tools::process::exited;
    use crate::tools::process::{Group, Members, live_members, signal_group, verify_membership};
    use nix::pty::Winsize;
    use std::{
        os::fd::{AsRawFd, OwnedFd, RawFd},
        process::Stdio,
    };
    use tokio::{
        io::unix::AsyncFd,
        process::{Child, Command},
        time::{Instant, sleep},
    };

    #[cfg(target_os = "macos")]
    use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

    const GRACE: Duration = Duration::from_secs(1);
    const CHUNK: usize = 64 * 1024;

    pub(in crate::tools::terminal) struct Pty {
        pub master: Option<AsyncFd<OwnedFd>>,
        child: Child,
        pid: i32,
        reaped: bool,
        group: Group,
        #[cfg(target_os = "macos")]
        cached_exit: Option<Exit>,
        #[cfg(target_os = "linux")]
        supervisor: supervisor::Supervisor,
        #[cfg(target_os = "linux")]
        finish_sent: bool,
        ready_to_reap: Option<Exit>,
    }

    impl Pty {
        pub fn spawn(
            shell: &str,
            cwd: &Path,
            session_id: Option<&str>,
            size: Size,
        ) -> io::Result<Self> {
            verify_membership(Members::Session(0))
                .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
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
                .env("COLORTERM", "truecolor");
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
            #[cfg(target_os = "linux")]
            let launch = supervisor::Launch::new()
                .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
            #[cfg(target_os = "linux")]
            let peer = launch.peer();
            // The stdio dup is complete in pre_exec, and only async-signal-safe calls run there.
            unsafe {
                cmd.pre_exec(move || {
                    #[cfg(target_os = "linux")]
                    supervisor::fork_shell(peer)?;
                    if libc::setsid() == -1
                        || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn()?;
            #[cfg(target_os = "linux")]
            let (pid, supervisor) = launch.started()?;
            #[cfg(target_os = "macos")]
            let pid = child.id().expect("spawned child has a PID") as i32;
            Ok(Self {
                master: Some(master),
                child,
                pid,
                reaped: false,
                group: Group::new(pid),
                #[cfg(target_os = "macos")]
                cached_exit: None,
                #[cfg(target_os = "linux")]
                supervisor,
                #[cfg(target_os = "linux")]
                finish_sent: false,
                ready_to_reap: None,
            })
        }

        pub fn pid(&self) -> u32 {
            self.pid as u32
        }

        #[cfg(target_os = "linux")]
        pub fn status(&self) -> io::Result<Option<Exit>> {
            Ok(self.supervisor.progress()?.exit)
        }

        #[cfg(target_os = "macos")]
        pub fn status(&self) -> io::Result<Option<Exit>> {
            if self.cached_exit.is_some() {
                return Ok(self.cached_exit);
            }
            let Some(info) = exited(self.pid)? else {
                return Ok(None);
            };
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

        #[cfg(target_os = "linux")]
        pub async fn stop(&mut self, shutdown: bool) -> io::Result<(Exit, Option<io::Error>)> {
            self.master.take();
            if !self.finish_sent {
                if shutdown {
                    self.stop_shell().await?;
                    self.supervisor.release()?;
                } else {
                    self.supervisor.close()?;
                }
                self.finish_sent = true;
            }
            let status = if shutdown {
                tokio::time::timeout(GRACE, self.child.wait()).await??
            } else {
                let deadline = Instant::now() + GRACE * 3;
                let mut confirmed = false;
                loop {
                    if let Some(status) = self.child.try_wait()? {
                        break status;
                    }
                    let progress = self.supervisor.progress()?;
                    if progress.census && !progress.done && !confirmed {
                        let signal = if Instant::now() + GRACE < deadline {
                            libc::SIGTERM
                        } else {
                            libc::SIGKILL
                        };
                        if live_members(Members::Session(self.pid), Some(signal)).await? == 0 {
                            self.supervisor.confirm()?;
                            confirmed = true;
                        }
                    }
                    if Instant::now() >= deadline {
                        return Err(progress.error.map_or_else(
                            || {
                                io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "terminal children still settling",
                                )
                            },
                            io::Error::from_raw_os_error,
                        ));
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            };
            let progress = self.supervisor.progress()?;
            if !status.success() || !progress.done {
                return Err(io::Error::other(
                    "terminal supervisor lost its ownership proof",
                ));
            }
            let exit = progress
                .exit
                .ok_or_else(|| io::Error::other("terminal shell exit status unavailable"))?;
            self.ready_to_reap = Some(exit);
            self.reaped = true;
            Ok((exit, None))
        }

        #[cfg(target_os = "macos")]
        pub async fn stop(&mut self, shutdown: bool) -> io::Result<(Exit, Option<io::Error>)> {
            self.master.take();
            if self.ready_to_reap.is_none() {
                self.status()?;
                if shutdown {
                    self.stop_shell().await?;
                } else {
                    self.stop_jobs().await?;
                }
                self.ready_to_reap = self.status()?;
            }
            let exit = self.ready_to_reap.ok_or_else(|| {
                io::Error::new(io::ErrorKind::TimedOut, "terminal shell is still running")
            })?;
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.reaped = true;
                    Ok((exit_status(status), None))
                }
                Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                    self.reaped = true;
                    Ok((exit, Some(error)))
                }
                Ok(None) => Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "terminal shell is not yet reaped",
                )),
                Err(error) => Err(error),
            }
        }

        #[cfg(target_os = "linux")]
        async fn stop_shell(&self) -> io::Result<()> {
            self.wait_for_shell().await?;
            let mut asked_to_reap = false;
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                self.group.signal(signal)?;
                let deadline = Instant::now() + GRACE;
                loop {
                    let progress = self.supervisor.progress()?;
                    if self.group.survives_leader_reap()
                        && progress.exit.is_some()
                        && !progress.reaped
                        && !asked_to_reap
                    {
                        self.supervisor.reap()?;
                        asked_to_reap = true;
                    }
                    if progress.exit.is_some() && self.group.is_empty().await? {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    sleep(Duration::from_millis(40)).await;
                }
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "terminal shell group still has live processes",
            ))
        }

        #[cfg(target_os = "macos")]
        async fn stop_shell(&mut self) -> io::Result<()> {
            self.wait_for_shell().await?;
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                self.group.signal(signal)?;
                let deadline = Instant::now() + GRACE;
                loop {
                    if !self.reaped
                        && self.group.survives_leader_reap()
                        && let Some(exit) = self.status()?
                    {
                        match self.child.try_wait() {
                            Ok(Some(status)) => self.cached_exit = Some(exit_status(status)),
                            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                                self.cached_exit = Some(exit)
                            }
                            Ok(None) => {}
                            Err(error) => return Err(error),
                        }
                        self.reaped = self.cached_exit.is_some();
                    }
                    if self.group.is_empty().await? {
                        return Ok(());
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    sleep(Duration::from_millis(40)).await;
                }
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "terminal shell group still has live processes",
            ))
        }

        async fn wait_for_shell(&self) -> io::Result<bool> {
            let deadline = Instant::now() + GRACE;
            while self.status()?.is_none() {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                sleep(Duration::from_millis(10)).await;
            }
            Ok(true)
        }

        #[cfg(target_os = "macos")]
        async fn stop_jobs(&self) -> io::Result<()> {
            for signal in [libc::SIGTERM, libc::SIGKILL] {
                if self.wait_for_jobs(None).await? {
                    return Ok(());
                }
                live_members(Members::Session(self.pid), Some(signal)).await?;
            }
            if self.wait_for_jobs(Some(libc::SIGKILL)).await? {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "terminal session still has live processes after SIGKILL",
            ))
        }

        #[cfg(target_os = "macos")]
        async fn wait_for_jobs(&self, signal: Option<i32>) -> io::Result<bool> {
            let deadline = Instant::now() + GRACE;
            loop {
                if live_members(Members::Session(self.pid), signal).await? == 0 {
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
            if self.ready_to_reap.is_none()
                && (self.reaped || self.status().is_ok())
                && let Err(error) = self.group.signal(libc::SIGKILL)
            {
                tracing::error!(%error, pid = self.pid, "failed to kill dropped terminal shell group");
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

    #[cfg(target_os = "macos")]
    fn exit_status(status: ExitStatus) -> Exit {
        Exit {
            code: status.code(),
            signal: status.signal(),
        }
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
