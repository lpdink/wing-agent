//! End-to-end: `wing tail` / `wing head --filter` against a fake gateway.
//!
//! The unit tests in `cmd::messages` pin the selection matrix on the typed
//! view; these pin the two things only a real process can show:
//!
//! 1. **The CLI vocabulary is closed.** `--filter user,content` used to reach
//!    no match arm, so the selection fell through to "everything" and the
//!    output was the *unfiltered* view — a silent degrade, reported by a user
//!    on a real session and "fixed" three times at different call sites. Names
//!    now go through one `ValueEnum`, so an unknown value is a clap error
//!    (exit 2, `[possible values: …]` on stderr) **before** any request.
//! 2. **What comes out of the process.** Text and `--json` from the same
//!    filter must carry the same elements and nothing else, and `head` / `tail`
//!    must slice the same selection from the two ends.
//!
//! The fake gateway answers `/api/health` (gateway discovery) and
//! `/api/session/get` (the history) only — no WS, no runtime.

use std::path::PathBuf;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

mod common;

use common::e2e::{read_request, run_wing, start_fake_gateway};

const SESSION_ID: &str = "20261010-074437-440e10fb";

/// The history served by the fake gateway: one row per element, each carrying
/// a sentinel that only that element renders — plus a `system` row, the shape
/// no element owns (the backend writes it as the `[rewind_to_root]` sentinel
/// after a rewind to the root).
///
/// The shape mirrors the Message projection (`serialize_message`), including
/// the `reasoning_content` the reported session had — the leak the user saw
/// was reasoning + tool calls + tool results showing up under `user,content`.
fn history() -> serde_json::Value {
    serde_json::json!([
        {"role": "user", "uuid": "u-user", "content": "USER-TEXT"},
        {
            "role": "assistant",
            "uuid": "u-asst",
            "reasoning_content": "REASONING",
            "content": "ANSWER",
            "tool_calls": [{"id": "call-1", "name": "bash", "arguments": {"cmd": "ls"}}]
        },
        {
            "role": "tool",
            "uuid": "u-tool",
            "tool_call_id": "call-1",
            "content": "RESULT-BODY"
        },
        {"role": "user", "uuid": "u-user-2", "content": "USER-TEXT-2"},
        {"role": "system", "uuid": "u-sys", "content": "SYS-MARKER"},
    ])
}

// ============================================================
// Fake gateway: minimal HTTP/1.1
// ============================================================
async fn handle_conn(mut stream: TcpStream, messages: Value) {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let Some((head, _body)) = read_request(&mut stream, &mut buf).await else {
            return;
        };
        let target = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_string();
        let path = target.split('?').next().unwrap_or("").to_string();

        let body = match path.as_str() {
            "/api/health" => {
                r#"{"service":"wing-gateway","status":"ok","version":"test","uptime":1}"#
                    .to_string()
            }
            "/api/session/get" => serde_json::json!({
                "session_id": SESSION_ID,
                "name": null,
                "template_name": null,
                "workspace": null,
                "status": "inactive",
                "messages": messages,
                "agent": null,
            })
            .to_string(),
            _ => "{}".to_string(),
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
            body.len(),
            body
        );
        if stream.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}
// ============================================================
// Fixtures
// ============================================================
/// The reported case: user text + assistant text, nothing else.
const REPORTED_FILTER: &str = "user,content";

// ============================================================
// Tests
// ============================================================

/// Bind a port, publish it in a scratch `WING_HOME`, serve the fixed history.
async fn start_gateway(tag: &str) -> PathBuf {
    let (home, _port) = start_fake_gateway("wing-tail-filter", tag, history(), handle_conn).await;
    home
}

/// The reported path, text mode: `--filter user,content` prints the two text
/// elements and not one byte of reasoning / tool call / tool result.
#[tokio::test]
async fn tail_user_content_prints_only_the_text_elements() {
    let home = start_gateway("tail-text").await;
    let (code, stdout, stderr) =
        run_wing(&["tail", SESSION_ID, "--filter", REPORTED_FILTER], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");

    for expected in ["USER-TEXT", "ANSWER"] {
        assert!(stdout.contains(expected), "{expected} missing:\n{stdout}");
    }
    for leaked in [
        "REASONING",
        "→ [call-1]",
        "← call-1",
        "RESULT-BODY",
        // A `system` row owns no element, so no element filter selects it.
        "SYS-MARKER",
    ] {
        assert!(!stdout.contains(leaked), "{leaked} leaked:\n{stdout}");
    }
    // Both user rows are selected; the assistant row yields its text only.
    assert!(stdout.contains("USER-TEXT-2"), "{stdout}");
    assert_eq!(
        stdout.matches("[user]").count(),
        2,
        "the two user rows: {stdout}"
    );

    // Baseline: the default `all` shows everything — the regression was that
    // `user,content` produced exactly this output.
    let (code, all, stderr) = run_wing(&["tail", SESSION_ID, "--filter", "all"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    for sentinel in [
        "USER-TEXT",
        "REASONING",
        "ANSWER",
        "→ [call-1]",
        "RESULT-BODY",
        // `all` is unfiltered: the system row's text renders here and only
        // here (the pre-element renderer printed it too).
        "SYS-MARKER",
    ] {
        assert!(
            all.contains(sentinel),
            "{sentinel} missing from `all`:\n{all}"
        );
    }

    let _ = std::fs::remove_dir_all(&home);
}

/// The reported path, `--json`: one stripped record per selected row — the
/// same elements text mode printed, with no raw payload smuggled in.
#[tokio::test]
async fn tail_user_content_json_carries_the_same_elements() {
    let home = start_gateway("tail-json").await;
    let (code, stdout, stderr) = run_wing(
        &["tail", SESSION_ID, "--filter", REPORTED_FILTER, "--json"],
        &home,
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");

    let records: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(
        records,
        serde_json::json!([
            {"uuid": "u-user", "content": "USER-TEXT"},
            {"uuid": "u-asst", "content": "ANSWER"},
            {"uuid": "u-user-2", "content": "USER-TEXT-2"},
        ]),
        "stripped text records only"
    );
    // No raw-payload shape: the `all` view keeps `role`, element filters never.
    assert!(!stdout.contains("\"role\""), "{stdout}");
    assert!(!stdout.contains("REASONING"), "{stdout}");
    assert!(!stdout.contains("tool_calls"), "{stdout}");
    assert!(!stdout.contains("SYS-MARKER"), "{stdout}");

    // `--json --filter all` stays byte-compatible with the raw messages (the
    // documented exception: `all` is "no filter", so nothing is stripped).
    let (code, stdout, stderr) =
        run_wing(&["tail", SESSION_ID, "--filter", "all", "--json"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let all: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(all, history(), "raw payloads verbatim");

    let _ = std::fs::remove_dir_all(&home);
}

/// `head` / `tail` slice the *same* selection from the two ends — the filter
/// decides what is in the run, the direction only decides which end.
#[tokio::test]
async fn head_and_tail_slice_the_same_selection() {
    let home = start_gateway("head-tail").await;

    let (code, head, stderr) = run_wing(
        &["head", SESSION_ID, "-n", "1", "-t", REPORTED_FILTER],
        &home,
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        head.contains("USER-TEXT") && !head.contains("USER-TEXT-2"),
        "{head}"
    );
    assert!(!head.contains("ANSWER"), "{head}");

    let (code, tail, stderr) = run_wing(
        &["tail", SESSION_ID, "-n", "1", "-t", REPORTED_FILTER],
        &home,
    )
    .await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        tail.contains("USER-TEXT-2") && !tail.contains("ANSWER"),
        "{tail}"
    );

    // A single element still renders exactly that element (`--filter content`
    // must not drag reasoning along).
    let (code, content, stderr) = run_wing(&["tail", SESSION_ID, "-t", "content"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(content.contains("ANSWER"), "{content}");
    assert!(!content.contains("REASONING"), "{content}");
    assert!(!content.contains("→ [call-1]"), "{content}");

    let _ = std::fs::remove_dir_all(&home);
}

/// The default path: no `--filter` at all must equal `--filter all` (clap
/// supplies the default, so the union semantics cannot turn the plain command
/// into a usage error or into an empty selection).
#[tokio::test]
async fn the_default_filter_is_all() {
    let home = start_gateway("default-filter").await;

    let (code, default, stderr) = run_wing(&["tail", SESSION_ID], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let (code, explicit, stderr) = run_wing(&["tail", SESSION_ID, "--filter", "all"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(default, explicit, "default filter must be `all`");

    let (code, default, stderr) = run_wing(&["head", SESSION_ID, "-n", "2"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    let (code, explicit, stderr) =
        run_wing(&["head", SESSION_ID, "-n", "2", "-t", "all"], &home).await;
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(default, explicit, "head shares the default");

    let _ = std::fs::remove_dir_all(&home);
}

async fn query_history(home: &std::path::Path, direction: &str, options: &[&str]) -> String {
    let mut args = vec![direction, SESSION_ID];
    args.extend_from_slice(options);
    let (code, stdout, stderr) = run_wing(&args, home).await;
    assert_eq!(code, 0, "{args:?}: {stderr}");
    assert!(stderr.is_empty(), "{args:?}: {stderr}");
    stdout
}

fn text_rows(stdout: &str) -> impl Iterator<Item = &str> {
    const DIVIDER: &str = "─────────────────────────────────────────────\n";
    stdout
        .strip_prefix(DIVIDER)
        .and_then(|stdout| stdout.strip_suffix(DIVIDER))
        .unwrap_or_else(|| panic!("missing history dividers: {stdout}"))
        .split(DIVIDER)
}

fn expected_tool_rows(results: &[&Value], labels: &[&str]) -> Vec<String> {
    results
        .iter()
        .zip(labels)
        .map(|(result, label)| {
            let uuid = result["uuid"].as_str().unwrap();
            let id = result["tool_call_id"].as_str().unwrap();
            let content = result["content"].as_str().unwrap();
            format!("[tool] {uuid}\n\n  ← {id} [{label}]\n  {content}\n")
        })
        .collect()
}

#[tokio::test]
async fn head_and_tail_preserve_tool_result_status() {
    let snapshot = include_str!("fixtures/wire_events.jsonl")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|event| event["type"] == "sync_session")
        .unwrap();
    let messages = &snapshot["messages"];
    let results: Vec<_> = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    let labels = ["failed", "success", "unknown"];
    assert_eq!(results.len(), labels.len());
    let expected = expected_tool_rows(&results, &labels);
    let projected: Vec<_> = results
        .iter()
        .map(|message| {
            let mut record = json!({
                "uuid": message["uuid"],
                "tool_call_id": message["tool_call_id"],
                "content": message["content"],
            });
            if let Some(success) = message["tool_success"].as_bool() {
                record["tool_success"] = json!(success);
            }
            record
        })
        .collect();
    let (home, _) = start_fake_gateway(
        "wing-tail-filter",
        "tool-status",
        messages.clone(),
        handle_conn,
    )
    .await;

    for (direction, boundary) in [("head", &projected[..1]), ("tail", &projected[2..])] {
        let raw = query_history(&home, direction, &["--json"]).await;
        assert_eq!(&serde_json::from_str::<Value>(&raw).unwrap(), messages);
        let default = query_history(&home, direction, &[]).await;
        let default_rows: Vec<_> = text_rows(&default).collect();
        assert_eq!(
            default_rows.len(),
            messages.as_array().unwrap().len(),
            "{default}"
        );
        let default_tools: Vec<_> = default_rows
            .into_iter()
            .filter(|row| row.starts_with("[tool] "))
            .collect();
        assert_eq!(default_tools, expected, "{default}");
        let filtered = query_history(&home, direction, &["-t", "tool_result"]).await;
        assert_eq!(
            text_rows(&filtered).collect::<Vec<_>>(),
            expected,
            "{filtered}"
        );
        let json = query_history(&home, direction, &["-t", "tool_result", "--json"]).await;
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&json).unwrap(),
            projected
        );
        let limited = query_history(
            &home,
            direction,
            &["-t", "tool_result", "-n", "1", "--json"],
        )
        .await;
        assert_eq!(
            serde_json::from_str::<Vec<Value>>(&limited).unwrap(),
            boundary
        );
    }

    let tail = query_history(&home, "tail", &["-n", "2", "-t", "tool_result"]).await;
    assert_eq!(
        text_rows(&tail).collect::<Vec<_>>(),
        expected[1..],
        "{tail}"
    );
    let _ = std::fs::remove_dir_all(&home);
}

/// The closed vocabulary: a value outside it is rejected by the process
/// (exit 2 + the valid names on stderr) instead of quietly printing the
/// unfiltered view.
#[tokio::test]
async fn unknown_filter_value_is_rejected_before_any_request() {
    let home = start_gateway("filter-reject").await;

    for value in ["bogus", "reasoning_content", "*"] {
        let (code, stdout, stderr) =
            run_wing(&["tail", SESSION_ID, "--filter", value], &home).await;
        assert_eq!(code, 2, "{value}: clap usage error\nstderr: {stderr}");
        assert!(stdout.is_empty(), "{value}: nothing on stdout: {stdout}");
        assert!(
            stderr.contains("invalid value") && stderr.contains(&format!("'{value}'")),
            "{value}: stderr names the value: {stderr}"
        );
        assert!(
            stderr.contains(
                "possible values: all, user, assistant, tool_call, tool_result, reasoning, content"
            ),
            "{value}: stderr lists the vocabulary: {stderr}"
        );
    }

    // An empty segment (`--filter user,`) is a value error too, not "user".
    let (code, _, stderr) = run_wing(&["tail", SESSION_ID, "--filter", "user,"], &home).await;
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(stderr.contains("--filter"), "{stderr}");
    // The wording is clap's own for an empty value — pinned so a change to it
    // is a deliberate act, not a silent one.
    assert!(
        stderr.contains("a value is required for '--filter <FILTER>'"),
        "{stderr}"
    );

    // `head` shares the vocabulary (one definition, two commands).
    let (code, _, stderr) = run_wing(&["head", SESSION_ID, "-t", "bogus"], &home).await;
    assert_eq!(code, 2, "stderr: {stderr}");
    assert!(stderr.contains("possible values"), "{stderr}");

    let _ = std::fs::remove_dir_all(&home);
}
