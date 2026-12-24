use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::body::{Body, to_bytes};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinHandle,
    time::timeout,
};

use crate::boundary::{
    Document,
    config::ModelBinding,
    message::RequestContext,
    model::ToolCall,
    tools::{Ask, ToolEvent, ToolEvents, ToolFeedback},
};

use super::{
    host::tests::{
        Fixture, channel, finish, json_response, queued, registration, reply, request, response,
    },
    *,
};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct CallPorts {
    answer: Option<&'static str>,
    facts: Mutex<Vec<Document>>,
    hints: Mutex<Vec<String>>,
    entered: Notify,
    gate: Option<Semaphore>,
}

#[async_trait]
impl ToolFeedback for CallPorts {
    async fn ask(&self, _: Ask, _: &CancellationToken) -> Result<String> {
        Ok(self.answer.expect("unexpected Ask").into())
    }

    fn interruption_hint(&self, _: &str, hint: String) {
        self.hints.lock().unwrap().push(hint);
    }
}

#[async_trait]
impl ToolEvents for CallPorts {
    async fn emit(&self, event: ToolEvent) -> Result<()> {
        if let ToolEvent::Fact { kind, fields } = event {
            assert_eq!(kind, "diff_content");
            self.entered.notify_one();
            if let Some(gate) = &self.gate {
                gate.acquire().await.unwrap().forget();
            }
            self.facts.lock().unwrap().push(fields);
        }
        Ok(())
    }
}

pub(super) fn bound_request(tools: &Tools, reference: &str, arguments: Value) -> ToolRequest {
    let definition = tools.resolve(reference).unwrap();
    let ports = Arc::new(CallPorts::default());
    ToolRequest {
        context: RequestContext {
            session_id: "sid".into(),
            request_id: "request".into(),
            client_id: None,
        },
        call: ToolCall {
            id: "model-call".into(),
            name: definition.effective_llm_name().into(),
            arguments: arguments.as_object().unwrap().clone(),
            arguments_error: None,
        },
        definition,
        workspace: None,
        model: ModelBinding {
            model_id: None,
            model_name: "test-model".into(),
            provider_name: "test-provider".into(),
            display_name: None,
            vision: false,
            context_window_tokens: 1_000,
            keep_recent_tokens: 100,
        },
        yolo: true,
        files: None,
        memory: None,
        feedback: ports.clone(),
        events: ports,
    }
}

fn launch(
    tools: &Arc<Tools>,
    request: ToolRequest,
    cancel: CancellationToken,
) -> JoinHandle<Result<ToolOutput>> {
    let tools = tools.clone();
    tokio::spawn(async move {
        let executor: &dyn ToolExecutor = tools.as_ref();
        executor.execute(request, cancel).await
    })
}

async fn register(f: &Fixture, namespace: &str, specs: Value) {
    let result = json_response(&f.router, registration(Some(namespace), specs), 200).await;
    assert_eq!(result["ok"], true);
}

#[tokio::test]
async fn shared_registry_routes_and_real_workspace_tools() {
    let (f, tools) = Fixture::integrated();
    let executor: &dyn ToolExecutor = tools.as_ref();
    let hosts: &dyn ToolHosts = tools.as_ref();
    let listed = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 200).await;
    let listed = listed["tools"].as_array().unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|item| item["ref"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "AskUserQuestion",
            "Bash",
            "Edit",
            "Glob",
            "Grep",
            "MemoryQuery",
            "MemoryWrite",
            "Read",
            "ReadImage",
            "TodoWrite",
            "Write"
        ]
    );
    for item in listed {
        let name = item["ref"].as_str().unwrap();
        let plain = executor.resolve(name).unwrap();
        let qualified = executor.resolve(&format!("default.{name}")).unwrap();
        assert_eq!(
            (plain.name.as_str(), plain.effective_llm_name()),
            (qualified.name.as_str(), qualified.effective_llm_name())
        );
        assert_eq!(item["description"], plain.description);
    }
    for invalid in ["", ".Read", "default.", "unknown.Read"] {
        assert_eq!(
            executor.resolve(invalid).unwrap_err().kind,
            ErrorKind::NotFound
        );
    }
    let (writer, mut queue) = channel(2);
    hosts.attach("a.sdk", writer).unwrap();
    register(
        &f,
        "a.sdk",
        json!({"tools":[{"name":"Write"},{"name":"Echo","llm_name":"SdkEcho"}]}),
    )
    .await;
    let listing = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 200).await;
    assert_eq!(listing["tools"][0]["ref"], "a.sdk.Echo");
    assert_eq!(listing["tools"][0]["llm_name"], "SdkEcho");
    assert_eq!(listing["tools"][1]["ref"], "a.sdk.Write");
    let remote = executor.resolve("a.sdk.Write").unwrap();
    let builtin = executor.resolve("Write").unwrap();
    let echo = executor.resolve("a.sdk.Echo").unwrap();
    assert!(validate_selection(&[builtin.clone(), echo]).is_ok());
    assert_eq!(
        validate_selection(&[builtin, remote]).unwrap_err().detail,
        "LLM name collision: 'Write' is claimed by both Write and a.sdk.Write"
    );

    let mut remote_write = bound_request(
        &tools,
        "a.sdk.Write",
        json!({"path":"bad-local.txt","content":"must stay remote"}),
    );
    remote_write.workspace = Some(f.workspace().into());
    let result = launch(&tools, remote_write, CancellationToken::new());
    let (write, receipt) = queued(&mut queue).await;
    assert_eq!(write.call.name, "Write");
    assert_eq!(write.call.arguments["path"], "bad-local.txt");
    receipt.send(Ok(())).unwrap();
    hosts
        .complete("a.sdk", reply(&write, "from remote", false))
        .unwrap();
    assert_eq!(finish(result).await.unwrap().content, "from remote");
    assert!(!f.workspace().join("bad-local.txt").exists());

    let ports = Arc::new(CallPorts::default());
    for (name, args) in [
        (
            "default.Write",
            json!({"path":"nested/data.txt","content":"first line\nsecond line\n"}),
        ),
        (
            "Edit",
            json!({"path":"nested/data.txt","old_string":"second", "new_string":"updated"}),
        ),
    ] {
        let mut request = bound_request(&tools, name, args);
        request.workspace = Some(f.workspace().into());
        request.events = ports.clone();
        request.feedback = ports.clone();
        let result = executor
            .execute(request, CancellationToken::new())
            .await
            .unwrap();
        assert!(result.success, "{}", result.content);
    }
    let mut read = bound_request(&tools, "Read", json!({"path":"nested/data.txt"}));
    read.workspace = Some(f.workspace().into());
    let result = executor
        .execute(read, CancellationToken::new())
        .await
        .unwrap();
    assert!(result.success && result.content.ends_with("first line\nupdated line"));
    let path = f.workspace().join("nested/data.txt");
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", path.to_str().unwrap())
        .finish();
    let actual = response(
        &f.router,
        request(
            "GET",
            &format!("/api/workspace/read?{query}"),
            Body::empty(),
        ),
    )
    .await;
    assert_eq!(actual.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(actual.into_body(), 1024).await.unwrap(),
        "first line\nupdated line\n"
    );
    let facts = ports.facts.lock().unwrap();
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[0]["new_text"], "first line\nsecond line\n");
    assert_eq!(facts[1]["new_text"], "first line\nupdated line");
}

#[tokio::test]
async fn malformed_or_stale_requests_never_fall_back_to_local_tools() {
    let (f, tools) = Fixture::integrated();
    let token = CancellationToken::new();
    let args = json!({"path":"late.txt", "content":"no local writes"});
    let (writer, mut queue) = channel(2);
    tools.attach("a.sdk", writer).unwrap();
    register(&f, "a.sdk", json!({"tools":[{"name":"Write"}]})).await;
    for reference in ["Write", "a.sdk.Write"] {
        let mut invalid = bound_request(&tools, reference, args.clone());
        invalid.workspace = Some(f.workspace().into());
        invalid.call.arguments_error = Some("unclosed object".into());
        let failed = tools.execute(invalid, token.clone()).await.unwrap();
        assert!(!failed.success && failed.content.contains("unclosed object"));
        let mut mismatch = bound_request(&tools, reference, args.clone());
        mismatch.workspace = Some(f.workspace().into());
        mismatch.call.name = "Read".into();
        let failed = tools.execute(mismatch, token.clone()).await.unwrap();
        assert!(!failed.success && failed.content.contains("permission"));
    }
    for (namespace, name, description) in [
        ("", "Write", false),
        ("default", "default.Write", false),
        ("default", "Write", true),
        ("missing", "Write", false),
    ] {
        let mut request = bound_request(&tools, "Write", args.clone());
        request.workspace = Some(f.workspace().into());
        request.definition.namespace = namespace.into();
        request.definition.name = name.into();
        if description {
            request.definition.description = "different definition".into();
        }
        let failed = tools.execute(request, token.clone()).await.unwrap();
        assert!(!failed.success, "{}", failed.content);
    }
    let mut stale = bound_request(&tools, "a.sdk.Write", args.clone());
    stale.workspace = Some(f.workspace().into());
    assert!(queue.try_recv().is_err());
    tools.detach("a.sdk", "transport closed");
    let failed = tools.execute(stale, token.clone()).await.unwrap();
    assert!(!failed.success && failed.content.contains("not connected"));
    let invalid = bound_request(&tools, "Write", json!({"path":"late.txt","content":12}));
    let failed = tools.execute(invalid, token.clone()).await.unwrap();
    assert!(!failed.success && failed.content.contains("content"));
    let mut pre_cancelled = bound_request(&tools, "Write", args);
    pre_cancelled.workspace = Some(f.workspace().into());
    token.cancel();
    assert_eq!(
        tools
            .execute(pre_cancelled, token)
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Cancelled
    );
    assert!(!f.workspace().join("late.txt").exists());
}

#[tokio::test]
async fn generation_bound_connection_cannot_complete_or_detach_replacement() {
    let (f, tools) = Fixture::integrated();
    let (writer, _) = channel(1);
    let old = tools.attach_connection("sdk", writer).unwrap();
    register(
        &f,
        "sdk",
        json!({"tools":[{"name":"Echo","llm_name":"SdkEcho"}]}),
    )
    .await;
    let stale = bound_request(&tools, "sdk.Echo", json!({}));
    tools.detach("sdk", "old connection disconnected");
    let (writer, mut queue) = channel(1);
    let current = tools.attach_connection("sdk", writer).unwrap();
    register(
        &f,
        "sdk",
        json!({"tools":[{"name":"Echo","llm_name":"SdkEcho", "description":"changed"}]}),
    )
    .await;
    let result = tools
        .execute(stale, CancellationToken::new())
        .await
        .unwrap();
    assert!(!result.success && result.content.contains("no longer registered"));
    assert!(queue.try_recv().is_err());
    let bound = bound_request(&tools, "sdk.Echo", json!({"immutable":[1,null]}));
    let mut invocation = launch(&tools, bound, CancellationToken::new());
    let (write, receipt) = queued(&mut queue).await;
    assert_eq!(write.call.arguments["immutable"], json!([1, null]));
    assert_eq!(
        old.complete(reply(&write, "stale", false))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    old.detach("late close");
    current.complete(reply(&write, "current", false)).unwrap();
    assert!(futures_util::poll!(&mut invocation).is_pending());
    receipt.send(Ok(())).unwrap();
    let result = finish(invocation).await.unwrap();
    assert!(result.success && result.content == "current");
    current.detach("socket closed");
    assert!(tools.resolve("sdk.Echo").is_err());
    let list = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 200).await;
    assert!(
        list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|definition| definition["namespace"] == "default")
    );
}

#[tokio::test]
async fn combined_shutdown_cancels_remote_and_new_work_but_waits_for_committed_fact() {
    let (f, tools) = Fixture::integrated();
    let (writer, mut queue) = channel(8);
    let connection = tools.attach_connection("sdk", writer.clone()).unwrap();
    register(&f, "sdk", json!({"tools":[{"name":"Echo"}]})).await;
    let remote = |args| bound_request(&tools, "sdk.Echo", args);

    let reject = launch(&tools, remote(json!({})), CancellationToken::new());
    let (_, receipt) = queued(&mut queue).await;
    receipt
        .send(Err(GatewayError::new(
            ErrorKind::Unavailable,
            "writer failure",
        )))
        .unwrap();
    let result = finish(reject).await.unwrap();
    assert!(!result.success && result.content.contains("writer failure"));

    let cancel = CancellationToken::new();
    let interrupted = launch(&tools, remote(json!({})), cancel.clone());
    let (write, receipt) = queued(&mut queue).await;
    cancel.cancel();
    assert_eq!(
        finish(interrupted).await.err().unwrap().kind,
        ErrorKind::Cancelled
    );
    assert!(write.cancel.is_cancelled() && receipt.send(Ok(())).is_err());

    let waiting = launch(&tools, remote(json!({})), CancellationToken::new());
    let (write, receipt) = queued(&mut queue).await;
    receipt.send(Ok(())).unwrap();
    let ports = Arc::new(CallPorts {
        gate: Some(Semaphore::new(0)),
        ..CallPorts::default()
    });
    let mut write_file = bound_request(
        &tools,
        "Write",
        json!({"path":"committed.txt", "content":"settle this"}),
    );
    write_file.workspace = Some(f.workspace().into());
    write_file.feedback = ports.clone();
    write_file.events = ports.clone();
    let committed = launch(&tools, write_file, CancellationToken::new());
    timeout(WAIT, ports.entered.notified()).await.unwrap();
    assert_eq!(
        tokio::fs::read(f.workspace().join("committed.txt"))
            .await
            .unwrap(),
        b"settle this"
    );

    let closing = tools.shutdown();
    tokio::pin!(closing);
    assert!(futures_util::poll!(&mut closing).is_pending());
    let result = finish(waiting).await.unwrap();
    assert!(!result.success && result.content.contains("gateway shutting down"));
    assert!(write.cancel.is_cancelled());
    assert_eq!(
        connection
            .complete(reply(&write, "too late", false))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        tools
            .complete("sdk", reply(&write, "too late", false))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        tools.attach("sdk-again", writer.clone()).unwrap_err().kind,
        ErrorKind::Unavailable
    );
    assert!(
        matches!(tools.attach_connection("sdk-again", writer), Err(error) if error.kind == ErrorKind::Unavailable)
    );
    let stopped = json_response(&f.router, request("GET", "/api/tools", Body::empty()), 503).await;
    assert_eq!(stopped["error"], "service_unavailable");
    let mut late = bound_request(&tools, "Write", json!({"path":"late.txt","content":"late"}));
    late.workspace = Some(f.workspace().into());
    assert_eq!(
        tools
            .execute(late, CancellationToken::new())
            .await
            .err()
            .unwrap()
            .kind,
        ErrorKind::Unavailable
    );
    assert!(!f.workspace().join("late.txt").exists());
    assert!(futures_util::poll!(&mut closing).is_pending());
    ports.gate.as_ref().unwrap().add_permits(1);
    assert!(finish(committed).await.unwrap().success);
    timeout(WAIT, closing).await.unwrap().unwrap();
    assert_eq!(ports.facts.lock().unwrap()[0]["new_text"], "settle this");
    assert!(ports.hints.lock().unwrap()[0].contains("already committed"));
    tools.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn session_yolo_requires_owner_confirmation_through_same_dispatch_checks() {
    #[derive(Default)]
    struct Permission(Mutex<Vec<String>>);

    #[async_trait]
    impl SessionYolo for Permission {
        async fn enable(&self, context: &RequestContext, _: &CancellationToken) -> Result<()> {
            self.0.lock().unwrap().push(context.session_id.clone());
            Ok(())
        }
    }

    let (f, tools) = Fixture::integrated();
    let owner = Arc::new(Permission::default());
    let feedback = Arc::new(CallPorts {
        answer: Some("Dangerous command: yolo"),
        ..CallPorts::default()
    });
    let bash = |name: &str| {
        let mut request = bound_request(
            &tools,
            "Bash",
            json!({"command":format!("printf authorized > {name}")}),
        );
        request.workspace = Some(f.workspace().into());
        request.yolo = false;
        request.feedback = feedback.clone();
        request
    };
    let missing = tools
        .execute(bash("denied"), CancellationToken::new())
        .await;
    assert_eq!(missing.err().unwrap().kind, ErrorKind::Unavailable);
    assert!(!f.workspace().join("denied").exists());
    let mut invalid = bash("invalid");
    invalid.definition.namespace = "unknown".into();
    let result = tools
        .execute_with_session_yolo(invalid, CancellationToken::new(), owner.clone())
        .await
        .unwrap();
    assert!(!result.success);
    assert!(owner.0.lock().unwrap().is_empty() && !f.workspace().join("invalid").exists());
    let output = tools
        .execute_with_session_yolo(bash("authorized"), CancellationToken::new(), owner.clone())
        .await
        .unwrap();
    assert!(output.success);
    assert_eq!(*owner.0.lock().unwrap(), ["sid"]);
    assert_eq!(
        tokio::fs::read(f.workspace().join("authorized"))
            .await
            .unwrap(),
        b"authorized"
    );
}

#[cfg(unix)]
struct BashPorts {
    supports_timing: bool,
    answer: &'static str,
    entered_ask: Notify,
    approval: Semaphore,
    notices: Mutex<Vec<Document>>,
    started: Notify,
}

#[cfg(unix)]
impl BashPorts {
    fn new(supports_timing: bool, answer: &'static str) -> Arc<Self> {
        Arc::new(Self {
            supports_timing,
            answer,
            entered_ask: Notify::new(),
            approval: Semaphore::new(0),
            notices: Mutex::default(),
            started: Notify::new(),
        })
    }
}

#[cfg(unix)]
#[async_trait]
impl ToolFeedback for BashPorts {
    async fn ask(&self, ask: Ask, cancel: &CancellationToken) -> Result<String> {
        assert_eq!(ask.tool_call_id, "model-call");
        self.entered_ask.notify_one();
        tokio::select! {
            () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "feedback cancelled")),
            permit = self.approval.acquire() => {
                permit.unwrap().forget();
                Ok(self.answer.into())
            }
        }
    }

    fn interruption_hint(&self, _: &str, _: String) {}
}

#[cfg(unix)]
#[async_trait]
impl ToolEvents for BashPorts {
    async fn emit(&self, event: ToolEvent) -> Result<()> {
        let ToolEvent::Notice { kind, fields } = event else {
            panic!("unexpected Bash fact");
        };
        if kind == "notice" {
            return Ok(());
        }
        assert_eq!(kind, "tool_execution_timing");
        let running = fields["timing"]["running"] == true;
        self.notices.lock().unwrap().push(fields);
        if !self.supports_timing {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "unsupported tool event",
            ));
        }
        if running {
            self.started.notify_one();
        }
        Ok(())
    }
}

#[cfg(unix)]
fn timed_bash(tools: &Tools, f: &Fixture, ports: &Arc<BashPorts>, command: &str) -> ToolRequest {
    let mut request = bound_request(tools, "Bash", json!({"command": command, "timeout": 30}));
    request.workspace = Some(f.workspace().into());
    request.yolo = false;
    request.feedback = ports.clone();
    request.events = ports.clone();
    request
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timing_constructor_preserves_approval_and_process_results() {
    for enabled in [false, true] {
        let (f, tools) = Fixture::integrated_with(|config, spills| {
            if enabled {
                new(config, spills)
            } else {
                let builtins = builtin::Builtins::new(config.clone(), spills);
                Ok(assemble(config, builtins))
            }
        });
        let deny = BashPorts::new(enabled, "Dangerous command: n");
        let blocked = timed_bash(&tools, &f, &deny, "printf denied > rejected.txt");
        let denied = launch(&tools, blocked, CancellationToken::new());
        timeout(WAIT, deny.entered_ask.notified()).await.unwrap();
        assert!(deny.notices.lock().unwrap().is_empty());
        deny.approval.add_permits(1);
        let denied = finish(denied).await.unwrap();
        assert!(!denied.success && denied.content.contains("rejected by user"));
        assert!(!f.workspace().join("rejected.txt").exists());
        assert!(deny.notices.lock().unwrap().is_empty());

        let allow = BashPorts::new(enabled, "Dangerous command: y");
        let approved = timed_bash(
            &tools,
            &f,
            &allow,
            "printf spawned > approved.txt; sleep 0.06; printf actual-output; exit 7",
        );
        let run = launch(&tools, approved, CancellationToken::new());
        timeout(WAIT, allow.entered_ask.notified()).await.unwrap();
        assert!(!f.workspace().join("approved.txt").exists());
        assert!(allow.notices.lock().unwrap().is_empty());
        if enabled {
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(!f.workspace().join("approved.txt").exists());
            assert!(allow.notices.lock().unwrap().is_empty());
        }
        let released = std::time::Instant::now();
        allow.approval.add_permits(1);
        let output = finish(run).await.unwrap();
        let since_approval = released.elapsed().as_millis();
        assert!(!output.success && output.content.contains("[exit code: 7 |"));
        assert!(output.content.contains("actual-output"));
        assert_eq!(
            std::fs::read(f.workspace().join("approved.txt")).unwrap(),
            b"spawned"
        );
        {
            let notices = allow.notices.lock().unwrap();
            if enabled {
                let [started, ended] = notices.as_slice() else {
                    panic!("expected start and settlement")
                };
                assert_eq!(started["tool_call_id"], "model-call");
                assert_eq!(ended["tool_call_id"], started["tool_call_id"]);
                assert_eq!(
                    started["timing"],
                    json!({"running":true,"elapsed_ms":0,"timeout_secs":30.0})
                );
                assert_eq!(ended["timing"]["running"], false);
                assert_eq!(ended["timing"]["timeout_secs"], 30.0);
                let elapsed = u128::from(ended["timing"]["elapsed_ms"].as_u64().unwrap());
                assert!(elapsed >= 50);
                assert!(
                    elapsed <= since_approval + 1,
                    "reported {elapsed} ms after approval {since_approval} ms ago"
                );
            } else {
                assert!(notices.is_empty());
            }
        }
        tools.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timing_cancellation_waits_for_real_process_cleanup() {
    let (f, tools) = Fixture::integrated_with(new_with_bash_timing);
    let ports = BashPorts::new(true, "Dangerous command: y");
    let request = timed_bash(
        &tools,
        &f,
        &ports,
        "printf '%s\\n' \"$$\" > shell.pid; exec sleep 20",
    );
    let cancel = CancellationToken::new();
    let run = launch(&tools, request, cancel.clone());
    timeout(WAIT, ports.entered_ask.notified()).await.unwrap();
    ports.approval.add_permits(1);
    timeout(WAIT, ports.started.notified()).await.unwrap();
    let pid = timeout(WAIT, async {
        loop {
            if let Ok(text) = tokio::fs::read_to_string(f.workspace().join("shell.pid")).await
                && let Some(record) = text.strip_suffix('\n')
                && let Ok(pid) = record.parse::<i32>()
                && pid > 0
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    assert_eq!(finish(run).await.err().unwrap().kind, ErrorKind::Cancelled);
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
    assert_eq!(ports.notices.lock().unwrap().len(), 1);
    tools.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bash_timing_respects_safe_pattern_fallback_and_preserves_signal_failure() {
    let (f, tools) = Fixture::integrated_with(new_with_bash_timing);
    let deny = BashPorts::new(true, "Dangerous command: n");
    let request = timed_bash(&tools, &f, &deny, "printf blocked > blocked.txt");
    f.configure(json!({"safe_command_patterns": [
        r"\bnever", r"^[[]", r"^[\b]", "^printf{,2}", "^printf]"
    ]}));
    let pending = launch(&tools, request, CancellationToken::new());
    timeout(WAIT, deny.entered_ask.notified()).await.unwrap();
    deny.approval.add_permits(1);
    let output = finish(pending).await.unwrap();
    assert!(!output.success && output.content.contains("rejected by user"));
    assert!(!f.workspace().join("blocked.txt").exists());
    assert!(deny.notices.lock().unwrap().is_empty());

    for pattern in ["^[abc", "^printf{3,1}$"] {
        f.configure(json!({"safe_command_patterns": [pattern, "printf"]}));
        let ports = BashPorts::new(true, "Dangerous command: y");
        let request = timed_bash(&tools, &f, &ports, "printf invalid > invalid.txt");
        let output = finish(launch(&tools, request, CancellationToken::new()))
            .await
            .unwrap();
        assert!(!output.success && output.content.contains("safe_command_patterns entry 1:"));
        assert!(!f.workspace().join("invalid.txt").exists());
        assert!(ports.notices.lock().unwrap().is_empty());
    }

    f.configure(json!({"safe_command_patterns": [r"\bprintf"]}));
    let ports = BashPorts::new(true, "Dangerous command: n");
    let request = timed_bash(&tools, &f, &ports, "printf '\\342\\202'; kill -TERM \"$$\"");
    let output = finish(launch(&tools, request, CancellationToken::new()))
        .await
        .unwrap();
    assert!(!output.success && output.content.contains("[exit code: -15 |"));
    assert!(output.content.contains('\u{fffd}'));
    let notices = ports.notices.lock().unwrap();
    let [start, end] = notices.as_slice() else {
        panic!("expected real process start and settlement for a signalled process");
    };
    assert_eq!(start["timing"]["running"], true);
    assert_eq!(end["timing"]["running"], false);
}

#[tokio::test]
async fn selected_tools_report_invalid_arguments_and_leave_rejected_edits_untouched() {
    let (f, tools) = Fixture::integrated();
    let grep = bound_request(
        &tools,
        "Grep",
        json!({"pattern":"needle", "head_limit": {"only'": ["\r\t\\\u{1}\u{2028}\"", null]}}),
    );
    let output = tools.execute(grep, CancellationToken::new()).await.unwrap();
    assert!(!output.success);
    assert_eq!(
        output.content,
        r#"grep: head_limit must be an integer, got {"only'": ['\r\t\\\x01\u2028"', None]}"#
    );

    for (original, needle, reason) in [
        ("", "a", "file is empty"),
        ("original\n", "x", "old_string not found"),
        ("aa", "a", "ambiguous (2 matches)"),
    ] {
        let path = f.workspace().join("edit-validation.txt");
        std::fs::write(&path, original).unwrap();
        let edit = bound_request(
            &tools,
            "Edit",
            json!({"path":path,"old_string":needle,"new_string":"changed"}),
        );
        let output = tools.execute(edit, CancellationToken::new()).await.unwrap();
        assert!(
            !output.success && output.content.contains(reason),
            "{}",
            output.content
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }
    let original = format!("xx{}", "a".repeat(9 << 20));
    let path = f.workspace().join("edit-diff.txt");
    std::fs::write(&path, &original).unwrap();
    let edit = bound_request(
        &tools,
        "Edit",
        json!({"path":path,"old_string":"x","new_string":"X","replace_all":true}),
    );
    let output = tools.execute(edit, CancellationToken::new()).await.unwrap();
    assert!(
        output.success && output.content.contains("2 replacements"),
        "{}",
        output.content
    );
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!("XX{}", &original[2..])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn selected_search_preserves_ripgrep_errors_and_bounded_output() {
    let (f, tools) = Fixture::integrated();
    let file = f.workspace().join("sample.txt");
    std::fs::write(&file, "needle\n").unwrap();
    let invalid_glob = bound_request(
        &tools,
        "Grep",
        json!({"path":f.workspace(), "pattern":"needle", "glob":"["}),
    );
    let output = tools
        .execute(invalid_glob, CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.starts_with("grep: error:"));

    let loop_path = f.workspace().join("loop");
    std::os::unix::fs::symlink(&loop_path, &loop_path).unwrap();
    let invalid_path = bound_request(&tools, "Grep", json!({"path":loop_path,"pattern":"needle"}));
    let output = tools
        .execute(invalid_path, CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.starts_with("grep: "));
    assert!(output.content.contains(loop_path.to_str().unwrap()));

    const MIB: usize = 1024 * 1024;
    let raw_search = || {
        bound_request(
            &tools,
            "Grep",
            json!({"path":file,"pattern":"needle","output_mode":"raw","head_limit":100}),
        )
    };
    std::fs::write(&file, format!("needle{}\n", "x".repeat(MIB))).unwrap();
    let output = tools
        .execute(raw_search(), CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.contains("ripgrep output line exceeded"));

    let line = format!("needle{}\n", "x".repeat(MIB - 16));
    std::fs::write(&file, line.repeat(9)).unwrap();
    let output = tools
        .execute(raw_search(), CancellationToken::new())
        .await
        .unwrap();
    assert!(output.success);
    assert_eq!(
        output.content,
        format!("sample.txt:{}", line.trim_end())
            .lines()
            .cycle()
            .take(9)
            .collect::<Vec<_>>()
            .join("\n")
    );

    std::fs::write(&file, "needle\n".repeat(50_002)).unwrap();
    let above_old_limit = bound_request(
        &tools,
        "Grep",
        json!({"path":file,"pattern":"needle","output_mode":"raw","head_limit":50_001}),
    );
    let output = tools
        .execute(above_old_limit, CancellationToken::new())
        .await
        .unwrap();
    assert!(output.success);
    assert_eq!(output.content.lines().count(), 50_002);
    assert!(output.content.ends_with("[... truncated at 50001 results]"));
    std::fs::write(&file, "needle\n").unwrap();
    for limit in [1u64 << 63, u64::MAX] {
        let request = bound_request(
            &tools,
            "Grep",
            json!({"path":file,"pattern":"needle","output_mode":"raw","head_limit":limit}),
        );
        let result = tools
            .execute(request, CancellationToken::new())
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(result.content, "sample.txt:needle");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn selected_file_tools_preserve_split_utf8_and_refuse_special_file_replacement() {
    let (f, tools) = Fixture::integrated();
    let path = f.workspace().join("split.txt");
    let mut bytes = vec![b'x'; 65_539];
    bytes.extend_from_slice("é\n".as_bytes());
    std::fs::write(&path, bytes).unwrap();
    let read = || bound_request(&tools, "Read", json!({"path":path,"limit":1}));
    let output = tools
        .execute(read(), CancellationToken::new())
        .await
        .unwrap();
    assert!(output.success && output.content.contains("utf-8"));
    std::fs::write(&path, b"end\xc3").unwrap();
    let output = tools
        .execute(read(), CancellationToken::new())
        .await
        .unwrap();
    assert!(
        output.success && output.content.contains("latin-1") && output.content.contains("endÃ")
    );

    let socket = f.workspace().join("in-use.sock");
    let endpoint = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let write = bound_request(
        &tools,
        "Write",
        json!({"path":socket,"content":"leave listener in place"}),
    );
    let output = tools
        .execute(write, CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.contains("Not a supported special file"));
    assert_eq!(
        endpoint.local_addr().unwrap().as_pathname(),
        Some(socket.as_path())
    );
    std::os::unix::net::UnixStream::connect(socket).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bash_reports_start_and_cleanup_for_immediate_timeouts() {
    let (f, tools) = Fixture::integrated();
    for budget in [0, -1] {
        let ports = BashPorts::new(true, "Dangerous command: y");
        let mut request = timed_bash(&tools, &f, &ports, "exec sleep 30");
        request
            .call
            .arguments
            .insert("timeout".into(), json!(budget));
        let run = launch(&tools, request, CancellationToken::new());
        timeout(WAIT, ports.entered_ask.notified()).await.unwrap();
        assert!(ports.notices.lock().unwrap().is_empty());
        ports.approval.add_permits(1);
        let output = finish(run).await.unwrap();
        assert!(!output.success && output.content.contains(&format!("(budget {budget}s)")));
        assert!(output.content.contains("The process group was killed."));
        let notices = ports.notices.lock().unwrap();
        let [start, end] = notices.as_slice() else {
            panic!("expected timing start and settlement: {notices:?}");
        };
        assert_eq!(start["tool_call_id"], "model-call");
        assert_eq!(end["tool_call_id"], "model-call");
        assert_eq!(
            start["timing"],
            json!({"running": true, "elapsed_ms": 0, "timeout_secs": f64::from(budget)})
        );
        assert_eq!(end["timing"]["running"], false);
        assert_eq!(end["timing"]["timeout_secs"], f64::from(budget));
        assert!(end["timing"]["elapsed_ms"].as_u64().is_some());
    }
    tools.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn process_scan_checks_live_threads_and_both_ownership_ids() {
    use super::process::{Members, linux_stat_member};

    let stat = |state, threads| {
        format!(
            "123 (shell with ) in comm) {state} 1 39 23 0 0 0 0 0 0 0 0 0 0 0 0 0 {threads} 0 0"
        )
    };
    let live =
        |state, threads, owner| linux_stat_member(stat(state, threads).as_bytes(), owner).unwrap();
    assert!(live('R', 1, Members::Group(39)));
    assert!(live('Z', 2, Members::Session(23)));
    assert!(!live('Z', 1, Members::Session(23)));
    assert!(!live('S', 1, Members::Group(23)));
    assert!(!live('S', 1, Members::Session(39)));
    let malformed = linux_stat_member(b"123 (broken) Z 1 39 23", Members::Group(39));
    assert_eq!(
        malformed.unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert!(linux_stat_member(b"123 unparseable", Members::Group(39)).is_err());
}

#[tokio::test]
async fn panicking_process_operation_is_reported_to_the_owner() {
    let result: std::io::Result<()> = super::drain::io_attempt(
        async { panic!("injected cleanup panic") },
        "cleanup failure",
    )
    .await;
    let error = result.unwrap_err();
    assert_eq!(error.to_string(), "cleanup failure");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn empty_scan_is_retried_when_a_parent_forks_after_enumeration() {
    use super::process::{Members, Scan, confirm_empty, fork_count, live_members, signal_group};
    use std::process::Stdio;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };

    let mut command = Command::new("/bin/sh");
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut parent = command
        .args([
            "-c",
            "read marker; sleep 30 </dev/null >/dev/null 2>&1 & printf '%s\\n' $!",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let sid = parent.id().unwrap() as i32;
    let generation = fork_count().unwrap();
    let snapshot = [sid];
    parent
        .stdin
        .take()
        .unwrap()
        .write_all(b"continue\n")
        .await
        .unwrap();
    let job: i32 = timeout(
        WAIT,
        BufReader::new(parent.stdout.take().unwrap())
            .lines()
            .next_line(),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap()
    .parse()
    .unwrap();
    parent.wait().await.unwrap();
    assert_eq!(unsafe { libc::getsid(job) }, sid);
    let owner = Members::Session(sid);
    let stale_live = snapshot
        .into_iter()
        .filter(|&pid| unsafe { libc::getsid(pid) } == sid)
        .count();
    assert_eq!(stale_live, 0);
    assert!(matches!(
        confirm_empty(stale_live, generation, fork_count).unwrap(),
        Scan::Changed
    ));
    assert_eq!(live_members(owner, None).await.unwrap(), 1);
    signal_group(sid, libc::SIGKILL).unwrap();
    timeout(WAIT, async {
        while live_members(owner, None).await.unwrap() != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn shutdown_diagnostics_include_current_owners_and_exclude_recovered_history() {
    use super::drain::Cleanup;
    use tokio_util::task::TaskTracker;
    use uuid::Uuid;

    let cleanup = Cleanup::default();
    let closed = TaskTracker::new();
    closed.close();
    let previous = Uuid::new_v4();
    cleanup.pending(previous, "historical problem");
    cleanup.settled(previous, None);
    let carried = Uuid::new_v4();
    cleanup.pending(carried, "owner still recovering when shutdown began");
    cleanup.begin_shutdown();
    assert_eq!(
        cleanup.drain(&closed).await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    cleanup.settled(carried, None);
    cleanup.settled(Uuid::new_v4(), Some("second terminal diagnostic"));
    let result = cleanup.drain(&closed).await.unwrap().unwrap();
    assert!(
        result
            .detail
            .contains("owner still recovering when shutdown began")
    );
    assert!(result.detail.contains("second terminal diagnostic"));
    assert!(!result.detail.contains("historical problem"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn group_anchor_tracks_orphans_after_leader_reap_under_unrelated_churn() {
    use super::process::{Group, exited};
    use std::{os::unix::process::CommandExt, process::Stdio};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut command = std::process::Command::new("/bin/sh");
    unsafe {
        command.pre_exec(|| match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    command
        .args([
            "-c",
            "sleep 30 </dev/null >/dev/null 2>&1 & printf '%s\\n' $!",
        ])
        .stdout(Stdio::piped());
    let mut child = tokio::process::Command::from(command).spawn().unwrap();
    let pid = child.id().unwrap() as i32;
    let anchor = Group::new(pid);
    let orphan: i32 = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .next_line()
        .await
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let churn = tokio::spawn({
        let stop = stop.clone();
        async move {
            let mut starts = 0;
            while !stop.is_cancelled() {
                tokio::process::Command::new("/usr/bin/true")
                    .status()
                    .await
                    .unwrap();
                starts += 1;
            }
            starts
        }
    });
    while exited(pid).unwrap().is_none() {
        tokio::task::yield_now().await;
    }
    let retained = !anchor.survives_leader_reap();
    eprintln!(
        "pidfd can observe the original process group after leader reap: {}",
        !retained
    );
    if !retained {
        child.wait().await.unwrap();
    }
    assert_eq!(unsafe { libc::getpgid(orphan) }, pid);
    assert!(!anchor.is_empty().await.unwrap());
    anchor.signal(libc::SIGKILL).unwrap();
    timeout(WAIT, async {
        while !anchor.is_empty().await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    if retained {
        child.wait().await.unwrap();
    }
    stop.cancel();
    assert!(churn.await.unwrap() > 0);
}
