use std::{
    io,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{
    process::{Child, Command},
    sync::OwnedSemaphorePermit,
    task::JoinHandle,
    time::{self, Instant},
};

use super::{CancellationToken, ErrorKind, GatewayError, Result, State};
use crate::tools::drain::{RETRY_INTERVAL, io_attempt};
#[cfg(unix)]
use crate::tools::process::{Members, exited, live_members, signal_group};

pub(super) enum End {
    Exited,
    TimedOut,
    Cancelled,
    Stopped,
}

pub(super) struct Process {
    child: Child,
    group: i32,
    ready_to_reap: bool,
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
            .spawn()?;
        let group = child.id().expect("spawned child has a PID") as i32;
        Ok(Self {
            child,
            group,
            ready_to_reap: false,
        })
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

    pub(super) fn start_cleanup(
        mut self,
        state: &std::sync::Arc<State>,
        permit: OwnedSemaphorePermit,
        deadline: Instant,
        cancel: CancellationToken,
        stop: CancellationToken,
    ) -> JoinHandle<Result<(End, ExitStatus)>> {
        let state = state.clone();
        let tasks = state.tasks.clone();
        tasks.spawn(async move {
            let _permit = permit;
            #[cfg(test)]
            let gate = state.cleanup_gate.lock().unwrap().clone();
            let end = tokio::select! {
                biased;
                _ = cancel.cancelled() => Ok(End::Cancelled),
                _ = stop.cancelled() => Ok(End::Stopped),
                _ = time::sleep_until(deadline) => Ok(End::TimedOut),
                result = self.exited() => result.map(|()| End::Exited),
            };
            let owner = uuid::Uuid::new_v4();
            let mut warning = end
                .as_ref()
                .err()
                .map(|error| io::Error::new(error.kind(), error.to_string()));
            let status = loop {
                let attempt = io_attempt(
                    async {
                        #[cfg(test)]
                        if gate.as_ref().is_some_and(|gate| !gate.is_cancelled()) {
                            return Err(io::Error::other("subprocess cleanup temporarily blocked"));
                        }
                        self.try_settle().await
                    },
                    "subprocess cleanup task panicked",
                )
                .await;
                match attempt {
                    Ok(status) => break status,
                    Err(error) => {
                        let detail =
                            format!("subprocess group {} cleanup failed: {error}", self.group);
                        state.cleanup.pending(owner, &detail);
                        warning.get_or_insert(error);
                        time::sleep(RETRY_INTERVAL).await;
                    }
                }
            };
            let result = warning.map_or_else(
                || status.and_then(|status| end.map(|end| (end, status))),
                Err,
            );
            let detail = result
                .as_ref()
                .err()
                .map(|error| format!("subprocess group {}: {error}", self.group));
            state.cleanup.settled(owner, detail.as_deref());
            result.map_err(io_failure)
        })
    }

    #[cfg(unix)]
    async fn exited(&self) -> io::Result<()> {
        let mut tick = time::interval(Duration::from_millis(10));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            if exited(self.group)?.is_some() {
                return Ok(());
            }
        }
    }

    #[cfg(unix)]
    async fn try_settle(&mut self) -> io::Result<io::Result<ExitStatus>> {
        if !self.ready_to_reap {
            exited(self.group)?;
            signal_group(self.group, libc::SIGKILL)?;
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if exited(self.group)?.is_some()
                    && live_members(Members::Group(self.group), None).await? == 0
                {
                    self.ready_to_reap = true;
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "subprocess group still has live processes",
                    ));
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        }
        match self.child.try_wait() {
            Ok(Some(status)) => Ok(Ok(status)),
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Ok(Err(error)),
            Ok(None) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "subprocess leader is not yet reaped",
            )),
            Err(error) => Err(error),
        }
    }

    #[cfg(not(unix))]
    async fn exited(&self) -> io::Result<()> {
        unreachable!("unsupported subprocess platform")
    }

    #[cfg(not(unix))]
    async fn try_settle(&mut self) -> io::Result<io::Result<ExitStatus>> {
        unreachable!("unsupported subprocess platform")
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.ready_to_reap
            && exited(self.group).is_ok()
            && let Err(error) = signal_group(self.group, libc::SIGKILL)
        {
            tracing::error!(%error, "failed to kill dropped builtin subprocess group");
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
