use std::{ffi::OsStr, path::Path};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::boundary::{
    CancellationToken,
    config::ProviderProtocol,
    model::ToolDefinition,
    tools::{ToolExecutor, ToolOutput, ToolRequest},
};

const PROBE: &str = include_str!("fixtures/probe.yaml");
const MINIMAL: &str = include_str!("fixtures/minimal.yaml");
const DEFAULTS: &str = include_str!("fixtures/defaults.json");
const EFFECTIVE: &str = include_str!("fixtures/effective.json");
const WIRE: &str = include_str!("fixtures/wire.json");

struct Sandbox {
    root: tempfile::TempDir,
    paths: Paths,
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let paths = Paths {
            core: root.path().join("wing/core"),
            sessions: root.path().join("sessions"),
        };
        fs::create_dir_all(&paths.core).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self { root, paths, home }
    }

    fn write(&self, name: &str, bytes: impl AsRef<[u8]>) {
        let path = self.root.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn config(&self, bytes: impl AsRef<[u8]>) {
        self.write("wing/core/config.yaml", bytes);
    }

    async fn boot(&self) -> Boot {
        let cwd = self.root.path().to_owned();
        let paths = self.paths.clone();
        let home = self.home.clone();
        blocking((), move || Ok(boot_with(paths, cwd, home)))
            .await
            .unwrap()
    }
}

pub(super) struct Registry;

#[async_trait::async_trait]
impl ToolExecutor for Registry {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition> {
        let Some(name) = ["Read", "Bash"].into_iter().find(|name| *name == reference) else {
            return Err(GatewayError::new(
                ErrorKind::NotFound,
                "no such registry entry",
            ));
        };
        Ok(ToolDefinition {
            name: name.to_owned(),
            namespace: "builtin".into(),
            llm_name: None,
            description: String::new(),
            params: Vec::new(),
            strict_args: false,
        })
    }

    async fn execute(
        &self,
        _request: ToolRequest,
        _cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        panic!("agent configuration must not execute tools")
    }
}

async fn http_raw(
    router: &Router,
    method: &str,
    path: &str,
    body: impl Into<Body>,
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&body)
            .unwrap_or_else(|err| panic!("{method} {path}: {status}: {body:?}: {err}")),
    )
}

async fn http(router: &Router, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    http_raw(router, method, path, body.to_string()).await
}

#[test]
fn path_resolution_uses_the_outer_home_and_session_override() {
    let cwd = Path::new("/project");
    let home = Path::new("/private/home");
    let paths = resolve_paths(cwd, home, None, Some(OsStr::new(""))).unwrap();
    assert_eq!(paths.core, home.join(".wing/core"));
    assert_eq!(paths.sessions, home.join(".wing/core/sessions"));
    let paths = resolve_paths(
        cwd,
        home,
        Some(OsStr::new("~/outer")),
        Some(OsStr::new("sessions")),
    )
    .unwrap();
    assert_eq!(paths.core, home.join("outer/core"));
    assert_eq!(paths.sessions, cwd.join("sessions"));
    assert_eq!(
        resolve_paths(cwd, home, Some(OsStr::new("relative")), None)
            .unwrap()
            .core,
        cwd.join("relative/core")
    );
}

#[tokio::test]
async fn public_boot_uses_the_isolated_environment() {
    if env::var_os("S7_BOOT_CHILD").is_some() {
        let home = PathBuf::from(env::var_os("HOME").unwrap());
        let sessions = PathBuf::from(env::var_os("WING_SESSIONS_PATH").unwrap());
        let boot = super::boot().await.unwrap();
        assert_eq!(boot.paths.core, home.join("wing/core"));
        assert_eq!(boot.paths.sessions, sessions);
        assert_eq!(boot.mode, BootMode::Normal);
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let executable = env::current_exe().unwrap();
    let wing = dir.path().join("sub-home/wing");
    fs::create_dir_all(wing.join("core")).unwrap();
    fs::write(wing.join("core/config.yaml"), MINIMAL).unwrap();
    let mut child = std::process::Command::new(executable);
    child.env_clear().current_dir(dir.path());
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE") {
        child.env("LLVM_PROFILE_FILE", profile);
    }
    let output = child
        .env("HOME", dir.path().join("sub-home"))
        .env("WING_HOME", "~/wing")
        .env("WING_SESSIONS_PATH", dir.path().join("sub-sessions"))
        .env("TMPDIR", dir.path())
        .env("S7_BOOT_CHILD", "1")
        .args([
            "--exact",
            "config::tests::public_boot_uses_the_isolated_environment",
            "--nocapture",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn probe_yaml_and_missing_fields_match_python_effective_config() {
    let sandbox = Sandbox::new();
    for (input, expected) in [(PROBE, EFFECTIVE), (MINIMAL, DEFAULTS)] {
        sandbox.config(input);
        let boot = sandbox.boot().await;
        assert_eq!(boot.mode, BootMode::Normal);
        assert!(boot.warnings.is_empty());
        let expected: Value = serde_json::from_str(expected).unwrap();
        let snapshot = boot.source.snapshot().unwrap();
        assert!(Arc::ptr_eq(
            &snapshot,
            &(boot.service.current().unwrap() as Arc<dyn ConfigSnapshot>)
        ));
        assert_eq!(snapshot.effective(), expected.as_object().unwrap());
        let provider = snapshot.provider("probe").unwrap();
        let mut options = expected["providers"][0].as_object().unwrap().clone();
        for key in ["name", "protocol", "base_url", "api_key"] {
            options.shift_remove(key);
        }
        assert_eq!(provider.options, options);
        assert_eq!(provider.protocol, ProviderProtocol::OpenAi);
        let template = snapshot.template(None).unwrap();
        assert_eq!(
            template.name,
            expected["agents"][0]["name"].as_str().unwrap()
        );
        assert_eq!(template.model.model_id.as_deref(), Some("probe/default"));
        assert_eq!(template.model.provider_name, "probe");
        assert_eq!(template.model.context_window_tokens, 256_000);
        assert_eq!(template.model.keep_recent_tokens, 50_000);
    }
    assert!(
        matches!(sandbox.boot().await.service.current().unwrap().model("missing"), Err(error) if error.kind == ErrorKind::InvalidInput)
    );
}

#[tokio::test]
async fn actual_python_wire_matches_axum_routes() {
    let expected: Value = serde_json::from_str(WIRE).unwrap();
    let sandbox = Sandbox::new();
    sandbox.config(PROBE);
    let boot = sandbox.boot().await;
    let snapshot = boot.source.snapshot().unwrap();
    let alternate = snapshot.model(" preview-alt ").unwrap();
    assert_eq!(alternate.model_name, "upstream-alt");
    assert_eq!(alternate.provider_name, "alt");
    assert_eq!(
        boot.service
            .current()
            .unwrap()
            .identify_model("alt", "upstream-alt"),
        Some("preview-alt")
    );
    assert_eq!(
        boot.service
            .current()
            .unwrap()
            .identify_model("probe", "upstream-alt"),
        None
    );
    assert_eq!(alternate.display_name.as_deref(), Some("Alternate"));
    assert!(alternate.vision);
    let unknown = snapshot.model("upstream-alt").unwrap_err();
    assert!(
        unknown
            .detail
            .contains("the call name of model id 'preview-alt'")
    );
    assert!(unknown.detail.contains("probe/default, preview-alt"));
    assert!(snapshot.provider("").is_err());
    assert!(snapshot.provider("missing").is_err());
    let router = routes(boot.service, Arc::new(Registry));
    for (name, method, path, body) in [
        ("models", "GET", "/api/models", Value::Null),
        ("agents", "GET", "/api/agents", Value::Null),
        ("commands", "GET", "/api/commands", Value::Null),
        ("default", "POST", "/api/agent/resolve", json!({})),
        (
            "override",
            "POST",
            "/api/agent/resolve",
            json!({"agent":{"model_id":"preview-alt","append_system_prompt":" extra ","effort":"high"}}),
        ),
        ("get", "GET", "/api/settings/get", Value::Null),
        ("status", "GET", "/api/settings/status", Value::Null),
    ] {
        let (status, value) = http(&router, method, path, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let mut baseline = expected[name].clone();
        if name == "get" {
            baseline["config_path"] = sandbox
                .paths
                .core
                .join("config.yaml")
                .to_string_lossy()
                .as_ref()
                .into();
            baseline["values"]
                .as_object_mut()
                .unwrap()
                .shift_remove("hooks");
        }
        assert_eq!(value, baseline, "{path}");
    }
    let (status, schema) = http(&router, "GET", "/api/settings/schema", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(schema["groups"][0]["members"], json!(["providers"]));
    assert_eq!(
        schema["root"]["children"][0]["element"]["children"][3]["secret"],
        true
    );
    assert_eq!(
        schema["config_path"],
        sandbox
            .paths
            .core
            .join("config.yaml")
            .to_string_lossy()
            .as_ref()
    );
}

#[tokio::test]
async fn repair_mode_exposes_diagnostics_and_keeps_the_configured_endpoint() {
    let sandbox = Sandbox::new();
    let fresh = sandbox.boot().await;
    assert!(matches!(
        fresh.mode,
        BootMode::Setup {
            reason: BootFailure::TemplateCreated,
            ..
        }
    ));
    assert_eq!(fresh.endpoint, Endpoint::default());
    assert_eq!(
        fs::read_to_string(fresh.service.config_path()).unwrap(),
        TEMPLATE
    );
    assert_eq!(
        fresh.source.snapshot().err().unwrap().kind,
        ErrorKind::Unavailable
    );
    assert!(!create_template(fresh.service.config_path()).unwrap());
    let existing = sandbox.boot().await;
    assert!(matches!(
        existing.mode,
        BootMode::Setup {
            reason: BootFailure::Invalid,
            ..
        }
    ));
    sandbox.config("gateway: {host: '::1', port: 4321}\n3: should-be-ignored-by-endpoint\n");
    let invalid = sandbox.boot().await;
    assert_eq!(
        invalid.endpoint,
        Endpoint {
            host: "::1".into(),
            port: 4321
        }
    );
    let router = routes(invalid.service.clone(), Arc::new(Registry));
    for (method, path) in [
        ("GET", "/api/models"),
        ("POST", "/api/system/reload"),
        ("POST", "/api/agent/resolve"),
    ] {
        let (status, value) = http(&router, method, path, Value::Null).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(value["error"], "setup_mode");
        assert!(
            value["detail"]
                .as_str()
                .unwrap()
                .contains("config.yaml 顶层键必须是字符串")
        );
    }
    sandbox.config(MINIMAL);
    let (status, settings) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["valid"], false);
    assert_eq!(settings["setup_mode"], true);
    assert!(!settings["problems"].as_array().unwrap().is_empty());
    assert_eq!(sandbox.boot().await.mode, BootMode::Normal);
}

#[tokio::test]
async fn config_io_and_yaml_errors_have_safe_reports() {
    let sandbox = Sandbox::new();
    for broken in ["- one\n- two", "secret-synthetic: [unterminated", "\0"] {
        sandbox.config(broken);
        let boot = sandbox.boot().await;
        assert!(matches!(
            boot.mode,
            BootMode::Setup {
                reason: BootFailure::ParseError,
                ..
            }
        ));
        assert!(!boot.service.setup_detail().contains("secret-synthetic"));
        let router = routes(boot.service, Arc::new(Registry));
        let (status, doc) = http(&router, "GET", "/api/settings/get", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(doc["values"], json!({}));
        assert_eq!(doc["fingerprint"].as_str().unwrap().len(), 64);
    }
    let large = format!("{MINIMAL}#{}", "x".repeat(8 * 1024 * 1024 + 1));
    sandbox.config(large);
    let boot = sandbox.boot().await;
    assert_eq!(boot.mode, BootMode::Normal);
    fs::remove_file(boot.service.config_path()).unwrap();
    fs::create_dir(boot.service.config_path()).unwrap();
    assert!(matches!(
        sandbox.boot().await.mode,
        BootMode::Setup {
            reason: BootFailure::ParseError,
            ..
        }
    ));
    let blocked = Sandbox::new();
    fs::remove_dir(&blocked.paths.core).unwrap();
    fs::write(&blocked.paths.core, "not a directory").unwrap();
    assert!(matches!(
        blocked.boot().await.mode,
        BootMode::Setup {
            reason: BootFailure::ParseError,
            ..
        }
    ));
}

#[test]
fn yaml_merges_literals_and_large_flat_documents() {
    let (doc, bad) = yaml(
        b"defaults: &defaults {port: 1234, host: localhost}\ngateway: {<<: *defaults, port: 45}\n",
    )
    .unwrap();
    assert!(!bad);
    assert_eq!(
        doc.json()["gateway"],
        json!({"port": 45, "host": "localhost"})
    );
    let (_, bad) = yaml(b"0: value\nvalid: 1\n").unwrap();
    assert!(bad);
    assert!(yaml(b"first: 1\n---\nsecond: 2").is_err());
    assert!(yaml(b"a: *undefined").is_err());
    assert!(yaml(b"a: &a [*a]").is_ok());
    assert!(yaml(b"future: {[]: 1}").is_err());
    assert!(yaml(b"future: !!int 1_0.5").is_err());
    assert!(yaml(b"a: !invalid tagged").is_err());
    let repeated = format!("a: &unit 'value'\nb: [{}]", "*unit, ".repeat(66_000));
    let (doc, _) = yaml(repeated.as_bytes()).unwrap();
    let sequence = doc.json()["b"].as_array().unwrap().clone();
    assert_eq!(sequence.len(), 66_000);
    assert!(sequence.iter().all(|item| item == "value"));
}

#[test]
fn invalid_config_collects_precise_field_and_cross_field_problems() {
    let input = "providers:\n  - name: 'wrong name'\n    base_url: https://unused.invalid\n    api_key: 42\n    image_max_bytes: 0\n    models:\n      - {name: same, id: explicit, context_window_tokens: 3000}\n      - {name: same, id: explicit}\n  - {name: dup, base_url: https://unused.invalid, api_key: example, models: [{name: other, id: explicit}]}\n  - {name: dup, base_url: https://unused.invalid, api_key: example}\nagents:\n  - {name: bad, model: typo}\n  - {name: bad, model: explicit}\nmemory: {dream_idle_seconds: '1', index_history: 'true'}\ngateway: {auth: {keys: [{key: 'é'}]}}\ntool_result_truncate: {keep_chars: -1}\n";
    let disk = Disk::parse(input.as_bytes(), String::new());
    let problems: Vec<_> = disk
        .problems
        .iter()
        .map(|p| (p.path.as_deref().unwrap(), p.kind))
        .collect();
    for problem in [
        ("providers[0].name", "invalid_value"),
        ("providers[0].api_key", "invalid_value"),
        ("providers[0].image_max_bytes", "invalid_value"),
        ("providers[0].models[0].keep_recent_tokens", "invalid_value"),
        ("providers[0].models[1].name", "duplicate"),
        ("providers[0].models[1].id", "duplicate"),
        ("providers[1].models[0].id", "duplicate"),
        ("providers[2].name", "duplicate"),
        ("providers[2].models", "missing_required"),
        ("agents[0].model", "unknown_reference"),
        ("agents[1].name", "duplicate"),
        ("memory.dream_idle_seconds", "invalid_value"),
        ("memory.index_history", "invalid_value"),
        ("gateway.auth.keys[0].key", "invalid_value"),
        ("tool_result_truncate.keep_chars", "invalid_value"),
    ] {
        assert!(
            problems.contains(&problem),
            "missing {problem:?} in {problems:?}"
        );
    }
    assert!(disk.effective.is_none());
    let invalid = Disk::parse(b"gateway: {host: localhost, port: nope}\n", String::new());
    assert_eq!(invalid.endpoint, Endpoint::default());
}

#[tokio::test]
async fn settings_read_redacts_configured_secrets_even_if_invalid() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.replace("api_key: probe-key", "api_key: {bad: invalid-secret}\n  extra_body: {key: nested-secret}")
        .replace("http://127.0.0.1:", "http://creds:credential-value@127.0.0.1:")
        .replace("/v1\n", "/v1?token=query-secret\n") + "fleet:\n  hosts:\n    'dev.one': {api_key: fleet1234}\n    plain: {}\ngateway:\n  auth:\n    keys: [{key: ''}, {}]\n");
    let boot = sandbox.boot().await;
    let router = routes(boot.service, Arc::new(Registry));
    let (status, response) = http(&router, "GET", "/api/settings/get", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["values"]["providers"][0]["api_key"], Value::Null);
    assert_eq!(
        response["values"]["providers"][0]["extra_body"]["key"],
        Value::Null
    );
    assert_eq!(
        response["secrets"]["providers[0].api_key"],
        json!({"state": "set", "hint": null})
    );
    assert_eq!(
        response["secrets"]["fleet.hosts[\"dev.one\"].api_key"]["hint"],
        "1234"
    );
    assert_eq!(
        response["secrets"]["fleet.hosts.plain.api_key"]["state"],
        "absent"
    );
    assert_eq!(
        response["secrets"]["gateway.auth.keys[0].key"]["state"],
        "empty"
    );
    assert_eq!(
        response["secrets"]["gateway.auth.keys[1].key"]["state"],
        "absent"
    );
    for secret in [
        "invalid-secret",
        "nested-secret",
        "credential-value",
        "query-secret",
        "fleet1234",
    ] {
        assert!(!response.to_string().contains(secret));
    }
}

#[tokio::test]
async fn reload_keeps_old_config_on_parse_error_and_clears_failed_commands() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['commands/*.md']}\n");
    sandbox.write(
        "commands/hello.md",
        "---\nname: hi\naliases: [hello]\n---\nOld $ARGUMENTS\n",
    );
    let boot = sandbox.boot().await;
    let old = boot.service.current().unwrap();
    let router = routes(boot.service.clone(), Arc::new(Registry));
    assert_eq!(
        old.expand_prompt("hello", "world").as_deref(),
        Some("Old world <user_input>world</user_input>")
    );
    sandbox.config("broken: [");
    let (status, failure) = http(&router, "POST", "/api/system/reload", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(failure["ok"], false);
    assert_eq!(failure["results"][0]["name"], "config.yaml");
    assert!(Arc::ptr_eq(&old, &boot.service.current().unwrap()));
    let (_, status) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    assert_eq!(status["valid"], false);
    assert_eq!(status["setup_mode"], false);
    sandbox
        .config(MINIMAL.to_owned() + "commands: {paths: ['~wing-s7-nonexistent-7c491791/*.md']}\n");
    let failure = boot.service.reload().await.unwrap();
    assert!(!failure.ok);
    assert_eq!(failure.results[1].name, "prompt commands");
    assert!(!failure.results[1].ok);
    let without_commands = boot.service.current().unwrap();
    assert_eq!(without_commands.generation(), old.generation() + 1);
    assert!(without_commands.expand_prompt("hi", "").is_none());
    sandbox.config(
        MINIMAL.replace("api_key: probe-key", "api_key: new-provider-key")
            + "commands: {paths: ['commands/*.md']}\n",
    );
    sandbox.write("commands/hello.md", "---\nname: hi\n---\nNew body\n");
    let (_, success) = http(&router, "POST", "/api/system/reload", json!({})).await;
    assert_eq!(success["ok"], false);
    assert_eq!(success["results"][0]["ok"], true);
    assert_eq!(success["results"][1]["ok"], true);
    assert_eq!(success["results"][2]["ok"], false);
    assert_eq!(success["results"][1]["name"], "prompt commands");
    let new = boot.service.current().unwrap();
    assert_eq!(new.generation(), old.generation() + 2);
    assert_eq!(new.expand_prompt("hi", "").as_deref(), Some("New body"));
    assert!(new.expand_prompt("hello", "").is_none());
    assert_eq!(old.expand_prompt("hi", "").as_deref(), Some("Old "));
    assert_eq!(old.provider("probe").unwrap().api_key, "probe-key");
    assert_eq!(new.provider("probe").unwrap().api_key, "new-provider-key");
    assert_eq!(
        sandbox
            .boot()
            .await
            .source
            .snapshot()
            .unwrap()
            .provider("probe")
            .unwrap()
            .api_key,
        "new-provider-key"
    );
    fs::remove_file(boot.service.config_path()).unwrap();
    let (_, absent) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    assert_eq!(absent["fingerprint"], "absent");
    let missing = boot.service.reload().await.unwrap();
    assert!(
        missing.results[0]
            .detail
            .as_deref()
            .unwrap()
            .contains("created template")
    );
    assert!(Arc::ptr_eq(&new, &boot.service.current().unwrap()));
}

#[test]
fn settings_io_completes_with_the_default_blocking_worker_occupied() {
    use std::time::Duration;

    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let sandbox = Sandbox::new();
            sandbox.config(MINIMAL);
            let service = sandbox.boot().await.service;
            service
                .install_runtime(Arc::new(TraceOwner(Arc::new(ReloadTrace::default()))))
                .await
                .unwrap();
            let (entered, observed) = tokio::sync::oneshot::channel();
            let (release, blocked) = std::sync::mpsc::channel::<()>();
            let holder = tokio::task::spawn_blocking(move || {
                entered.send(()).unwrap();
                let _ = blocked.recv();
            });
            observed.await.unwrap();
            let extra = tokio::task::spawn_blocking(|| ());
            let router = routes(service.clone(), Arc::new(Registry));
            let (status, current) = tokio::time::timeout(
                Duration::from_secs(5),
                http(&router, "GET", "/api/settings/get", Value::Null),
            )
            .await
            .expect("configuration read must not wait for the Tokio blocking pool");
            assert_eq!(status, StatusCode::OK);
            let mut values = current["values"].clone();
            values["agents"][0]["system_prompt"] = json!("independent configuration job");
            let (status, saved) = tokio::time::timeout(
                Duration::from_secs(5),
                http(
                    &router,
                    "POST",
                    "/api/settings/set",
                    json!({
                        "base": current["fingerprint"], "document": values,
                    }),
                ),
            )
            .await
            .expect("configuration save must not wait for the Tokio blocking pool");
            assert_eq!(status, StatusCode::OK);
            assert_eq!(saved["ok"], true, "{saved}");
            assert_eq!(saved["reload"]["ok"], true, "{saved}");
            assert_eq!(
                fs::read(service.config_path().with_extension("yaml.bak")).unwrap(),
                MINIMAL.as_bytes()
            );
            assert!(!extra.is_finished());
            release.send(()).unwrap();
            holder.await.unwrap();
            extra.await.unwrap();
        });
}

#[tokio::test]
async fn configuration_reads_enter_beyond_four_running_workers() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let mut releases = Vec::new();
    let mut tasks = Vec::new();
    for _ in 0..6 {
        let (entered, observed) = tokio::sync::oneshot::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        releases.push(release);
        tasks.push(tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .work(move || {
                        entered.send(()).unwrap();
                        blocked
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                        Ok(())
                    })
                    .await
            }
        }));
        tokio::time::timeout(std::time::Duration::from_secs(2), observed)
            .await
            .unwrap()
            .unwrap();
    }
    let router = routes(service.clone(), Arc::new(Registry));
    let (status, body) = http(&router, "GET", "/api/settings/get", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["setup_mode"], false);
    assert_eq!(service.current().unwrap().generation(), 1);
    for release in releases {
        release.send(()).unwrap();
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    assert!(service.reload().await.unwrap().results[0].ok);
}

#[tokio::test]
async fn agent_previews_share_resource_discovery_and_validate_tool_resolution() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.replace("name: one\n  model: probe/default", "name: one\n  model: probe/default\n  tools: [Read, Bash]\n  rules: ['rules/*.md', '~/missing/*.md']\n  skills: ['skills/**/SKILL.md']")
        .replace("name: two\n  model: probe/default", "name: two\n  model: probe/default\n  tools: [Read, Read]"));
    sandbox.write("selected/rules/team.md", "Scoped rule\r\n");
    sandbox.write(
        "selected/skills/a/SKILL.md",
        "---\r\nname: alpha\r\ndescription: |\r\n  first\r\n  second\r\n---\r\nbody\r\n",
    );
    sandbox.write(
        "selected/skills/b/child/SKILL.md",
        "---\nname: beta\ndescription: nested\n---\nbody",
    );
    sandbox.write(
        "selected/skills/c/SKILL.md",
        "---\nname: alpha\ndescription: duplicate\n---\n",
    );
    sandbox.write("selected/skills/z/SKILL.md", "no front matter");
    sandbox.write(
        "selected/skills/.hidden/SKILL.md",
        "---\nname: hidden\ndescription: should not match\n---\n",
    );
    fs::create_dir_all(sandbox.root.path().join("selected/rules/directory.md")).unwrap();
    let boot = sandbox.boot().await;
    let resources = boot
        .service
        .load_resources(
            Some("selected".into()),
            vec!["skills/**/SKILL.md".into()],
            vec!["rules/*.md".into()],
        )
        .await
        .unwrap();
    assert_eq!(resources.rules[0].source.size, Some(13));
    assert!(resources.rules[0].source.mtime.is_some());
    let router = routes(boot.service, Arc::new(Registry));
    let (_, body) = http(
        &router,
        "POST",
        "/api/agent/resolve",
        json!({"workspace":"selected", "agent":{"append_system_prompt":" Extra ", "tools":[]}}),
    )
    .await;
    let absolute = sandbox.root.path().join("selected");
    let (_, same) = http(
        &router,
        "POST",
        "/api/agent/resolve",
        json!({"workspace":absolute, "agent":{"append_system_prompt":" Extra ", "tools":[]}}),
    )
    .await;
    assert_eq!(body, same);
    assert_eq!(body["skills"], json!(["alpha", "beta"]));
    assert_eq!(body["rules"], json!([absolute.join("rules/team.md")]));
    assert_eq!(body["tools"], json!([]));
    assert_eq!(body["system_prompt"], resources.system_prompt("", "Extra"));
    assert!(
        body["skills_info"]
            .as_str()
            .unwrap()
            .contains("alpha: first\nsecond")
    );
    for (input, expected) in [
        (json!({"template":"missing"}), "missing"),
        (json!({"agent":{"effort":"turbo"}}), "invalid effort"),
        (json!({"agent":{"model_id":"unknown"}}), "unknown model id"),
        (
            json!({"agent":{"tools":["Missing"]}}),
            "cannot resolve tool reference",
        ),
        (
            json!({"template":"two", "agent":{"tools":[]}}),
            "LLM name collision",
        ),
    ] {
        let (status, error) = http(&router, "POST", "/api/agent/resolve", input).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["error"], "bad_request");
        assert!(
            error["detail"].as_str().unwrap().contains(expected),
            "{error}"
        );
    }
    let (status, _) = http_raw(
        &router,
        "POST",
        "/api/agent/resolve",
        r#"{"workspace":"\ud800"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, error) = http(
        &router,
        "POST",
        "/api/agent/resolve",
        json!({"thinking":42}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(error["error"], "validation_error");
}

#[tokio::test]
async fn command_resolution_obeys_primary_names_late_aliases_and_scan_bounds() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['commands/**/*.md']}\n");
    sandbox.write(
        "commands/a.md",
        "---\nname: review\naliases: [old]\n---\nOld",
    );
    sandbox.write(
        "commands/b.md",
        "---\nname: review\naliases: [go, shared, go]\n---\nNew",
    );
    sandbox.write(
        "commands/sub/c.md",
        "---\nname: my command\naliases: [review, shared]\n---\n/help $ARGUMENTS",
    );
    sandbox.write(
        "commands/sub/d.md",
        "---\nname: no-alias\naliases: wrong\n---\nWorks",
    );
    sandbox.write("commands/sub/bad.md", "---\nname: [bad\n---\n");
    let boot = sandbox.boot().await;
    let snapshot = boot.source.snapshot().unwrap();
    assert_eq!(snapshot.expand_prompt("review", "").as_deref(), Some("New"));
    assert_eq!(
        snapshot.expand_prompt("shared", "please").as_deref(),
        Some(" /help please <user_input>please</user_input>")
    );
    assert!(snapshot.expand_prompt("old", "").is_none());
    let long = "a".repeat(4 * 1024 * 1024);
    assert_eq!(
        snapshot.expand_prompt("shared", &long).unwrap(),
        format!(" /help {long} <user_input>{long}</user_input>")
    );
    let router = routes(boot.service.clone(), Arc::new(Registry));
    let (_, body) = http(&router, "GET", "/api/commands", Value::Null).await;
    assert_eq!(body["commands"][0]["aliases"], json!(["go"]));
    assert_eq!(body["commands"][1]["name"], "mycommand");
    assert_eq!(body["commands"][1]["aliases"], json!(["shared"]));
    let contents = "x".repeat(256 * 1024 + 1);
    sandbox.write("rules/huge.md", &contents);
    let loaded = boot
        .service
        .load_resources(None, Vec::new(), vec!["rules/*.md".into()])
        .await
        .unwrap();
    assert_eq!(loaded.rules[0].content, contents);
    let deep = (0..65).map(|_| "x").collect::<Vec<_>>().join("/") + "/deep.md";
    sandbox.write(&deep, "tail");
    let loaded = boot
        .service
        .load_resources(None, Vec::new(), vec![deep])
        .await
        .unwrap();
    assert_eq!(loaded.rules[0].content, "tail");
}

#[tokio::test]
async fn anthropic_preview_honors_provider_defaults_and_template_order() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.replace(
        "api_key: probe-key",
        "api_key: probe-key\n  protocol: anthropic\n  extra_body: {thinking: {type: enabled}}\n  image_delivery: inline\n  image_max_bytes: 42\n  max_connections: null",
    ).replace("name: two\n  model: probe/default", "name: two\n  model: probe/default\n  default: true\n  max_turns: 4\n  yolo: true")
        + "gateway: {host: '::1', port: 0, auth: {enabled: true}}\n");
    let boot = sandbox.boot().await;
    assert_eq!(
        boot.endpoint,
        Endpoint {
            host: "::1".into(),
            port: 0
        }
    );
    assert!(boot.warnings[0].contains("keys list is empty"));
    let snapshot = boot.source.snapshot().unwrap();
    let provider = snapshot.provider("probe").unwrap();
    assert_eq!(provider.protocol, ProviderProtocol::Anthropic);
    assert_eq!(provider.options["image_delivery"], "inline");
    assert_eq!(provider.options["image_max_bytes"], 42);
    assert_eq!(provider.options["max_connections"], Value::Null);
    let template = snapshot.template(None).unwrap();
    assert_eq!(template.name, "two");
    assert_eq!(template.max_turns, Some(4));
    let router = routes(boot.service, Arc::new(Registry));
    let (_, normal) = http(&router, "POST", "/api/agent/resolve", json!({})).await;
    assert_eq!(normal["thinking"], true);
    assert_eq!(normal["yolo"], true);
    let (_, overridden) = http(
        &router,
        "POST",
        "/api/agent/resolve",
        json!({"thinking":false,"agent":{"yolo":false, "system_prompt":""}}),
    )
    .await;
    assert_eq!(overridden["thinking"], false);
    assert_eq!(overridden["yolo"], false);
    assert_eq!(overridden["system_prompt"], "");
}

#[tokio::test]
async fn dropping_a_request_does_not_release_its_worker_while_it_is_running() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let boot = sandbox.boot().await;
    let service = boot.service.clone();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        service
            .work(move || {
                entered_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                settled_tx.send(()).unwrap();
                Ok(())
            })
            .await
    });
    entered_rx.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let (_, status) = http(
        &routes(boot.service.clone(), Arc::new(Registry)),
        "GET",
        "/api/settings/status",
        Value::Null,
    )
    .await;
    assert_eq!(status["valid"], true);
    use crate::boundary::Shutdown;
    let shutdown = boot.service.shutdown();
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release_tx.send(()).unwrap();
    settled_rx.await.unwrap();
    shutdown.await.unwrap();
}

const REVIEW_BASE: &str = include_str!("fixtures/review-base.json");

#[tokio::test]
async fn legacy_yaml_and_agent_coercion_match_actual_base_responses() {
    let expected: Value = serde_json::from_str(REVIEW_BASE).unwrap();
    let sandbox = Sandbox::new();
    let yaml = expected["yaml"].as_str().unwrap();
    sandbox.config(yaml);
    let boot = sandbox.boot().await;
    assert_eq!(boot.mode, BootMode::Normal);
    assert_eq!(
        boot.source.snapshot().unwrap().effective(),
        expected["effective"].as_object().unwrap()
    );
    let router = routes(boot.service.clone(), Arc::new(Registry));
    for (key, request) in [
        ("default", json!({})),
        (
            "lax",
            json!({"thinking":"false","agent":{"tools":[],"max_turns":"3","yolo":"true"}}),
        ),
    ] {
        let (status, response) = http(&router, "POST", "/api/agent/resolve", request).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response, expected[key]);
    }
    sandbox.config(yaml.replace("enable_thinking: off", "enable_thinking: 'off'"));
    assert!(boot.service.reload().await.unwrap().results[0].ok);
    let (_, response) = http(&router, "POST", "/api/agent/resolve", json!({})).await;
    assert_eq!(response["thinking"], true);
    sandbox.config(expected["invalid_yaml"].as_str().unwrap());
    let (_, settings) = http(&router, "GET", "/api/settings/get", Value::Null).await;
    for baseline in expected["invalid_settings"].as_array().unwrap() {
        let actual = settings["problems"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["path"] == baseline["path"] && p["kind"] == baseline["kind"])
            .unwrap_or_else(|| panic!("missing {baseline} in {}", settings["problems"]));
        if baseline["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("name:"))
        {
            assert_eq!(actual["hint"], baseline["hint"]);
        }
    }
    sandbox.config(format!("2030-12-01: date key\n{yaml}"));
    let denied = sandbox.boot().await;
    assert!(matches!(
        denied.mode,
        BootMode::Setup {
            reason: BootFailure::Invalid,
            ..
        }
    ));
    assert_eq!(
        serde_json::to_value(BootFailure::Invalid).unwrap(),
        expected["date_reason"]
    );
    assert_eq!(
        json!([denied.endpoint.host, denied.endpoint.port]),
        expected["date_endpoint"]
    );
    sandbox.config(format!("'2030-12-01': string key\n{yaml}"));
    assert_eq!(sandbox.boot().await.mode, BootMode::Normal);
    sandbox.config(yaml.replace("enable_thinking: off", "enable_thinking: .nan"));
    let denied = sandbox.boot().await;
    assert!(
        matches!(denied.mode, BootMode::Setup { problems, .. } if problems.iter().any(|p| p.path.as_deref() == Some("providers[0].extra_body")))
    );
}

#[tokio::test]
async fn send_expansion_uses_current_bytes_with_frozen_names() {
    let expected: Value = serde_json::from_str(REVIEW_BASE).unwrap();
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['command.md']}\n");
    sandbox.write(
        "command.md",
        "---\nname: plan\naliases: [pl]\n---\nOld $ARGUMENTS\n",
    );
    let boot = sandbox.boot().await;
    let service = &boot.service;
    let expand = |name: &str| service.expand_prompt(name.to_owned(), "draft".into());
    assert_eq!(
        json!(expand("pl").await.unwrap()),
        expected["command_initial"]
    );
    sandbox.write("command.md", "---\nname: renamed\n---\nNew $ARGUMENTS\n");
    assert_eq!(
        json!(expand("pl").await.unwrap()),
        expected["command_edited"]
    );
    assert!(expand("renamed").await.unwrap().is_none());
    let path = sandbox.root.path().join("command.md");
    fs::remove_file(&path).unwrap();
    assert_eq!(
        json!(expand("pl").await.unwrap()),
        expected["command_deleted"]
    );
    sandbox.write("command.md", "Recreated without front matter\n");
    assert_eq!(
        json!(expand("pl").await.unwrap()),
        expected["command_recreated"]
    );
    sandbox.write("command.md", "---\nname: renamed\n---\n$ARGUMENTS");
    let long = "x".repeat(4 * 1024 * 1024);
    assert_eq!(
        service
            .expand_prompt("pl".into(), long.clone())
            .await
            .unwrap()
            .unwrap(),
        format!("{long} <user_input>{long}</user_input>")
    );
    assert!(service.reload().await.unwrap().results[1].ok);
    assert!(expand("pl").await.unwrap().is_none());
    assert!(
        expand("renamed")
            .await
            .unwrap()
            .unwrap()
            .contains("<user_input>draft</user_input>")
    );
    assert_eq!(service.current().unwrap().generation(), 2);
}

#[tokio::test]
async fn bind_override_is_independent_from_setup_discovery_fallback() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "gateway: {host: '::1', port: -1}\n");
    let boot = sandbox.boot().await;
    assert_eq!(boot.mode, BootMode::Normal);
    assert!(boot.bind_endpoint(None, None).is_err());
    assert!(boot.bind_endpoint(Some("localhost".into()), None).is_err());
    assert_eq!(
        boot.bind_endpoint(None, Some(0)).unwrap(),
        Endpoint {
            host: "::1".into(),
            port: 0
        }
    );
    sandbox.config(MINIMAL.to_owned() + "gateway: {host: '', port: 32534}\n");
    let boot = sandbox.boot().await;
    assert_eq!(
        boot.bind_endpoint(Some("localhost".into()), None).unwrap(),
        Endpoint {
            host: "localhost".into(),
            port: 32534
        }
    );
    sandbox.config("gateway: {host: '::1', port: 22999}\nproviders: []\nagents: []\n");
    let boot = sandbox.boot().await;
    assert!(matches!(boot.mode, BootMode::Setup { .. }));
    assert_eq!(
        boot.bind_endpoint(None, None).unwrap(),
        Endpoint {
            host: "::1".into(),
            port: 22999
        }
    );
    assert_eq!(
        boot.bind_endpoint(Some("localhost".into()), None)
            .unwrap()
            .port,
        22999
    );
}

#[tokio::test]
async fn unknown_account_path_retires_commands_but_does_not_block_configuration() {
    let sandbox = Sandbox::new();
    sandbox.write("command.md", "---\nname: plan\n---\nExisting");
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['command.md']}\n");
    let boot = sandbox.boot().await;
    let old = boot.service.current().unwrap();
    let missing = "~wing-s7-nonexistent-7c491791";
    sandbox.config(format!(
        "{MINIMAL}yolo: true\ncommands: {{paths: ['{missing}/*.md']}}\n"
    ));
    let status = boot.service.reload().await.unwrap();
    assert!(!status.ok);
    assert_eq!(status.results[1].name, "prompt commands");
    assert!(
        status.results[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("expand resource pattern home")
    );
    let new = boot.service.current().unwrap();
    assert_eq!(new.generation(), old.generation() + 1);
    assert_eq!(new.effective()["yolo"], true);
    assert!(
        boot.service
            .expand_prompt("plan".into(), String::new())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        sandbox.boot().await.mode,
        BootMode::Setup {
            reason: BootFailure::Invalid,
            ..
        }
    ));
    assert!(
        resolve_paths(
            sandbox.root.path(),
            &sandbox.home,
            None,
            Some(OsStr::new(missing))
        )
        .is_err()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn recursive_links_are_followed_and_cycles_are_bounded() {
    use std::os::unix::fs::symlink;
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['commands/**/*.md']}\n");
    sandbox.write("real/actual.md", "---\nname: linked\n---\nLinked body");
    sandbox.write(
        "real/SKILL.md",
        "---\nname: via-link\ndescription: readable\n---\n",
    );
    fs::create_dir_all(sandbox.root.path().join("commands")).unwrap();
    fs::create_dir_all(sandbox.root.path().join("skills")).unwrap();
    symlink("../real", sandbox.root.path().join("commands/link")).unwrap();
    symlink("../real", sandbox.root.path().join("skills/link")).unwrap();
    symlink(".", sandbox.root.path().join("real/loop")).unwrap();
    let boot = sandbox.boot().await;
    assert_eq!(boot.mode, BootMode::Normal);
    assert_eq!(
        boot.service
            .expand_prompt("linked".into(), String::new())
            .await
            .unwrap()
            .as_deref(),
        Some("Linked body")
    );
    let resources = boot
        .service
        .load_resources(None, vec!["skills/**/SKILL.md".into()], vec![])
        .await
        .unwrap();
    assert_eq!(resources.skills.len(), 1);
    assert_eq!(resources.skills[0].source.path, "skills/link");
    sandbox.write(
        "real/custom.md",
        "---\nname: alias\ndescription: named differently\n---\n",
    );
    let resources = boot
        .service
        .load_resources(None, vec!["real/custom.md".into()], vec![])
        .await
        .unwrap();
    assert_eq!(
        resources.skills[0].source.size,
        Some(
            fs::metadata(sandbox.root.path().join("real/SKILL.md"))
                .unwrap()
                .len()
        )
    );
    fs::remove_file(sandbox.root.path().join("real/SKILL.md")).unwrap();
    let resources = boot
        .service
        .load_resources(None, vec!["real/custom.md".into()], vec![])
        .await
        .unwrap();
    assert_eq!(
        resources.skills[0].source.size,
        Some(
            fs::metadata(sandbox.root.path().join("real"))
                .unwrap()
                .len()
        )
    );
}

#[tokio::test]
async fn extension_credentials_never_roundtrip_through_public_settings() {
    let sandbox = Sandbox::new();
    let yaml = MINIMAL.replace("api_key: probe-key", "api_key: synthetic-secret\n  extra_body:\n    client_secret: unrelated-private-value\n    arbitrary_auth: [{access_material: list-member-private}]\n    'secret-as-an-extension-key': true\n    thinking: {type: enabled, budget_tokens: 42, vendor_data: {pass: nested-private}}\n    enable_thinking: false\n    temperature: 0.2");
    sandbox.config(&yaml);
    let boot = sandbox.boot().await;
    let snapshot = boot.source.snapshot().unwrap();
    assert_eq!(
        snapshot.provider("probe").unwrap().options["extra_body"]["client_secret"],
        "unrelated-private-value"
    );
    let normal = routes(boot.service, Arc::new(Registry));
    sandbox.config(
        yaml.replace(
            "secret-as-an-extension-key': true",
            "secret-as-an-extension-key': .nan",
        ) + "log: not-a-map\n",
    );
    let setup = routes(sandbox.boot().await.service, Arc::new(Registry));
    for router in [normal, setup] {
        let (_, response) = http(&router, "GET", "/api/settings/get", Value::Null).await;
        assert_eq!(
            response["values"]["providers"][0]["extra_body"],
            json!({"thinking":{"type":"enabled","budget_tokens":42},"enable_thinking":false,"temperature":0.2})
        );
        assert_eq!(
            response["secrets"]["providers[0].extra_body"],
            json!({"state":"set","hint":null})
        );
        for secret in [
            "unrelated-private-value",
            "list-member-private",
            "secret-as-an-extension-key",
            "nested-private",
            "synthetic-secret",
        ] {
            assert!(!response.to_string().contains(secret));
        }
    }
}

#[tokio::test]
async fn unknown_model_diagnostics_list_all_matching_call_names_and_problems() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let boot = sandbox.boot().await;
    let original = boot.service.current().unwrap();
    let mut input = "providers:\n".to_owned();
    for i in 0..160 {
        input.push_str(&format!("- {{name: p{i}, base_url: 'http://127.0.0.1:1', api_key: '', models: [{{name: shared, id: model-{i}}}]}}\n"));
    }
    input.push_str("agents:\n");
    for i in 0..220 {
        input.push_str(&format!("- {{name: a{i}, model: shared}}\n"));
    }
    sandbox.config(&input);
    let router = routes(boot.service.clone(), Arc::new(Registry));
    let (_, settings) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    let problems = settings["problems"].as_array().unwrap();
    assert_eq!(problems.len(), 220);
    assert!(
        problems[0]["message"]
            .as_str()
            .unwrap()
            .contains("model-9, …")
    );
    assert!(
        problems[0]["message"]
            .as_str()
            .unwrap()
            .contains("'model-159' (provider 'p159')")
    );
    assert_eq!(problems[219]["path"], "agents[219].model");
    assert!(!boot.service.reload().await.unwrap().ok);
    assert!(Arc::ptr_eq(&original, &boot.service.current().unwrap()));
}

const RELOAD_WIRE: &str = include_str!("fixtures/reload/base-wire.json");

#[derive(Default)]
pub(super) struct ReloadTrace {
    events: std::sync::Mutex<Vec<&'static str>>,
    failures: std::sync::Mutex<std::collections::HashSet<&'static str>>,
    panics: std::sync::Mutex<std::collections::HashSet<&'static str>>,
    pause: std::sync::Mutex<Option<ReloadPause>>,
    sources: std::sync::Mutex<Vec<Arc<RuntimeConfigSource>>>,
}

struct ReloadPause {
    step: &'static str,
    entered: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

impl ReloadTrace {
    pub(super) fn configure_failures(&self, failures: &[&'static str]) {
        *self.failures.lock().unwrap() = failures.iter().copied().collect();
    }

    pub(super) fn take_events(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    pub(super) fn pause_at(
        &self,
        step: &'static str,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered, monitor) = tokio::sync::oneshot::channel();
        let (release, gate) = tokio::sync::oneshot::channel();
        *self.pause.lock().unwrap() = Some(ReloadPause {
            step,
            entered,
            release: gate,
        });
        (monitor, release)
    }

    async fn execute(&self, step: &'static str) -> Result<()> {
        self.events.lock().unwrap().push(step);
        let pause = {
            let mut pause = self.pause.lock().unwrap();
            if pause.as_ref().is_some_and(|pause| pause.step == step) {
                pause.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            pause.entered.send(()).unwrap();
            let _ = pause.release.await;
        }
        assert!(
            !self.panics.lock().unwrap().clone().contains(step),
            "synthetic owner panic"
        );
        if self.failures.lock().unwrap().contains(step) {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                format!("isolated {step} failure"),
            ));
        }
        Ok(())
    }
}

pub(super) struct TraceOwner(pub(super) Arc<ReloadTrace>);
struct TraceHandle {
    name: &'static str,
    trace: Arc<ReloadTrace>,
}

#[async_trait::async_trait]
impl crate::boundary::Shutdown for TraceHandle {
    async fn shutdown(&self) -> Result<()> {
        self.trace.execute(self.name).await
    }
}

#[async_trait::async_trait]
impl RuntimeAssembler for TraceOwner {
    async fn configure_log(&self, level: &str, _stop: &CancellationToken) -> Result<()> {
        assert!(matches!(level, "WARNING" | "INFO" | "ERROR" | "CRITICAL"));
        self.0.execute("log level").await
    }

    async fn assemble(
        &self,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        scope.register(Arc::new(TraceHandle {
            name: "close runtime",
            trace: self.0.clone(),
        }))?;
        let source = candidate.source.clone();
        assert_eq!(
            source.snapshot()?.effective(),
            candidate.snapshot.effective()
        );
        self.0.sources.lock().unwrap().push(source.clone());
        self.0.execute("runtime").await?;
        let router = candidate.config_routes(Arc::new(Registry)).route(
            "/runtime-fixture",
            axum::routing::get(move || {
                let source = source.clone();
                async move {
                    axum::Json(json!({"yolo": source.snapshot().unwrap().effective()["yolo"]}))
                }
            }),
        );
        Ok(PreparedRuntime {
            router,
            reload: Arc::new(TraceOwner(self.0.clone())),
        })
    }

    async fn prepare_background(
        &self,
        candidate: &PendingRuntime,
        _runtime: &PreparedRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<()> {
        assert!(candidate.source.snapshot().is_ok());
        scope.register(Arc::new(TraceHandle {
            name: "close jobs",
            trace: self.0.clone(),
        }))?;
        self.0.execute("background jobs").await
    }
}

#[async_trait::async_trait]
impl OperationalReload for TraceOwner {
    async fn configuration_changed(
        &self,
        config: &Snapshot,
        _stop: &CancellationToken,
    ) -> Result<()> {
        assert!(config.template(None).is_ok());
        self.0.execute("fleet").await
    }

    async fn prepare_providers(
        &self,
        config: Arc<Snapshot>,
        _stop: &CancellationToken,
    ) -> Result<reload::ProviderCommit> {
        self.0.execute("provider").await?;
        let count = config.effective()["providers"].as_array().unwrap().len();
        Ok(Box::new(move || Ok(count)))
    }

    async fn refresh_resources(&self, _stop: &CancellationToken) -> Result<()> {
        self.0.execute("skills & rules").await
    }
}

fn step_status(report: &Value) -> Vec<(&str, bool)> {
    report["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap(),
                entry["ok"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn mounted_reload_wire_matches_base_and_propagates_independent_errors() {
    let expected: Value = serde_json::from_str(RELOAD_WIRE).unwrap();
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['plan.md']}\n");
    sandbox.write("plan.md", "---\nname: plan\n---\nPlan it\n");
    let boot = sandbox.boot().await;
    let service = &boot.service;
    let trace = Arc::new(ReloadTrace::default());
    let startup = service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    assert!(startup.setup_mode_exited);
    assert_eq!(json!(startup.reload), expected["setup_success"]);
    assert_eq!(
        trace.take_events(),
        ["log level", "runtime", "background jobs", "fleet"]
    );
    assert!(
        service
            .install_runtime(Arc::new(TraceOwner(trace.clone())))
            .await
            .is_err()
    );
    assert!(matches!(
        service.access_mode().unwrap(),
        crate::platform::AccessMode::Operational(_)
    ));
    let router = routes(service.clone(), Arc::new(Registry));
    let (_, reload) = http(&router, "POST", "/api/system/reload", json!({})).await;
    assert_eq!(reload, expected["normal"]);
    assert_eq!(
        trace.take_events(),
        ["provider", "fleet", "skills & rules", "log level"]
    );
    let previous = service.current().unwrap();
    assert_eq!(
        previous.expand_prompt("plan", "").as_deref(),
        Some("Plan it")
    );

    for content in [
        "", "null\n", "{}\n", "[]\n", "false\n", "0\n", "0.0\n", "''\n",
    ] {
        sandbox.config(content);
        let (_, reload) = http(&router, "POST", "/api/system/reload", json!({})).await;
        assert_eq!(step_status(&reload), [("config.yaml", false)]);
        assert_eq!(
            reload["results"][0]["detail"],
            format!("Config file is empty: {}", service.config_path().display())
        );
        assert!(Arc::ptr_eq(&previous, &service.current().unwrap()));
        assert!(trace.take_events().is_empty());
    }
    sandbox.config("agents: []\nproviders: []\n");
    let (_, reload) = http(&router, "POST", "/api/system/reload", json!({})).await;
    assert_eq!(
        step_status(&reload),
        step_status(&expected["config_failure"])
    );
    assert!(
        reload["results"][0]["detail"]
            .as_str()
            .unwrap()
            .starts_with("Invalid config:")
    );
    assert!(Arc::ptr_eq(&previous, &service.current().unwrap()));
    assert!(trace.take_events().is_empty());

    sandbox.config(
        MINIMAL.replace("api_key: probe-key", "api_key: fixture-next")
            + "yolo: true\ncommands: {paths: ['~wing-s7-nonexistent-7c491791/*.md']}\n",
    );
    let (_, reload) = http(&router, "POST", "/api/system/reload", json!({})).await;
    assert_eq!(
        step_status(&reload),
        step_status(&expected["command_failure"])
    );
    assert_eq!(
        trace.take_events(),
        ["provider", "fleet", "skills & rules", "log level"]
    );
    let active = service.active_runtime().unwrap().unwrap();
    assert_eq!(active.snapshot.generation(), previous.generation() + 1);
    assert_eq!(
        active.snapshot.provider("probe").unwrap().api_key,
        "fixture-next"
    );
    assert!(active.snapshot.expand_prompt("plan", "").is_none());
    assert_eq!(
        previous.expand_prompt("plan", "").as_deref(),
        Some("Plan it")
    );
    let (_, runtime) = http(&active.router, "GET", "/runtime-fixture", Value::Null).await;
    assert_eq!(runtime["yolo"], true);

    trace.configure_failures(&["fleet", "provider", "skills & rules", "log level"]);
    sandbox.config(MINIMAL.to_owned() + "log: {level: ERROR}\n");
    let reload = service.reload().await.unwrap();
    assert!(!reload.ok);
    assert_eq!(reload.warnings, ["isolated fleet failure"]);
    assert_eq!(
        reload.results[0].detail.as_deref(),
        Some("isolated fleet failure")
    );
    assert_eq!(
        step_status(&json!(reload)),
        [
            ("config.yaml", true),
            ("prompt commands", true),
            ("provider", false),
            ("skills & rules", false),
            ("log level", false)
        ]
    );
    assert_eq!(
        trace.take_events(),
        ["provider", "fleet", "skills & rules", "log level"]
    );
    assert_eq!(
        service.current().unwrap().effective()["log"]["level"],
        "ERROR"
    );
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
    assert_eq!(trace.take_events(), ["close jobs", "close runtime"]);
    assert!(service.active_runtime().unwrap().is_none());
    assert!(service.reload().await.is_err());
}

#[tokio::test]
async fn platform_http_and_websocket_keep_their_admitted_configuration_generation() {
    use axum::{
        Extension,
        extract::Request,
        middleware::{self, Next},
        response::IntoResponse,
        routing::get,
    };
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let sandbox = Sandbox::new();
    let keyed = |model: &str, key: &str| {
        MINIMAL.replace("probe/default", model)
            + &format!("gateway: {{auth: {{enabled: true, keys: [{{key: {key}}}]}}}}\n")
    };
    sandbox.config("gateway: []\n");
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    let policy = crate::platform::RequestPolicy::new(
        "127.0.0.1".into(),
        Vec::new(),
        Arc::new({
            let config = Arc::downgrade(&service);
            move || config.upgrade().ok_or_else(state_error)?.access_mode()
        }),
    );
    let (ws, registry) = crate::platform::ws::new(crate::platform::ws::Dependencies {
        authenticate: policy.ws_authorizer(),
        sessions: None,
        tool_hosts: None,
    });
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let pause = middleware::from_fn({
        let (entered, release) = (entered.clone(), release.clone());
        move |request: Request, next: Next| {
            let (entered, release) = (entered.clone(), release.clone());
            async move {
                if request.headers().contains_key("x-test-pause") {
                    entered.notify_one();
                    release.notified().await;
                }
                next.run(request).await
            }
        }
    });
    let dynamic = Router::new().route(
        "/api/models",
        get(
            |Extension(active): Extension<ActiveRuntime>, request: Request| async move {
                active
                    .router
                    .oneshot(request)
                    .await
                    .unwrap()
                    .into_response()
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let ingress =
        crate::platform::app_router(policy, stop.clone(), vec![dynamic.merge(ws).layer(pause)]);
    let server = tokio::spawn(crate::platform::serve(
        listener,
        service.pin_transport(ingress),
        stop.clone(),
    ));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = format!("http://{address}/api/models");
    let setup = client.get(&url).send().await.unwrap();
    assert_eq!(setup.status(), 503);
    assert!(setup.text().await.unwrap().contains("setup_mode"));
    sandbox.config(keyed("probe/default", "old-key"));
    assert!(
        service
            .install_runtime(Arc::new(TraceOwner(trace)))
            .await
            .unwrap()
            .setup_mode_exited
    );
    let old = tokio::spawn({
        let request = client
            .get(&url)
            .bearer_auth("old-key")
            .header("x-test-pause", "1");
        async move { request.send().await.unwrap() }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    sandbox.config(keyed("probe/new", "new-key"));
    assert!(service.reload().await.unwrap().ok);
    release.notify_one();
    let response = old.await.unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.text().await.unwrap().contains("probe/default"));
    assert_eq!(
        client
            .get(&url)
            .bearer_auth("old-key")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert!(
        client
            .get(&url)
            .bearer_auth("new-key")
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
            .contains("probe/new")
    );

    let ws_url = format!("ws://{address}/ws?client_id=pinned");
    let mut request = ws_url.as_str().into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", "Bearer new-key".parse().unwrap());
    request
        .headers_mut()
        .insert("x-test-pause", "1".parse().unwrap());
    let connect = tokio::spawn(tokio_tungstenite::connect_async(request));
    tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
        .await
        .unwrap();
    sandbox.config(keyed("probe/latest", "latest-key"));
    assert!(service.reload().await.unwrap().ok);
    release.notify_one();
    let (mut socket, response) = connect.await.unwrap().unwrap();
    assert_eq!(response.status(), 101);
    let frame = socket.next().await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["type"],
        "connected"
    );
    drop(socket);
    let mut denied = ws_url.as_str().into_client_request().unwrap();
    denied
        .headers_mut()
        .insert("authorization", "Bearer new-key".parse().unwrap());
    assert!(
        matches!(tokio_tungstenite::connect_async(denied).await, Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 403)
    );
    service.begin_shutdown().unwrap();
    stop.cancel();
    server.await.unwrap().unwrap();
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
    crate::boundary::Shutdown::shutdown(registry.as_ref())
        .await
        .unwrap();
}

fn commit_test_config(path: &Path, content: &str) -> Result<SettingsWrite<usize>> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    file.write_all(content.as_bytes()).unwrap();
    file.as_file().sync_all().unwrap();
    file.persist(path).unwrap();
    Ok(SettingsWrite::Committed {
        value: content.len(),
        fingerprint: Disk::read(path).fingerprint,
    })
}

#[tokio::test]
async fn setup_stops_at_each_failure_then_recovers_while_preserving_published_auth_and_routes() {
    let expected: Value = serde_json::from_str(RELOAD_WIRE).unwrap();
    let sandbox = Sandbox::new();
    sandbox.config("gateway: []\n");
    let boot = sandbox.boot().await;
    let service = &boot.service;
    let trace = Arc::new(ReloadTrace::default());
    let first = service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    assert_eq!(first.reload.results.len(), 1);
    assert!(!first.reload.results[0].ok);
    assert!(trace.take_events().is_empty());
    assert!(service.active_runtime().unwrap().is_none());
    assert!(service.current().is_err());
    assert!(matches!(
        service.access_mode().unwrap(),
        crate::platform::AccessMode::Setup(_)
    ));
    let no_change = service
        .save_and_activate(|_| Ok(SettingsWrite::Unchanged(17_u8)))
        .await
        .unwrap();
    assert_eq!(no_change.value, 17);
    assert!(no_change.activation.is_none());

    let failed = service
        .save_and_activate(|path| {
            commit_test_config(
                path,
                &(MINIMAL.to_owned()
                    + "commands: {paths: ['~wing-s7-nonexistent-7c491791/*.md']}\n"),
            )
        })
        .await
        .unwrap();
    let activation = failed.activation.unwrap();
    assert_eq!(
        step_status(&json!(activation.reload)),
        step_status(&expected["setup_command_failure"])
    );
    assert!(!activation.setup_mode_exited);
    assert_eq!(trace.take_events(), ["log level"]);
    assert!(service.current().is_err());
    assert_eq!(
        fs::metadata(service.config_path()).unwrap().len() as usize,
        failed.value
    );

    for (step, calls) in [
        ("log level", &[("log level")][..]),
        ("runtime", &["log level", "runtime", "close runtime"]),
        (
            "background jobs",
            &[
                "log level",
                "runtime",
                "background jobs",
                "close jobs",
                "close runtime",
            ],
        ),
    ] {
        trace.configure_failures(&[step]);
        let result = service
            .save_and_activate(|path| commit_test_config(path, MINIMAL))
            .await
            .unwrap()
            .activation
            .unwrap();
        assert!(!result.setup_mode_exited);
        assert_eq!(result.reload.results.last().unwrap().name, step);
        assert!(!result.reload.results.last().unwrap().ok);
        assert_eq!(trace.take_events(), calls);
        assert!(service.active_runtime().unwrap().is_none());
        for source in trace.sources.lock().unwrap().iter() {
            assert!(source.snapshot().is_err());
        }
    }

    trace.configure_failures(&[]);
    let (entered, release) = trace.pause_at("background jobs");
    let retry = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .save_and_activate(|path| {
                    commit_test_config(
                        path,
                        &(MINIMAL.to_owned() + "gateway: {auth: {enabled: true}}\n"),
                    )
                })
                .await
                .unwrap()
        }
    });
    entered.await.unwrap();
    assert!(service.current().is_err());
    assert!(service.active_runtime().unwrap().is_none());
    assert!(matches!(
        service.access_mode().unwrap(),
        crate::platform::AccessMode::Setup(_)
    ));
    release.send(()).unwrap();
    let activation = retry.await.unwrap().activation.unwrap();
    assert!(activation.setup_mode_exited);
    assert!(activation.reload.ok);
    assert!(
        activation
            .reload
            .results
            .last()
            .unwrap()
            .detail
            .as_deref()
            .unwrap()
            .contains("keys list is empty")
    );
    assert_eq!(
        trace.take_events(),
        ["log level", "runtime", "background jobs", "fleet"]
    );
    let view = service.active_runtime().unwrap().unwrap();
    assert_eq!(view.snapshot.generation(), 1);
    assert_eq!(
        view.snapshot.effective()["gateway"]["auth"]["enabled"],
        true
    );
    assert!(Arc::ptr_eq(&view.snapshot, &service.current().unwrap()));
    assert_eq!(service.mode().unwrap(), BootMode::Normal);
    assert_eq!(service.setup_detail(), "");
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_runtime_failure_is_visible_and_cleanup_is_retried_before_assembly() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let boot = sandbox.boot().await;
    assert_eq!(boot.mode, BootMode::Normal);
    let trace = Arc::new(ReloadTrace::default());
    trace.configure_failures(&["runtime", "close runtime"]);
    let service = &boot.service;
    let failed = service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    assert!(!failed.setup_mode_exited);
    assert!(failed.reload.warnings[0].contains("cleanup failed"));
    assert_eq!(
        trace.take_events(),
        ["log level", "runtime", "close runtime"]
    );
    let router = routes(service.clone(), Arc::new(Registry));
    let (_, status) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    assert_eq!(status["valid"], false);
    assert_eq!(status["setup_mode"], true);
    assert!(
        status["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("runtime:")
    );
    trace.configure_failures(&[]);
    let retry = service.activate().await.unwrap();
    assert!(retry.setup_mode_exited);
    assert!(retry.reload.ok);
    assert_eq!(
        trace.take_events(),
        [
            "log level",
            "close runtime",
            "runtime",
            "background jobs",
            "fleet"
        ]
    );
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn settings_serialization_survives_disconnect_and_reports_external_replacement() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let boot = sandbox.boot().await;
    let trace = Arc::new(ReloadTrace::default());
    let service = &boot.service;
    service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    let (entered, release) = trace.pause_at("provider");
    let client = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .save_and_activate(|path| {
                    commit_test_config(path, &(MINIMAL.to_owned() + "yolo: true\n"))
                })
                .await
        }
    });
    entered.await.unwrap();
    let mut queued_reload = Box::pin(service.reload());
    assert!(futures_util::poll!(&mut queued_reload).is_pending());
    let mut queued_write = Box::pin(service.save_and_activate(|_| -> Result<SettingsWrite<()>> {
        panic!("a cancelled waiter must not write")
    }));
    assert!(futures_util::poll!(&mut queued_write).is_pending());
    drop(queued_write);
    client.abort();
    assert!(matches!(client.await, Err(error) if error.is_cancelled()));
    let close = crate::boundary::Shutdown::shutdown(service.as_ref());
    tokio::pin!(close);
    assert!(futures_util::poll!(&mut close).is_pending());
    assert!(matches!(queued_reload.await, Err(error) if error.kind == ErrorKind::Unavailable));
    release.send(()).unwrap();
    close.await.unwrap();
    let events = trace.take_events();
    assert!(events.ends_with(&["provider", "close jobs", "close runtime"]));
    assert!(
        fs::read_to_string(service.config_path())
            .unwrap()
            .contains("yolo: true")
    );
    assert!(service.active_runtime().unwrap().is_none());

    let next = sandbox.boot().await;
    let candidate = next
        .service
        .save_and_activate(|path| {
            let applied = commit_test_config(path, MINIMAL)?;
            fs::write(path, MINIMAL.to_owned() + "steer: false\n").unwrap();
            Ok(applied)
        })
        .await
        .unwrap();
    assert_eq!(candidate.value, MINIMAL.len());
    assert!(!candidate.activation.unwrap().reload.ok);
    assert_eq!(next.service.current().unwrap().effective()["yolo"], true);
}

#[tokio::test]
async fn shutdown_never_publishes_a_runtime_still_being_prepared() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    let (entered, release) = trace.pause_at("background jobs");
    let install = tokio::spawn({
        let service = service.clone();
        let trace = trace.clone();
        async move {
            service
                .install_runtime(Arc::new(TraceOwner(trace)))
                .await
                .unwrap()
        }
    });
    entered.await.unwrap();
    assert!(service.active_runtime().unwrap().is_none());
    let shutdown = crate::boundary::Shutdown::shutdown(service.as_ref());
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    let result = install.await.unwrap();
    assert!(!result.setup_mode_exited);
    assert!(!result.reload.ok);
    assert!(service.active_runtime().unwrap().is_none());
    shutdown.await.unwrap();
    assert_eq!(
        trace.take_events(),
        [
            "log level",
            "runtime",
            "background jobs",
            "close jobs",
            "close runtime"
        ]
    );
}

#[tokio::test]
async fn model_recovery_prefers_identity_and_is_independent_of_live_provider() {
    let sandbox = Sandbox::new();
    sandbox.config(PROBE);
    let view = sandbox.boot().await.service.current().unwrap();
    let default = view.select_template(None, None).unwrap().model;
    let selected = view
        .select_template(Some("default"), Some("preview-alt"))
        .unwrap();
    assert_eq!(selected.model.provider_name, "alt");
    assert!(view.select_template(None, Some("upstream-alt")).is_err());
    let changed = view.restore_model(
        Some("preview-alt"),
        Some("probe"),
        Some("older-name"),
        &default,
    );
    assert_eq!(changed.origin, ModelOrigin::Id);
    assert_eq!(changed.binding.display_name.as_deref(), Some("Alternate"));
    let recorded = view.restore_model(
        Some("discontinued"),
        Some("alt"),
        Some("upstream-alt"),
        &default,
    );
    assert_eq!(recorded.origin, ModelOrigin::Recorded);
    assert_eq!(recorded.binding.model_id.as_deref(), Some("preview-alt"));
    assert!(recorded.warning.unwrap().contains("discontinued"));
    let recovered = view.restore_model(None, Some("alt"), Some("older-name"), &default);
    assert_eq!(recovered.origin, ModelOrigin::Recorded);
    assert_eq!(recovered.binding.model_name, "older-name");
    assert_eq!(
        recovered.binding.context_window_tokens,
        default.context_window_tokens
    );
    assert!(recovered.binding.model_id.is_none());
    assert_eq!(recovered.binding.display_name, None);
    let missing = view.restore_model(None, Some("removed"), Some("older-name"), &default);
    assert_eq!(missing.origin, ModelOrigin::Template);
    assert!(missing.warning.unwrap().contains("removed"));
    assert_eq!(
        view.restore_model(None, None, None, &default).origin,
        ModelOrigin::Template
    );
}

#[tokio::test]
async fn resource_discovery_supports_base_delimiters_and_current_invalid_metadata() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL.to_owned() + "commands: {paths: ['commands/*.md']}\n");
    sandbox.write(
        "commands/yaml.md",
        "----  \nname: 17\naliases: [yes, 2, [one, two], {dir: 'quoted'}]\n---\nPrompt\n",
    );
    sandbox.write(
        "commands/json.md",
        "{\n\"name\":\"json\",\"description\":false\n}\nJSON body\n",
    );
    let boot = sandbox.boot().await;
    assert_eq!(
        boot.service
            .expand_prompt("True".into(), String::new())
            .await
            .unwrap()
            .as_deref(),
        Some("Prompt")
    );
    assert_eq!(
        boot.service
            .expand_prompt("json".into(), String::new())
            .await
            .unwrap()
            .as_deref(),
        Some("JSON body")
    );
    for alias in ["['one', 'two']", "{'dir': 'quoted'}"] {
        assert_eq!(
            boot.service
                .expand_prompt(alias.into(), String::new())
                .await
                .unwrap()
                .as_deref(),
            Some("Prompt")
        );
    }
    sandbox.write(
        "commands/json.md",
        "---\nheader without a closing delimiter\n",
    );
    assert_eq!(
        boot.service
            .expand_prompt("json".into(), String::new())
            .await
            .unwrap()
            .as_deref(),
        Some("---\nheader without a closing delimiter")
    );
    sandbox.write("commands/json.md", "---\nname: [\n---\nunreadable header\n");
    assert!(
        boot.service
            .expand_prompt("json".into(), String::new())
            .await
            .unwrap()
            .is_none()
    );
    sandbox.write("rules/[local.md", "Rule contents");
    let resource = boot
        .service
        .load_resources(
            Some("absent/..".into()),
            vec!["~wing-s7-nonexistent-7c491791/*.md".into()],
            vec!["rules/[*.md".into()],
        )
        .await
        .unwrap();
    assert_eq!(resource.rules.len(), 1);
    assert!(resource.rules_prompt.ends_with("Rule contents"));
    assert_eq!(
        resource.rules[0].source.path,
        sandbox
            .root
            .path()
            .join("rules/[local.md")
            .to_str()
            .unwrap()
    );
}

#[tokio::test]
async fn failed_owner_panics_are_contained_and_registered_handles_still_close() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    trace.panics.lock().unwrap().insert("background jobs");
    let activation = service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    assert!(!activation.setup_mode_exited);
    assert!(
        activation
            .reload
            .results
            .last()
            .unwrap()
            .detail
            .as_deref()
            .unwrap()
            .contains("failed unexpectedly")
    );
    assert_eq!(
        trace.take_events(),
        [
            "log level",
            "runtime",
            "background jobs",
            "close jobs",
            "close runtime"
        ]
    );
    trace.panics.lock().unwrap().clear();
    let activation = service.activate().await.unwrap();
    assert!(activation.setup_mode_exited);
    trace.panics.lock().unwrap().insert("provider");
    let reload = service.reload().await.unwrap();
    assert!(!reload.ok);
    assert_eq!(reload.results[2].name, "provider");
    assert!(!reload.results[2].ok);
    assert!(reload.results[3].ok);
    assert!(reload.results[4].ok);
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
}

#[tokio::test]
async fn cancelled_shutdown_retains_the_unfinished_scope_for_a_retry() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    let _ = trace.take_events();
    let (entered, release) = trace.pause_at("close jobs");
    let shutdown = tokio::spawn({
        let service = service.clone();
        async move { crate::boundary::Shutdown::shutdown(service.as_ref()).await }
    });
    entered.await.unwrap();
    shutdown.abort();
    assert!(matches!(shutdown.await, Err(error) if error.is_cancelled()));
    drop(release);
    assert!(service.active_runtime().unwrap().is_none());
    crate::boundary::Shutdown::shutdown(service.as_ref())
        .await
        .unwrap();
    assert_eq!(
        trace.take_events(),
        ["close jobs", "close jobs", "close runtime"]
    );
}

#[tokio::test]
async fn teardown_preserves_dependencies_until_a_failed_owner_is_joined() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    trace.take_events();
    trace.configure_failures(&["close jobs"]);
    let lock = crate::platform::InstanceLock::acquire(&sandbox.paths, "127.0.0.1", 0).unwrap();
    service.begin_shutdown().unwrap();
    let result = service.drain_runtime().await;
    assert!(matches!(result, Err(error) if error.detail.contains("close jobs")));
    assert_eq!(trace.take_events(), ["close jobs"]);
    assert!(service.active_runtime().unwrap().is_none());
    assert!(matches!(
        crate::platform::InstanceLock::acquire(&sandbox.paths, "127.0.0.1", 0),
        Err(crate::platform::LockError::Occupied(_))
    ));
    trace.configure_failures(&[]);
    assert!(service.drain_runtime().await.unwrap().is_none());
    assert_eq!(trace.take_events(), ["close jobs", "close runtime"]);
    drop(lock);
    crate::platform::InstanceLock::acquire(&sandbox.paths, "127.0.0.1", 0).unwrap();
    let weak = Arc::downgrade(&service);
    drop(service);
    assert!(weak.upgrade().is_none());
}

struct FlushAfterJoin(Arc<ReloadTrace>);
struct DrainedJobs(Arc<ReloadTrace>);

#[async_trait::async_trait]
impl RuntimeDrain for DrainedJobs {
    async fn drain(&self) -> Result<Option<GatewayError>> {
        self.0.execute("joined jobs").await?;
        Ok(Some(GatewayError::new(
            ErrorKind::Unavailable,
            "late fsync failed",
        )))
    }
}

#[async_trait::async_trait]
impl RuntimeAssembler for FlushAfterJoin {
    async fn configure_log(&self, level: &str, stop: &CancellationToken) -> Result<()> {
        TraceOwner(self.0.clone()).configure_log(level, stop).await
    }
    async fn assemble(
        &self,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        TraceOwner(self.0.clone()).assemble(candidate, scope).await
    }
    async fn prepare_background(
        &self,
        _: &PendingRuntime,
        _: &PreparedRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<()> {
        scope.register_drain(Arc::new(DrainedJobs(self.0.clone())))
    }
}

#[tokio::test]
async fn drained_flush_failure_is_visible_and_does_not_retain_dependencies() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(FlushAfterJoin(trace.clone())))
        .await
        .unwrap();
    trace.take_events();
    let warning = service.drain_runtime().await.unwrap().unwrap();
    assert!(warning.detail.contains("late fsync failed"));
    assert_eq!(trace.take_events(), ["joined jobs", "close runtime"]);
    assert!(service.drain_runtime().await.unwrap().is_none());
}

#[tokio::test]
async fn drained_flush_failure_survives_a_dependency_retry_and_cancelled_wait() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(FlushAfterJoin(trace.clone())))
        .await
        .unwrap();
    trace.take_events();
    trace.configure_failures(&["close runtime"]);
    let pending = service.drain_runtime().await.unwrap_err();
    assert!(pending.detail.contains("close runtime"));
    assert_eq!(trace.take_events(), ["joined jobs", "close runtime"]);
    trace.configure_failures(&[]);
    let (entered, release) = trace.pause_at("close runtime");
    let requested = tokio::spawn({
        let service = service.clone();
        async move { service.drain_runtime().await }
    });
    entered.await.unwrap();
    requested.abort();
    assert!(requested.await.unwrap_err().is_cancelled());
    drop(release);
    let warning = service.drain_runtime().await.unwrap().unwrap();
    assert!(warning.detail.contains("late fsync failed"));
    assert_eq!(trace.take_events(), ["close runtime", "close runtime"]);
    assert!(service.drain_runtime().await.unwrap().is_none());
}

#[tokio::test]
async fn cancellation_between_assembly_and_background_skips_preparation() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    let (entered, release) = trace.pause_at("runtime");
    let install = tokio::spawn({
        let service = service.clone();
        let trace = trace.clone();
        async move {
            service
                .install_runtime(Arc::new(TraceOwner(trace)))
                .await
                .unwrap()
        }
    });
    entered.await.unwrap();
    service.begin_shutdown().unwrap();
    let shutdown = service.drain_runtime();
    tokio::pin!(shutdown);
    assert!(futures_util::poll!(&mut shutdown).is_pending());
    release.send(()).unwrap();
    let activation = install.await.unwrap();
    assert!(!activation.setup_mode_exited);
    assert_eq!(
        activation.reload.results.last().unwrap().name,
        "background jobs"
    );
    assert!(!activation.reload.results.last().unwrap().ok);
    assert_eq!(
        trace.take_events(),
        ["log level", "runtime", "close runtime"]
    );
    shutdown.await.unwrap();
}

struct GatedOwner {
    trace: Arc<ReloadTrace>,
    service: std::sync::Weak<ConfigService>,
    path: PathBuf,
    started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    written: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

#[derive(Default)]
struct JoinFixture(tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>);

#[async_trait::async_trait]
impl crate::boundary::Shutdown for JoinFixture {
    async fn shutdown(&self) -> Result<()> {
        if let Some(task) = self.0.lock().await.take() {
            task.await.unwrap();
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl RuntimeAssembler for GatedOwner {
    async fn configure_log(&self, level: &str, stop: &CancellationToken) -> Result<()> {
        TraceOwner(self.trace.clone())
            .configure_log(level, stop)
            .await
    }
    async fn assemble(
        &self,
        candidate: &PendingRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<PreparedRuntime> {
        TraceOwner(self.trace.clone())
            .assemble(candidate, scope)
            .await
    }
    async fn prepare_background(
        &self,
        _: &PendingRuntime,
        _: &PreparedRuntime,
        scope: &mut RuntimeScope,
    ) -> Result<()> {
        let join = Arc::new(JoinFixture::default());
        scope.register(join.clone())?;
        let (gate, service, path) = (scope.gate(), self.service.clone(), self.path.clone());
        let started = self.started.lock().unwrap().take().unwrap();
        let written = self.written.lock().unwrap().take().unwrap();
        *join.0.lock().await = Some(tokio::spawn(async move {
            started.send(()).unwrap();
            if gate.wait().await.is_ok() {
                let service = service.upgrade().unwrap();
                let view = service.active_runtime().unwrap().unwrap();
                assert_eq!(
                    view.snapshot.effective()["gateway"]["auth"]["enabled"],
                    true
                );
                assert!(matches!(
                    service.access_mode().unwrap(),
                    crate::platform::AccessMode::Operational(_)
                ));
                tokio::fs::write(path, b"published").await.unwrap();
                written.send(()).unwrap();
            }
        }));
        self.trace.execute("background jobs").await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn staged_background_can_do_real_work_only_after_publication() {
    for fail in [true, false] {
        let sandbox = Sandbox::new();
        sandbox.config(MINIMAL.to_owned() + "gateway: {auth: {enabled: true}}\n");
        let service = sandbox.boot().await.service;
        let trace = Arc::new(ReloadTrace::default());
        if fail {
            trace.configure_failures(&["background jobs"]);
        }
        let marker = sandbox.root.path().join("first-job-marker");
        let (started, waiting) = tokio::sync::oneshot::channel();
        let (written, finished) = tokio::sync::oneshot::channel();
        let owner = Arc::new(GatedOwner {
            trace: trace.clone(),
            service: Arc::downgrade(&service),
            path: marker.clone(),
            started: std::sync::Mutex::new(Some(started)),
            written: std::sync::Mutex::new(Some(written)),
        });
        let (entered, release) = trace.pause_at("background jobs");
        let install = tokio::spawn({
            let service = service.clone();
            async move { service.install_runtime(owner).await.unwrap() }
        });
        entered.await.unwrap();
        waiting.await.unwrap();
        assert!(!marker.exists());
        assert!(service.active_runtime().unwrap().is_none());
        release.send(()).unwrap();
        let activated = install.await.unwrap();
        assert_eq!(activated.setup_mode_exited, !fail);
        if fail {
            assert!(finished.await.is_err());
            assert!(!marker.exists());
        } else {
            finished.await.unwrap();
            assert_eq!(fs::read(&marker).unwrap(), b"published");
        }
        service.drain_runtime().await.unwrap();
    }
}

#[tokio::test]
async fn settings_event_completes_after_disconnect_in_publish_order() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    trace.configure_failures(&["provider"]);
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (entered, observed) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let first = tokio::spawn({
        let service = service.clone();
        let events = events.clone();
        async move {
            service
                .save_and_activate_with(
                    |path| commit_test_config(path, &(MINIMAL.to_owned() + "yolo: true\n")),
                    move |_, fingerprint, activation| {
                        Box::pin(async move {
                            assert!(!activation.reload.ok);
                            entered.send(()).unwrap();
                            wait.await.unwrap();
                            events.lock().unwrap().push(fingerprint.to_owned());
                            Ok(())
                        })
                    },
                )
                .await
        }
    });
    observed.await.unwrap();
    let first_fingerprint = Disk::read(service.config_path()).fingerprint;
    first.abort();
    assert!(matches!(first.await, Err(error) if error.is_cancelled()));
    trace.configure_failures(&[]);
    let approval = events.clone();
    let (wrote, written) = tokio::sync::oneshot::channel();
    let second = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .save_and_activate_with(
                    move |path| {
                        let saved =
                            commit_test_config(path, &(MINIMAL.to_owned() + "steer: false\n"))?;
                        wrote.send(()).unwrap();
                        Ok(saved)
                    },
                    move |_, fingerprint, activation| {
                        Box::pin(async move {
                            assert!(activation.reload.ok);
                            approval.lock().unwrap().push(fingerprint.to_owned());
                            Ok(())
                        })
                    },
                )
                .await
                .unwrap()
        }
    });
    written.await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while service.current().unwrap().effective()["steer"] != false {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(events.lock().unwrap().is_empty());
    assert!(!second.is_finished());
    release.send(()).unwrap();
    let second = second.await.unwrap();
    assert!(second.publication_error.is_none());
    let second_fingerprint = Disk::read(service.config_path()).fingerprint;
    assert_eq!(
        *events.lock().unwrap(),
        [first_fingerprint, second_fingerprint]
    );
    let failed_event = service
        .save_and_activate_with(
            |path| commit_test_config(path, MINIMAL),
            |_, _, _| {
                Box::pin(async {
                    Err(GatewayError::new(ErrorKind::Overloaded, "event inbox full"))
                })
            },
        )
        .await
        .unwrap();
    assert!(failed_event.activation.unwrap().reload.ok);
    assert!(
        failed_event
            .publication_error
            .unwrap()
            .detail
            .contains("event inbox full")
    );
    service.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn unchanged_disk_can_retry_setup_without_emitting_a_commit_event() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    trace.configure_failures(&["runtime"]);
    let denied = service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    assert!(!denied.setup_mode_exited);
    trace.configure_failures(&[]);
    let first = Disk::read(service.config_path()).fingerprint;
    let retry = service
        .save_and_activate_with(
            move |_| {
                Ok(SettingsWrite::Retry {
                    value: 7,
                    fingerprint: first,
                })
            },
            |_, _, _| Box::pin(async { panic!("no write requires no commit event") }),
        )
        .await
        .unwrap();
    assert_eq!(retry.value, 7);
    assert!(retry.activation.unwrap().setup_mode_exited);
    service.drain_runtime().await.unwrap();
}

#[tokio::test]
async fn startup_consumes_the_parsed_boot_configuration_and_source_follows_reload() {
    let sandbox = Sandbox::new();
    sandbox.config(PROBE.to_owned() + "commands: {paths: ['plan.md']}\n");
    sandbox.write("plan.md", "---\nname: plan\n---\nOriginal plan\n");
    sandbox.write("rule.md", "test workspace rule");
    let boot = sandbox.boot().await;
    let startup = boot.bind_endpoint(None, None).unwrap();
    let original = boot.service.current().unwrap();
    sandbox.config("gateway: []\n");
    let trace = Arc::new(ReloadTrace::default());
    let service = boot.service;
    assert!(
        service
            .install_runtime(Arc::new(TraceOwner(trace.clone())))
            .await
            .unwrap()
            .reload
            .ok
    );
    assert!(Arc::ptr_eq(&original, &service.current().unwrap()));
    assert_eq!(
        service.current().unwrap().effective()["gateway"]["port"],
        startup.port
    );
    let source = trace.sources.lock().unwrap().last().unwrap().clone();
    sandbox.write("plan.md", "---\nname: plan\n---\nCurrent plan\n");
    assert_eq!(
        source
            .expand_prompt("plan".into(), String::new())
            .await
            .unwrap()
            .as_deref(),
        Some("Current plan")
    );
    let resources = source
        .load_resources(None, Vec::new(), vec!["rule.md".into()])
        .await
        .unwrap();
    assert_eq!(resources.rules.len(), 1);
    let resumed = source.current().unwrap();
    let fallback = resumed.select_template(None, None).unwrap().model;
    assert_eq!(
        resumed
            .restore_model(Some("preview-alt"), None, None, &fallback)
            .binding
            .provider_name,
        "alt"
    );
    sandbox.config(MINIMAL);
    assert!(service.reload().await.unwrap().ok);
    let reloaded = source.current().unwrap();
    assert!(Arc::ptr_eq(&reloaded, &service.current().unwrap()));
    assert!(reloaded.model("preview-alt").is_err());
    assert_eq!(
        reloaded
            .restore_model(
                Some("preview-alt"),
                Some("alt"),
                Some("upstream-alt"),
                &fallback
            )
            .origin,
        ModelOrigin::Template
    );
    service.drain_runtime().await.unwrap();
    assert!(source.current().is_err());
    assert!(
        source
            .load_resources(None, Vec::new(), Vec::new())
            .await
            .is_err()
    );
    let weak = Arc::downgrade(&service);
    drop(boot.source);
    drop(service);
    assert!(weak.upgrade().is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn dangling_workspace_symlink_is_followed_before_parent_components() {
    use std::os::unix::fs::symlink;
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    sandbox.write("target/rules.md", "target rule");
    sandbox.write("rules.md", "different rule");
    symlink("target/absent", sandbox.root.path().join("alias")).unwrap();
    let service = sandbox.boot().await.service;
    for workspace in [
        PathBuf::from("alias/.."),
        sandbox.root.path().join("alias/.."),
    ] {
        let resources = service
            .load_resources(Some(workspace), vec![], vec!["rules.md".into()])
            .await
            .unwrap();
        let path = sandbox.root.path().join("target/rules.md");
        assert_eq!(resources.rules[0].source.path, path.to_str().unwrap());
        assert_eq!(
            resources.system_prompt("base", "append"),
            format!("base\n\nappend\n\n{}\n\ntarget rule", path.display())
        );
    }
    symlink("cycle", sandbox.root.path().join("cycle")).unwrap();
    assert!(
        service
            .load_resources(Some("cycle".into()), vec![], vec![])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn normal_and_setup_auth_warning_wire_matches_actual_base() {
    let expected: Value = serde_json::from_str(RELOAD_WIRE).unwrap();
    for setup in [true, false] {
        let sandbox = Sandbox::new();
        sandbox.config(if setup { "gateway: []\n" } else { MINIMAL });
        let service = sandbox.boot().await.service;
        let trace = Arc::new(ReloadTrace::default());
        service
            .install_runtime(Arc::new(TraceOwner(trace)))
            .await
            .unwrap();
        let saved = service
            .save_and_activate(|path| {
                commit_test_config(
                    path,
                    &(MINIMAL.to_owned()
                        + "gateway: {auth: {enabled: true, keys: []}}\nlog: {level: CRITICAL}\n"),
                )
            })
            .await
            .unwrap();
        let applied = saved.activation.unwrap();
        let key = if setup {
            "setup_auth_lockout_settings"
        } else {
            "normal_auth_lockout_settings"
        };
        assert_eq!(
            json!({"reload": applied.reload, "warnings": applied.reload.warnings}),
            expected[key]
        );
        assert_eq!(applied.setup_mode_exited, setup);
        service.drain_runtime().await.unwrap();
    }
}

#[tokio::test]
async fn resolve_keeps_the_full_utf8_prompt_with_rule_paths_and_separators() {
    const LIMIT: usize = 4 * 1024 * 1024;
    const FILE_LIMIT: usize = 256 * 1024;
    let sandbox = Sandbox::new();
    let config = MINIMAL.replace(
        "- name: one\n",
        "- name: one\n  system_prompt: 基\n  rules: [rule-*.md]\n",
    );
    sandbox.config(config);
    let mut expected = "基\n\n补".to_owned();
    for index in 0..16 {
        let name = format!("rule-{index:02}.md");
        expected.push_str("\n\n");
        expected.push_str(&name);
        expected.push_str("\n\n");
        let length = if index == 15 {
            LIMIT - expected.len()
        } else {
            FILE_LIMIT
        };
        let text = "界".repeat(length / 3) + &"x".repeat(length % 3);
        expected.push_str(&text);
        sandbox.write(&name, text);
    }
    assert_eq!(expected.len(), LIMIT);
    let service = sandbox.boot().await.service;
    let router = routes(service, Arc::new(Registry));
    let path = "/api/agent/resolve";
    let (status, preview) = http(
        &router,
        "POST",
        path,
        json!({"agent":{"append_system_prompt":"  补 \n"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["system_prompt"].as_str(), Some(expected.as_str()));
    let (status, preview) = http(
        &router,
        "POST",
        path,
        json!({"agent":{"append_system_prompt":"  补a \n"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(preview["system_prompt"], expected.replacen("补", "补a", 1));
}

#[tokio::test]
async fn resolve_uses_the_last_accepted_provider_generation_and_requested_model_catalog() {
    let sandbox = Sandbox::new();
    let original = MINIMAL.replace(
        "api_key: probe-key",
        "api_key: probe-key\n  extra_body: {enable_thinking: false}\n  reasoning_effort: low",
    );
    sandbox.config(&original);
    let service = sandbox.boot().await.service;
    let trace = Arc::new(ReloadTrace::default());
    service
        .install_runtime(Arc::new(TraceOwner(trace.clone())))
        .await
        .unwrap();
    let router = service.pin_transport(routes(service.clone(), Arc::new(Registry)));
    let path = "/api/agent/resolve";
    let candidate = original
        .replace("38441/v1", "38442/v2?key=private-query#private-fragment")
        .replace("probe/default", "new/model")
        .replace("enable_thinking: false", "enable_thinking: true")
        .replace("reasoning_effort: low", "reasoning_effort: high");
    sandbox.config(candidate);
    trace.configure_failures(&["provider"]);
    assert!(!service.activate().await.unwrap().reload.ok);
    let (status, retained) = http(&router, "POST", path, Value::Object(Document::new())).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(retained["model"], "new/model");
    assert_eq!(retained["api_url"], "http://127.0.0.1:38441/v1");
    assert_eq!(retained["thinking"], false);
    assert_eq!(retained["reasoning_effort"], "low");
    trace.configure_failures(&[]);
    assert!(service.activate().await.unwrap().reload.ok);
    let (status, accepted) = http(&router, "POST", path, json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(accepted["api_url"], "http://127.0.0.1:38442/v2");
    assert_eq!(accepted["thinking"], true);
    assert_eq!(accepted["reasoning_effort"], "high");
    assert!(!accepted.to_string().contains("private"));
    service.drain_runtime().await.unwrap();
}

#[test]
fn shared_tool_selection_and_yolo_keep_base_precedence() {
    let refs = |values: &[&str]| {
        values
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>()
    };
    let template = refs(&["Read", "absent.Remote"]);
    let names =
        |tools: Vec<ToolDefinition>| tools.into_iter().map(|tool| tool.name).collect::<Vec<_>>();
    assert_eq!(
        names(select_agent_tools(&Registry, &template, None).unwrap()),
        ["Read"]
    );
    assert_eq!(
        names(select_agent_tools(&Registry, &template, Some(&refs(&["Bash"]))).unwrap()),
        ["Bash"]
    );
    assert!(
        select_agent_tools(&Registry, &template, Some(&[]))
            .unwrap()
            .is_empty()
    );
    assert!(
        select_agent_tools(&Registry, &template, Some(&refs(&["absent.Remote"])))
            .unwrap_err()
            .detail
            .contains("cannot resolve")
    );
    assert!(
        select_agent_tools(&Registry, &refs(&["Read", "Read"]), Some(&[]))
            .unwrap_err()
            .detail
            .contains("LLM name collision")
    );
    let mut effective = Disk::parse(MINIMAL.as_bytes(), String::new())
        .effective
        .unwrap();
    effective.insert("yolo".into(), json!(true));
    let snapshot = Snapshot::new(effective, Commands::default(), 1);
    assert!(snapshot.effective_yolo(None, None));
    assert!(!snapshot.effective_yolo(Some(false), None));
    assert!(!snapshot.effective_yolo(Some(true), Some(false)));
    assert!(snapshot.effective_yolo(Some(false), Some(true)));
}

#[tokio::test]
async fn rules_with_extremely_long_literal_paths_reach_the_os_without_stack_recursion() {
    let sandbox = Sandbox::new();
    sandbox.config(MINIMAL);
    let service = sandbox.boot().await.service;
    let path = "dir/".repeat(30_000) + "rule.md";
    assert!(
        service
            .load_resources(None, Vec::new(), vec![path])
            .await
            .unwrap()
            .rules
            .is_empty()
    );
}

#[tokio::test]
async fn settings_preserve_diagnostics_for_long_keys_with_common_prefixes() {
    let sandbox = Sandbox::new();
    let prefix = "same".repeat(150);
    let first = format!("{prefix}a");
    let second = format!("{prefix}b");
    sandbox.config(format!(
        "{MINIMAL}fleet:\n  hosts:\n    {first}: {{port: []}}\n    {second}: {{port: []}}\n"
    ));
    let router = routes(sandbox.boot().await.service, Arc::new(Registry));
    let (_, status) = http(&router, "GET", "/api/settings/status", Value::Null).await;
    let paths = status["problems"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|problem| problem["path"].as_str())
        .collect::<Vec<_>>();
    assert!(
        paths.contains(&format!("fleet.hosts.{first}.port").as_str()),
        "{paths:?}"
    );
    assert!(
        paths.contains(&format!("fleet.hosts.{second}.port").as_str()),
        "{paths:?}"
    );
}
