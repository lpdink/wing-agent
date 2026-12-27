//! Process coverage for gateway-classified human history from both ends.

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;

use e2e::{read_request, request_path, start_fake_gateway, wing_command};

const SESSION_ID: &str = "20261201-010101-00000001";
const HISTORY_REQUESTS: &[(&str, &str)] = &[("GET", "/api/health"), ("GET", "/api/session/get")];
const SEPARATOR: &str = "─────────────────────────────────────────────";

type Requests = Arc<Mutex<Vec<(String, String)>>>;

struct Gateway {
    home: PathBuf,
    requests: Requests,
}

impl Gateway {
    async fn start(tag: &str, messages: Value) -> Self {
        let requests = Requests::default();
        let history = json!({
            "session_id": SESSION_ID,
            "status": "inactive",
            "name": null,
            "template_name": null,
            "workspace": null,
            "agent": null,
            "messages": messages,
        });
        let state = (requests.clone(), Arc::new(history.to_string()));
        let (home, _) = start_fake_gateway("wing-history-human", tag, state, serve_history).await;
        Self { home, requests }
    }

    async fn run(&self, argv: &[&str], expected_requests: &[(&str, &str)]) -> Output {
        let mut command = wing_command(argv, &self.home);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("WING_HOME", &self.home)
            .env("PATH", &self.home)
            .current_dir(&self.home);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        let output = tokio::time::timeout(Duration::from_secs(3), command.output())
            .await
            .unwrap_or_else(|_| panic!("wing {argv:?} timed out"))
            .unwrap();
        let requests = std::mem::take(&mut *self.requests.lock().unwrap());
        let actual: Vec<_> = requests
            .iter()
            .map(|(method, path)| (method.as_str(), path.as_str()))
            .collect();
        assert_eq!(actual, expected_requests, "wing {argv:?}");
        output
    }

    async fn query(&self, command: &str, args: &[&str]) -> String {
        let mut argv = vec![command, SESSION_ID];
        argv.extend_from_slice(args);
        success(self.run(&argv, HISTORY_REQUESTS).await)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

async fn serve_history(mut stream: TcpStream, (requests, history): (Requests, Arc<String>)) {
    let Some((head, _)) = read_request(&mut stream, &mut Vec::new()).await else {
        return;
    };
    let method = head.split_whitespace().next().unwrap_or_default();
    let path = request_path(&head);
    requests.lock().unwrap().push((method.into(), path.into()));
    let (status, body) = match (method, path) {
        ("GET", "/api/health") => (
            "200 OK",
            r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#,
        ),
        ("GET", "/api/session/get") => ("200 OK", history.as_str()),
        _ => ("404 Not Found", "{}"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn user(uuid: &str, sender: &str, content: &str) -> Value {
    json!({"role": "user", "uuid": uuid, "sender": sender, "content": content})
}

fn history() -> Value {
    json!([
        user("w0", "wake", "continue"),
        user("h1", "user", "[Compact] keep"),
        {"role": "user", "uuid": "a1", "sender": "agent", "content": "continue", "origin_session_id": "sched"},
        {"role": "assistant", "uuid": "r1", "content": "response", "reasoning_content": "thinking"},
        user("s1", "system", "[System Reminder] changed"),
        user("c1", "compaction", "[Compact] summary"),
        user("m1", "mixed", "continue"),
        {"role": "user", "uuid": "u0", "content": "continue"},
        user("h2", "user", "continue"),
        user("w1", "wake", "continue"),
    ])
}

fn human_record(uuid: &str, content: &str) -> Value {
    json!({"uuid": uuid, "content": content})
}

#[tokio::test]
async fn head_and_tail_count_only_human_matches_in_both_formats() {
    let gateway = Gateway::start("ends", history()).await;
    let humans = [("h1", "[Compact] keep"), ("h2", "continue")];
    for command in ["head", "tail"] {
        for (n, expected) in [
            ("0", &[][..]),
            (
                "1",
                if command == "head" {
                    &humans[..1]
                } else {
                    &humans[1..]
                },
            ),
            ("2", &humans[..]),
            ("10", &humans[..]),
            ("11", &humans[..]),
        ] {
            let text = gateway
                .query(command, &["--filter", "human", "-n", n])
                .await;
            if expected.is_empty() {
                assert_eq!(text, "No messages matching filter 'human'.\n");
            } else {
                let mut expected_text = String::new();
                for (uuid, content) in expected {
                    expected_text.push_str(&format!("{SEPARATOR}\n[user] {uuid}\n\n{content}\n"));
                }
                expected_text.push_str(&format!("{SEPARATOR}\n"));
                assert_eq!(text, expected_text, "{command} -n {n}");
            }
            let stdout = gateway
                .query(command, &["-t", "human", "-n", n, "--json"])
                .await;
            let records: Vec<Value> = serde_json::from_str(&stdout).unwrap();
            let expected: Vec<_> = expected
                .iter()
                .map(|(uuid, content)| human_record(uuid, content))
                .collect();
            assert_eq!(records, expected, "{command} -n {n} --json");
        }
    }
}

#[tokio::test]
async fn only_an_explicit_sender_on_a_decodable_user_row_matches() {
    let rejected = json!([
        {"role": "user", "uuid": "missing", "content": "continue"},
        {"role": "user", "sender": null, "uuid": "null", "content": "continue"},
        user("mixed", "mixed", "continue"),
        {"role": "user", "uuid": "origin-only", "origin_session_id": "sched", "content": "continue"},
        {"role": "assistant", "sender": "user", "uuid": "wrong-role", "content": "continue"},
        {"role": "user", "sender": "user", "uuid": 42, "content": "continue"},
        false,
    ]);
    let no_match = Gateway::start("no-match", rejected.clone()).await;
    let mut rows = rejected.as_array().unwrap().clone();
    rows.push(json!({"role": "user", "sender": "user", "origin_session_id": "sched", "uuid": "empty", "content": ""}));
    let empty_body = Gateway::start("empty-body", json!(rows)).await;
    for command in ["head", "tail"] {
        assert_eq!(
            no_match.query(command, &["-t", "human", "--json"]).await,
            "[]\n"
        );
        assert_eq!(
            no_match.query(command, &["-t", "human"]).await,
            "No messages matching filter 'human'.\n"
        );
        let text = empty_body.query(command, &["-t", "human", "-n", "1"]).await;
        assert_eq!(text, format!("{SEPARATOR}\n[user] empty\n{SEPARATOR}\n"));
        let stdout = empty_body.query(command, &["-t", "human", "--json"]).await;
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap(),
            json!([human_record("empty", "")])
        );
    }
}

#[tokio::test]
async fn object_form_sender_cannot_claim_a_human_slot() {
    let rows = json!([
        {"role": "user", "uuid": "bad-head", "sender": {"user": null}, "content": "continue"},
        user("human", "user", "continue"),
        {"role": "user", "uuid": "bad-tail", "sender": {"user": null}, "content": "continue"},
    ]);
    let gateway = Gateway::start("object-sender", rows.clone()).await;
    for (command, nearest) in [("head", "bad-head"), ("tail", "bad-tail")] {
        for filter in ["human", "human,content"] {
            let stdout = gateway
                .query(command, &["-t", filter, "-n", "1", "--json"])
                .await;
            assert_eq!(
                serde_json::from_str::<Value>(&stdout).unwrap(),
                json!([human_record("human", "continue")]),
                "{command} -t {filter}"
            );
        }
        let stdout = gateway
            .query(command, &["-t", "user", "-n", "1", "--json"])
            .await;
        assert_eq!(
            serde_json::from_str::<Value>(&stdout).unwrap(),
            json!([human_record(nearest, "continue")])
        );
        let stdout = gateway.query(command, &["-t", "all", "--json"]).await;
        assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), rows);
    }
}

#[tokio::test]
async fn the_sender_label_distinguishes_identical_text_and_caps_long_tail_output() {
    for sender in ["user", "wake"] {
        let gateway = Gateway::start(sender, json!([user("q", sender, "continue")])).await;
        for command in ["head", "tail"] {
            let stdout = gateway.query(command, &["-t", "human", "--json"]).await;
            let text = gateway.query(command, &["-t", "human"]).await;
            if sender == "user" {
                assert_eq!(
                    serde_json::from_str::<Value>(&stdout).unwrap(),
                    json!([human_record("q", "continue")])
                );
                assert_eq!(
                    text,
                    format!("{SEPARATOR}\n[user] q\n\ncontinue\n{SEPARATOR}\n")
                );
            } else {
                assert_eq!(stdout, "[]\n");
                assert_eq!(text, "No messages matching filter 'human'.\n");
            }
        }
    }

    let mut rows = vec![user("h2", "user", "continue")];
    rows.extend((1..=1000).map(|n| user(&format!("w{n:04}"), "wake", "continue")));
    let gateway = Gateway::start("long-tail", json!(rows)).await;
    let stdout = gateway
        .query("tail", &["-t", "human", "-n", "1", "--json"])
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        json!([human_record("h2", "continue")])
    );
    assert!(stdout.len() < 64, "{stdout}");
}

#[tokio::test]
async fn human_combines_with_existing_filters_in_either_order() {
    let gateway = Gateway::start("union", history()).await;
    for command in ["head", "tail"] {
        let unions: &[(&str, &[&[&str]])] = &[
            (
                "human",
                &[&["-t", "human,human"], &["-t", "human", "-t", "human"]],
            ),
            (
                "user",
                &[
                    &["-t", "user,human"],
                    &["-t", "human,user"],
                    &["-t", "human", "-t", "user"],
                ],
            ),
            (
                "all",
                &[
                    &["-t", "all,human"],
                    &["-t", "human,all"],
                    &["-t", "human", "-t", "all"],
                ],
            ),
        ];
        for &(base, forms) in unions {
            for as_json in [false, true] {
                let mut limit_and_format = vec!["-n", "10"];
                if as_json {
                    limit_and_format.push("--json");
                }
                let mut args = vec!["-t", base];
                args.extend(&limit_and_format);
                let expected = gateway.query(command, &args).await;
                for &form in forms {
                    let mut args = form.to_vec();
                    args.extend(&limit_and_format);
                    assert_eq!(
                        gateway.query(command, &args).await,
                        expected,
                        "{command} {args:?}"
                    );
                }
            }
        }
        for filter in ["human,content", "content,human"] {
            let text = gateway.query(command, &["-t", filter, "-n", "10"]).await;
            let body: Vec<_> = text
                .lines()
                .filter(|line| !line.is_empty() && *line != SEPARATOR)
                .collect();
            assert_eq!(
                body,
                [
                    "[user] h1",
                    "[Compact] keep",
                    "[assistant] r1",
                    "response",
                    "[user] h2",
                    "continue"
                ]
            );
            let stdout = gateway
                .query(command, &["-t", filter, "-n", "10", "--json"])
                .await;
            assert_eq!(
                serde_json::from_str::<Value>(&stdout).unwrap(),
                json!([
                    human_record("h1", "[Compact] keep"),
                    human_record("r1", "response"),
                    human_record("h2", "continue"),
                ])
            );
        }
        assert_eq!(
            gateway
                .query(command, &["-t", "content,human,human", "-n", "0"])
                .await,
            "No messages matching filter 'human,content'.\n"
        );
        assert_eq!(
            gateway
                .query(command, &["-t", "human,user", "-n", "0"])
                .await,
            "No messages matching filter 'user'.\n"
        );
    }
}

#[tokio::test]
async fn human_is_documented_and_typos_make_no_requests() {
    let gateway = Gateway::start("cli", history()).await;
    for command in ["head", "tail"] {
        let help = success(gateway.run(&[command, "--help"], &[]).await);
        for required in [
            "human",
            "classified as human by the gateway",
            "missing and mixed senders",
        ] {
            assert!(help.contains(required), "Missing {required}: {help}");
        }
        let output = gateway
            .run(&[command, SESSION_ID, "-t", "humna", "--json"], &[])
            .await;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("invalid value 'humna'"), "{stderr}");
        assert!(
            stderr.contains(
                "all, user, assistant, tool_call, tool_result, reasoning, content, human"
            ),
            "{stderr}"
        );
    }
}
