use std::{future::IntoFuture, io, time::Duration};

use axum::Router;
use clap::Parser;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

mod health;
mod signal;

pub use health::health_router;
pub use signal::ShutdownSignal;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 32523;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Parser)]
#[command(name = "wing-gateway", about = "Wing Gateway")]
pub struct BindAddress {
    #[arg(short = 'H', long)]
    pub host: Option<String>,
    #[arg(short, long)]
    pub port: Option<u16>,
}

impl BindAddress {
    pub async fn bind(self) -> io::Result<TcpListener> {
        let host = self.host.as_deref().unwrap_or(DEFAULT_HOST);
        let port = self.port.unwrap_or(DEFAULT_PORT);
        TcpListener::bind((host, port)).await.map_err(|error| {
            io::Error::new(error.kind(), format!("cannot bind {host}:{port}: {error}"))
        })
    }
}

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    let serving = axum::serve(listener, router)
        .with_graceful_shutdown(stop.clone().cancelled_owned())
        .into_future();
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result,
        () = stop.cancelled() => tokio::time::timeout(SHUTDOWN_TIMEOUT, serving)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HTTP shutdown timed out"))?,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_optional_overrides() {
        let omitted = BindAddress::try_parse_from(["wing-gateway"]).unwrap();
        assert_eq!((omitted.host, omitted.port), (None, None));
        let explicit =
            BindAddress::try_parse_from(["wing-gateway", "-H", "::1", "-p", "0"]).unwrap();
        assert_eq!(
            (explicit.host.as_deref(), explicit.port),
            (Some("::1"), Some(0))
        );
        assert!(BindAddress::try_parse_from(["wing-gateway", "--port", "65536"]).is_err());
    }

    #[tokio::test]
    async fn occupied_port_reports_the_address() {
        let first = TcpListener::bind((DEFAULT_HOST, 0)).await.unwrap();
        let port = first.local_addr().unwrap().port();
        let failed = BindAddress {
            host: Some(DEFAULT_HOST.into()),
            port: Some(port),
        }
        .bind()
        .await
        .unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::AddrInUse);
        assert!(
            failed
                .to_string()
                .contains(&format!("{DEFAULT_HOST}:{port}"))
        );
    }
}
