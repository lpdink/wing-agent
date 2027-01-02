//! Exercise the explicit watch receipt against a scripted loopback gateway.

use std::process::Output;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{RUN_TIMEOUT, read_request, send_json_with_status, start_fake_gateway, wing_command};

const WATCH: &[&str] = &["watch", "child97", "--to", "parent97"];
const SOURCE: &str = "child97";
const TARGET: &str = "parent97";
const CREATE: &str = "POST /api/wake/create";
const LIST: &str = "GET /api/wake/list?all=true";
const CANCEL: &str = "POST /api/wake/cancel";

#[derive(Clone)]
enum Reply {
    Ok(Value),
    Error(&'static str),
    Disconnect,
}

type Request = (String, Value);

struct Script {
    reply: Reply,
    requests: Vec<Request>,
}

async fn serve(mut stream: TcpStream, script: Arc<Mutex<Script>>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let request = head.lines().next().unwrap();
        let route = request.strip_suffix(" HTTP/1.1").unwrap().to_owned();
        let reply = {
            let mut script = script.lock().unwrap();
            let health = route == "GET /api/health";
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            script.requests.push((route, body));
            if health {
                Reply::Ok(
                    json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
                )
            } else {
                script.reply.clone()
            }
        };
        let (status, payload) = match reply {
            Reply::Ok(payload) => ("200 OK", payload),
            Reply::Error(status) => (
                status,
                json!({"error": "test", "detail": "synthetic failure"}),
            ),
            Reply::Disconnect => return,
        };
        if send_json_with_status(&mut stream, status, &payload.to_string())
            .await
            .is_err()
        {
            return;
        }
    }
}

struct Gateway {
    home: std::path::PathBuf,
    script: Arc<Mutex<Script>>,
}

impl Gateway {
    async fn start(tag: &str) -> Self {
        let script = Arc::new(Mutex::new(Script {
            reply: Reply::Disconnect,
            requests: Vec::new(),
        }));
        let (home, _) = start_fake_gateway("wing-watch-outcome", tag, script.clone(), serve).await;
        Self { home, script }
    }

    async fn run(
        &self,
        args: &[&str],
        json: bool,
        reply: Reply,
        route: &str,
        body: Value,
    ) -> Output {
        {
            let mut script = self.script.lock().unwrap();
            script.reply = reply;
            script.requests.clear();
        }
        let mut command = wing_command(args, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("WING_GATEWAY_CMD", self.home.join("no-gateway-start"));
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        if json {
            command.arg("--json");
        }
        let child = command.spawn().unwrap();
        let output = tokio::time::timeout(RUN_TIMEOUT, child.wait_with_output())
            .await
            .unwrap_or_else(|_| panic!("wing {args:?} timed out"))
            .unwrap();
        assert_eq!(
            self.script.lock().unwrap().requests,
            [
                ("GET /api/health".into(), Value::Null),
                (route.into(), body)
            ],
            "wing {args:?} (json={json})"
        );
        output
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn session_body(fields: Value) -> Value {
    let mut base =
        json!({"kind": "session", "target_session_id": TARGET, "source_session_id": SOURCE});
    base.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    base
}

fn session_snapshot(id: i64, events: &str, prompt: Option<&str>) -> Value {
    json!({
        "id": id, "kind": "session", "source_session_id": SOURCE, "target_session_id": TARGET,
        "on_events": events, "spec": null, "prompt": prompt, "state": "active", "fire_count": 0,
        "created_at": "2026-10-10T12:00:00", "next_fire_at": null, "last_fire_at": null,
        "last_error": null,
    })
}

fn stdout(output: Output) -> String {
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn assert_failed(output: Output) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("wing watch error:"),
        "{output:?}"
    );
}

fn assert_json(text: &str, payload: Value) {
    assert_eq!(text.lines().count(), 1, "{text:?}");
    assert_eq!(serde_json::from_str::<Value>(text).unwrap(), payload);
}

fn assert_watch_receipt(text: &str, json: bool, wake: &Value, created: bool) {
    if json {
        assert_json(text, json!({"wake": wake, "created": created}));
    } else {
        let id = wake["id"].as_i64().unwrap();
        let events = wake["on_events"].as_str().unwrap();
        let mut expected = format!(
            "wake:    #{id}\nkind:    session\nsource:  {SOURCE}\non:      {events}\ntarget:  {TARGET}\n"
        );
        if let Some(prompt) = wake["prompt"].as_str() {
            expected.push_str(&format!("prompt:  {prompt}\n"));
        }
        let action = if created { "created" } else { "refreshed" };
        expected.push_str(&format!("state:   active\naction: {action}\n"));
        assert_eq!(text, expected);
    }
}

struct Registration<'a> {
    extra: &'a [&'a str],
    fields: Value,
    wake: Value,
}

impl Registration<'_> {
    async fn run(&self, gateway: &Gateway, json: bool, created: Option<bool>) -> String {
        let mut args = WATCH.to_vec();
        args.extend_from_slice(self.extra);
        let mut payload = json!({"wake": self.wake});
        if let Some(created) = created {
            payload["created"] = json!(created);
        }
        stdout(
            gateway
                .run(
                    &args,
                    json,
                    Reply::Ok(payload),
                    CREATE,
                    session_body(self.fields.clone()),
                )
                .await,
        )
    }
}

#[tokio::test]
async fn repeated_watches_and_refresh_sequences_report_the_gateway_action() {
    let gateway = Gateway::start("register").await;
    let pairs = [
        Registration {
            extra: &[],
            fields: json!({}),
            wake: session_snapshot(7, "done,ask", None),
        },
        Registration {
            extra: &["--on", "ask,done", "--times", "3", "-p", "P97"],
            fields: json!({"on_events": "done,ask", "times": 3, "prompt": "P97"}),
            wake: session_snapshot(7, "done,ask", Some("P97")),
        },
        Registration {
            extra: &["--on", "ask"],
            fields: json!({"on_events": "ask"}),
            wake: session_snapshot(7, "ask", None),
        },
        Registration {
            extra: &["--on", "done", "--times", "2"],
            fields: json!({"on_events": "done", "times": 2}),
            wake: session_snapshot(7, "done", None),
        },
    ];
    let sequence = [
        (
            true,
            Registration {
                extra: &["--times", "3", "-p", "KEEP"],
                fields: json!({"times": 3, "prompt": "KEEP"}),
                wake: session_snapshot(7, "done,ask", Some("KEEP")),
            },
        ),
        (
            false,
            Registration {
                extra: &["--on", "ask,done"],
                fields: json!({"on_events": "done,ask"}),
                wake: session_snapshot(7, "done,ask", Some("KEEP")),
            },
        ),
        (
            false,
            Registration {
                extra: &["--times", "2", "-p", "NEW"],
                fields: json!({"times": 2, "prompt": "NEW"}),
                wake: session_snapshot(7, "done,ask", Some("NEW")),
            },
        ),
        (
            true,
            Registration {
                extra: &["--on", "ask"],
                fields: json!({"on_events": "ask"}),
                wake: session_snapshot(8, "ask", None),
            },
        ),
    ];
    for json in [false, true] {
        for case in &pairs {
            let first = case.run(&gateway, json, Some(true)).await;
            let second = case.run(&gateway, json, Some(false)).await;
            assert_watch_receipt(&first, json, &case.wake, true);
            assert_watch_receipt(&second, json, &case.wake, false);
            assert_ne!(first, second);
        }
        for (created, case) in &sequence {
            let output = case.run(&gateway, json, Some(*created)).await;
            assert_watch_receipt(&output, json, &case.wake, *created);
        }
    }
}

#[tokio::test]
async fn identical_lists_do_not_erase_distinct_registration_receipts() {
    let gateway = Gateway::start("list").await;
    let case = Registration {
        extra: &[],
        fields: json!({}),
        wake: session_snapshot(7, "done,ask", None),
    };
    let mut outputs = Vec::new();
    for created in [true, false] {
        let receipt = case.run(&gateway, true, Some(created)).await;
        let list = stdout(
            gateway
                .run(
                    &["watch", "--list", "--all"],
                    true,
                    Reply::Ok(json!({"wakes": [case.wake]})),
                    LIST,
                    Value::Null,
                )
                .await,
        );
        assert_watch_receipt(&receipt, true, &case.wake, created);
        assert_json(&list, json!([case.wake]));
        outputs.push((receipt, list));
    }
    assert_ne!(outputs[0].0, outputs[1].0);
    assert_eq!(outputs[0].1, outputs[1].1);
}

#[tokio::test]
async fn missing_created_defaults_to_true_and_timer_keeps_its_output() {
    let gateway = Gateway::start("controls").await;
    let case = Registration {
        extra: &[],
        fields: json!({}),
        wake: session_snapshot(7, "done,ask", None),
    };
    let timer = json!({
        "id": 7, "kind": "timer", "target_session_id": TARGET, "source_session_id": null,
        "on_events": "", "spec": "every:30m", "prompt": "ping", "state": "active",
        "fire_count": 0, "last_fire_at": null, "last_error": null,
        "created_at": "2026-10-10T12:00:00", "next_fire_at": "2026-10-10T12:30:00.123456",
    });
    for json in [false, true] {
        let timer_output = stdout(gateway.run(
            &["wake", "--every", "30m", "--to", TARGET, "-p", "ping"],
            json, Reply::Ok(json!({"wake": timer, "created": true})), CREATE,
            json!({"kind": "timer", "target_session_id": TARGET, "spec": "every:30m", "prompt": "ping"}),
        ).await);
        if json {
            assert_json(&timer_output, json!({"wake": timer}));
        } else {
            assert_eq!(
                timer_output,
                concat!(
                    "wake:    #7\nkind:    timer\ntarget:  parent97\nspec:    every:30m\n",
                    "next:    2026-10-10T12:30:00.123456\nprompt:  ping\nstate:   active\n"
                )
            );
        }
        let receipt = case.run(&gateway, json, None).await;
        assert_watch_receipt(&receipt, json, &case.wake, true);
    }
}

#[tokio::test]
async fn malformed_or_unsuccessful_responses_emit_no_success_receipt() {
    let gateway = Gateway::start("errors").await;
    let wake = session_snapshot(7, "done,ask", None);
    for json in [false, true] {
        for reply in [
            Reply::Error("400 Bad Request"),
            Reply::Ok(json!({"wake": wake, "created": null})),
            Reply::Ok(json!({"wake": wake, "created": "false"})),
            Reply::Disconnect,
            Reply::Error("503 Service Unavailable"),
        ] {
            assert_failed(
                gateway
                    .run(WATCH, json, reply, CREATE, session_body(json!({})))
                    .await,
            );
        }
    }
}

#[tokio::test]
async fn cancel_keeps_its_output_and_only_sends_the_id() {
    let gateway = Gateway::start("cancel").await;
    for json in [false, true] {
        let output = stdout(
            gateway
                .run(
                    &["watch", "--cancel", "7"],
                    json,
                    Reply::Ok(json!({"ok": true, "canceled": true})),
                    CANCEL,
                    json!({"id": 7}),
                )
                .await,
        );
        if json {
            assert_json(&output, json!({"id": 7, "canceled": true}));
        } else {
            assert_eq!(output, "canceled 7\n");
        }
    }
}
