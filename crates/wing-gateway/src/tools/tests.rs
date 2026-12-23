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
