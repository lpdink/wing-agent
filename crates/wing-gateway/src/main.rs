use std::process::ExitCode;

use clap::Parser;
use wing_gateway::platform::{
    BindAddress, PlatformBoot, PlatformRoutes, StartupError, WebSocketServices, run_gateway,
};

#[tokio::main]
async fn main() -> ExitCode {
    let address = BindAddress::parse();
    match run(address).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wing-gateway: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

async fn run(address: BindAddress) -> Result<(), StartupError> {
    let boot = PlatformBoot::unconfigured().await?;
    eprintln!("wing-gateway: 配置服务尚未装配，修复访问要求可信的本机连接");
    run_gateway(address, boot, |context| async move {
        let mut routes = PlatformRoutes::default();
        routes.mount_websocket(&context, WebSocketServices::default());
        Ok(routes)
    })
    .await
}
