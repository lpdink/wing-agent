use std::{
    io,
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};

use tokio::{
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::oneshot,
    task::JoinHandle,
    time::{self, Instant},
};

use super::{CancellationToken, ErrorKind, GatewayError, Result, State};
use crate::tools::drain::{RETRY_INTERVAL, io_attempt};
#[cfg(unix)]
use crate::tools::process::{Group, Members, exited, verify_membership};

#[derive(Clone, Copy)]
pub(super) enum End {
    Exited,
    TimedOut,
    Cancelled,
    Stopped,
}

#[cfg(test)]
pub(super) struct SpawnGate {
    pub(super) started: oneshot::Sender<()>,
    pub(super) release: std::sync::mpsc::Receiver<()>,
    pub(super) pid: oneshot::Sender<i32>,
}

#[cfg(test)]
pub(super) struct CleanupGate {
    pub(super) ready: oneshot::Sender<()>,
    pub(super) release: CancellationToken,
}

type Settlement = Result<(End, ExitStatus)>;
type Launch = io::Result<Settlement>;

pub(super) struct Running {
    pub(super) stdout: ChildStdout,
    pub(super) stderr: ChildStderr,
    pub(super) owner: JoinHandle<Launch>,
}

pub(super) fn outcome(
    joined: std::result::Result<Launch, tokio::task::JoinError>,
) -> Result<(End, ExitStatus)> {
    joined
        .map_err(io::Error::other)
        .and_then(|result| result)
        .map_err(io_failure)?
}

struct Process {
    child: Child,
    group: i32,
    #[cfg(unix)]
    group_owner: Group,
    leader_reaped: bool,
    ready_to_reap: bool,
    forced: bool,
}

impl Process {
    #[cfg(unix)]
    fn spawn(command: &mut Command) -> io::Result<Self> {
        verify_membership(Members::Group(0))
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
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
            group_owner: Group::new(group),
            leader_reaped: false,
            ready_to_reap: false,
            forced: false,
        })
    }

    #[cfg(not(unix))]
    fn spawn(_command: &mut Command) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "builtin subprocesses require Unix process groups",
        ))
    }

    async fn settle(
        mut self,
        state: Arc<State>,
        deadline: Instant,
        cancel: CancellationToken,
        stop: CancellationToken,
        preserve_background: bool,
        owner: uuid::Uuid,
    ) -> Result<(End, ExitStatus)> {
        #[cfg(test)]
        let gate = state.cleanup_gate.lock().unwrap().take().map(|gate| {
            let _ = gate.ready.send(());
            gate.release
        });
        let end = tokio::select! {
            biased;
            _ = cancel.cancelled() => Ok(End::Cancelled),
            _ = stop.cancelled() => Ok(End::Stopped),
            _ = time::sleep_until(deadline) => Ok(End::TimedOut),
            result = self.exited() => result.map(|()| End::Exited),
        };
        let natural_exit = preserve_background && matches!(end, Ok(End::Exited));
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
                    let keep = natural_exit && !cancel.is_cancelled() && !stop.is_cancelled();
                    self.try_settle(keep).await
                },
                "subprocess cleanup task panicked",
            )
            .await;
            match attempt {
                Ok(status) => break status,
                Err(error) => {
                    let detail = format!("subprocess group {} cleanup failed: {error}", self.group);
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
    async fn try_settle(
        &mut self,
        preserve_background: bool,
    ) -> io::Result<io::Result<ExitStatus>> {
        if preserve_background && !self.forced {
            self.ready_to_reap = exited(self.group)?.is_some();
        }
        if !self.ready_to_reap {
            self.forced = true;
            if !self.leader_reaped {
                exited(self.group)?;
            }
            self.group_owner.signal(libc::SIGKILL)?;
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if self.leader_reaped || exited(self.group)?.is_some() {
                    if !self.leader_reaped && self.group_owner.survives_leader_reap() {
                        match self.child.try_wait() {
                            Ok(Some(_)) => self.leader_reaped = true,
                            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                                self.leader_reaped = true
                            }
                            Ok(None) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    if self.group_owner.is_empty().await? {
                        self.ready_to_reap = true;
                        break;
                    }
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
    async fn try_settle(
        &mut self,
        _preserve_background: bool,
    ) -> io::Result<io::Result<ExitStatus>> {
        unreachable!("unsupported subprocess platform")
    }
}

pub(super) async fn start(
    state: &Arc<State>,
    mut command: Command,
    deadline: Instant,
    cancel: &CancellationToken,
    stop: &CancellationToken,
    preserve_background: bool,
) -> io::Result<Running> {
    let (publish, ready) = oneshot::channel();
    let state = state.clone();
    let tasks = state.tasks.clone();
    let cancel = cancel.clone();
    let stop = stop.clone();
    let owner = tasks.spawn(async move {
        let blocked_cancel = cancel.clone();
        let blocked_stop = stop.clone();
        #[cfg(test)]
        let gate = state.spawn_gate.lock().unwrap().take();
        let runtime = tokio::runtime::Handle::current();
        let launch = crate::platform::blocking::spawn(state.tasks.token(), move || {
            if blocked_cancel.is_cancelled() || blocked_stop.is_cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "subprocess launch cancelled",
                ));
            }
            #[cfg(test)]
            let observed = gate.map(|gate| {
                let _ = gate.started.send(());
                let _ = gate.release.recv();
                gate.pid
            });
            let _runtime = runtime.enter();
            let process = Process::spawn(&mut command)?;
            #[cfg(test)]
            if let Some(observed) = observed {
                let _ = observed.send(process.group);
            }
            Ok::<_, io::Error>(process)
        });
        tokio::pin!(launch);
        let key = uuid::Uuid::new_v4();
        let launched = tokio::select! {
            biased;
            launched = &mut launch => launched,
            () = cancel.cancelled() => {
                state.cleanup.pending(key, "subprocess launch still pending after cancellation");
                launch.await
            },
            () = stop.cancelled() => {
                state.cleanup.pending(key, "subprocess launch still pending after caller disconnected");
                launch.await
            },
            () = time::sleep_until(deadline) => {
                state.cleanup.pending(key, "subprocess launch still pending after its deadline");
                launch.await
            },
        };
        let mut process = match launched.and_then(|r| r) {
            Ok(process) => process,
            Err(error) => {
                state.cleanup.settled(key, None);
                return Err(error);
            }
        };
        let stdout = process.child.stdout.take().expect("piped stdout");
        let stderr = process.child.stderr.take().expect("piped stderr");
        if publish.send((stdout, stderr)).is_err() {
            stop.cancel();
        }
        Ok(process
            .settle(state, deadline, cancel, stop, preserve_background, key)
            .await)
    });
    match ready.await {
        Ok((stdout, stderr)) => Ok(Running {
            stdout,
            stderr,
            owner,
        }),
        Err(_) => {
            owner
                .await
                .map_err(io::Error::other)??
                .map_err(io::Error::other)?;
            Err(io::Error::other(
                "subprocess owner closed before delivering pipes",
            ))
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        #[cfg(unix)]
        if !self.ready_to_reap
            && (self.leader_reaped || exited(self.group).is_ok())
            && let Err(error) = self.group_owner.signal(libc::SIGKILL)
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
