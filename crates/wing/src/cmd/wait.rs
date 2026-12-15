//! `wing wait` — block until specified sessions reach idle.
//!
//! Semantics: **wait for idle**. A session is "done" when its status
//! becomes `idle` or `inactive`. We do not distinguish "task hasn't
//! started yet" from "task already finished" — if it's idle, it's done.
//!
//! An idle session still reports **which turn** closed it: the idle exits read
//! `/api/session/status`'s `last_turn_subtype` (success / error_during_execution /
//! error_max_turns) into `subtype` / `is_error`, and echo `last_turn_end` so the
//! caller can tell *when* that outcome closed. A session that has never closed a
//! turn carries neither field and keeps the `success` the idle exits reported
//! before those fields were mirrored.
//!
//! Uses a hybrid approach: subscribes to session events via WebSocket
//! for fast TurnResult notification (live events only, narrowed to the
//! `turn_result` kind), and polls HTTP `/api/session/status` every 1 second
//! as a safety net (prevents starvation if the WS event is missed due to
//! subscription timing).
//!
//! The poll asks the **lightweight** endpoint: it only ever reads `status`,
//! and `/api/session/info` rebuilds the whole 45-field snapshot (system
//! prompt, skills, context stats, ~8 KB) per call — at 1 Hz per pending
//! session that was ~94% of the gateway's HTTP requests. Both endpoints share
//! `require_session`, so the error surface (404 / `session_archived`) is the
//! same. A gateway that predates `/api/session/status` answers 404 to the
//! initial check below, which reports it as that session's failure (no retry
//! loop) — there is no fallback to `/api/session/info`; 0.x does not carry
//! compatibility branches for mismatched versions.
//!
//! `--timeout N` is a **budget for the waiting**, not a number of polls: the
//! deadline is taken right after the subscriptions are in place and before the
//! first status probe, every HTTP await from there on is bounded by it
//! (`tokio::time::timeout_at`), and the loop itself has a deadline arm so a
//! probe that hangs cannot keep the wait open. The only work that runs past the
//! deadline is the best-effort unsubscribe sweep, capped at [`CLEANUP_CAP`]:
//! once the budget starts, `wing wait --timeout N` ends within
//! `N + CLEANUP_CAP` however slow the gateway is and however many sessions are
//! still pending.
//!
//! Setup is deliberately outside that budget — gateway discovery, the WS
//! handshake and the per-session `subscribe` requests all run before it, so a
//! gateway that needs to boot does not eat the waiting time. They are bounded
//! only by the HTTP client's 60 s request timeout (the WS handshake by the
//! connection itself), so a gateway that stops answering *before* the wait
//! starts can still delay the start of the budget; `--timeout` does not cover
//! that.
//!
//! # Example (orchestrator pattern)
//!
//! ```sh
//! SID1=$(wing run -p "task 1" --json | jq -r .session_id)
//! SID2=$(wing run -p "task 2" --json | jq -r .session_id)
//! wing wait "$SID1" "$SID2"
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::collections::HashSet;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use tokio::time::interval;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::SessionStatusResponse;

use super::common;
use crate::gateway::CloseReason;
use crate::gateway::GatewayClient;
use crate::protocol::SessionMessage;
use crate::protocol::WingEvent;

/// Per-session result tracked during wait.
#[derive(Serialize, Clone)]
struct SessionResult {
    session_id: String,
    status: String,
    subtype: String,
    is_error: bool,
    result: String,
    num_messages: i64,
    /// Only the idle exits know when the outcome closed — `last_turn_end` is
    /// echoed verbatim from `/api/session/status` (an opaque local naive ISO
    /// string) and omitted from the JSON when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    last_turn_end: Option<String>,
}

/// Output of `wing wait`.
#[derive(Serialize)]
struct WaitOutput {
    results: Vec<SessionResult>,
}

/// Entry point for `wing wait`.
pub async fn run_wait(session_ids: &[String], timeout_secs: u64, json: bool) -> ExitCode {
    match wait_inner(session_ids, timeout_secs).await {
        Ok(output) => {
            if json {
                common::print_json_compact(&output);
            } else {
                print_text(&output);
            }
            // Exit code: FAILURE if any session had an error.
            let any_error = output.results.iter().any(|r| r.is_error);
            if any_error {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => common::fail("wait", e),
    }
}

async fn wait_inner(session_ids: &[String], timeout_secs: u64) -> Result<WaitOutput> {
    if session_ids.is_empty() {
        anyhow::bail!("no session IDs provided");
    }

    // 1. Ensure gateway is running.
    let (host, port) = common::ensure_gateway().await?;
    let ws_url = format!("ws://{host}:{port}/ws");
    let http_base = format!("http://{host}:{port}");
    let api_key = common::load_api_key();
    let api_key_ref = api_key.as_deref();

    // 2. WS connect (for TurnResult events).
    let mut gateway = GatewayClient::connect(&ws_url, api_key_ref).await?;
    let client_id = gateway.client_id().to_string();

    // 3. HTTP client.
    let http = GatewayApiClient::new(&http_base, api_key_ref)
        .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?;

    // 4. Subscribe to each session.
    //
    // `wing wait` reads exactly one thing off the socket — `TurnResult` (see the
    // match in `handle_wait_event`) — so it says so in the request: no history
    // snapshot (`replay:false`) and only that event type (`kinds`). Anything
    // else (reasoning / tool_call_stream increments, and up to 2.4 MB of
    // `sync_session` per subscription) was built, serialized and shipped only
    // to be dropped here. Widen the `kinds` list whenever `handle_wait_event`
    // starts reading another variant.
    for sid in session_ids {
        http.subscribe_live_kinds(sid, &client_id, &["turn_result"])
            .await
            .map_err(|e| anyhow::anyhow!("Failed to subscribe to {sid}: {e}"))?;
    }

    // 5. Initialize tracking state.
    let mut pending: HashSet<String> = session_ids.iter().cloned().collect();
    let mut results: Vec<SessionResult> = Vec::new();

    // The waiting runs on one budget, taken after the subscriptions and
    // **before** the first probe: a slow initial check used to run before the
    // clock even started, so `--timeout 2` returned 17 s later and still called
    // it a timeout. Setup (steps 1-4) stays outside the budget on purpose —
    // see the module docs.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

    // 6. Check initial status — "wait for idle" means idle/inactive → done now.
    //
    // Bounded by that same deadline (see `mark_timeouts` for what happens to a
    // session that is dropped here).
    let _ = tokio::time::timeout_at(deadline, async {
        for sid in session_ids {
            match http.get_session_status(sid).await {
                Ok(st) => {
                    if is_idle(&st.status) {
                        // Already idle — fetch result and mark done.
                        //
                        // Push before removing: `idle_result` awaits
                        // (`fetch_last_result`), and until it returns `sid` is
                        // still in `pending` — the invariant `mark_timeouts`
                        // relies on when the deadline drops this block.
                        results.push(idle_result(&http, sid, st).await);
                        pending.remove(sid);
                    }
                }
                Err(e) => {
                    // Session not found or error — treat as done with error.
                    // (A gateway without `/api/session/status` lands here too: 404 →
                    // one failed result per session, never a poll loop.)
                    tracing::warn!("Failed to get status for {sid}: {e}");
                    results.push(SessionResult {
                        session_id: sid.clone(),
                        status: "unknown".into(),
                        subtype: "error".into(),
                        is_error: true,
                        result: format!("failed to get session status: {e}"),
                        num_messages: 0,
                        last_turn_end: None,
                    });
                    pending.remove(sid);
                }
            }
        }
    })
    .await;

    // 7. Hybrid event loop: WS events + HTTP polling.
    //
    // The WS arm is **fail-fast**: a dead event stream is a fatal error, not a
    // reason to keep looping. `recv_event()` returns `None` as soon as the read
    // task ends, and a closed tokio channel returns `None` *immediately* — the
    // old `warn!`-and-continue behavior turned this into a 100% CPU busy loop
    // until the timeout while the actual cause (frame limit / close frame / IO
    // error) stayed invisible. Consumers must be able to say why (and to which
    // sessions) the wait failed, so they can decide whether re-running is
    // useful at all.
    let mut poll_timer = interval(Duration::from_secs(1));
    // A sweep that ran past a tick must not be followed by a burst of catch-up
    // sweeps: on a slow gateway that multiplies the very HTTP load the sweep is
    // waiting on. `Delay` pushes the next tick a full interval out instead.
    poll_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // First tick fires immediately; skip it.
    poll_timer.tick().await;

    let mut fatal: Option<anyhow::Error> = None;

    while !pending.is_empty() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            mark_timeouts(&mut pending, &mut results, timeout_secs);
            break;
        }

        tokio::select! {
            // `biased`: arms are polled in order, so a deadline that is already
            // due wins over an event or tick that is due at the same instant —
            // "at the deadline" is a timeout, not one more round.
            //
            // The cost: under `biased`, `poll_timer` sits behind `recv_event`,
            // so a continuously ready event stream can starve the 1 Hz poll.
            // WS is the fast path (an event finishes the wait), and the deadline
            // arm below is what still guarantees the loop ends.
            biased;

            // Deadline arm: the loop must not depend on an arm returning to
            // notice the time. Without this, a poll already in flight (up to
            // the HTTP client's 60 s request timeout, per pending session) held
            // the wait open past `--timeout`.
            _ = tokio::time::sleep_until(deadline) => break,

            // WS event path: fast TurnResult notification.
            event = gateway.recv_event() => {
                if let Err(e) = handle_wait_event(
                    event,
                    &mut pending,
                    &mut results,
                    gateway.close_reason(),
                ) {
                    fatal = Some(e);
                    break;
                }
            }

            // HTTP polling path: safety net (every 1s).
            // "Wait for idle": if status is idle/inactive → done.
            // Only the lightweight endpoint: this runs once per second per
            // pending session, and it only ever reads `status`.
            _ = poll_timer.tick() => {
                let to_check: Vec<String> = pending.iter().cloned().collect();
                // The whole sweep shares the leftover budget: deadlines are
                // checked per await, so one hanging probe used to add its full
                // client timeout (× pending sessions) to the wait.
                let _ = tokio::time::timeout_at(deadline, async {
                    for sid in to_check {
                        if let Ok(st) = http.get_session_status(&sid).await
                            && is_idle(&st.status)
                        {
                            // Compute first, then write: while `idle_result`
                            // awaits, `sid` is still in `pending`, so a drop at
                            // the deadline leaves it for `mark_timeouts` (see
                            // the invariant there). `pending.remove` before the
                            // await would lose the session outright.
                            let res = idle_result(&http, &sid, st).await;
                            pending.remove(&sid);
                            results.push(res);
                        }
                    }
                })
                .await;
            }
        }
    }

    // Whatever is still pending when the deadline ended the loop is a timeout
    // (`mark_timeouts` drains `pending`, so this is a no-op on the paths that
    // already marked them).
    if fatal.is_none() {
        mark_timeouts(&mut pending, &mut results, timeout_secs);
    }

    // 8. Unsubscribe (best effort) — runs on both the normal and the fatal path.
    //
    // One shared budget for the whole sweep, with every call in flight at once:
    // `session_ids` is the full input (not just what is still pending), and a
    // per-session timeout would let a hanging gateway charge the cleanup N
    // times over — the overshoot would just move from the poll arm to here.
    let cleanup_deadline = tokio::time::Instant::now() + CLEANUP_CAP;
    let _ = tokio::time::timeout_at(
        cleanup_deadline,
        futures_util::future::join_all(
            session_ids
                .iter()
                .map(|sid| http.unsubscribe(sid, &client_id)),
        ),
    )
    .await;

    if let Some(e) = fatal {
        return Err(e);
    }

    // Sort results to match input order.
    let mut ordered: Vec<SessionResult> = Vec::new();
    for sid in session_ids {
        if let Some(r) = results.iter().find(|r| &r.session_id == sid) {
            ordered.push(r.clone());
        }
    }
    // Append any results not in the original order (e.g. timeouts).
    for r in results {
        if !ordered.iter().any(|o| o.session_id == r.session_id) {
            ordered.push(r);
        }
    }

    Ok(WaitOutput { results: ordered })
}

/// A session is idle (done) if its status is `idle` or `inactive`.
fn is_idle(status: &str) -> bool {
    status == "idle" || status == "inactive"
}

/// Upper bound on the best-effort unsubscribe sweep that ends a wait.
///
/// Unsubscribing is best-effort (dropping the connection clears the
/// subscription anyway), and it is the only work that runs after the deadline:
/// this cap is what makes `wing wait --timeout N` end within `N + CLEANUP_CAP`
/// no matter how many sessions are being cleaned up or how slow the gateway is.
const CLEANUP_CAP: Duration = Duration::from_millis(500);

/// Record every still-pending session as a timeout.
///
/// # Invariant
///
/// A `timeout_at(deadline, …)` block can be dropped at any await, and when it
/// is, **every session id is in exactly one of `pending` or `results`**: inside
/// those blocks a `sid` must never sit in the "removed from `pending`, not yet
/// pushed to `results`" state across an `await`. That is why the sweeps compute
/// first and write afterwards (`let res = idle_result(…).await;` then the
/// synchronous `pending.remove` / `results.push`) — whoever lands here after a
/// drop can still account for every id.
///
/// `pending.drain()` makes this idempotent: the loop top, the deadline arm and
/// the post-loop sweep all funnel into the same accounting.
fn mark_timeouts(
    pending: &mut HashSet<String>,
    results: &mut Vec<SessionResult>,
    timeout_secs: u64,
) {
    for sid in pending.drain() {
        results.push(SessionResult {
            session_id: sid,
            status: "timeout".into(),
            subtype: "timeout".into(),
            is_error: true,
            result: format!("timed out after {timeout_secs}s"),
            num_messages: 0,
            last_turn_end: None,
        });
    }
}

/// How an idle exit reads the outcome off the status probe.
///
/// The verdict is the gateway's own: `last_turn_subtype` is the subtype the
/// closing `turn_result` carried (success / error_during_execution /
/// error_max_turns), so `is_error` here matches what the WS exit would report.
///
/// A session that has never closed a turn has no `last_turn_subtype`; it stays
/// on `success`, the value the idle exits reported unconditionally before.
///
/// It is the **last closed turn**, not necessarily "the turn you were waiting
/// for": `wing wait` does not track turn identity, and an interrupted turn
/// writes no `turn_result` (the fields stay on the previous turn). The echoed
/// `last_turn_end` is the caller's handle on that — compare it with the moment
/// you dispatched the prompt: a `last_turn_end` that is not after that moment
/// means this turn never closed and the subtype is the previous turn's. (A
/// session that was already idle when the wait started is the normal case: its
/// `last_turn_end` predates the wait and is still its own verdict.)
fn idle_outcome(last_turn_subtype: Option<&str>) -> (String, bool) {
    let subtype = last_turn_subtype.unwrap_or("success").to_string();
    let is_error = subtype != "success";
    (subtype, is_error)
}

/// The result of an idle exit: the gateway's last-turn verdict plus a
/// best-effort `result` from the session history.
///
/// Both idle exits — the initial status check and the 1 Hz poll — end here:
/// they are the same outcome reached two ways, and a second copy would drift.
async fn idle_result(
    http: &GatewayApiClient,
    sid: &str,
    st: SessionStatusResponse,
) -> SessionResult {
    let (result_text, num_messages) = fetch_last_result(http, sid).await;
    let (subtype, is_error) = idle_outcome(st.last_turn_subtype.as_deref());
    SessionResult {
        session_id: sid.to_string(),
        status: st.status,
        subtype,
        is_error,
        result: result_text,
        num_messages,
        last_turn_end: st.last_turn_end,
    }
}

/// Apply one WS event to the wait state.
///
/// `Err` means the event stream is gone: the caller MUST abort the wait
/// instead of looping on (a dead stream can never report the remaining
/// sessions, and `recv()` on the closed channel returns `None` instantly).
///
/// Kept as a pure function (no I/O) so the fail-fast decision is unit-testable
/// without a gateway.
fn handle_wait_event(
    event: Option<WingEvent>,
    pending: &mut HashSet<String>,
    results: &mut Vec<SessionResult>,
    close_reason: Option<&CloseReason>,
) -> Result<()> {
    match event {
        Some(WingEvent::TurnResult {
            subtype,
            is_error,
            result,
            num_turns,
            meta,
            ..
        }) => {
            let sid = meta.session_id.unwrap_or_default();
            if pending.remove(&sid) {
                results.push(SessionResult {
                    session_id: sid.clone(),
                    status: "idle".into(),
                    subtype,
                    is_error,
                    result: result.unwrap_or_default(),
                    num_messages: num_turns,
                    last_turn_end: None,
                });
            }
            Ok(())
        }
        // Other events are ignored: the subscription's `kinds` keeps the live
        // stream to `turn_result` already, and the direct pushes it cannot
        // filter (`session_init` / `context_stats` from `_push_sync`) are not
        // wait's business either.
        Some(_) => Ok(()),
        None => Err(ws_stream_ended_error(close_reason, pending)),
    }
}

/// Build the fatal error for a terminated event stream.
///
/// Carries both halves of the diagnosis: *why* the stream died (so the
/// orchestrator knows whether re-running could ever help) and *which* sessions
/// were still pending (so it knows what to re-run).
fn ws_stream_ended_error(
    close_reason: Option<&CloseReason>,
    pending: &HashSet<String>,
) -> anyhow::Error {
    let reason = match close_reason {
        Some(r) => r.describe(),
        None => "no close reason recorded".to_string(),
    };
    let mut waiting: Vec<&str> = pending.iter().map(|s| s.as_str()).collect();
    waiting.sort_unstable(); // HashSet order is unstable — keep the message stable.
    anyhow::anyhow!(
        "gateway event stream closed ({reason}); still waiting for {} session(s): {}",
        waiting.len(),
        waiting.join(", "),
    )
}

/// Fetch the last assistant message from a session as a best-effort result.
async fn fetch_last_result(http: &GatewayApiClient, sid: &str) -> (String, i64) {
    match http.get_session(sid).await {
        Ok(resp) => {
            // Find last assistant message with content (decoded through the
            // shared history mirror — undecodable payloads are skipped).
            for msg_val in resp.messages.iter().rev() {
                let Ok(msg) = SessionMessage::from_json(msg_val) else {
                    continue;
                };
                if msg.role == "assistant" && !msg.content.is_empty() {
                    let count = resp.messages.len() as i64;
                    return (msg.content, count);
                }
            }
            (String::new(), resp.messages.len() as i64)
        }
        Err(_) => (String::new(), 0),
    }
}

fn print_text(output: &WaitOutput) {
    for r in &output.results {
        println!("session_id:   {}", r.session_id);
        println!("  status:        {}", r.status);
        if let Some(end) = &r.last_turn_end {
            println!("  last_turn_end: {end}");
        }
        println!("  subtype:       {}", r.subtype);
        println!("  is_error:      {}", r.is_error);
        println!("  num_messages:  {}", r.num_messages);
        // Truncate long results for display.
        let result_display = common::truncate_chars(&r.result, 200);
        println!("  last_text:     {result_display}");
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::EventMeta;

    fn turn_result(sid: &str, is_error: bool) -> WingEvent {
        WingEvent::TurnResult {
            uuid: "u".into(),
            subtype: if is_error { "error" } else { "success" }.into(),
            is_error,
            result: Some("done".into()),
            num_turns: 3,
            duration_ms: 100,
            usage: None,
            errors: vec![],
            meta: EventMeta {
                created_at: "2026-01-01T00:00:00+00:00".into(),
                session_id: Some(sid.into()),
                request_id: "r".into(),
            },
        }
    }

    fn pending_of(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// A row an idle exit records for a session that finished cleanly.
    fn idle_row(sid: &str) -> SessionResult {
        SessionResult {
            session_id: sid.to_string(),
            status: "idle".into(),
            subtype: "success".into(),
            is_error: false,
            result: "done".into(),
            num_messages: 3,
            last_turn_end: None,
        }
    }

    /// The idle exits read the gateway's last-turn verdict instead of the
    /// `success` constant they used to write (an `error_during_execution`
    /// session reported success + exit 0).
    #[test]
    fn idle_outcome_reads_the_last_turn_subtype() {
        // No field = the session never closed a turn: byte-for-byte the
        // pre-fix answer.
        assert_eq!(idle_outcome(None), ("success".to_string(), false));
        assert_eq!(
            idle_outcome(Some("success")),
            ("success".to_string(), false)
        );
        // Every non-success subtype in the gateway's value domain is an error —
        // `wing wait`'s exit code is `any(is_error)`.
        for subtype in ["error_during_execution", "error_max_turns"] {
            assert_eq!(
                idle_outcome(Some(subtype)),
                (subtype.to_string(), true),
                "{subtype} must be an error"
            );
        }
        // Verbatim passthrough: an unknown subtype is still not swallowed.
        assert_eq!(idle_outcome(Some("error")), ("error".to_string(), true));
    }

    #[test]
    fn turn_result_records_session_and_clears_pending() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();

        handle_wait_event(
            Some(turn_result("s1", false)),
            &mut pending,
            &mut results,
            None,
        )
        .unwrap();

        assert_eq!(pending, pending_of(&["s2"]));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, "s1");
        assert_eq!(results[0].num_messages, 3);
        assert!(!results[0].is_error);
    }

    #[test]
    fn unknown_events_are_ignored() {
        let mut pending = pending_of(&["s1"]);
        let mut results = Vec::new();

        let event = WingEvent::Done {
            meta: EventMeta {
                created_at: "2026-01-01T00:00:00+00:00".into(),
                session_id: Some("s1".into()),
                request_id: "r".into(),
            },
        };
        handle_wait_event(Some(event), &mut pending, &mut results, None).unwrap();

        assert_eq!(pending, pending_of(&["s1"]));
        assert!(results.is_empty());
    }

    /// The regression this change fixes: a dead event stream must fail the
    /// wait instead of being swallowed (`warn!` + continue ⇒ busy loop).
    #[test]
    fn terminated_event_stream_is_fatal() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();
        let reason = CloseReason::FrameTooLarge {
            size: 22_151_988,
            max_size: 16_777_216,
        };

        let err = handle_wait_event(None, &mut pending, &mut results, Some(&reason))
            .expect_err("None must be fatal");

        let text = err.to_string();
        assert!(text.contains("22151988"), "{text}");
        assert!(text.contains("16777216"), "{text}");
        // Both remaining sessions listed, in stable order.
        assert!(text.contains("still waiting for 2 session(s)"), "{text}");
        assert!(text.contains("s1, s2"), "{text}");
        // Nothing was recorded as a result — the wait did not "finish".
        assert!(results.is_empty());
    }

    #[test]
    fn every_close_reason_is_reported() {
        for reason in [
            CloseReason::CloseFrame {
                code: 1000,
                reason: "bye".into(),
            },
            CloseReason::ReadError {
                detail: "connection reset by peer".into(),
            },
            CloseReason::StreamEnded,
            CloseReason::ChannelClosed,
        ] {
            let mut pending = pending_of(&["s1"]);
            let mut results = Vec::new();
            let err = handle_wait_event(None, &mut pending, &mut results, Some(&reason))
                .expect_err("None must be fatal");
            let text = err.to_string();
            assert!(text.contains(&reason.describe()), "{text}");
        }
    }

    #[test]
    fn missing_close_reason_still_fails_with_context() {
        let mut pending = pending_of(&["s1"]);
        let mut results = Vec::new();
        let err = handle_wait_event(None, &mut pending, &mut results, None)
            .expect_err("None must be fatal");
        let text = err.to_string();
        assert!(text.contains("no close reason recorded"), "{text}");
        assert!(text.contains("s1"), "{text}");
    }

    /// A `TurnResult` for an unknown session must not panic or add results.
    #[test]
    fn turn_result_for_untracked_session_is_ignored() {
        let mut pending = pending_of(&["s1"]);
        let mut results = Vec::new();
        handle_wait_event(
            Some(turn_result("other", false)),
            &mut pending,
            &mut results,
            None,
        )
        .unwrap();
        assert_eq!(pending, pending_of(&["s1"]));
        assert!(results.is_empty());
    }

    /// Every session still pending when time runs out is accounted for — one
    /// `timeout` / `is_error` result each, no `last_turn_end` (only an idle exit
    /// knows when a turn closed), and no session is dropped.
    #[test]
    fn mark_timeouts_accounts_for_every_remaining_session() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();

        mark_timeouts(&mut pending, &mut results, 2);

        assert!(pending.is_empty(), "nothing may be left pending");
        assert_eq!(results.len(), 2, "every pending session gets one result");
        for r in &results {
            assert_eq!(r.status, "timeout");
            assert_eq!(r.subtype, "timeout");
            assert!(r.is_error);
            assert_eq!(r.result, "timed out after 2s");
            assert_eq!(r.num_messages, 0);
            assert!(r.last_turn_end.is_none(), "only the idle exits know one");
        }
        let mut ids: Vec<&str> = results.iter().map(|r| r.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["s1", "s2"]);
    }

    /// The loop top, the deadline arm and the post-loop sweep all end here, so
    /// the second call must be a no-op (no duplicate rows for one session).
    #[test]
    fn mark_timeouts_is_idempotent() {
        let mut pending = pending_of(&["s1"]);
        let mut results = Vec::new();

        mark_timeouts(&mut pending, &mut results, 1);
        mark_timeouts(&mut pending, &mut results, 1);

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, "s1");
    }

    /// A row an idle exit already recorded is not touched, and the pending half
    /// still gets its timeout: one row per requested session, mixed verdicts.
    #[test]
    fn mark_timeouts_keeps_already_recorded_results() {
        let mut pending = pending_of(&["s2"]);
        let mut results = vec![idle_row("s1")];

        mark_timeouts(&mut pending, &mut results, 2);

        let mut ids: Vec<&str> = results.iter().map(|r| r.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["s1", "s2"], "one row per requested session");
        let s1 = results.iter().find(|r| r.session_id == "s1").unwrap();
        assert_eq!(s1.status, "idle", "a recorded verdict stays as recorded");
        assert_eq!(s1.subtype, "success");
        assert!(!s1.is_error);
        let s2 = results.iter().find(|r| r.session_id == "s2").unwrap();
        assert_eq!(s2.subtype, "timeout");
    }

    /// The state a `timeout_at` drop actually leaves behind: the sweep recorded
    /// one session and was dropped mid-way through the next one. Every id is
    /// still in exactly one of `pending` / `results`, so `mark_timeouts`
    /// completes the output without losing or duplicating a row.
    #[tokio::test]
    async fn a_sweep_dropped_mid_way_leaves_every_session_accounted_for() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results: Vec<SessionResult> = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(10);

        let _ = tokio::time::timeout_at(deadline, async {
            // s1: the probe answered idle — compute then write, synchronously.
            results.push(idle_row("s1"));
            pending.remove("s1");
            // s2: this probe never answers; the deadline drops it here.
            std::future::pending::<()>().await;
        })
        .await;

        // The drop left s1 recorded and s2 still pending — never both, never
        // neither.
        assert_eq!(pending, pending_of(&["s2"]));
        assert_eq!(results.len(), 1);

        mark_timeouts(&mut pending, &mut results, 2);

        let mut ids: Vec<&str> = results.iter().map(|r| r.session_id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["s1", "s2"], "one row per requested session");
    }

    /// `--timeout 0` is a budget that is already spent: the deadline is past
    /// before the initial probe can answer, so the wait never runs a poll round
    /// and every session lands in `mark_timeouts`. (The loop top's
    /// `remaining.is_zero()` and the `sleep_until` arm agree on this;
    /// `sleep_until` on an elapsed deadline completes at once.)
    #[tokio::test]
    async fn zero_timeout_is_already_spent() {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(0);
        assert!(
            deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .is_zero(),
            "a 0s budget leaves no time to probe"
        );
        // A probe under that deadline never gets to answer.
        assert!(
            tokio::time::timeout_at(deadline, std::future::pending::<()>())
                .await
                .is_err(),
            "an elapsed deadline must fire immediately"
        );

        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();
        mark_timeouts(&mut pending, &mut results, 0);
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.subtype == "timeout"));
        assert!(results[0].result.contains("after 0s"));
    }
}
