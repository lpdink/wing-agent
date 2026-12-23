use std::{io, net::SocketAddr, time::Duration};

use axum::{Extension, Router, extract::ConnectInfo};
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::ws::UpgradeOwner;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn serve(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
) -> io::Result<()> {
    serve_with_timeout(listener, router, stop, SHUTDOWN_TIMEOUT).await
}

async fn serve_with_timeout(
    listener: TcpListener,
    router: Router,
    stop: CancellationToken,
    grace: Duration,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    let upgrades = TaskTracker::new();
    let accepting = loop {
        tokio::select! {
            biased;
            () = stop.cancelled() => break Ok(()),
            result = connections.join_next(), if !connections.is_empty() => {
                if let Some(Err(error)) = result {
                    break Err(io::Error::other(error));
                }
            }
            result = listener.accept() => match result {
                Ok((socket, peer)) => { connections.spawn(serve_connection(socket, peer, router.clone(), stop.clone(), upgrades.clone())); }
                Err(error) if matches!(error.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::ConnectionReset) => {},
                Err(error) => break Err(error),
            }
        }
    };
    drop(listener);
    stop.cancel();

    let drained = tokio::time::timeout(grace, async {
        let mut result = Ok(());
        while let Some(connection) = connections.join_next().await {
            if let Err(error) = connection {
                result = Err(io::Error::other(error));
            }
        }
        result
    })
    .await;
    let result = match drained {
        Ok(result) => accepting.and(result),
        Err(_) => {
            connections.shutdown().await;
            accepting.and(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP shutdown timed out",
            )))
        }
    };
    upgrades.close();
    upgrades.wait().await;
    result
}

async fn serve_connection(
    socket: TcpStream,
    peer: SocketAddr,
    router: Router,
    stop: CancellationToken,
    upgrades: TaskTracker,
) {
    let upgrade = UpgradeOwner::new(stop.clone(), upgrades);
    let router = router
        .layer(Extension(ConnectInfo(peer)))
        .layer(Extension(upgrade.clone()));
    let connection = http1::Builder::new()
        .serve_connection(TokioIo::new(socket), TowerToHyperService::new(router))
        .with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        result = &mut connection => result,
        () = stop.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(%error, "HTTP connection closed");
        return;
    }
    if let Some(job) = upgrade.take() {
        job.await;
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::routing::get;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::oneshot,
        task::JoinHandle,
    };

    use super::*;

    struct RequestDrop(Option<oneshot::Sender<()>>);

    impl Drop for RequestDrop {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }

    struct ActiveRequest {
        address: SocketAddr,
        stop: CancellationToken,
        release: oneshot::Sender<()>,
        dropped: oneshot::Receiver<()>,
        socket: TcpStream,
        server: JoinHandle<io::Result<()>>,
    }

    async fn start_request(grace: Duration) -> ActiveRequest {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        let (dropped_tx, dropped) = oneshot::channel();
        let controls = std::sync::Arc::new(std::sync::Mutex::new(Some((
            entered_tx, release_rx, dropped_tx,
        ))));
        let router = Router::new().route(
            "/hold",
            get(move || async move {
                let (entered, release, dropped) = controls.lock().unwrap().take().unwrap();
                let _guard = RequestDrop(Some(dropped));
                entered.send(()).unwrap();
                let _ = release.await;
                "settled"
            }),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(serve_with_timeout(listener, router, stop.clone(), grace));
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket
            .write_all(b"GET /hold HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .unwrap()
            .unwrap();
        ActiveRequest {
            address,
            stop,
            release,
            dropped,
            socket,
            server,
        }
    }

    #[tokio::test]
    async fn shutdown_drains_active_request() {
        let ActiveRequest {
            stop,
            release,
            mut dropped,
            mut socket,
            server,
            ..
        } = start_request(Duration::from_secs(5)).await;
        stop.cancel();
        release.send(()).unwrap();
        server.await.unwrap().unwrap();
        dropped.try_recv().unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.ends_with("settled"));
    }

    #[tokio::test]
    async fn shutdown_timeout_joins_connection_before_returning() {
        let ActiveRequest {
            address,
            stop,
            release,
            mut dropped,
            mut socket,
            server,
        } = start_request(Duration::ZERO).await;
        stop.cancel();
        let error = server.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        dropped.try_recv().unwrap();
        assert!(release.send(()).is_err());
        assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
        assert!(TcpListener::bind(address).await.is_ok());
    }
}
