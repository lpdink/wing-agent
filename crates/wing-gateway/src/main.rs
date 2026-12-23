use std::io;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use wing_gateway::platform::{self, BindAddress};

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let address = BindAddress::parse();
    match run(address).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wing-gateway: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(address: BindAddress) -> io::Result<()> {
    let shutdown = platform::ShutdownSignal::install()?;
    let listener = address.bind().await?;
    eprintln!("wing-gateway: listening on {}", listener.local_addr()?);
    let stop = CancellationToken::new();
    let server = platform::serve(listener, platform::health_router(), stop.clone());
    tokio::pin!(server);

    tokio::select! {
        result = &mut server => result,
        signal = shutdown.wait() => {
            signal?;
            stop.cancel();
            server.await
        }
    }
}
