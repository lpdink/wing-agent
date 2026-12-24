use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tempfile::TempDir;
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
    process::{Child, Command},
    task::JoinHandle,
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use super::discovery::HostSpec;

const CONTROL_POLL: Duration = Duration::from_millis(50);
const EXIT_GRACE: Duration = Duration::from_secs(1);
const PORT_ATTEMPTS: usize = 3;

pub(super) const fn address(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

struct Process {
    child: Child,
    group: Option<u32>,
    diagnostics_stop: CancellationToken,
    diagnostics: JoinHandle<Vec<u8>>,
}

impl Process {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("LC_ALL", "C")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn()?;
        let group = child.id();
        let mut stderr = child.stderr.take().expect("piped SSH stderr");
        let diagnostics_stop = CancellationToken::new();
        let stop = diagnostics_stop.clone();
        let diagnostics = tokio::spawn(async move {
            let mut retained = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    read = stderr.read(&mut buffer) => read,
                };
                match read {
                    Ok(0) => break,
                    Ok(count) => retained.extend_from_slice(&buffer[..count]),
                    Err(error) => {
                        tracing::warn!(%error, "Could not read SSH diagnostics");
                        break;
                    }
                }
            }
            retained
        });
        Ok(Self {
            child,
            group,
            diagnostics_stop,
            diagnostics,
        })
    }

    fn signal(&mut self, force: bool) {
        let Some(group) = self.group else { return };
        #[cfg(unix)]
        {
            use nix::{
                errno::Errno,
                sys::signal::{Signal, killpg},
                unistd::Pid,
            };
            let signal = if force {
                Signal::SIGKILL
            } else {
                Signal::SIGTERM
            };
            if let Err(error) = killpg(Pid::from_raw(group as i32), signal)
                && error != Errno::ESRCH
            {
                tracing::warn!(%error, "Could not signal SSH process group");
                let _ = self.child.start_kill();
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (group, force);
            let _ = self.child.start_kill();
        }
    }

    async fn close(mut self) -> String {
        self.signal(false);
        match timeout(EXIT_GRACE, self.child.wait()).await {
            Ok(Ok(_)) => (),
            Ok(Err(error)) => tracing::warn!(%error, "Could not wait for SSH process"),
            Err(_) => {
                self.signal(true);
                if let Err(error) = self.child.wait().await {
                    tracing::warn!(%error, "Could not reap SSH process");
                }
            }
        }
        // A helper in the group can keep the pipes open after the master exits.
        self.signal(true);
        self.group = None;
        let finished = match timeout(EXIT_GRACE, &mut self.diagnostics).await {
            Ok(finished) => finished,
            Err(_) => {
                self.diagnostics_stop.cancel();
                (&mut self.diagnostics).await
            }
        };
        match finished {
            Ok(bytes) => String::from_utf8_lossy(&bytes)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            Err(error) => {
                tracing::warn!(%error, "Could not join SSH diagnostics");
                String::new()
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.group.is_some() {
            self.signal(true);
            self.diagnostics_stop.cancel();
        }
    }
}

pub(super) struct Tunnel {
    pub port: u16,
    master: Process,
    directory: TempDir,
}

impl Tunnel {
    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        self.master.child.wait().await
    }

    pub async fn close(self) {
        self.master.close().await;
        close_directory(self.directory).await;
    }
}

async fn close_directory(directory: TempDir) {
    match tokio::task::spawn_blocking(move || directory.close()).await {
        Ok(Ok(())) => (),
        Ok(Err(error)) => tracing::warn!(%error, "Could not remove SSH control directory"),
        Err(error) => tracing::error!(%error, "Could not join SSH control directory cleanup"),
    }
}

fn control_directory() -> io::Result<TempDir> {
    let mut parent = std::env::temp_dir();
    // OpenSSH also appends a random suffix while binding its control socket.
    if !parent.is_absolute() || parent.as_os_str().len() + 45 >= 104 {
        parent = PathBuf::from("/tmp");
    }
    tempfile::Builder::new().prefix("wf-").tempdir_in(parent)
}

fn master_command(ssh: &Path, control: &Path, host: &HostSpec) -> Command {
    let mut command = Command::new(ssh);
    command.env("HOME", &*host.home);
    if let Some(config) = &host.ssh_config {
        command.arg("-F").arg(&**config);
    }
    command
        .args(["-N", "-T", "-M", "-S"])
        .arg(control)
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ExitOnForwardFailure=yes",
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ControlPersist=no",
            "-o",
            "ForkAfterAuthentication=no",
            "-o",
            "PermitLocalCommand=no",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
        ])
        .arg(format!(
            "ConnectTimeout={}",
            host.timeout.as_secs_f64().ceil()
        ));
    if let Some(hostname) = &host.hostname_override {
        command.arg("-o").arg(format!("HostName={hostname}"));
    }
    if let Some(user) = &host.user_override {
        command.arg("-l").arg(user);
    }
    command.arg("--").arg(&host.alias);
    command
}

async fn control_ready(control: &Path) -> bool {
    tokio::fs::symlink_metadata(control)
        .await
        .is_ok_and(|metadata| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                metadata.file_type().is_socket()
            }
            #[cfg(not(unix))]
            metadata.is_file()
        })
}

async fn until<T>(
    stop: &CancellationToken,
    deadline: Option<Instant>,
    work: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::select! {
        biased;
        () = stop.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "Fleet SSH connection cancelled")),
        result = async {
            match deadline {
                Some(deadline) => timeout_at(deadline, work).await.unwrap_or_else(|_| {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "Timed out connecting to the SSH host or Gateway"))
                }),
                None => work.await,
            }
        } => result,
    }
}

async fn forward(
    ssh: &Path,
    control: &Path,
    host: &HostSpec,
    stop: &CancellationToken,
    deadline: Option<Instant>,
) -> io::Result<u16> {
    for _ in 0..PORT_ATTEMPTS {
        let listener = until(stop, deadline, TcpListener::bind(address(0))).await?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let spec = format!("{}:{}", address(port), address(host.port));
        let mut command = Command::new(ssh);
        command.args(["-F", "/dev/null", "-S"]).arg(control).args([
            "-O",
            "forward",
            "-L",
            &spec,
            "--",
            &host.alias,
        ]);
        let mut process = Process::spawn(&mut command)?;
        let status = until(stop, deadline, process.child.wait()).await;
        let detail = process.close().await;
        if status?.success() {
            return Ok(port);
        }
        if !control_ready(control).await {
            return Err(io::Error::other(if detail.is_empty() {
                "SSH control connection lost".into()
            } else {
                detail
            }));
        }
    }
    Err(io::Error::other(
        "SSH could not bind a loopback forwarding port",
    ))
}

pub(super) async fn open(
    ssh: &Path,
    host: &HostSpec,
    stop: &CancellationToken,
) -> io::Result<Tunnel> {
    let deadline = Instant::now().checked_add(host.timeout);
    let directory = tokio::task::spawn_blocking(control_directory)
        .await
        .map_err(io::Error::other)??;
    let control = directory.path().join("s");
    let started = until(stop, deadline, async {
        Process::spawn(&mut master_command(ssh, &control, host))
    })
    .await;
    let mut master = match started {
        Ok(master) => master,
        Err(error) => {
            close_directory(directory).await;
            return Err(error);
        }
    };
    let ready = until(stop, deadline, async {
        loop {
            if let Some(status) = master.child.try_wait()? {
                return Err(io::Error::other(format!("SSH exited with {status}")));
            }
            if control_ready(&control).await {
                return Ok(());
            }
            sleep(CONTROL_POLL).await;
        }
    })
    .await;
    let port = match ready {
        Ok(()) => forward(ssh, &control, host, stop, deadline).await,
        Err(error) => Err(error),
    };
    match port {
        Ok(port) => Ok(Tunnel {
            port,
            master,
            directory,
        }),
        Err(error) => {
            let detail = master.close().await;
            close_directory(directory).await;
            if detail.is_empty()
                || matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                )
            {
                Err(error)
            } else {
                Err(io::Error::new(error.kind(), format!("{error}: {detail}")))
            }
        }
    }
}
