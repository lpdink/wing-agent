pub(crate) mod blocking;
pub(crate) mod default_executor;
use std::{
    io,
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    thread,
};

use clap::Parser;
use tokio::net::{TcpListener, TcpSocket};
use tokio_util::task::TaskTracker;

mod health;
mod http;
mod signal;
pub mod ws;

pub use health::health_router;
pub use http::serve;
pub use signal::{ShutdownReason, ShutdownSignal};
pub use ws::UpgradeOwner;

const LISTEN_BACKLOG: u32 = 2048;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 32523;

#[derive(Debug, Default, Parser)]
#[command(name = "wing-gateway", about = "Wing Gateway")]
pub struct BindAddress {
    #[arg(short = 'H', long)]
    pub host: Option<String>,
    #[arg(short, long)]
    pub port: Option<u16>,
}

pub(crate) async fn resolve_host(
    host: &str,
    port: u16,
    resolver_jobs: &TaskTracker,
) -> io::Result<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let host = host.to_owned();
    let lifetime = resolver_jobs.token();
    let (send, receive) = tokio::sync::oneshot::channel();
    // Once submitted, a system lookup runs even if its caller drops the result.
    thread::Builder::new()
        .name("gateway dns".into())
        .spawn(move || {
            let _lifetime = lifetime;
            let addresses = (host.as_str(), port)
                .to_socket_addrs()
                .map(Iterator::collect);
            let _ = send.send(addresses);
        })?;
    receive.await.map_err(io::Error::other)?
}

impl BindAddress {
    pub async fn bind(self) -> io::Result<TcpListener> {
        self.bind_tracked(&TaskTracker::new()).await
    }

    async fn bind_tracked(self, resolver_jobs: &TaskTracker) -> io::Result<TcpListener> {
        let host = self.host.as_deref().unwrap_or(DEFAULT_HOST);
        let port = self.port.unwrap_or(DEFAULT_PORT);
        let bind = async {
            let mut last_error = None;
            for addr in resolve_host(host, port, resolver_jobs).await? {
                let listen = || {
                    let socket = if addr.is_ipv4() {
                        TcpSocket::new_v4()?
                    } else {
                        TcpSocket::new_v6()?
                    };
                    #[cfg(not(windows))]
                    socket.set_reuseaddr(true)?;
                    socket.bind(addr)?;
                    socket.listen(LISTEN_BACKLOG)
                };
                match listen() {
                    Ok(listener) => return Ok(listener),
                    Err(error) => last_error = Some(error),
                }
            }
            Err(last_error.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "could not resolve to any address",
                )
            }))
        };
        bind.await.map_err(|error| {
            let detail = if error.kind() == io::ErrorKind::AddrInUse {
                format!("端口 {port} 已被占用，请指定其他端口或释放占用。 ({host}:{port}: {error})")
            } else {
                format!("cannot bind {host}:{port}: {error}")
            };
            io::Error::new(error.kind(), detail)
        })
    }
}

mod cors;
mod diagnostics;
mod error;
mod gateway;
mod gzip;
mod instance;
mod logging;
mod policy;
mod provider_metadata;
mod startup;

pub use error::{error_response, gateway_error};
pub use gateway::{run, run_with_shutdown_reason};
pub use instance::{INSTANCE_LOCKED, InstanceLock, LockError};
#[doc(hidden)]
pub use logging::report_startup_error_if_console_unavailable;
pub use policy::{AccessMode, AuthPolicy, PolicySource, RequestPolicy, SetupProblem, WsAuthorizer};
pub use startup::{
    Endpoint, PlatformBoot, PlatformContext, PlatformRoutes, StartupError, WebSocketServices,
    app_router, resolve_paths, run_gateway,
};

#[cfg(test)]
mod platform_tests;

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
                .contains(&format!("端口 {port} 已被占用"))
        );
        assert!(
            failed
                .to_string()
                .contains(&format!("{DEFAULT_HOST}:{port}"))
        );
    }

    #[test]
    fn named_bind_enters_the_system_resolver_while_tokio_blocking_is_occupied() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (started, running) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let held = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                blocked.recv().unwrap();
            });
            running.await.unwrap();
            let witness = tokio::task::spawn_blocking(|| ());
            let bound = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                BindAddress {
                    host: Some("localhost".into()),
                    port: Some(0),
                }
                .bind(),
            )
            .await;
            let was_queued = !witness.is_finished();
            release.send(()).unwrap();
            held.await.unwrap();
            witness.await.unwrap();
            assert!(was_queued);
            assert!(
                bound
                    .unwrap()
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .ip()
                    .is_loopback()
            );
        });
    }

    #[tokio::test]
    async fn other_bind_errors_do_not_report_a_port_collision() {
        let error = BindAddress {
            host: Some("invalid\0host".into()),
            port: Some(0),
        }
        .bind()
        .await
        .unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::AddrInUse);
        assert!(error.to_string().contains("cannot bind"));
    }
}
