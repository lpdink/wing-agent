//! Batch archive, restore and release receipts from the real CLI.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::net::TcpStream;
use unicode_width::UnicodeWidthStr;

#[allow(dead_code)]
#[path = "common/e2e.rs"]
mod e2e;
use e2e::{read_request, request_target, run_wing, send_json_with_status, start_fake_gateway};

#[derive(Clone, Copy)]
struct Operation {
    args: &'static [&'static str],
    path: &'static str,
    archived: Option<bool>,
    changed: &'static str,
    skipped: &'static str,
}

const ARCHIVE: Operation = Operation {
    args: &["archive"],
    path: "/api/session/archive",
    archived: Some(true),
    changed: "archived",
    skipped: "already archived",
};
const RESTORE: Operation = Operation {
    args: &["archive", "--restore"],
    archived: Some(false),
    changed: "restored",
    skipped: "not archived",
    ..ARCHIVE
};
const RELEASE: Operation = Operation {
    args: &["release"],
    path: "/api/session/release",
    archived: None,
    changed: "released",
    skipped: "not loaded",
};
const OPERATIONS: [Operation; 3] = [ARCHIVE, RESTORE, RELEASE];
const A: &str = "team-nightly-build-20261227-worker-A";
const B: &str = "team-nightly-build-20261227-worker-B";
const C: &str = "team-nightly-build-20261227-worker-C";
static NEXT_HOME: AtomicUsize = AtomicUsize::new(0);
const BUSY: &str = "session is pinned: status=working";

#[derive(Clone, Copy)]
enum Outcome {
    Changed,
    Skipped,
    Busy,
}
use Outcome::{Busy, Changed, Skipped};

struct Gateway {
    replies: Vec<(&'static str, Value)>,
    requests: Mutex<Vec<(String, String, Value)>>,
}

async fn serve(mut stream: TcpStream, gateway: Arc<Gateway>) {
    let mut buf = Vec::new();
    while let Some((head, body)) = read_request(&mut stream, &mut buf).await {
        let method = head.split_whitespace().next().unwrap();
        let target = request_target(&head);
        let (status, reply) = if (method, target) == ("GET", "/api/health") {
            (
                "200 OK",
                json!({"service": "wing-gateway", "status": "ok", "version": "test", "uptime": 1}),
            )
        } else {
            let mut requests = gateway.requests.lock().unwrap();
            let next = requests.len();
            let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
            requests.push((method.to_owned(), target.to_owned(), body));
            gateway.replies.get(next).cloned().unwrap_or((
                "500 Internal Server Error",
                json!({"detail": "unexpected request"}),
            ))
        };
        send_json_with_status(&mut stream, status, &reply.to_string())
            .await
            .unwrap();
    }
}

async fn receipt(op: Operation, rows: &[(&str, Outcome)], json_output: bool) -> String {
    let replies = rows
        .iter()
        .map(|&(sid, outcome)| {
            let (changed, detail) = match outcome {
                Changed => (true, op.changed),
                Skipped => (false, op.skipped),
                Busy => return ("409 Conflict", json!({"error": "conflict", "detail": BUSY})),
            };
            let reply = match op.archived {
                Some(archived) => json!({
                    "ok": true, "session_id": sid, "archived": archived,
                    "changed": changed, "detail": detail,
                }),
                None => json!({"ok": true, "released": changed, "detail": detail}),
            };
            ("200 OK", reply)
        })
        .collect();
    let gateway = Arc::new(Gateway {
        replies,
        requests: Mutex::default(),
    });
    let tag = NEXT_HOME.fetch_add(1, Ordering::Relaxed).to_string();
    let (home, _) = start_fake_gateway("wing-session-receipts", &tag, gateway.clone(), serve).await;
    let mut args = op.args.to_vec();
    if json_output {
        args.push("--json");
    }
    args.extend(rows.iter().map(|&(sid, _)| sid));
    let (code, stdout, stderr) = run_wing(&args, &home).await;
    std::fs::remove_dir_all(&home).unwrap();

    let expected_code = i32::from(rows.iter().any(|&(_, outcome)| matches!(outcome, Busy)));
    assert_eq!(
        code,
        expected_code,
        "{:?}, {} IDs: {stderr}",
        op.args,
        rows.len()
    );
    assert!(stderr.is_empty(), "{:?}: {stderr}", op.args);
    let expected_requests: Vec<_> = rows
        .iter()
        .map(|&(sid, _)| {
            let body = match op.archived {
                Some(archived) => json!({"session_id": sid, "archived": archived}),
                None => json!({"session_id": sid}),
            };
            ("POST".to_owned(), op.path.to_owned(), body)
        })
        .collect();
    assert_eq!(*gateway.requests.lock().unwrap(), expected_requests);
    stdout
}

fn assert_text_rows(op: Operation, text: &str, expected: &[(&str, Outcome)]) {
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap().split_whitespace().collect::<Vec<_>>(),
        ["SESSION", "ID", "RESULT", "DETAIL"]
    );
    assert!(lines.next().unwrap().bytes().all(|b| b == b'-'));
    let lines: Vec<_> = lines.collect();
    assert_eq!(lines.len(), expected.len());
    for (line, &(sid, outcome)) in lines.into_iter().zip(expected) {
        let cells = line
            .strip_prefix(sid)
            .and_then(|rest| rest.strip_prefix(' '))
            .unwrap_or_else(|| panic!("expected full first-column ID {sid:?} in {line:?}"));
        let (result, detail) = cells.trim_start().split_once(' ').unwrap();
        let detail = detail.trim_start();
        match outcome {
            Changed => assert_eq!((result, detail), (op.changed, op.changed)),
            Skipped => assert_eq!((result, detail), ("skipped", op.skipped)),
            Busy => {
                assert_eq!(result, "error");
                assert_eq!(detail, format!("session {sid}: API error (409): {BUSY}"));
            }
        }
    }
}

async fn assert_swapped_receipts(op: Operation) {
    assert!(A.len() > 30 && B.len() > 30 && A[..30] == B[..30]);
    let forward = [(A, Changed), (B, Skipped)];
    let backward = [(B, Changed), (A, Skipped)];
    let first = receipt(op, &forward, false).await;
    let second = receipt(op, &backward, false).await;
    assert_text_rows(op, &first, &forward);
    assert_text_rows(op, &second, &backward);
    assert_ne!(first, second);
}

#[tokio::test]
async fn archive_distinguishes_swapped_ids() {
    assert_swapped_receipts(ARCHIVE).await;
}

#[tokio::test]
async fn restore_distinguishes_swapped_ids() {
    assert_swapped_receipts(RESTORE).await;
}

#[tokio::test]
async fn release_distinguishes_swapped_ids() {
    assert_swapped_receipts(RELEASE).await;
}

#[tokio::test]
async fn receipts_keep_error_and_duplicate_rows_in_order() {
    let rows = [(A, Changed), (B, Busy), (C, Skipped), (A, Skipped)];
    for op in OPERATIONS {
        let text = receipt(op, &rows, false).await;
        assert_text_rows(op, &text, &rows);
    }
}

#[tokio::test]
async fn json_receipts_keep_action_state_and_error_details() {
    for op in OPERATIONS {
        for rows in [
            &[(A, Changed), (A, Skipped)][..],
            &[(A, Changed), (B, Busy), (C, Skipped)],
        ] {
            let text = receipt(op, rows, true).await;
            let expected: Vec<_> = rows.iter().map(|&(sid, outcome)| {
                let (changed, is_error, detail) = match outcome {
                    Changed => (true, false, op.changed.to_owned()),
                    Skipped => (false, false, op.skipped.to_owned()),
                    Busy => (false, true, format!("session {sid}: API error (409): {BUSY}")),
                };
                match op.archived {
                    Some(archived) => {
                        let mut row = json!({"session_id": sid, "changed": changed, "detail": detail, "is_error": is_error});
                        if !is_error {
                            row["archived"] = json!(archived);
                        }
                        row
                    }
                    None => json!({"session_id": sid, "released": changed, "detail": detail, "is_error": is_error}),
                }
            }).collect();
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({"results": expected})
            );
        }
    }
}

#[tokio::test]
async fn short_ascii_receipts_match_the_previous_layout() {
    let short = "s".repeat(24);
    let limit = "s".repeat(30);
    let rows = [(short.as_str(), Changed), (limit.as_str(), Skipped)];
    for op in OPERATIONS {
        let text = receipt(op, &rows, false).await;
        let short_only = receipt(op, &rows[..1], false).await;
        assert_eq!(
            short_only,
            text.lines().take(3).collect::<Vec<_>>().join("\n") + "\n"
        );
        assert_eq!(
            text,
            format!(
                "SESSION ID                     RESULT     DETAIL\n{}\n{short:30} {:10} {}\n{limit:30} skipped    {}\n",
                "-".repeat(70),
                op.changed,
                op.changed,
                op.skipped,
            )
        );
    }
}

#[tokio::test]
async fn receipts_align_mixed_unicode_widths_without_trimming_ids() {
    let prefix = "工".repeat(30);
    let first = format!("{prefix}A");
    let second = format!("{prefix}B");
    let rows = [
        (first.as_str(), Changed),
        (second.as_str(), Skipped),
        (" padded id ", Skipped),
    ];
    for op in OPERATIONS {
        let text = receipt(op, &rows, false).await;
        assert_text_rows(op, &text, &rows);
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap().find("RESULT"), Some(62));
        assert_eq!(lines.next().unwrap().len(), 101);
        for (line, &(sid, _)) in lines.zip(&rows) {
            let suffix = line.strip_prefix(sid).unwrap();
            let padding = suffix.len() - suffix.trim_start().len();
            assert_eq!(sid.width() + padding, 62, "{line}");
        }
    }
}

#[tokio::test]
async fn receipts_keep_all_127_pairs_and_bound_padding_for_oversized_ids() {
    let ids: Vec<_> = (2..=128)
        .flat_map(|n| ['A', 'B'].map(|suffix| format!("{}{suffix}", "s".repeat(n - 1))))
        .collect();
    let oversized = "o".repeat(256);
    let rows: Vec<_> = ids
        .iter()
        .enumerate()
        .map(|(index, sid)| (sid.as_str(), if index % 2 == 0 { Changed } else { Skipped }))
        .chain([(oversized.as_str(), Changed)])
        .collect();
    for op in OPERATIONS {
        let text = receipt(op, &rows, false).await;
        assert_text_rows(op, &text, &rows);
        let mut lines = text.lines();
        assert_eq!(lines.next().unwrap().find("RESULT"), Some(129));
        assert_eq!(lines.next().unwrap().len(), 168);
        for (line, &(sid, _)) in lines.zip(&rows) {
            let suffix = line.strip_prefix(sid).unwrap();
            let padding = suffix.len() - suffix.trim_start_matches(' ').len();
            let expected = if sid == oversized { 1 } else { 129 - sid.len() };
            assert_eq!(padding, expected, "{line}");
        }
    }
}
