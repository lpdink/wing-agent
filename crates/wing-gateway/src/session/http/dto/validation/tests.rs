use std::sync::{Mutex, mpsc};

use axum::{
    Router,
    http::StatusCode,
    routing::{get, post},
};
use bytes::Bytes;
use serde_json::Value;
use tokio::{sync::Notify, time::timeout};

use super::*;
use crate::session::http::{
    tests::{LIMIT, LiveServer},
    wire::Body,
};

static ENTERED: Notify = Notify::const_new();
static RELEASE: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

struct HeldInput;

impl Input for HeldInput {
    fn read(_: Field<'_>, issues: &mut Issues) -> Option<Self> {
        let release = RELEASE.lock().unwrap().take().unwrap();
        ENTERED.notify_one();
        release.recv_timeout(LIMIT).unwrap();
        for _ in 0..50_000 {
            issues.invalid::<()>("invalid entry");
        }
        issues.invalid("last entry invalid")
    }
}

#[tokio::test]
async fn session_http_split_body_validation_does_not_block_another_tcp_request() {
    let router = Router::new()
        .route(
            "/decode",
            post(|Body(_): Body<HeldInput>| async { StatusCode::OK }),
        )
        .route("/status", get(|| async { StatusCode::OK }));
    let live = LiveServer::start(router).await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .unwrap();
    let (release, receiver) = mpsc::channel();
    *RELEASE.lock().unwrap() = Some(receiver);
    let payload = reqwest::Body::wrap_stream(futures_util::stream::iter([
        Ok::<_, std::io::Error>(Bytes::from_static(b"{\"value\":\"")),
        Ok(Bytes::from(vec![b'x'; 512 * 1024])),
        Ok(Bytes::from_static(b"\"}")),
    ]));
    let request = http
        .post(format!("http://{}/decode", live.address))
        .header("content-type", "application/json")
        .body(payload);
    let waiting = tokio::spawn(async move { request.send().await.unwrap() });
    timeout(LIMIT, ENTERED.notified()).await.unwrap();
    assert!(!waiting.is_finished());
    assert_eq!(
        http.get(format!("http://{}/status", live.address))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(!waiting.is_finished());
    release.send(()).unwrap();
    let response = waiting.await.unwrap();
    assert_eq!(response.status(), 422);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body: Value = response.json().await.unwrap();
    let detail = body["detail"].as_str().unwrap();
    let (prefix, tail) = detail.rsplit_once("; ").unwrap();
    assert_eq!(tail, "last entry invalid");
    assert!(prefix.split("; ").all(|entry| entry == "invalid entry"));
    assert_eq!(prefix.split("; ").count(), 50_000);
    live.close().await;
}
