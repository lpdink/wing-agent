use std::{
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    process::{Child, Command},
    time::{self, Instant},
};

use super::{CancellationToken, ErrorKind, GatewayError, Result};

pub(super) enum End {
    Exited,
    TimedOut,
    Cancelled,
    Stopped,
}

pub(super) struct Process {
    child: Child,
    group: Option<i32>,
}

impl Process {
    #[cfg(unix)]
    pub(super) fn spawn(command: &mut Command) -> io::Result<Self> {
        // The child owns the session and its group before exec can run.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let group = child.id().map(|id| id as i32);
        Ok(Self { child, group })
    }

    #[cfg(not(unix))]
    pub(super) fn spawn(_command: &mut Command) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "builtin subprocesses require Unix process groups",
        ))
    }

    pub(super) fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    pub(super) async fn settle(
        &mut self,
        deadline: Instant,
        cancel: &CancellationToken,
        stop: &CancellationToken,
    ) -> Result<(End, ExitStatus)> {
        let end = tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(End::Cancelled),
            _ = stop.cancelled() => Ok(End::Stopped),
            _ = time::sleep_until(deadline) => Ok(End::TimedOut),
            result = self.exited() => result.map(|()| End::Exited),
        };
        let kill = self.kill_group();
        let status = self.child.wait().await.map_err(io_failure);
        self.group = None;
        kill.map_err(io_failure)?;
        Ok((end.map_err(io_failure)?, status?))
    }

    #[cfg(unix)]
    async fn exited(&self) -> io::Result<()> {
        let pid = self.group.expect("valid child process id");
        let mut tick = time::interval(Duration::from_millis(10));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
            // WNOWAIT reserves the group leader PID until the final group signal is sent.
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
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if unsafe { info.assume_init().si_pid() } != 0 {
                return Ok(());
            }
        }
    }

    #[cfg(not(unix))]
    async fn exited(&self) -> io::Result<()> {
        unreachable!("unsupported subprocess platform")
    }

    fn kill_group(&self) -> io::Result<()> {
        #[cfg(unix)]
        if let Some(group) = self.group {
            let result = unsafe { libc::kill(-group, libc::SIGKILL) };
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.kill_group() {
            tracing::error!(%error, "failed to kill builtin subprocess group");
        }
    }
}

pub(super) fn io_failure(error: io::Error) -> GatewayError {
    GatewayError::new(
        ErrorKind::Internal,
        format!("subprocess cleanup or pipe failure: {error}"),
    )
}

pub(super) fn status_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status
            .code()
            .or_else(|| status.signal().map(|signal| -signal))
            .unwrap_or(-1)
    }
    #[cfg(not(unix))]
    status.code().unwrap_or(-1)
}
