//! 会话血缘的 CLI 端到端：真 `wing` 二进制 + 进程内假网关（不联网、不碰用户 `~/.wing`）。
//!
//! 判据是**网关实际收到的请求体**与**命令的读回输出**（协议面，不是内部状态）：
//!
//! - `wing -p`（stdio，编排器主力路径，即 agent 的 Bash 里跑的那条）遇到 `WING_SESSION_ID`
//!   时，创建请求带上它；
//! - `wing new` / `wing run` 请求带上它，且 `--json` 输出 = **读回**的 parent；
//! - 环境里没有它（用户自己的 shell）= 根会话（请求不带字段、输出 null）；
//! - 同一个 env 还让 `wing run` 与 stdio 在发送请求里**报告发送方**
//!   （`origin_session_id`，普通发送与回答 ask 同一条规则）：正文一个字节都不改，
//!   回执里 `prompt` 与 `attribution` 分开说。
//!
//! 假网关复用 [`acp_harness::gateway`]（自包含），这里只补它依赖的两个最小 fixture；
//! 子进程的环境设置走共享底座 [`e2e::wing_command`]（root shell 是缺省，要父会话就显式叠加）。

mod acp_harness {
    use std::time::Duration;

    use serde_json::Value;
    use serde_json::json;

    // 假网关自包含（`acp_harness/gateway.rs`）；本 crate 只用其中一部分 API
    // （列表 / 创建 / 记录），其余归 acp_e2e 的场景。
    #[path = "gateway.rs"]
    #[allow(dead_code)]
    pub mod gateway;

    /// 条件轮询（有界超时）——原版在 `acp_harness/mod.rs`（捆着 ACP 客户端依赖）。
    pub async fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = probe() {
                return value;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待超时：{what}（假网关没收到预期请求？）"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 事件帧补元数据（原版 fixture 的最小复制；`gateway.rs` 的推帧路径要用）。
    pub fn wing_event(session_id: &str, mut frame: Value) -> Value {
        frame["session_id"] = json!(session_id);
        frame["created_at"] = json!("2026-01-01T00:00:00+00:00");
        frame["request_id"] = json!("req-e2e");
        frame
    }
}

use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

// 共享 CLI 底座（子进程环境设置的唯一一份）；本文件不 `mod common`（那会把渲染基线
// harness 一起编进来），按路径单独 include。
#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use acp_harness::gateway::FakeGateway;
use acp_harness::gateway::RecordedRequest;

static HOME_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 全新 `$WING_HOME`（Drop 清理），`core/config.yaml` 指向假网关。
struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(port: u16) -> Self {
        let seq = HOME_SEQ.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("wing-lineage-e2e-{}-{seq}", std::process::id()));
        std::fs::create_dir_all(path.join("core")).expect("create temp WING_HOME");
        std::fs::write(
            path.join("core").join("config.yaml"),
            format!("gateway:\n  host: 127.0.0.1\n  port: {port}\n"),
        )
        .expect("write gateway config into the temp WING_HOME");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 起一个 `wing`（真二进制）并保持子进程活着（stdio 用例要随后 kill 它）。
fn spawn_wing(home: &Path, args: &[&str], parent_env: Option<&str>) -> tokio::process::Child {
    let mut command = e2e::wing_command(args, home);
    if let Some(parent) = parent_env {
        command.env("WING_SESSION_ID", parent);
    }
    command.spawn().expect("spawn wing")
}

/// 等一条 `/api/session/send` 并取出请求体（发送方归属断言看的就是它）。
async fn wait_send(gateway: &FakeGateway) -> serde_json::Value {
    let send: RecordedRequest = gateway
        .wait_request("session/send", |request| {
            request.path == "/api/session/send"
        })
        .await;
    send.body.expect("send 请求体")
}

/// 等一条创建请求并取出请求体。
async fn wait_create(gateway: &FakeGateway) -> serde_json::Value {
    let create: RecordedRequest = gateway
        .wait_request("session/create", |request| {
            request.path == "/api/session/create"
        })
        .await;
    create.body.expect("create 请求体")
}

/// `wing -p`（stdio）：agent 的 Bash 里跑的那条路径。
#[tokio::test(flavor = "multi_thread")]
async fn stdio_records_the_env_parent_on_create() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut child = spawn_wing(
        home.path(),
        &["-p", "hi", "--output-format", "json"],
        Some("20261015-211837-sched"),
    );

    let body = wait_create(&gateway).await;
    assert_eq!(body["parent_session_id"], "20261015-211837-sched");

    let _ = child.kill().await;
}

/// 环境里没有 `WING_SESSION_ID`（用户自己的 shell）→ 根会话：请求不带字段。
#[tokio::test(flavor = "multi_thread")]
async fn stdio_without_the_env_sends_no_parent() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    let mut child = spawn_wing(home.path(), &["-p", "hi", "--output-format", "json"], None);

    let body = wait_create(&gateway).await;
    assert!(
        body.get("parent_session_id").is_none(),
        "根会话不得凭空长出父：{body}"
    );

    let _ = child.kill().await;
}

/// `wing new --json`：请求带上，输出 = 读回的 parent；无 env 时输出 null。
#[tokio::test(flavor = "multi_thread")]
async fn wing_new_reports_the_recorded_parent() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let child = spawn_wing(home.path(), &["new", "--json"], Some("sched"));
    let output = child.wait_with_output().await.expect("wing new exits");
    assert!(output.status.success(), "{output:?}");
    let body = wait_create(&gateway).await;
    assert_eq!(body["parent_session_id"], "sched");
    let printed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("wing new --json prints JSON");
    assert_eq!(printed["parent_session_id"], "sched");

    // 用户自己的 shell：根会话（读回 null，不带字段）。
    let child = spawn_wing(home.path(), &["new", "--json"], None);
    let output = child.wait_with_output().await.expect("wing new exits");
    let printed: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    assert!(printed["parent_session_id"].is_null(), "{printed}");
}

/// `wing run --json`：请求带上，输出 = 读回的 parent。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_reports_the_recorded_parent() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let child = spawn_wing(
        home.path(),
        &["run", "-p", "task for the team", "--json"],
        Some("sched"),
    );
    let output = child.wait_with_output().await.expect("wing run exits");
    assert!(output.status.success(), "{output:?}");
    let body = wait_create(&gateway).await;
    assert_eq!(body["parent_session_id"], "sched");
    let printed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("wing run --json prints JSON");
    assert_eq!(printed["parent_session_id"], "sched");
}

/// `wing run` 报告发送方（事实）：`/api/session/send` 带 `origin_session_id`，
/// **正文一个字节都不改**；回执把「请求了什么」与「声明了谁发的」分开说。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_reports_the_origin_without_touching_the_body() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let (code, stdout, stderr) = e2e::run_wing_with_env(
        &["run", "-p", "task for the team", "--json"],
        home.path(),
        &[("WING_SESSION_ID", "sched")],
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");

    let sent = wait_send(&gateway).await;
    assert_eq!(sent["content"], "task for the team", "正文原样，不加前缀");
    assert_eq!(sent["origin_session_id"], "sched");
    let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
    assert_eq!(printed["prompt"], "task for the team");
    assert_eq!(printed["attribution"], "sched");
}

/// `-r` 续跑（回报上级）同样报告：归属在「新建 / 恢复」的分支之后算。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_resuming_a_session_reports_the_origin() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let (code, stdout, stderr) = e2e::run_wing_with_env(
        &["run", "-p", "dispatch", "--json"],
        home.path(),
        &[("WING_SESSION_ID", "child")],
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let created: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
    let parent = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let (code, stdout, stderr) = e2e::run_wing_with_env(
        &[
            "run",
            "-r",
            parent.as_str(),
            "-p",
            "done: all green",
            "--json",
        ],
        home.path(),
        &[("WING_SESSION_ID", "child")],
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");

    let sent = gateway
        .wait_request("report back to the parent", |request| {
            request.path == "/api/session/send"
                && request.body.as_ref().is_some_and(|body| {
                    body["content"]
                        .as_str()
                        .is_some_and(|content| content.contains("done: all green"))
                })
        })
        .await;
    let body = sent.body.expect("send 请求体");
    assert_eq!(body["session_id"], parent.as_str());
    assert_eq!(body["content"], "done: all green");
    assert_eq!(body["origin_session_id"], "child");
    let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
    assert_eq!(printed["attribution"], "child");
}

/// 回答 ask（`--tool-call-id`）时，答复正文、路由 ID 和发送方分别上报。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_answering_an_ask_reports_origin() {
    for (caller, expected_origin) in [
        ("sched", Some("sched")),
        (" sched ", Some(" sched ")),
        ("caller\u{200d}session", None),
    ] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        gateway.add_resumable("asking", None);

        let (code, stdout, stderr) = e2e::run_wing_with_env(
            &[
                "run",
                "-r",
                "asking",
                "--tool-call-id",
                "call_abc",
                "-p",
                "y",
                "--json",
            ],
            home.path(),
            &[("WING_SESSION_ID", caller)],
        )
        .await;
        assert_eq!(code, 0, "stderr: {stderr}");

        let sent = wait_send(&gateway).await;
        assert_eq!(sent["session_id"], "asking");
        assert_eq!(sent["content"], "y", "答复正文一个字节都不动");
        assert_eq!(sent["tool_call_id"], "call_abc");
        let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        let expected = expected_origin.map(serde_json::Value::from);
        assert_eq!(sent.get("origin_session_id"), expected.as_ref());
        assert_eq!(printed.get("attribution"), expected.as_ref());
        assert_eq!(printed["prompt"], "y");
    }
}

/// 普通发送与回答 ask 同一条规则：caller 的**精确** ID（会话 id 合法地可含空格）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_normal_send_preserves_the_exact_caller_id() {
    for caller in [" child ", " "] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        gateway.add_resumable("target", None);

        let (code, stdout, stderr) = e2e::run_wing_with_env(
            &["run", "-r", "target", "-p", "agent input", "--json"],
            home.path(),
            &[("WING_SESSION_ID", caller)],
        )
        .await;
        assert_eq!(code, 0, "stderr: {stderr}");

        let sent = wait_send(&gateway).await;
        assert_eq!(sent["content"], "agent input");
        assert_eq!(sent["origin_session_id"], caller);
        let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        assert_eq!(printed["attribution"], caller);
    }
}

/// stdio（`wing -p`）与 `wing run` 共用发送方声明：普通发送与定向答复都报 caller。
#[tokio::test(flavor = "multi_thread")]
async fn stdio_sends_report_the_caller_like_wing_run() {
    for tool_call_id in [None, Some("call_abc")] {
        let gateway = FakeGateway::start();
        let home = TempHome::new(gateway.port());
        gateway.add_resumable("asking", None);

        let mut args = vec!["-r", "asking", "-p", "y", "--output-format", "json"];
        if let Some(id) = tool_call_id {
            args.extend(["--tool-call-id", id]);
        }
        let mut child = spawn_wing(home.path(), &args, Some("sched"));

        let sent = wait_send(&gateway).await;
        assert_eq!(sent["session_id"], "asking");
        assert_eq!(sent["content"], "y");
        assert_eq!(sent["origin_session_id"], "sched");
        assert_eq!(
            sent.get("tool_call_id").and_then(|v| v.as_str()),
            tool_call_id
        );

        let _ = child.kill().await;
    }
}

/// 用户自己的 shell（没有 `WING_SESSION_ID`）→ 什么都不声明；文本输出也没有归属行。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_outside_an_agent_shell_declares_no_origin() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let (code, stdout, stderr) =
        e2e::run_wing_with_env(&["run", "-p", "task", "--json"], home.path(), &[]).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let sent = wait_send(&gateway).await;
    assert_eq!(sent["content"], "task");
    assert!(sent.get("origin_session_id").is_none(), "{sent}");
    let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
    assert!(printed.get("attribution").is_none(), "{printed}");

    let (code, stdout, stderr) =
        e2e::run_wing_with_env(&["run", "-p", "task"], home.path(), &[]).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(!stdout.contains("attributed:"), "{stdout}");
}

/// 非法的 `WING_SESSION_ID` 被卫生闸门丢弃 → 按根 shell 处理：不声明来源。
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_caller_env_declares_no_origin() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    for bad in [
        "a/b".to_string(),         // 路径分隔符
        "line\nbreak".to_string(), // 控制字符
        ".hidden".to_string(),     // 点开头（存储的点命名空间）
        "x".repeat(129),           // 超过 128 字节
    ] {
        let (code, stdout, stderr) = e2e::run_wing_with_env(
            &["run", "-p", "task", "--json"],
            home.path(),
            &[("WING_SESSION_ID", bad.as_str())],
        )
        .await;
        assert_eq!(code, 0, "stderr: {stderr}");
        let printed: serde_json::Value = serde_json::from_str(stdout.trim()).expect("JSON");
        assert!(
            printed.get("attribution").is_none(),
            "{bad:?} 必须被丢弃：{printed}"
        );
    }
    for request in gateway.requests() {
        if request.path == "/api/session/send" {
            let body = request.body.expect("send 请求体");
            assert_eq!(body["content"], "task", "{body}");
            assert!(body.get("origin_session_id").is_none(), "{body}");
        }
    }
}

/// 文本输出：`attributed:  from <sid>` 紧贴在 `prompt:` 之上。
#[tokio::test(flavor = "multi_thread")]
async fn wing_run_text_receipt_prints_the_attribution_line() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let (code, stdout, stderr) = e2e::run_wing_with_env(
        &["run", "-p", "task"],
        home.path(),
        &[("WING_SESSION_ID", "sched")],
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");

    let attributed = stdout
        .lines()
        .position(|line| line == "attributed:  from sched")
        .unwrap_or_else(|| panic!("缺归属行：{stdout}"));
    let prompt = stdout
        .lines()
        .position(|line| line.starts_with("prompt:"))
        .unwrap_or_else(|| panic!("缺 prompt 行：{stdout}"));
    assert_eq!(
        attributed + 1,
        prompt,
        "归属行要紧贴在 prompt 之上：{stdout}"
    );
}

/// `wing info`：有父显示 `parent:` 行；根会话不显示。
///
/// `wait_create` 之外还要等 info 帧准备好——创建与 `wing info` 是两条进程，第一条
/// 先落地（`wing new` 退出即已创建），所以这里串行跑。
#[tokio::test(flavor = "multi_thread")]
async fn wing_info_shows_the_parent_line() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());

    let child = spawn_wing(home.path(), &["new", "--json"], Some("sched"));
    let output = child.wait_with_output().await.expect("wing new exits");
    assert!(output.status.success(), "{output:?}");
    let created: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let child = spawn_wing(home.path(), &["info", &session_id], None);
    let output = child.wait_with_output().await.expect("wing info exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("parent:              sched"), "{stdout}");

    // 根会话：没有 parent 行（缺席即根，不写空行）。
    let child = spawn_wing(home.path(), &["new", "--json"], None);
    let output = child.wait_with_output().await.expect("wing new exits");
    let root: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let root_id = root["session_id"].as_str().expect("session id").to_string();

    let child = spawn_wing(home.path(), &["info", &root_id], None);
    let output = child.wait_with_output().await.expect("wing info exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(!stdout.contains("parent:"), "{stdout}");
}

/// `wing ps --parent`：查询串带上参数，且 CLI 只列直接子（含 inactive；不含孙）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_filters_by_parent() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row("sched", None, "working"),
        row("kid", Some("sched"), "inactive"),
        row("grandkid", Some("kid"), "idle"),
    ]);

    let child = spawn_wing(home.path(), &["ps", "--parent", "sched", "--json"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&output.stdout).expect("wing ps --json prints JSON");
    let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(ids, ["kid"], "只列直接子（inactive 也要在）：{rows:?}");

    // client 参数本身：假网关不看它，但请求必须带上。
    let list = gateway
        .wait_request("session/list", |request| {
            request.path == "/api/session/list"
        })
        .await;
    assert_eq!(
        list.query.as_deref(),
        Some("parent=sched"),
        "查询串必须带 ?parent="
    );
}

/// `wing ps --tree`：子会话挂在创建者下面（前缀进 SESSION ID 列）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_tree_draws_the_forest() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row("sched", None, "working"),
        row("kid", Some("sched"), "idle"),
    ]);

    let child = spawn_wing(home.path(), &["ps", "--tree", "--all"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("└─ kid"), "{stdout}");
    // 根行没有前缀。
    assert!(stdout.contains("┃ sched"), "{stdout}");
}

/// `wing ps` 的人类默认输出：一行一个任务 **+ 一行一个活跃的 sub**，idle 的后代折进
/// `SUB` 列，行尾说明两条展开出口。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_default_lists_tasks_and_active_subs() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row_with(
            "sched",
            None,
            "working",
            &["pin"],
            "2026-10-15T21:00:00.000000",
        ),
        row_with("quiet", None, "idle", &[], "2026-10-15T20:00:00.000000"),
        row_with(
            "kid-asking",
            Some("sched"),
            "waiting",
            &[],
            "2026-10-15T21:10:00.000000",
        ),
        row_with(
            "kid-working",
            Some("sched"),
            "working",
            &[],
            "2026-10-15T21:20:00.000000",
        ),
        // 未 pin 的 inactive 根：默认视图不显示（`--all` 才列）。
        row_with("gone", None, "inactive", &[], "2026-10-15T19:00:00.000000"),
    ]);

    let child = spawn_wing(home.path(), &["ps"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");

    // inactive 且未 pin 的根默认不显示；任务行 + 活跃的 sub 各自成行。
    assert!(stdout.contains("sched"), "{stdout}");
    assert!(stdout.contains("quiet"), "{stdout}");
    assert!(
        !stdout.contains("gone"),
        "inactive 且未 pin：不显示：{stdout}"
    );
    assert!(stdout.contains("↳ kid-asking"), "活跃的 sub 成行：{stdout}");
    assert!(stdout.contains("↳ kid-working"), "{stdout}");

    // SUB：2 个后代，其中 1 个在等、1 个在干活。
    assert!(stdout.contains("SUB"), "{stdout}");
    assert!(stdout.contains("2 ?1 ●1"), "{stdout}");

    // 行尾汇总：任务数 / sub 数 + 两条出口。
    let summary = stdout.lines().last().expect("summary line");
    assert!(
        summary.starts_with("2 tasks · 2 subs"),
        "汇总行：{summary}\n{stdout}"
    );
    assert!(
        summary.contains("--parent") && summary.contains("--tree"),
        "两条出口：{summary}"
    );
    // 汇总行在表格之后（它是最后一行，且不是框线）。
    assert!(!summary.starts_with('┗'), "{summary}");
}

/// 会话 shell（`WING_SESSION_ID`）里：无框线、第一行是读者自己（`->you`）、
/// 然后是自己派发的活跃 sub，再是其他的活跃。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_in_a_session_shell_prints_the_reader_first() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row_with("me", None, "idle", &[], "2026-10-15T20:00:00.000000"),
        row_with(
            "my-kid",
            Some("me"),
            "working",
            &[],
            "2026-10-15T21:00:00.000000",
        ),
        row_with("other", None, "working", &[], "2026-10-15T21:10:00.000000"),
    ]);

    let child = spawn_wing(home.path(), &["ps"], Some("me"));
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");

    // 没有框线（框线字符一个都不该出现）。
    for glyph in ["┏", "┓", "┗", "┛", "┃", "│", "━"] {
        assert!(
            !stdout.contains(glyph),
            "agent shell 不画框线（{glyph}）：{stdout}"
        );
    }
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(lines[0].starts_with("SESSION ID"), "{stdout}");
    // 第一行数据是自己，带箭头；第二行是自己派发的活跃 sub；再是别的活跃会话。
    assert!(lines[1].starts_with("me"), "{stdout}");
    assert!(lines[1].contains("->you"), "{stdout}");
    assert!(lines[2].contains("↳ my-kid"), "{stdout}");
    assert!(lines[3].contains("other"), "{stdout}");
}

/// `--json` 是数据面：`--tree` 不改变它的行集与字段。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_json_ignores_the_human_modes() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row("sched", None, "working"),
        row("kid", Some("sched"), "idle"),
        row("grandkid", Some("kid"), "waiting"),
    ]);

    let mut printed: Vec<Vec<serde_json::Value>> = Vec::new();
    for extra in [&[][..], &["--tree"][..]] {
        let mut args = vec!["ps", "--json"];
        args.extend_from_slice(extra);
        let child = spawn_wing(home.path(), &args, None);
        let output = child.wait_with_output().await.expect("wing ps exits");
        assert!(output.status.success(), "{output:?}");
        printed.push(serde_json::from_slice(&output.stdout).expect("JSON rows"));
    }
    assert_eq!(printed[0], printed[1], "--tree 不影响 --json");
    let ids: Vec<&str> = printed[0]
        .iter()
        .filter_map(|row| row["id"].as_str())
        .collect();
    assert_eq!(ids.len(), 3, "行集不变：{ids:?}");
    assert!(
        printed[0][0].get("parent_session_id").is_some(),
        "血缘只加一个键：{:?}",
        printed[0][0]
    );
}

/// `--parent` = 一层往下：只列直接子；行集是子集，所以既没有行尾汇总、也没有
/// `SUB` 列（同一条判据：逐行 rollup 会把不在这一层的孙辈也数进来）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_parent_lists_children_without_a_rollup() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row("sched", None, "working"),
        row_with(
            "kid",
            Some("sched"),
            "working",
            &[],
            "2026-10-15T21:00:00.000000",
        ),
        row_with(
            "grandkid",
            Some("kid"),
            "waiting",
            &[],
            "2026-10-15T21:10:00.000000",
        ),
    ]);

    let child = spawn_wing(home.path(), &["ps", "--parent", "sched"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("kid"), "{stdout}");
    assert!(!stdout.contains("sched"), "父自己不在子层：{stdout}");
    assert!(!stdout.contains("grandkid"), "孙是第三层：{stdout}");
    assert!(!stdout.contains("SUB"), "子层不给 rollup：{stdout}");
    assert!(!stdout.contains("1 ?1"), "不数屏外的孙辈：{stdout}");
    // 子层的行集不是「根层」：汇总行不打（否则数字把屏幕上已有的行也算进去）。
    assert!(!stdout.contains("`--parent <sid>`"), "{stdout}");

    // 现代网关只回直接子（`?parent=` 过滤在网关侧）：行集相同，没有后代可折。
    gateway.set_sessions(vec![row("kid", Some("sched"), "working")]);
    let child = spawn_wing(home.path(), &["ps", "--parent", "sched"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("kid"), "{stdout}");
    assert!(!stdout.contains("SUB"), "没有后代就没有列：{stdout}");
    assert!(!stdout.contains("`--parent <sid>`"), "{stdout}");
}

/// `--tag` 是标签子集（不是一层）：命中的行逐行列出（任意深度，不折叠），
/// **不带 `SUB` 列**（行集是子集，逐行 rollup 会把不在屏上的后代也数进来——与不打
/// 行尾汇总是同一条判据）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_tag_lists_every_match_without_folding() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![
        row_with(
            "sched",
            None,
            "working",
            &["task=a"],
            "2026-10-15T21:00:00.000000",
        ),
        row_with(
            "kid-a",
            Some("sched"),
            "idle",
            &["task=a"],
            "2026-10-15T21:05:00.000000",
        ),
        row_with(
            "grandkid",
            Some("kid-a"),
            "waiting",
            &[],
            "2026-10-15T21:10:00.000000",
        ),
        row_with(
            "other",
            None,
            "idle",
            &["task=b"],
            "2026-10-15T20:00:00.000000",
        ),
    ]);

    let child = spawn_wing(home.path(), &["ps", "--tag", "task=a"], None);
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");

    // 父与子都被打标 → 两行都列（标签穿过血缘，不折叠）。
    assert!(stdout.contains("sched"), "{stdout}");
    assert!(stdout.contains("kid-a"), "{stdout}");
    assert!(!stdout.contains("grandkid"), "未打标签的孙不列：{stdout}");
    assert!(!stdout.contains("other"), "{stdout}");
    // 收窄视图不给 rollup：否则 sched 数 2、kid-a 数 1（同一个孙被数两遍）会同屏出现。
    assert!(!stdout.contains("SUB"), "标签子集没有 SUB 列：{stdout}");
    assert!(!stdout.contains("?1"), "不数屏外的后代：{stdout}");
    // 行集不是一层 → 不打汇总行。
    assert!(!stdout.contains("`--parent <sid>`"), "{stdout}");
}

/// 坏掉的 `WING_SESSION_ID`：形状按「在会话的 shell 里」走（无框线），但没有能用的
/// id ⇒ 没有读者那一行、没有 `->you`。两个问题刻意分开（见 `cmd::common`）。
#[tokio::test(flavor = "multi_thread")]
async fn wing_ps_with_a_malformed_env_keeps_the_shape_without_a_reader_row() {
    let gateway = FakeGateway::start();
    let home = TempHome::new(gateway.port());
    gateway.set_sessions(vec![row("live", None, "idle")]);

    let child = spawn_wing(home.path(), &["ps"], Some("bad/value"));
    let output = child.wait_with_output().await.expect("wing ps exits");
    let stdout = String::from_utf8(output.stdout).expect("utf-8 stdout");
    assert!(output.status.success(), "{stdout}");
    assert!(!stdout.contains('┏'), "形状仍在场即无框：{stdout}");
    assert!(stdout.starts_with("SESSION ID"), "{stdout}");
    assert!(
        !stdout.contains("->you"),
        "没有能用的 id 就没有读者行：{stdout}"
    );
    assert!(stdout.contains("live"), "{stdout}");
}

/// 一行 `/api/session/list` 会话（只给血缘相关的字段）。
fn row(id: &str, parent: Option<&str>, status: &str) -> serde_json::Value {
    row_with(id, parent, status, &[], "2026-10-15T21:00:00.000000")
}

/// 同上，带标签与最后交互时间（pin / subs 的素材）。
fn row_with(
    id: &str,
    parent: Option<&str>,
    status: &str,
    tags: &[&str],
    last_interaction: &str,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": id,
        "created_at": null,
        "template_name": "default",
        "workspace": null,
        "parent_session_id": parent,
        "last_interaction": last_interaction,
        "status": status,
        "tags": tags,
        "tag_meta": {},
        "model_id": null,
        "model_name": null,
        "provider_name": null,
        "model_display_name": null,
    })
}
