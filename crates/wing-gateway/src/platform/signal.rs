use std::io;

/// Origin of a successfully drained gateway shutdown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShutdownReason {
    Http,
    Interrupt,
    Terminate,
    Listener,
    BackgroundFailure,
    StartupOrTransport,
}

impl ShutdownReason {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
            Self::Listener => "listener",
            Self::BackgroundFailure => "background_failure",
            Self::StartupOrTransport => "startup_or_transport",
        }
    }
}

#[cfg(unix)]
pub struct ShutdownSignal {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl ShutdownSignal {
    pub fn install() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    pub async fn wait(self) -> io::Result<()> {
        self.wait_reason().await.map(drop)
    }

    pub(super) async fn wait_reason(mut self) -> io::Result<ShutdownReason> {
        let reason = tokio::select! {
            _ = self.interrupt.recv() => ShutdownReason::Interrupt,
            _ = self.terminate.recv() => ShutdownReason::Terminate,
        };
        Ok(reason)
    }
}

#[cfg(not(unix))]
pub struct ShutdownSignal;

#[cfg(not(unix))]
impl ShutdownSignal {
    pub fn install() -> io::Result<Self> {
        Ok(Self)
    }

    pub async fn wait(self) -> io::Result<()> {
        self.wait_reason().await.map(drop)
    }

    pub(super) async fn wait_reason(self) -> io::Result<ShutdownReason> {
        tokio::signal::ctrl_c()
            .await
            .map(|()| ShutdownReason::Interrupt)
    }
}
