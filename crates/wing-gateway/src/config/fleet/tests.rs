use std::{fs, net::SocketAddr, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration};

use axum::{
    body::{Body, Bytes},
    extract::{
        Query, WebSocketUpgrade,
        ws::{CloseFrame, Message},
    },
    http::{HeaderMap, HeaderValue, Method, header},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    client_async, connect_async,
    tungstenite::{self, protocol::frame::coding::CloseCode},
};
use tokio_util::sync::CancellationToken;

use crate::{
    boundary::{Document, Shutdown},
    platform::{self, AccessMode, AuthPolicy, RequestPolicy},
};

use super::*;

const FIXTURE: &str = include_str!("tests/ssh_fixture.py");
const WAIT: Duration = Duration::from_secs(8);
const HUB_KEY: &str = "hub-key";
const REMOTE_KEY: &str = "remote-key";
const DATA: &[u8] = b"first\0\xff second";

struct Sandbox {
    root: TempDir,
    config: PathBuf,
    ssh: PathBuf,
}

impl Sandbox {
    fn new(stanzas: &str) -> Self {
        let root = tempdir().unwrap();
        let config = root.path().join("ssh_config");
        fs::write(&config, stanzas).unwrap();
        let ssh = root.path().join("ssh");
        fs::write(&ssh, FIXTURE).unwrap();
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, config, ssh }
    }

    fn fleet(&self, stop: &CancellationToken) -> Arc<Fleet> {
        Fleet::with_ssh(Some(self.config.clone()), stop.clone(), self.ssh.clone())
    }

    fn attempts(&self) -> Vec<(String, i32, PathBuf)> {
        let text =
            fs::read_to_string(self.root.path().join("ssh_config.attempts")).unwrap_or_default();
        text.lines()
            .map(|line| {
                let mut parts = line.splitn(3, ' ');
                (
                    parts.next().unwrap().into(),
                    parts.next().unwrap().parse().unwrap(),
                    parts.next().unwrap().into(),
                )
            })
            .collect()
    }

    fn reaped(&self) {
        for (alias, pid, socket) in self.attempts() {
            assert!(
                !socket.parent().unwrap().exists(),
                "control directory leaked for {alias}"
            );
            assert_eq!(
                nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None),
                Err(nix::errno::Errno::ESRCH)
            );
        }
    }
}

fn document(value: Value) -> Document {
    value.as_object().unwrap().clone()
}

fn config(port: u16) -> Document {
    document(json!({"fleet": {
        "remote_port": port, "connect_timeout_seconds": 2, "probe_interval_seconds": 30,
        "hosts": {"working": {"api_key": REMOTE_KEY}}
    }}))
}

struct Server {
    addr: SocketAddr,
    stop: CancellationToken,
    job: JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn new(router: Router, stop: CancellationToken) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let job = tokio::spawn(platform::serve(listener, router, stop.clone()));
        Self { addr, stop, job }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    async fn stop(self) {
        self.stop.cancel();
        timeout(WAIT, self.job).await.unwrap().unwrap().unwrap();
    }
}

fn policy(key: &str) -> RequestPolicy {
    let auth = AuthPolicy::from_effective(&document(json!({"gateway": {"auth": {
        "enabled": true, "keys": [{"key": key}, {"key": "tool", "role": "tool_runtime"}]
    }}})))
    .unwrap();
    let auth = Arc::new(auth);
    RequestPolicy::new(
        "127.0.0.1".into(),
        Vec::new(),
        Arc::new(move || Ok(AccessMode::Operational(auth.clone()))),
    )
}

fn local_health() -> FleetHealth {
    FleetHealth {
        version: "local-assembly".into(),
        commit: None,
        uptime: 0.0,
    }
}

async fn hub(fleet: Arc<Fleet>, stop: CancellationToken) -> Server {
    Server::new(
        platform::app_router(
            policy(HUB_KEY),
            stop.clone(),
            vec![routes(fleet, local_health)],
        ),
        stop,
    )
    .await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(WAIT)
        .build()
        .unwrap()
}

async fn raw(server: &Server, head: &str) -> Vec<u8> {
    let mut socket = TcpStream::connect(server.addr).await.unwrap();
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    timeout(WAIT, socket.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    bytes
}

async fn eventually<T>(mut sample: impl FnMut() -> Option<T>) -> T {
    timeout(WAIT, async {
        loop {
            if let Some(value) = sample() {
                return value;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[test]
fn ssh_discovery_uses_static_order_large_files_and_host_overrides() {
    let fixture = Sandbox::new(concat!(
        "User root-first# comment\nInclude parts/*\nMatch final\n Include condition\n",
        "Host other no-name local . ..\n User fallback\nHost DEV dev\n User late\n",
        "Match originalhost other\n HostName other.example\nMatch User root-first !host negated\n Tag lead\n",
        "Match tagged lead\n User assigned\nMatch canonical\n HostName never\n",
        "Include \"${__WING_FLEET_UNSET_INCLUDE__}\"\nHost \"bad\nHost override\n"
    ));
    let parts = fixture.root.path().join("parts");
    let condition = fixture.root.path().join("condition");
    let stanzas = fs::read_to_string(&fixture.config)
        .unwrap()
        .replace("parts/*", &format!("{}/*", parts.display()))
        .replace(
            "Include condition",
            &format!("Include {}", condition.display()),
        );
    fs::write(&fixture.config, stanzas).unwrap();
    fs::create_dir(&parts).unwrap();
    fs::create_dir(parts.join("broken")).unwrap();
    fs::write(
        parts.join(".hidden"),
        "Host override\n HostName hidden-file.test\n",
    )
    .unwrap();
    fs::write(
        parts.join("last"),
        "Include ~wing-fleet-fixture-missing-account/file\n",
    )
    .unwrap();
    fs::write(
        parts.join("first"),
        format!(
            "Include {}\nHost dev !blocked\n HostName=%h.example\n",
            fixture.config.display()
        ),
    )
    .unwrap();
    fs::write(condition, "Host hidden\n HostName hidden.example\n").unwrap();
    let settings = discovery::Settings::parse(&document(json!({"fleet": {
        "include": ["[Dd][Ee][Vv]", "other", "override", "hidden", "no-name", "local", ".", ".."],
        "exclude": ["DEV"], "hosts": {"override": {"hostname": "fixed.test", "port": 4321, "user": "two", "api_key": "token"}}
    }}))).unwrap();
    let hosts = discovery::hosts(Some(&fixture.config), &settings).unwrap();
    assert_eq!(
        hosts
            .iter()
            .map(|host| (
                host.alias.as_str(),
                host.hostname.as_str(),
                host.user.as_deref(),
                host.port
            ))
            .collect::<Vec<_>>(),
        [
            ("dev", "dev.example", Some("root-first"), 32523),
            ("other", "other.example", Some("root-first"), 32523),
            ("override", "fixed.test", Some("two"), 4321),
        ]
    );
    assert!(hosts[2].authorization.as_ref().unwrap().is_sensitive());
    assert!(
        discovery::hosts(Some(&parts.join("missing")), &settings)
            .unwrap()
            .is_empty()
    );
    assert!(discovery::hosts(Some(&parts.join("broken")), &settings).is_err());
    let first = parts.join("first");
    let entries = fs::read_to_string(&first).unwrap();
    fs::write(
        &first,
        format!("#{}\n{entries}", "x".repeat(1024 * 1024 + 1)),
    )
    .unwrap();
    let large = discovery::hosts(Some(&fixture.config), &settings).unwrap();
    assert_eq!(
        large.iter().map(|host| &host.alias).collect::<Vec<_>>(),
        hosts.iter().map(|host| &host.alias).collect::<Vec<_>>()
    );
    for fleet in [
        json!([]),
        json!({"probe_interval_seconds":0}),
        json!({"connect_timeout_seconds":-1}),
        json!({"remote_port":0}),
        json!({"hosts":{"x":{"port":0}}}),
        json!({"hosts":{"x":{"hostname":""}}}),
        json!({"hosts":{"x":{"api_key":"é"}}}),
    ] {
        assert!(discovery::Settings::parse(&document(json!({"fleet":fleet}))).is_err());
    }
}

#[tokio::test]
async fn ssh_forward_retries_reports_errors_and_reaps_started_processes() {
    for (alias, expected) in [
        ("retry", None),
        ("fails", Some("host key verification failed")),
        ("collisions", Some("could not bind")),
        ("disappears", Some("control connection lost")),
        ("slow-forward", Some("Timed out")),
    ] {
        let fixture = Sandbox::new(&format!("Host {alias}\nHostName {alias}.test\n"));
        let mut document = config(5);
        document["fleet"]["connect_timeout_seconds"] =
            json!(if alias == "slow-forward" { 0.5 } else { 2.0 });
        document["fleet"]["hosts"][alias] = json!({"hostname":"127.0.0.1", "user":"fixture"});
        let settings = discovery::Settings::parse(&document).unwrap();
        let specs = discovery::hosts(Some(&fixture.config), &settings).unwrap();
        match ssh::open(&fixture.ssh, &specs[0], &CancellationToken::new()).await {
            Ok(tunnel) => {
                assert_eq!(expected, None);
                assert!(TcpStream::connect(ssh::address(tunnel.port)).await.is_ok());
                tunnel.close().await;
            }
            Err(error) => assert!(
                error.to_string().contains(expected.unwrap()),
                "{alias}: {error}"
            ),
        }
        assert_eq!(fixture.attempts().len(), 1);
        fixture.reaped();
    }
    let fixture = Sandbox::new("Host stall\nHostName stall.test\n");
    let settings = discovery::Settings::parse(&config(5)).unwrap();
    let specs = discovery::hosts(Some(&fixture.config), &settings).unwrap();
    let stop = CancellationToken::new();
    let (result, ()) = tokio::join!(ssh::open(&fixture.ssh, &specs[0], &stop), async {
        eventually(|| (!fixture.attempts().is_empty()).then_some(())).await;
        stop.cancel();
    });
    assert_eq!(
        result.err().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
    fixture.reaped();
}

#[tokio::test]
async fn reconciles_refreshes_rolls_back_and_cancels_each_host() {
    let remote_stop = CancellationToken::new();
    let remote = Server::new(platform::health_router(), remote_stop).await;
    let fixture = Sandbox::new(
        "Host working\nHostName worker.test\nMatch originalhost working\nUser builder\nHost fails\nHostName fails.test\n",
    );
    let stop = CancellationToken::new();
    let fleet = fixture.fleet(&stop);
    let mut effective = config(remote.addr.port());
    effective["fleet"]["probe_interval_seconds"] = json!(0.08);
    fleet.reconcile(Some(&effective)).await.unwrap();
    fleet.refresh().await.unwrap();
    let hosts = fleet.hosts();
    assert_eq!(hosts[0].status, HostStatus::Offline);
    assert_eq!(hosts[1].status, HostStatus::Online);
    assert_eq!(hosts[1].user.as_deref(), Some("builder"));
    assert!(
        hosts[0]
            .error
            .as_ref()
            .unwrap()
            .contains("host key verification failed")
    );
    let working = fleet.host("working").unwrap();
    let original = Arc::downgrade(&working.target().unwrap());
    let count = || {
        fixture
            .attempts()
            .iter()
            .filter(|(alias, _, _)| alias == "fails")
            .count()
    };
    eventually(|| (count() >= 7).then_some(())).await;
    let settled = count();
    sleep(Duration::from_millis(250)).await;
    assert_eq!(count(), settled);
    fleet.refresh().await.unwrap();
    assert_eq!(count(), settled + 1);
    effective["fleet"]["probe_interval_seconds"] = json!(60.0);
    fleet.reconcile(Some(&effective)).await.unwrap();
    assert!(Arc::ptr_eq(
        &original.upgrade().unwrap(),
        &working.target().unwrap()
    ));
    effective["fleet"]["include"] = json!(["working"]);
    fs::remove_file(&fixture.config).unwrap();
    fs::create_dir(&fixture.config).unwrap();
    assert!(fleet.reconcile(Some(&effective)).await.is_err());
    assert!(fleet.refresh().await.is_err());
    assert!(Arc::ptr_eq(
        &original.upgrade().unwrap(),
        &working.target().unwrap()
    ));
    fs::remove_dir(&fixture.config).unwrap();
    fs::write(
        &fixture.config,
        "Host working\nHostName changed.test\nPort 2222\nHost fails\nHostName fails.test\n",
    )
    .unwrap();
    fleet.refresh().await.unwrap();
    assert!(fleet.host("fails").is_none());
    let current = fleet.host("working").unwrap();
    assert_eq!(current.spec.hostname, "changed.test");
    assert!(working.target().is_none());
    assert!(current.target().is_some());
    assert!(original.upgrade().is_none());
    effective["fleet"]["enabled"] = json!(false);
    fleet.reconcile(Some(&effective)).await.unwrap();
    fleet.refresh().await.unwrap();
    assert!(fleet.hosts().is_empty());
    fixture.reaped();
    fleet.shutdown().await.unwrap();
    assert!(fleet.reconcile(Some(&effective)).await.is_err());
    assert!(fleet.refresh().await.is_err());
    remote.stop().await;
}

#[tokio::test]
async fn late_loss_from_retired_http_target_does_not_close_current_target() {
    let remote = Server::new(platform::health_router(), CancellationToken::new()).await;
    let fixture = Sandbox::new("Host working\nHostName synthetic.test\n");
    let fleet = fixture.fleet(&CancellationToken::new());
    fleet
        .reconcile(Some(&config(remote.addr.port())))
        .await
        .unwrap();
    fleet.refresh().await.unwrap();
    let host = fleet.host("working").unwrap();
    let retired = host.target().unwrap();

    host.lost(&retired);
    assert!(retired.stop.is_cancelled());
    fleet.refresh().await.unwrap();
    assert!(Arc::ptr_eq(&host, &fleet.host("working").unwrap()));
    let current = host.target().unwrap();
    assert!(!Arc::ptr_eq(&current, &retired));

    host.lost(&retired);
    assert!(Arc::ptr_eq(&current, &host.target().unwrap()));
    assert!(!current.stop.is_cancelled());
    fleet.shutdown().await.unwrap();
    assert!(current.stop.is_cancelled());
    fixture.reaped();
    remote.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_http_enters_over_512_across_independent_tunnels() {
    const HOSTS: usize = 6;
    const PER_HOST: usize = 86;
    let (entered, mut entries) = tokio::sync::mpsc::unbounded_channel();
    let release = CancellationToken::new();
    let upstream = Router::new().merge(platform::health_router()).route(
        "/hold/{id}",
        get({
            let release = release.clone();
            move |axum::extract::Path(id): axum::extract::Path<usize>| {
                let (entered, release) = (entered.clone(), release.clone());
                async move {
                    entered.send(id).unwrap();
                    release.cancelled().await;
                    id.to_string()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_port = listener.local_addr().unwrap().port();
    let remote = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let stanzas = (0..HOSTS)
        .map(|i| format!("Host worker{i}\n HostName synthetic.test\n"))
        .collect::<String>();
    let fixture = Sandbox::new(&stanzas);
    let stop = CancellationToken::new();
    let fleet = fixture.fleet(&stop);
    fleet.reconcile(Some(&config(remote_port))).await.unwrap();
    fleet.refresh().await.unwrap();
    assert!(
        fleet
            .hosts()
            .iter()
            .all(|host| host.status == HostStatus::Online)
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = routes(fleet.clone(), local_health);
    // Exercise the Fleet route independently of the platform's transport admission budget.
    let hub_stop = stop.clone();
    let hub = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(hub_stop.cancelled_owned())
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(25))
        .build()
        .unwrap();
    let mut clients = tokio::task::JoinSet::new();
    for id in 0..HOSTS * PER_HOST {
        let client = client.clone();
        clients.spawn(async move {
            let response = client
                .get(format!("http://{addr}/m/worker{}/hold/{id}", id % HOSTS))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(response.text().await.unwrap(), id.to_string());
        });
    }
    let result = timeout(Duration::from_secs(15), async {
        let mut observed = std::collections::BTreeSet::new();
        for _ in 0..HOSTS * PER_HOST {
            assert!(observed.insert(entries.recv().await.unwrap()));
        }
        observed
    })
    .await;
    release.cancel();
    while let Some(result) = clients.join_next().await {
        result.unwrap();
    }
    stop.cancel();
    fleet.shutdown().await.unwrap();
    hub.await.unwrap();
    remote.abort();
    assert!(remote.await.unwrap_err().is_cancelled());
    fixture.reaped();
    assert_eq!(
        result.unwrap().into_iter().collect::<Vec<_>>(),
        (0..HOSTS * PER_HOST).collect::<Vec<_>>()
    );
}

async fn inspect(request: Request) -> Response {
    let (parts, body) = request.into_parts();
    assert!(!parts.headers.contains_key("x-hop"));
    assert!(!parts.headers.contains_key("x-forwarded-proto"));
    assert!(!parts.headers.contains_key("x-api-key"));
    let body = axum::body::to_bytes(body, 1000).await.unwrap();
    let mut response =
        format!("{} {} {:?}", parts.method, parts.uri, body.to_vec()).into_response();
    *response.status_mut() = StatusCode::MULTI_STATUS;
    let headers = response.headers_mut();
    headers.append(header::SET_COOKIE, HeaderValue::from_static("a=1"));
    headers.append(header::SET_COOKIE, HeaderValue::from_static("b=2"));
    headers.append(header::CONNECTION, HeaderValue::from_static("x-strip"));
    headers.insert("x-strip", HeaderValue::from_static("hide"));
    response
}

#[tokio::test]
async fn proxies_real_http_streams_gzip_and_downstream_disconnect() {
    let stop = CancellationToken::new();
    let arrived = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let (wait_tx, wait_rx) = oneshot::channel();
    let (drop_tx, drop_rx) = oneshot::channel();
    let controls = Arc::new(std::sync::Mutex::new(Some((wait_tx, drop_tx))));
    let config_root = tempdir().unwrap();
    let core = config_root.path().join("core");
    fs::create_dir(&core).unwrap();
    fs::write(
        core.join("config.yaml"),
        include_str!("../fixtures/minimal.yaml"),
    )
    .unwrap();
    let remote_config = super::super::boot_with(
        crate::boundary::config::Paths {
            core,
            sessions: config_root.path().join("sessions"),
        },
        config_root.path().into(),
        config_root.path().into(),
    );
    let config_routes = super::super::routes(
        remote_config.service,
        Arc::new(super::super::tests::Registry),
    );
    let fixture_remote = Router::new()
        .route("/inspect/{*rest}", any(inspect))
        .route(
            "/wait",
            get(move || async move {
                struct OnDrop(Option<oneshot::Sender<()>>);
                impl Drop for OnDrop {
                    fn drop(&mut self) {
                        let _ = self.0.take().unwrap().send(());
                    }
                }
                let (entered, dropped) = controls.lock().unwrap().take().unwrap();
                let _dropped = OnDrop(Some(dropped));
                entered.send(()).unwrap();
                std::future::pending::<()>().await;
            }),
        )
        .route(
            "/stream",
            post({
                let arrived = arrived.clone();
                let release = release.clone();
                move |body: Body| async move {
                    let mut chunks = body.into_data_stream();
                    assert_eq!(&chunks.next().await.unwrap().unwrap()[..], b"first");
                    arrived.notify_one();
                    assert_eq!(&chunks.next().await.unwrap().unwrap()[..], b"second");
                    assert!(chunks.next().await.is_none());
                    Body::from_stream(async_stream::stream! {
                        yield Ok::<_, std::io::Error>(Bytes::from_static(b"response"));
                        release.notified().await;
                        yield Ok(Bytes::from_static(DATA));
                    })
                }
            }),
        )
        .route(
            "/asset",
            get(|headers: HeaderMap| async move {
                if headers.contains_key(header::RANGE) {
                    (
                        StatusCode::PARTIAL_CONTENT,
                        [(header::CONTENT_RANGE, "bytes 1-3/4096")],
                        "aaa",
                    )
                        .into_response()
                } else {
                    "a".repeat(4096).into_response()
                }
            }),
        )
        .route(
            "/location",
            get(
                |Query(query): Query<std::collections::HashMap<String, String>>| async move {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(header::LOCATION, query["to"].clone())],
                    )
                },
            ),
        );
    let remote_stop = CancellationToken::new();
    let remote = Server::new(
        platform::app_router(
            policy(REMOTE_KEY),
            remote_stop.clone(),
            vec![fixture_remote, config_routes],
        ),
        remote_stop,
    )
    .await;
    let fixture = Sandbox::new("Host working\nHostName loopback.test\n");
    let fleet = fixture.fleet(&stop);
    fleet
        .reconcile(Some(&config(remote.addr.port())))
        .await
        .unwrap();
    fleet.refresh().await.unwrap();
    let hub = hub(fleet.clone(), stop).await;
    let client = client();
    let listed = client
        .post(hub.url("/api/fleet/refresh"))
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let listed: Value = serde_json::from_str(&listed.text().await.unwrap()).unwrap();
    assert_eq!(
        listed["hosts"][0],
        json!({"alias":"local", "hostname":null,"user":null,"status":"online","health":{"version":"local-assembly","commit":null,"uptime":0.0},"last_probe":null,"error":null})
    );
    assert_eq!(listed["hosts"][1]["alias"], "working");
    let list = client
        .get(hub.url("/api/fleet/hosts"))
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
    for (path, status, code) in [
        ("/m/absent/asset", 404, "fleet_unknown_host"),
        ("/m/working%2Fasset/", 500, "internal_error"),
    ] {
        let result = client
            .get(hub.url(path))
            .bearer_auth(HUB_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), status);
        assert_eq!(
            serde_json::from_str::<Value>(&result.text().await.unwrap()).unwrap()["error"],
            code
        );
    }
    let head = client
        .head(hub.url("/api/fleet/hosts"))
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 405);
    assert_eq!(head.headers()[header::ALLOW], "GET");
    for (input, output) in [
        ("/api/fleet/hosts/?arg=%2f", "/api/fleet/hosts?arg=%2f"),
        ("/m/working?arg=+", "/m/working/?arg=+"),
    ] {
        let redirect = client
            .get(hub.url(input))
            .bearer_auth(HUB_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(redirect.status(), 307);
        assert_eq!(redirect.headers()[header::LOCATION], hub.url(output));
    }
    let query = "item=%2f&item=+";
    let direct = client
        .get(remote.url(&format!("/api/models/?{query}")))
        .bearer_auth(REMOTE_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(direct.status(), 307);
    let direct_location = remote.url(&format!("/api/models?{query}"));
    assert_eq!(direct.headers()[header::LOCATION], direct_location);
    let models = client
        .get(direct_location)
        .bearer_auth(REMOTE_KEY)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(models.contains("probe/default"));
    for forwarded_proto in [None, Some("https")] {
        let mut request = client
            .get(hub.url(&format!("/m/working/api/models/?{query}")))
            .bearer_auth(HUB_KEY);
        if let Some(proto) = forwarded_proto {
            request = request.header("X-Forwarded-Proto", proto);
        }
        let redirect = request.send().await.unwrap();
        assert_eq!(redirect.status(), 307);
        let location = format!("/m/working/api/models?{query}");
        assert_eq!(redirect.headers()[header::LOCATION], location);
        let proxied = client
            .get(hub.url(&location))
            .bearer_auth(HUB_KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(proxied.status(), 200);
        assert_eq!(proxied.text().await.unwrap(), models);
    }
    let original_ssh = fs::read_to_string(&fixture.config).unwrap();
    fs::remove_file(&fixture.config).unwrap();
    fs::create_dir(&fixture.config).unwrap();
    let failed = client
        .post(hub.url("/api/fleet/refresh"))
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 503);
    fs::remove_dir(&fixture.config).unwrap();
    fs::write(&fixture.config, original_ssh).unwrap();
    for method in [
        "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "TRACE", "REPORT",
    ] {
        let response = client
            .request(
                Method::from_bytes(method.as_bytes()).unwrap(),
                hub.url("/m/working/inspect/a%2fb?arg=a%20b&arg=+&case=%2f"),
            )
            .bearer_auth(HUB_KEY)
            .header("x-api-key", "replace-me")
            .header("x-forwarded-proto", "https")
            .header("connection", "x-hop, keep-alive")
            .header("x-hop", "removed")
            .body(DATA)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 207);
        assert_eq!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .collect::<Vec<_>>(),
            ["a=1", "b=2"]
        );
        assert!(!response.headers().contains_key("x-strip"));
        let text = response.text().await.unwrap();
        if method == "HEAD" {
            assert!(text.is_empty());
        } else {
            assert_eq!(
                text,
                format!(
                    "{method} /inspect/a%2fb?arg=a%20b&arg=+&case=%2f {:?}",
                    DATA
                )
            );
        }
    }
    let report = client
        .request(
            Method::from_bytes(b"REPORT").unwrap(),
            hub.url("/m/working/inspect/%FF"),
        )
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(report.status(), StatusCode::MULTI_STATUS);
    assert_eq!(report.text().await.unwrap(), "REPORT /inspect/%FF []");
    let upload = async_stream::stream! {
        yield Ok::<_, std::io::Error>(Bytes::from_static(b"first"));
        arrived.notified().await;
        yield Ok(Bytes::from_static(b"second"));
    };
    let mut chunks = client
        .post(hub.url("/m/working/stream"))
        .bearer_auth(HUB_KEY)
        .body(reqwest::Body::wrap_stream(upload))
        .send()
        .await
        .unwrap()
        .bytes_stream();
    assert_eq!(&chunks.next().await.unwrap().unwrap()[..], b"response");
    fleet.refresh().await.unwrap();
    release.notify_one();
    assert_eq!(&chunks.next().await.unwrap().unwrap()[..], DATA);
    assert!(chunks.next().await.is_none());
    let mut socket = TcpStream::connect(hub.addr).await.unwrap();
    socket.write_all(b"GET /m/working/wait HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hub-key\r\n\r\n").await.unwrap();
    timeout(WAIT, wait_rx).await.unwrap().unwrap();
    drop(socket);
    timeout(WAIT, drop_rx).await.unwrap().unwrap();
    let range = client
        .get(hub.url("/m/working/asset"))
        .bearer_auth(HUB_KEY)
        .header(header::RANGE, "bytes=1-3")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), 206);
    assert_eq!(range.headers()[header::CONTENT_RANGE], "bytes 1-3/4096");
    assert!(!range.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(range.text().await.unwrap(), "aaa");
    let origin = format!(
        "http://{}",
        ssh::address(fleet.host("working").unwrap().target().unwrap().port)
    );
    for (location, expected) in [
        ("/p?%2f".into(), "/m/working/p?%2f"),
        (format!("{origin}?x=%2F#part"), "/m/working/?x=%2F#part"),
        ("//external.test/x".into(), "//external.test/x"),
        ("../x".into(), "../x"),
        ("https://external.test/x".into(), "https://external.test/x"),
    ] {
        let result = client
            .get(hub.url("/m/working/location"))
            .bearer_auth(HUB_KEY)
            .query(&[("to", location)])
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 307);
        assert_eq!(result.headers()[header::LOCATION], expected);
    }
    for (headers, gzip, chunked) in [
        (
            "Accept-Encoding: gzip\r\nConnection: close\r\n",
            true,
            false,
        ),
        (
            "Accept-Encoding: gzip\r\nConnection: accept-encoding, close\r\n",
            true,
            true,
        ),
        ("Connection: close\r\n", false, false),
    ] {
        let packet = raw(&hub, &format!("GET /m/working/asset HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hub-key\r\n{headers}\r\n")).await;
        let split = packet
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let head = std::str::from_utf8(&packet[..split])
            .unwrap()
            .to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert_eq!(
            head.matches("content-encoding: gzip").count(),
            usize::from(gzip)
        );
        assert!(head.contains("accept-encoding"));
        assert_eq!(head.contains("transfer-encoding: chunked"), chunked);
        if !gzip {
            assert_eq!(&packet[split + 4..], vec![b'a'; 4096]);
        }
    }
    remote.stop().await;
    let response = client
        .get(hub.url("/m/working/asset"))
        .bearer_auth(HUB_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    assert_eq!(fleet.hosts()[0].status, HostStatus::Offline);
    hub.stop().await;
    fleet.shutdown().await.unwrap();
    fixture.reaped();
}

fn ws_request(server: &Server, path: &str) -> tungstenite::handshake::client::Request {
    use tungstenite::client::IntoClientRequest;
    format!("ws://{}{path}", server.addr)
        .into_client_request()
        .unwrap()
}

async fn denial(server: &Server, path: &str, status: u16) -> Value {
    let url = format!("ws://{}{path}", server.addr);
    let Err(tungstenite::Error::Http(error)) = connect_async(url).await else {
        panic!("expected WebSocket denial for {path}");
    };
    assert_eq!(error.status(), status);
    serde_json::from_slice(error.body().as_ref().unwrap()).unwrap()
}

#[tokio::test]
async fn upgrades_real_websockets_negotiates_and_relays_both_close_directions() {
    let (client_closed, closed) = oneshot::channel();
    let client_closed = Arc::new(std::sync::Mutex::new(Some(client_closed)));
    let remote_router = Router::new()
        .route(
            "/ws",
            get(
                move |Query(query): Query<std::collections::HashMap<String, String>>,
                      ws: WebSocketUpgrade| async move {
                    let operation = query.get("mode").cloned().unwrap_or_default();
                    if operation == "reject" {
                        return StatusCode::TOO_MANY_REQUESTS.into_response();
                    }
                    ws.protocols(["console"])
                        .on_upgrade(move |mut socket| async move {
                            socket.send(Message::Text(" ⇄ 雪 ".into())).await.unwrap();
                            if operation == "upstream" {
                                socket
                                    .send(Message::Close(Some(CloseFrame {
                                        code: 4131,
                                        reason: "remote gone 雪".into(),
                                    })))
                                    .await
                                    .unwrap();
                                let _ = socket.recv().await;
                                return;
                            }
                            while let Some(Ok(message)) = socket.recv().await {
                                match message {
                                    Message::Close(frame) => {
                                        if let Some(sender) = client_closed.lock().unwrap().take() {
                                            let _ = sender.send(
                                                frame.map(|f| (f.code, f.reason.to_string())),
                                            );
                                        }
                                        return;
                                    }
                                    Message::Binary(data) => {
                                        socket.send(Message::Binary(data)).await.unwrap()
                                    }
                                    Message::Text(data) => {
                                        socket.send(Message::Text(data)).await.unwrap()
                                    }
                                    _ => (),
                                }
                            }
                        })
                },
            ),
        )
        .route(
            "/ws/term",
            get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                assert_eq!(headers[header::ORIGIN], "http://fleet.example:48000");
                assert_eq!(headers[header::HOST], "fleet.example:48000");
                ws.on_upgrade(|mut socket| async move {
                    socket.send(Message::Binary(DATA.into())).await.unwrap();
                    let _ = socket.recv().await;
                })
            }),
        );
    let remote_stop = CancellationToken::new();
    let remote = Server::new(
        platform::app_router(policy(REMOTE_KEY), remote_stop.clone(), vec![remote_router]),
        remote_stop,
    )
    .await;
    let fixture = Sandbox::new(
        "Host working\nHostName loopback.test\nHost fails\nHostName offline.test\nHost other\nHostName other.test\n",
    );
    let hub_stop = CancellationToken::new();
    let fleet = fixture.fleet(&hub_stop);
    let mut effective = config(remote.addr.port());
    effective["fleet"]["hosts"]["other"] = json!({"api_key":REMOTE_KEY});
    fleet.reconcile(Some(&effective)).await.unwrap();
    fleet.refresh().await.unwrap();
    let hub = hub(fleet.clone(), hub_stop.clone()).await;
    for (path, status, code) in [
        ("/m/working/ws", 401, "unauthorized"),
        ("/m/working/ws/term?api_key=tool", 403, "forbidden"),
        ("/m/absent/ws?api_key=hub-key", 404, "fleet_unknown_host"),
        ("/m/fails/ws?api_key=hub-key", 502, "fleet_host_offline"),
    ] {
        assert_eq!(denial(&hub, path, status).await["error"], code);
    }
    assert_eq!(
        denial(&hub, "/m/working/ws?api_key=hub-key&mode=reject", 429).await["error"],
        "fleet_upstream_rejected"
    );
    let other = format!("ws://{}/m/other/ws?api_key=hub-key&mode=upstream", hub.addr);
    let (mut independent, _) = connect_async(other).await.unwrap();
    assert!(independent.next().await.unwrap().unwrap().is_text());
    assert!(independent.next().await.unwrap().unwrap().is_close());
    let _ = independent.flush().await;

    let mut request = ws_request(&hub, "/m/working/ws/future");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer hub-key"),
    );
    let error = connect_async(request).await.unwrap_err();
    assert!(matches!(error, tungstenite::Error::Http(response) if response.status() == 403));
    for fields in [
        "Sec-WebSocket-Key: INVALID\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: bad token\r\n",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: console, console\r\n",
    ] {
        let malformed = raw(&hub, &format!("GET /m/working/ws HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer hub-key\r\nConnection: close, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n{fields}\r\n")).await;
        assert!(malformed.starts_with(b"HTTP/1.1 400"));
    }
    let mut request = ws_request(&hub, "/m/working/ws?mode=upstream&api_key=hub-key");
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static("console"),
    );
    let (mut upstream, response) = connect_async(request).await.unwrap();
    assert_eq!(
        response.headers()[header::SEC_WEBSOCKET_PROTOCOL],
        "console"
    );
    assert_eq!(
        upstream.next().await.unwrap().unwrap().into_text().unwrap(),
        " ⇄ 雪 "
    );
    let tungstenite::Message::Close(Some(frame)) = upstream.next().await.unwrap().unwrap() else {
        panic!("expected close")
    };
    assert_eq!(
        (u16::from(frame.code), frame.reason.as_str()),
        (4131, "remote gone 雪")
    );
    let _ = upstream.flush().await;
    let mut unselected = TcpStream::connect(hub.addr).await.unwrap();
    unselected.write_all("GET /m/working/ws?mode=upstream&api_key=hub-key HTTP/1.1\r\nHost: localhost\r\nConnection: upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Protocol: unselected\r\n\r\n".as_bytes()).await.unwrap();
    let packet = timeout(WAIT, async {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(unselected.read_u8().await.unwrap());
        }
        head
    })
    .await
    .unwrap();
    drop(unselected);
    assert!(packet.starts_with(b"HTTP/1.1 101"));
    assert!(
        !packet
            .windows(22)
            .any(|w| w.eq_ignore_ascii_case(b"sec-websocket-protocol"))
    );
    let url = format!("ws://{}/m/working/ws?api_key=hub-key", hub.addr);
    let (mut downstream, _) = connect_async(&url).await.unwrap();
    assert!(downstream.next().await.unwrap().unwrap().is_text());
    downstream
        .send(tungstenite::Message::Binary(DATA.into()))
        .await
        .unwrap();
    assert_eq!(
        &downstream.next().await.unwrap().unwrap().into_data()[..],
        DATA
    );
    downstream
        .send(tungstenite::Message::Text("  echo 雪  ".into()))
        .await
        .unwrap();
    assert_eq!(
        downstream
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap(),
        "  echo 雪  "
    );
    downstream
        .close(Some(tungstenite::protocol::CloseFrame {
            code: CloseCode::Library(4132),
            reason: "client gone 雪".into(),
        }))
        .await
        .unwrap();
    assert_eq!(
        timeout(WAIT, closed).await.unwrap().unwrap(),
        Some((4132, "client gone 雪".into()))
    );
    let mut request = ws_request(&hub, "/m/working/ws/term?api_key=hub-key");
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("http://blocked.example"),
    );
    let error = connect_async(request.clone()).await.unwrap_err();
    assert!(matches!(error, tungstenite::Error::Http(response) if response.status() == 403));
    request.headers_mut().insert(
        header::HOST,
        HeaderValue::from_static("fleet.example:48000"),
    );
    request.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("http://fleet.example:48000"),
    );
    let (mut term, _) = client_async(request, TcpStream::connect(hub.addr).await.unwrap())
        .await
        .unwrap();
    assert_eq!(&term.next().await.unwrap().unwrap().into_data()[..], DATA);
    hub_stop.cancel();
    let tungstenite::Message::Close(Some(frame)) =
        timeout(WAIT, term.next()).await.unwrap().unwrap().unwrap()
    else {
        panic!("expected shutdown close")
    };
    assert_eq!(frame.code, CloseCode::Restart);
    hub.stop().await;
    fleet.shutdown().await.unwrap();
    fixture.reaped();
    remote.stop().await;
}

#[tokio::test]
async fn repair_mode_disables_fleet_without_discovering_or_starting_ssh() {
    let fixture = Sandbox::new("Host working\nHostName would-run.test\n");
    let stop = CancellationToken::new();
    let fleet = fixture.fleet(&stop);
    fleet.reconcile(None).await.unwrap();
    let policy = RequestPolicy::new(
        "127.0.0.1".into(),
        Vec::new(),
        Arc::new(|| Ok(AccessMode::Setup(Vec::new().into()))),
    );
    let hub = Server::new(
        platform::app_router(
            policy,
            stop.clone(),
            vec![routes(fleet.clone(), local_health)],
        ),
        stop,
    )
    .await;
    for (method, path) in [
        (Method::GET, "/api/fleet/hosts"),
        (Method::POST, "/api/fleet/refresh"),
        (Method::GET, "/m/working/api/health"),
    ] {
        let response = client()
            .request(method, hub.url(path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 503);
        assert_eq!(
            serde_json::from_str::<Value>(&response.text().await.unwrap()).unwrap()["error"],
            "setup_mode"
        );
    }
    assert_eq!(
        denial(&hub, "/m/working/ws", 503).await["error"],
        "setup_mode"
    );
    assert!(fleet.hosts().is_empty());
    assert!(fixture.attempts().is_empty());
    hub.stop().await;
    fleet.shutdown().await.unwrap();
}

#[tokio::test]
async fn distinguishes_large_valid_health_from_invalid_and_delayed_health() {
    for (response, reason) in [
        ((503, "unavailable".into()), "HTTP 503"),
        (
            (
                200,
                json!({"service":"other","status":"ok","version":"dev","commit":null,"uptime":1.0})
                    .to_string(),
            ),
            "did not report Gateway health",
        ),
        (
            (
                200,
                json!({"service":"wing-gateway","status":"ok","version":"dev","uptime":1.0})
                    .to_string(),
            ),
            "Invalid remote Gateway health",
        ),
        ((200, "a".repeat(17000)), "Invalid remote Gateway health"),
    ] {
        let remote = Server::new(
            Router::new().route(
                "/api/health",
                get(move || async move { (StatusCode::from_u16(response.0).unwrap(), response.1) }),
            ),
            CancellationToken::new(),
        )
        .await;
        let error = http::health(remote.addr.port(), WAIT).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        remote.stop().await;
    }
    let large = "v".repeat(17_000);
    let remote = Server::new(
        Router::new().route("/api/health", get({
            let version = large.clone();
            move || async move { axum::Json(json!({"service":"wing-gateway", "status":"ok", "version": version, "commit":null, "uptime":1})) }
        })),
        CancellationToken::new(),
    ).await;
    assert_eq!(
        http::health(remote.addr.port(), WAIT)
            .await
            .unwrap()
            .version,
        large
    );
    remote.stop().await;
    let remote = Server::new(
        Router::new().route(
            "/api/health",
            get(|| async {
                std::future::pending::<()>().await;
            }),
        ),
        CancellationToken::new(),
    )
    .await;
    assert!(
        http::health(remote.addr.port(), Duration::from_millis(100))
            .await
            .unwrap_err()
            .to_string()
            .contains("Timed out")
    );
    remote.stop().await;
}

#[test]
fn slow_control_directory_cleanup_is_joined_off_the_io_runtime() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            let fixture = Sandbox::new("Host retry\nHostName synthetic.test\n");
            let mut specs = discovery::hosts(
                Some(&fixture.config),
                &discovery::Settings::parse(&config(5)).unwrap(),
            )
            .unwrap();
            let tunnel = ssh::open(&fixture.ssh, &specs.remove(0), &CancellationToken::new())
                .await
                .unwrap();
            let (occupied, waiting) = oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                occupied.send(()).unwrap();
                blocked.recv_timeout(WAIT).unwrap();
            });
            waiting.await.unwrap();
            let job = tokio::spawn(tunnel.close());
            let attempts = fixture.attempts();
            eventually(|| {
                (nix::sys::signal::kill(nix::unistd::Pid::from_raw(attempts[0].1), None)
                    == Err(nix::errno::Errno::ESRCH))
                .then_some(())
            })
            .await;
            assert!(attempts[0].2.parent().unwrap().exists());
            assert!(!job.is_finished());
            let ingress = Server::new(platform::health_router(), CancellationToken::new()).await;
            assert_eq!(
                client()
                    .get(ingress.url("/api/health"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                200
            );
            ingress.stop().await;
            release.send(()).unwrap();
            blocker.await.unwrap();
            timeout(WAIT, job).await.unwrap().unwrap();
            fixture.reaped();
        });
}
