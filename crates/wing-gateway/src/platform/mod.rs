use std::io;

use clap::Parser;
use tokio::net::TcpListener;

mod health;
mod http;
mod signal;
pub mod ws;

pub use health::health_router;
pub use http::serve;
pub use signal::ShutdownSignal;
pub use ws::UpgradeOwner;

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

impl BindAddress {
    pub async fn bind(self) -> io::Result<TcpListener> {
        let host = self.host.as_deref().unwrap_or(DEFAULT_HOST);
        let port = self.port.unwrap_or(DEFAULT_PORT);
        TcpListener::bind((host, port)).await.map_err(|error| {
            io::Error::new(error.kind(), format!("cannot bind {host}:{port}: {error}"))
        })
    }
}

mod cors;
mod error;
mod gateway;
mod gzip;
mod instance;
mod logging;
mod policy;
mod startup;

pub use error::{error_response, gateway_error};
pub use gateway::run;
pub use instance::{INSTANCE_LOCKED, InstanceLock, LockError};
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
                .contains(&format!("{DEFAULT_HOST}:{port}"))
        );
    }
}
