use std::{
    io::Read,
    sync::{Arc, RwLock},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::*;

fn auth(enabled: bool, key: &str) -> AccessMode {
    let document = json!({"gateway": {"auth": {"enabled": enabled, "keys": [
        {"key": key}, {"key":"tools-only", "role":"tool_runtime"}
    ]}}});
    AccessMode::Operational(Arc::new(
        AuthPolicy::from_effective(document.as_object().unwrap()).unwrap(),
    ))
}

fn policy(mode: AccessMode, host: &str, origins: &[&str]) -> RequestPolicy {
    RequestPolicy::new(
        host.into(),
        origins.iter().map(|value| (*value).into()).collect(),
        Arc::new(move || Ok(mode.clone())),
    )
}

fn setup() -> AccessMode {
    AccessMode::Setup(
        vec![SetupProblem {
            path: "providers".into(),
            message: "synthetic setup diagnostic".into(),
        }]
        .into(),
    )
}

fn test_routes() -> Router {
    // Test-only routes make policy outcomes observable without registering production stand-ins.
    Router::new()
        .route(
            "/api/settings/schema",
            get(|| async { Json(json!({"text":"schema".repeat(12_000)})) }),
        )
        .route("/api/session/media", get(|| async { "media" }))
        .route("/api/workspace/read", get(|| async { "file" }))
        .route("/m/remote/api/workspace/read", get(|| async { "file" }))
        .route("/api/tools/register", post(|| async { "registered" }))
        .route("/ws", get(|| async { "upgrade route" }))
        .route("/ws/term", get(|| async { "terminal route" }))
        .route("/m/remote/ws", get(|| async { "fleet route" }))
}

async fn call(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    peer: Option<&str>,
) -> Response {
    let mut request = Request::builder().method(method).uri(uri);
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    let mut request = request.body(Body::empty()).unwrap();
    if let Some(peer) = peer {
        request
            .extensions_mut()
            .insert(ConnectInfo(peer.parse::<std::net::SocketAddr>().unwrap()));
    }
    router.clone().oneshot(request).await.unwrap()
}

async fn as_json(response: Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

#[tokio::test]
async fn http_auth_roles_query_paths_and_precedence() {
    let router = app_router(
        policy(auth(true, "admin-key"), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![test_routes()],
    );
    for (method, path, headers, expected) in [
        (Method::GET, "/api/health", vec![], 200),
        (Method::GET, "/api/settings/schema", vec![], 401),
        (
            Method::GET,
            "/api/settings/schema?api_key=admin-key",
            vec![],
            401,
        ),
        (
            Method::GET,
            "/api/settings/schema",
            vec![("Authorization", "beARer  admin-key ")],
            200,
        ),
        (
            Method::GET,
            "/api/settings/schema",
            vec![
                ("Authorization", "Bearer wrong"),
                ("X-API-Key", "admin-key"),
            ],
            401,
        ),
        (
            Method::GET,
            "/api/settings/schema",
            vec![("Authorization", "Bearer   "), ("X-API-Key", "admin-key")],
            200,
        ),
        (
            Method::GET,
            "/api/session/media?api_key=wrong&api_key=admin-key",
            vec![],
            200,
        ),
        (
            Method::GET,
            "/api/session/media?api_key=admin-key&api_key=",
            vec![],
            401,
        ),
        (
            Method::GET,
            "/m/remote/api/workspace/read?api_key=admin-key",
            vec![],
            200,
        ),
        (
            Method::GET,
            "/api/workspace/read?api_key=admin-key",
            vec![("X-API-Key", "wrong")],
            401,
        ),
        (
            Method::GET,
            "/api/settings/schema",
            vec![("X-API-Key", "tools-only")],
            403,
        ),
        (
            Method::POST,
            "/api/tools/register",
            vec![("X-API-Key", "tools-only")],
            200,
        ),
        (Method::POST, "/api/shutdown?api_key=admin-key", vec![], 401),
    ] {
        let response = call(&router, method, path, &headers, None).await;
        assert_eq!(response.status().as_u16(), expected, "{path}");
        if expected == 401 {
            assert_eq!(as_json(response).await["error"], "unauthorized");
        }
    }
}

#[tokio::test]
async fn policy_hot_changes_and_shutdown_require_authority() {
    let current = Arc::new(RwLock::new(auth(true, "old-key")));
    let source = current.clone();
    let policy = RequestPolicy::new(
        DEFAULT_HOST.into(),
        vec!["https://startup.example".into()],
        Arc::new(move || Ok(source.read().unwrap().clone())),
    );
    let stop = CancellationToken::new();
    let router = app_router(policy, stop.clone(), vec![test_routes()]);
    *current.write().unwrap() = auth(true, "new-key");
    let old = call(
        &router,
        Method::POST,
        "/api/shutdown",
        &[("X-API-Key", "old-key")],
        None,
    )
    .await;
    assert_eq!(old.status(), 401);
    assert!(!stop.is_cancelled());
    let denied = call(
        &router,
        Method::POST,
        "/api/shutdown",
        &[("X-API-Key", "tools-only")],
        None,
    )
    .await;
    assert_eq!(denied.status(), 403);
    assert!(!stop.is_cancelled());
    let allowed = call(
        &router,
        Method::POST,
        "/api/shutdown",
        &[
            ("X-API-Key", "new-key"),
            ("Origin", "https://startup.example"),
        ],
        None,
    )
    .await;
    assert_eq!(
        allowed.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://startup.example"
    );
    assert_eq!(as_json(allowed).await, json!({"status":"shutting_down"}));
    assert!(stop.is_cancelled());
}

#[tokio::test]
async fn setup_requires_trusted_peer_and_loopback_bind_before_whitelist() {
    for (bound, peer, expected) in [
        ("127.0.0.1", None, 403),
        ("127.0.0.1", Some("192.0.2.1:90"), 403),
        ("0.0.0.0", Some("127.0.0.1:90"), 403),
        ("127.0.0.1", Some("127.0.0.1:90"), 200),
        ("::1", Some("[::1]:90"), 200),
        ("127.0.0.1", Some("127.0.0.2:90"), 403),
    ] {
        let policy = policy(setup(), bound, &[]);
        let router = app_router(policy.clone(), CancellationToken::new(), vec![]);
        let health = call(
            &router,
            Method::GET,
            "/api/health",
            &[("X-Forwarded-For", "127.0.0.1")],
            peer,
        )
        .await;
        assert_eq!(health.status().as_u16(), expected);
        let business = call(&router, Method::GET, "/api/session/list", &[], peer).await;
        if expected == 200 {
            assert_eq!(business.status(), 503);
            let body = as_json(business).await;
            assert_eq!(body["error"], "setup_mode");
            assert!(
                body["detail"]
                    .as_str()
                    .unwrap()
                    .contains("- providers: synthetic setup diagnostic")
            );
        } else {
            assert_eq!(business.status(), 403);
        }
        let mut body = "# TYPE wing_auth_rejections_total counter\n".to_owned();
        policy.auth_samples(&mut body);
        match (bound, expected) {
            ("0.0.0.0", 403) => assert!(body.contains("{reason=\"setup_non_loopback_bind\"} 2")),
            (_, 403) => assert!(body.contains("{reason=\"setup_non_loopback\"} 2")),
            _ => assert_eq!(body.lines().count(), 1),
        }
    }
}

#[tokio::test]
async fn websocket_guard_uses_its_own_origin_and_key_rules() {
    let mode = policy(
        auth(true, "admin-key"),
        "0.0.0.0",
        &["https://configured.example"],
    );
    let callback = mode.ws_authorizer();
    let router = app_router(mode, CancellationToken::new(), vec![test_routes()]);
    for (path, origin, host, accepted) in [
        (
            "/ws?api_key=admin-key",
            "http://[::1]:987",
            "one.example",
            true,
        ),
        (
            "/ws?api_key=admin-key",
            "http://127.0.0.1",
            "one.example",
            true,
        ),
        (
            "/ws?api_key=admin-key",
            "https://configured.example",
            "one.example",
            true,
        ),
        (
            "/ws?api_key=admin-key",
            "https://ONE.example:443",
            "one.example:443",
            true,
        ),
        (
            "/ws?api_key=admin-key",
            "https://one.example",
            "one.example:443",
            false,
        ),
        (
            "/ws?api_key=admin-key",
            "http://localhost/",
            "one.example",
            false,
        ),
        ("/ws?api_key=admin-key", "http://[bogus]", "[bogus]", false),
        (
            "/ws?api_key=admin-key",
            "https://foreign.example",
            "one.example",
            false,
        ),
        (
            "/ws?api_key=tools-only",
            "http://localhost",
            "one.example",
            true,
        ),
        (
            "/ws/term?api_key=tools-only",
            "http://localhost",
            "one.example",
            false,
        ),
        (
            "/ws/term?api_key=admin-key",
            "http://localhost",
            "one.example",
            true,
        ),
    ] {
        let pairs = [
            ("Upgrade", "websocket"),
            ("Connection", "keep-alive, Upgrade"),
            ("Origin", origin),
            ("Host", host),
        ];
        let headers = pairs
            .into_iter()
            .map(|(name, value)| {
                (
                    axum::http::HeaderName::try_from(name).unwrap(),
                    value.parse().unwrap(),
                )
            })
            .collect();
        let checked = callback(&headers, &path.parse().unwrap());
        assert_eq!(checked.is_ok(), accepted, "{path} {origin} {host}");
        if accepted {
            assert_eq!(checked.unwrap(), path.ends_with("tools-only"));
        }
        let result = call(&router, Method::GET, path, &pairs, None).await;
        assert_eq!(result.status(), if accepted { 200 } else { 403 });
    }
    let plain = call(&router, Method::GET, "/ws?api_key=admin-key", &[], None).await;
    assert_eq!(plain.status(), 401);
    let setup = policy(setup(), DEFAULT_HOST, &["*"]);
    assert!(setup.ws_authorizer()(&Default::default(), &"/ws".parse().unwrap()).is_err());
}

#[tokio::test]
async fn cors_preflight_validates_origin_method_and_headers_before_auth() {
    let router = app_router(
        policy(
            auth(true, "admin-key"),
            DEFAULT_HOST,
            &["https://allowed.example"],
        ),
        CancellationToken::new(),
        vec![test_routes()],
    );
    let accepted = call(
        &router,
        Method::OPTIONS,
        "/api/settings/schema",
        &[
            ("Origin", "http://[::1]:8178"),
            ("Access-Control-Request-Method", "GET"),
            ("Access-Control-Request-Headers", "X-API-Key"),
        ],
        None,
    )
    .await;
    assert_eq!(accepted.status(), 200);
    assert_eq!(
        accepted.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "http://[::1]:8178"
    );
    assert!(
        !accepted
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
    );
    let rejected = call(
        &router,
        Method::OPTIONS,
        "/api/settings/schema",
        &[
            ("Origin", "https://foreign.example"),
            ("Access-Control-Request-Method", "PUT"),
            ("Access-Control-Request-Headers", "Not-Allowed"),
            ("Access-Control-Request-Private-Network", "true"),
        ],
        None,
    )
    .await;
    assert_eq!(rejected.status(), 400);
    assert_eq!(
        rejected.into_body().collect().await.unwrap().to_bytes(),
        "Disallowed CORS origin, method, headers, private-network"
    );
    let foreign = call(
        &router,
        Method::GET,
        "/api/settings/schema",
        &[("Origin", "https://foreign.example")],
        None,
    )
    .await;
    assert_eq!(foreign.status(), 401);
    assert!(
        !foreign
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    let lan = app_router(
        policy(auth(false, "unused"), "0.0.0.0", &[]),
        CancellationToken::new(),
        vec![],
    );
    let loopback = call(
        &lan,
        Method::GET,
        "/api/health",
        &[("Origin", "http://localhost:8000")],
        None,
    )
    .await;
    assert!(
        !loopback
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
}

#[tokio::test]
async fn canonical_health_preserves_method_status_and_query() {
    let router = app_router(
        policy(auth(false, "unused"), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![],
    );
    let response = call(
        &router,
        Method::POST,
        "/api/health/?probe=one",
        &[("Host", "localhost:8123")],
        None,
    )
    .await;
    assert_eq!(response.status(), 307);
    assert_eq!(
        response.headers()[header::LOCATION],
        "http://localhost:8123/api/health?probe=one"
    );
    let response = call(&router, Method::POST, "/api/health", &[], None).await;
    assert_eq!(response.status(), 405);
    assert_eq!(response.headers()[header::ALLOW], "GET");
    assert_eq!(
        as_json(response).await,
        json!({"error":"method_not_allowed","detail":"Method Not Allowed"})
    );
}

fn vary(response: &Response, field: &str) -> bool {
    response
        .headers()
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim().eq_ignore_ascii_case(field))
}

#[tokio::test]
async fn gzip_buffers_ordinary_body_preserves_identity_and_excludes_small_and_ranges() {
    let added = test_routes()
        .route(
            "/range",
            get(|| async { (StatusCode::PARTIAL_CONTENT, "a".repeat(2048)) }),
        )
        .route(
            "/encoded",
            get(|| async { ([(header::CONTENT_ENCODING, "identity")], "a".repeat(2048)) }),
        )
        .route(
            "/png",
            get(|| async { ([(header::CONTENT_TYPE, "image/png")], "a".repeat(2048)) }),
        )
        .route(
            "/svg",
            get(|| async { ([(header::CONTENT_TYPE, "image/svg+xml")], "a".repeat(2048)) }),
        );
    let router = app_router(
        policy(auth(false, "unused"), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![added],
    );
    let uri = "/api/settings/schema";
    let plain = call(
        &router,
        Method::GET,
        uri,
        &[("Accept-Encoding", "identity")],
        None,
    )
    .await;
    assert!(vary(&plain, "Accept-Encoding"));
    let size = plain.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let plain = plain.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(plain.len(), size);
    let packed = call(
        &router,
        Method::GET,
        uri,
        &[("Accept-Encoding", "gzip;q=0")],
        None,
    )
    .await;
    assert_eq!(packed.headers()[header::CONTENT_ENCODING], "gzip");
    assert!(vary(&packed, "Accept-Encoding"));
    let length = packed.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse::<usize>()
        .unwrap();
    let bytes = packed.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.len(), length);
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(bytes.as_ref())
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(decoded, plain);
    for path in ["/api/health", "/range", "/png", "/encoded"] {
        let response = call(
            &router,
            Method::GET,
            path,
            &[("Accept-Encoding", "gzip")],
            None,
        )
        .await;
        assert!(!vary(&response, "Accept-Encoding"));
        assert_ne!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok()),
            Some("gzip")
        );
    }
    let svg = call(
        &router,
        Method::GET,
        "/svg",
        &[("Accept-Encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(svg.headers()[header::CONTENT_ENCODING], "gzip");
}

#[tokio::test]
async fn gzip_streams_multiple_chunks() {
    let route = Router::new().route(
        "/stream",
        get(|| async {
            Body::from_stream(futures_util::stream::iter([
                Ok::<_, std::io::Error>("a".repeat(65536)),
                Ok("last".to_owned()),
            ]))
            .into_response()
        }),
    );
    let router = app_router(
        policy(auth(false, "unused"), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![route],
    );
    let packed = call(
        &router,
        Method::GET,
        "/stream",
        &[("Accept-Encoding", "gzip")],
        None,
    )
    .await;
    assert_eq!(packed.headers()[header::CONTENT_ENCODING], "gzip");
    assert!(!packed.headers().contains_key(header::CONTENT_LENGTH));
    let bytes = packed.into_body().collect().await.unwrap().to_bytes();
    let mut decoded = String::new();
    flate2::read::GzDecoder::new(bytes.as_ref())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, format!("{}last", "a".repeat(65536)));
}

#[cfg(unix)]
#[test]
fn instance_lock_second_failure_releases_first_and_symlink_never_truncates() {
    use crate::boundary::config::Paths;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("core-a");
    let b = temp.path().join("core-b");
    let shared = temp.path().join("shared");
    let paths = |core| Paths {
        core,
        sessions: shared.clone(),
    };
    let first = InstanceLock::acquire(&paths(a.clone()), DEFAULT_HOST, 1234).unwrap();
    let second = InstanceLock::acquire(&paths(b.clone()), DEFAULT_HOST, 1235);
    assert!(
        matches!(second, Err(LockError::Occupied(detail)) if detail.contains("WING_SESSIONS_PATH") && detail.contains("127.0.0.1:1234"))
    );
    let own = Paths {
        core: b.clone(),
        sessions: b.join("sessions"),
    };
    let other = InstanceLock::acquire(&own, DEFAULT_HOST, 1236).unwrap();
    assert!(own.sessions.join(".gateway.lock").is_file());
    assert_eq!(
        fs::metadata(b.join("gateway.lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(other);
    drop(first);
    assert!(InstanceLock::acquire(&paths(b), DEFAULT_HOST, 1235).is_ok());
    let core = temp.path().join("malformed");
    fs::create_dir(&core).unwrap();
    let target = temp.path().join("untouched");
    fs::write(&target, b"real data").unwrap();
    symlink(&target, core.join("gateway.lock")).unwrap();
    let error = InstanceLock::acquire(
        &Paths {
            core: core.clone(),
            sessions: core.join("sessions"),
        },
        DEFAULT_HOST,
        0,
    );
    assert!(matches!(error, Err(LockError::Io { .. })));
    assert_eq!(fs::read(target).unwrap(), b"real data");
}

#[cfg(unix)]
#[tokio::test]
async fn bound_http_shutdown_keeps_lock_until_service_cleanup() {
    use crate::boundary::{self, Shutdown, config::Paths};
    use tokio::sync::oneshot;

    struct Cleanup {
        paths: Paths,
        entered: std::sync::Mutex<Option<oneshot::Sender<()>>>,
        finish: tokio::sync::Mutex<oneshot::Receiver<()>>,
    }
    #[async_trait::async_trait]
    impl Shutdown for Cleanup {
        async fn shutdown(&self) -> boundary::Result<()> {
            assert!(matches!(
                InstanceLock::acquire(&self.paths, DEFAULT_HOST, 0),
                Err(LockError::Occupied(_))
            ));
            self.entered
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            (&mut *self.finish.lock().await).await.unwrap();
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: tmp.path().join("core"),
        sessions: tmp.path().join("external"),
    };
    let (entered, cleanup_started) = oneshot::channel();
    let (cleanup_finish, finish) = oneshot::channel();
    let (bound, address) = oneshot::channel();
    let mode = auth(true, "admin-key");
    let boot = PlatformBoot {
        paths: paths.clone(),
        origins: Vec::new(),
        endpoint: Some(Endpoint {
            host: DEFAULT_HOST.into(),
            port: 1,
        }),
        access: Arc::new(move || Ok(mode.clone())),
    };
    let cleanup = Arc::new(Cleanup {
        paths: paths.clone(),
        entered: std::sync::Mutex::new(Some(entered)),
        finish: tokio::sync::Mutex::new(finish),
    });
    let process = tokio::spawn(run_gateway(
        BindAddress {
            host: None,
            port: Some(0),
        },
        boot,
        |context| async move {
            bound.send(context.listen_addr).unwrap();
            Ok(PlatformRoutes {
                routers: Vec::new(),
                access: None,
                shutdown: vec![cleanup],
            })
        },
    ));
    let address = address.await.unwrap();
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let url = format!("http://{address}");
    let health = client
        .get(format!("{url}/api/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(
        health.json::<Value>().await.unwrap()["service"],
        "wing-gateway"
    );
    let stopped = client
        .post(format!("{url}/api/shutdown"))
        .bearer_auth("admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(stopped.status(), 200);
    assert_eq!(
        stopped.json::<Value>().await.unwrap()["status"],
        "shutting_down"
    );
    tokio::time::timeout(std::time::Duration::from_secs(3), cleanup_started)
        .await
        .unwrap()
        .unwrap();
    assert!(tokio::net::TcpListener::bind(address).await.is_ok());
    cleanup_finish.send(()).unwrap();
    process.await.unwrap().unwrap();
    assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
}

#[tokio::test]
async fn fleet_upgrade_keeps_base_status_and_error_shape() {
    let basic_headers = [("Upgrade", "websocket"), ("Connection", "Upgrade")];
    let router = app_router(
        policy(setup(), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![test_routes()],
    );
    for path in ["/m/remote/ws", "/m/remote/ws/term"] {
        let response = call(&router, Method::GET, path, &basic_headers, None).await;
        assert_eq!(response.status(), 503);
        assert_eq!(as_json(response).await, json!({"error":"setup_mode"}));
    }
    let router = app_router(
        policy(auth(true, "admin-key"), DEFAULT_HOST, &[]),
        CancellationToken::new(),
        vec![test_routes()],
    );
    let unknown = call(
        &router,
        Method::GET,
        "/m/remote/ws/future?api_key=admin-key",
        &basic_headers,
        None,
    )
    .await;
    assert_eq!(unknown.status(), 403);
    assert_eq!(as_json(unknown).await, json!({"error":"forbidden"}));
    for (query, status, code) in [
        ("?api_key=wrong", 401, "unauthorized"),
        ("?api_key=tools-only", 403, "forbidden"),
    ] {
        let response = call(
            &router,
            Method::GET,
            &format!("/m/remote/ws{query}"),
            &basic_headers,
            None,
        )
        .await;
        assert_eq!(response.status(), status);
        assert_eq!(as_json(response).await, json!({"error":code}));
    }
}

#[tokio::test]
async fn final_setup_mode_discards_configured_origins_and_wildcard_keeps_vary() {
    let setup_policy = RequestPolicy::pending(DEFAULT_HOST.into());
    let state = Arc::new(RwLock::new(setup()));
    let source = state.clone();
    let callback = setup_policy.ws_authorizer();
    let formerly_configured = [
        ("Origin", "https://startup.example"),
        ("Host", "unrelated.example"),
    ];
    setup_policy.activate(
        vec!["https://startup.example".into()],
        Arc::new(move || Ok(source.read().unwrap().clone())),
    );
    let router = app_router(setup_policy, CancellationToken::new(), vec![]);
    let rejected = call(
        &router,
        Method::OPTIONS,
        "/api/health",
        &[
            ("Origin", "https://startup.example"),
            ("Access-Control-Request-Method", "GET"),
        ],
        None,
    )
    .await;
    assert_eq!(rejected.status(), 400);
    *state.write().unwrap() = auth(false, "irrelevant");
    let headers = formerly_configured
        .into_iter()
        .map(|(name, value)| {
            (
                axum::http::HeaderName::try_from(name).unwrap(),
                value.parse().unwrap(),
            )
        })
        .collect();
    assert!(callback(&headers, &"/ws".parse().unwrap()).is_err());

    let router = app_router(
        policy(auth(false, "unused"), DEFAULT_HOST, &["*"]),
        CancellationToken::new(),
        vec![test_routes()],
    );
    for origin in [None, Some("https://any.example")] {
        let mut headers = vec![("Accept-Encoding", "gzip")];
        if let Some(origin) = origin {
            headers.push(("Origin", origin));
        }
        let response = call(&router, Method::GET, "/api/settings/schema", &headers, None).await;
        assert!(vary(&response, "Origin"));
        assert!(vary(&response, "Accept-Encoding"));
        assert_eq!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_some(),
            origin.is_some()
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn draining_the_failed_attempt_precedes_repair_and_retains_process_resources() {
    use crate::boundary::{self, ErrorKind, GatewayError, Shutdown, config::Paths};
    use tokio::{
        sync::{mpsc, oneshot},
        time::{Duration, timeout},
    };

    struct Handle {
        name: &'static str,
        entered: mpsc::UnboundedSender<&'static str>,
        stop: CancellationToken,
        paths: Paths,
        gate: Option<Arc<tokio::sync::Notify>>,
    }

    #[async_trait::async_trait]
    impl Shutdown for Handle {
        async fn shutdown(&self) -> boundary::Result<()> {
            assert!(self.stop.is_cancelled());
            assert!(matches!(
                InstanceLock::acquire(&self.paths, DEFAULT_HOST, 0),
                Err(LockError::Occupied(_))
            ));
            self.entered.send(self.name).unwrap();
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            Ok(())
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths {
        core: tmp.path().join("core"),
        sessions: tmp.path().join("sessions"),
    };
    let operational = auth(false, "unused");
    let boot = PlatformBoot {
        paths: paths.clone(),
        endpoint: None,
        origins: vec!["https://startup.example".into()],
        access: Arc::new(move || Ok(operational.clone())),
    };
    let (bound, server) = oneshot::channel();
    let (enter, mut closing) = mpsc::unbounded_channel();
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let running = tokio::spawn(run_gateway(
        BindAddress {
            host: None,
            port: Some(0),
        },
        boot,
        move |context| async move {
            let handle = |name, stop, gate| {
                Arc::new(Handle {
                    name,
                    entered: enter.clone(),
                    stop,
                    paths: context.paths.clone(),
                    gate,
                })
            };
            context.register_process_shutdown(handle("process", context.stop.clone(), None))?;
            context.register_shutdown(handle("first", context.assembly_stop(), None))?;
            context.register_shutdown(handle("second", context.assembly_stop(), Some(gate)))?;
            bound
                .send((context.listen_addr, context.stop.clone()))
                .unwrap();
            Ok(PlatformRoutes::repair(
                "runtime",
                &GatewayError::new(ErrorKind::Unavailable, "private failure"),
            ))
        },
    ));
    let (address, stop) = server.await.unwrap();
    let wait = Duration::from_secs(5);
    assert_eq!(timeout(wait, closing.recv()).await.unwrap(), Some("second"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(wait)
        .build()
        .unwrap();
    let health = client.get(format!("http://{address}/api/health")).send();
    tokio::pin!(health);
    assert!(
        timeout(Duration::from_millis(20), &mut health)
            .await
            .is_err()
    );
    assert!(!stop.is_cancelled());
    assert!(closing.try_recv().is_err());
    release.notify_one();
    assert_eq!(timeout(wait, closing.recv()).await.unwrap(), Some("first"));
    assert_eq!(health.await.unwrap().status(), 200);
    let response = client
        .request(Method::OPTIONS, format!("http://{address}/api/health"))
        .header(header::ORIGIN, "https://startup.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    let denied = client
        .get(format!("http://{address}/api/session/list"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 503);
    let problem = denied.json::<Value>().await.unwrap();
    let detail = problem["detail"].as_str().unwrap();
    assert!(detail.contains("<document>: 配置合法但运行时装配失败：runtime:"));
    assert!(!detail.contains("private failure"));
    assert!(closing.try_recv().is_err());
    stop.cancel();
    timeout(wait, running).await.unwrap().unwrap().unwrap();
    assert_eq!(closing.recv().await, Some("process"));
    assert!(InstanceLock::acquire(&paths, DEFAULT_HOST, 0).is_ok());
}

#[tokio::test]
async fn public_tcp_composition_checks_actual_listener_before_granting_repair() {
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };

    let stop = CancellationToken::new();
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mode = RequestPolicy::new("localhost".into(), vec![], Arc::new(|| Ok(setup())));
    let router = app_router(mode, stop.clone(), vec![]);
    let running = tokio::spawn(serve(listener, router, stop.clone()));
    let wait = Duration::from_secs(5);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(wait)
        .build()
        .unwrap();
    let response = client
        .get(format!("http://127.0.0.1:{port}/api/health"))
        .header(header::ORIGIN, "http://localhost:123")
        .header("X-Forwarded-For", "127.0.0.1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(
        !response
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
    );
    assert!(
        response.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("non-loopback address")
    );
    stop.cancel();
    timeout(wait, running).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn upgrade_uses_one_authorization_read_and_joins_external_driver() {
    use axum::{Extension, extract::Request};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::{
        net::TcpListener,
        sync::oneshot,
        time::{Duration, timeout},
    };
    use tokio_tungstenite::{
        connect_async,
        tungstenite::{client::IntoClientRequest, handshake::server::create_response_with_body},
    };

    let calls = Arc::new(AtomicUsize::new(0));
    let source = calls.clone();
    let first = auth(true, "first");
    let second = auth(true, "second");
    let policy = RequestPolicy::new(
        DEFAULT_HOST.into(),
        vec![],
        Arc::new(move || {
            if source.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(first.clone())
            } else {
                Ok(second.clone())
            }
        }),
    );
    calls.store(0, Ordering::SeqCst);
    let (router, registry) = ws::with_request_policy(ws::Dependencies {
        authenticate: Arc::new(|_, _| panic!("vetted handshake was re-authorized")),
        sessions: None,
        tool_hosts: None,
    });
    let (exited, done) = oneshot::channel();
    let exited = Arc::new(std::sync::Mutex::new(Some(exited)));
    let terminal = Router::new().route(
        "/ws/term",
        get(
            move |Extension(owner): Extension<UpgradeOwner>, mut request: Request| {
                let exited = exited.clone();
                async move {
                    let response = create_response_with_body(&request, Body::empty).unwrap();
                    owner
                        .register(&mut request, move |io, stop| async move {
                            stop.cancelled().await;
                            drop(io);
                            exited.lock().unwrap().take().unwrap().send(()).unwrap();
                        })
                        .unwrap();
                    assert_eq!(
                        owner.register(&mut request, |_, _| async {}),
                        Err(StatusCode::CONFLICT)
                    );
                    response
                }
            },
        ),
    );
    let stop = CancellationToken::new();
    let router = app_router(policy, stop.clone(), vec![router, terminal]);
    let listener = TcpListener::bind((DEFAULT_HOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let connect = |path: &str, key: &'static str| {
        let mut request = format!("ws://{address}{path}")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-api-key", key.parse().unwrap());
        connect_async(request)
    };
    let wait = Duration::from_secs(5);
    let (regular, _) = timeout(wait, connect("/ws", "first"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (term, _) = timeout(wait, connect("/ws/term", "second"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    stop.cancel();
    timeout(wait, server).await.unwrap().unwrap().unwrap();
    done.await.unwrap();
    drop((regular, term));
    crate::boundary::Shutdown::shutdown(registry.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn wire_gzip_stream_is_preserved_when_upstream_has_already_compressed() {
    use std::io::Write;
    use tokio::{
        net::TcpListener,
        time::{Duration, timeout},
    };

    let raw = "gzip transport fixture\n".repeat(4096);
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(raw.as_bytes()).unwrap();
    let encoded = Bytes::from(gzip.finish().unwrap());
    let upstream = encoded.clone();
    let first = raw[..32768].to_owned();
    let rest = raw[32768..].to_owned();
    let routes = Router::new()
        .route(
            "/stream",
            get(move || {
                let chunks = [Ok::<_, std::io::Error>(first.clone()), Ok(rest.clone())];
                async move { Body::from_stream(futures_util::stream::iter(chunks)) }
            }),
        )
        .route(
            "/precompressed",
            get(move || {
                let compressed = upstream.clone();
                async move { ([(header::CONTENT_ENCODING, "gzip")], compressed) }
            }),
        );
    let stop = CancellationToken::new();
    let router = app_router(
        policy(auth(false, "unused"), DEFAULT_HOST, &[]),
        stop.clone(),
        vec![routes],
    );
    let listener = TcpListener::bind((DEFAULT_HOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, router, stop.clone()));
    let wait = Duration::from_secs(5);
    let client = reqwest::Client::builder()
        .no_proxy()
        .gzip(false)
        .timeout(wait)
        .build()
        .unwrap();
    let url = format!("http://{address}");
    for (route, accept, coding) in [
        ("stream", "identity", None),
        ("stream", "gzip", Some("gzip")),
        ("precompressed", "gzip", Some("gzip")),
    ] {
        let response = client
            .get(format!("{url}/{route}"))
            .header(header::ACCEPT_ENCODING, accept)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_ENCODING)
                .map(|value| value.to_str().unwrap()),
            coding
        );
        let bytes = response.bytes().await.unwrap();
        if route == "precompressed" {
            assert_eq!(bytes, encoded);
        }
        if coding.is_some() {
            let mut decoded = String::new();
            flate2::read::GzDecoder::new(bytes.as_ref())
                .read_to_string(&mut decoded)
                .unwrap();
            assert_eq!(decoded, raw);
        } else {
            assert_eq!(bytes, raw.as_bytes());
        }
    }
    stop.cancel();
    timeout(wait, server).await.unwrap().unwrap().unwrap();
}
