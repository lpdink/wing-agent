//! `wing wait` — block until specified sessions reach idle.
//!
//! Semantics: **wait for idle**. A session is "done" when its status
//! becomes `idle` or `inactive`. We do not distinguish "task hasn't
//! started yet" from "task already finished" — if it's idle, it's done.
//!
//! `waiting` is the fourth ending. A session blocked on an open Ask is
//! `waiting`, not `idle`, and nothing on the scale of `--timeout` will make it
//! idle (an ask expires on its own only after minutes) — so the wait stops on
//! it instead of running out the clock: `status=waiting` / `subtype=ask_pending`,
//! with the question and the `tool_call_id` that unblocks it (see
//! [`waiting_result`]). The live `ask` event is the fast path; the 1 Hz poll
//! seeing `waiting` is the safety net for an ask that arrived before the
//! subscription, and its results get their detail filled in afterwards by one
//! snapshot.
//!
//! A `timeout` row says what the last probe saw — `timed out after 1800s
//! (last poll: status=working)` / `(last poll error: API error (503): …)` — and
//! stays plain `timed out after 1800s` when there was nothing to report. A
//! **404** from the poll is not that kind of silence: the session is gone
//! (deleted, archived, or lost by the gateway), so the wait ends there with
//! `status=gone` / `subtype=not_found` and [`common::session_error`]'s wording —
//! the same verdict `wing info` / `wing interrupt` print, and the one the
//! initial check has always reported as `unknown` / `error`. Every other probe
//! failure (5xx, transport, 401/403) is recorded and the wait keeps going.
//!
//! An idle session still reports **which turn** closed it: the idle exits read
//! `/api/session/status`'s `last_turn_subtype` (success / error_during_execution /
//! error_max_turns) into `subtype` / `is_error`, and echo `last_turn_end` so the
//! caller can tell *when* that outcome closed. A session that has never closed a
//! turn carries neither field and keeps the `success` the idle exits reported
//! before those fields were mirrored.
//!
//! Uses a hybrid approach: subscribes to session events via WebSocket
//! for fast TurnResult (and Ask) notification (live events only, narrowed to
//! the `turn_result` + `ask` kinds), and polls HTTP `/api/session/status`
//! every 1 second as a safety net (prevents starvation if the WS event is
//! missed due to subscription timing).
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
//! deadline is the best-effort unsubscribe sweep, capped at [`CLEANUP_CAP`], and
//! — only when a `waiting` result still needs its question detail filled in —
//! one snapshot round trip under [`ASK_DETAIL_CAP`]: once the budget starts,
//! `wing wait --timeout N` ends within
//! `N + CLEANUP_CAP + ASK_DETAIL_CAP` however slow the gateway is and however
//! many sessions are still pending.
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

use std::collections::HashMap;
use std::collections::HashSet;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;
use tokio::time::interval;
use wing_api_client::ApiClientError;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::SessionStatusResponse;

use super::asks::{PendingAsk, collect_asks};
use super::common;
use crate::gateway::CloseReason;
use crate::gateway::GatewayClient;
use crate::protocol::SessionMessage;
use crate::protocol::SessionSnapshot;
use crate::protocol::SessionStatus;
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
    /// The asks a `waiting` session is blocked on (empty for every other
    /// outcome, and omitted from the JSON when empty).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pending_asks: Vec<PendingAsk>,
}

/// `subtype` of a wait that stopped because the session asked a question.
const SUBTYPE_ASK_PENDING: &str = "ask_pending";

/// `subtype` of a `waiting` verdict whose ask was settled in the gap between
/// the status probe and the snapshot that was going to name it (answered /
/// cancelled / expired) — there is nothing left to answer.
const SUBTYPE_ASK_SETTLED: &str = "ask_settled";

/// How long the (rare) ask-detail backfill may take, shared by every `waiting`
/// session in one wait. The snapshot it fetches is a single round trip on
/// loopback; this is the cap, not the expectation.
const ASK_DETAIL_CAP: Duration = Duration::from_millis(1000);

/// The result of a session that is blocked on an open Ask: waiting cannot carry
/// it to an idle — not on the scale of `--timeout` (an ask can expire on its
/// own after minutes, but that is the caller's clock, not this wait's).
///
/// `is_error` stays `true` (and the exit code stays 1) — the session did not
/// settle, which is what callers already branch on. What changes is *when*
/// they learn it (on the ask, not after the whole timeout) and that the result
/// names the ask that unblocks it.
///
/// Synchronous on purpose (formatting only, no I/O): every call site pairs it
/// with `pending.remove(&sid)`, and the invariant in [`mark_timeouts`] needs
/// those writes to have no await between them.
fn waiting_result(session_id: String, asks: Vec<PendingAsk>) -> SessionResult {
    let hint = match asks.first() {
        None => format!("run `wing asks {session_id}` to see the question"),
        Some(ask) => {
            // The reply is one `-p` line per question, in order, each prefixed
            // with that question's tab label (`_answer_text` in
            // `libs/core/wing/tools/builtin/ask_user.py`). A one-line template
            // would answer the first question only, so an ask with several
            // questions names every one of them.
            let questions = &ask.questions;
            let first = questions.first().map_or_else(
                || "<header>: <answer>".to_string(),
                |q| format!("{}: <answer>", q.tab_label()),
            );
            let mut hint = format!(
                "answer it with `wing run -r {session_id} --tool-call-id {} -p \"{first}\"`",
                ask.tool_call_id
            );
            if questions.len() > 1 {
                let labels = questions
                    .iter()
                    .map(|q| q.tab_label())
                    .collect::<Vec<_>>()
                    .join(", ");
                hint.push_str(&format!(
                    " — {} questions, one line each in this order: {labels}",
                    questions.len()
                ));
            }
            hint
        }
    };
    let detail = asks
        .iter()
        .flat_map(|ask| ask.questions.iter())
        .map(|q| format!("[{}] {}", q.tab_label(), common::single_line(&q.question)))
        .collect::<Vec<_>>()
        .join(" | ");
    let result = if detail.is_empty() {
        format!("session is waiting on an Ask; {hint}")
    } else {
        format!("session is waiting on an Ask ({detail}); {hint}")
    };
    SessionResult {
        session_id,
        status: SessionStatus::Waiting.as_str().to_string(),
        subtype: SUBTYPE_ASK_PENDING.into(),
        is_error: true,
        result,
        num_messages: 0,
        last_turn_end: None,
        pending_asks: asks,
    }
}

/// The `waiting` verdict when the snapshot reports **no** open ask.
///
/// The status probe said `waiting`, but by the time the snapshot answered the
/// ask had been settled (answered / cancelled / expired in that gap). Saying
/// "waiting on an Ask" and pointing at `wing asks` would send the caller to a
/// session with nothing to answer, so the result says what happened and names
/// the command that does make progress: waiting again (wait is idempotent).
fn ask_settled_result(session_id: String) -> SessionResult {
    let mut result = waiting_result(session_id.clone(), Vec::new());
    result.subtype = SUBTYPE_ASK_SETTLED.into();
    result.result = format!(
        "session was waiting on an Ask that is no longer pending (answered, cancelled, or expired); \
         run `wing wait {session_id}` again"
    );
    result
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
    // `wing wait` reads exactly two things off the socket — `turn_result` (the
    // turn closed) and `ask` (the turn cannot close: a session blocked on a
    // question does not reach idle on this wait's clock, so waiting it out is
    // waiting for nothing) — and it still wants neither a history snapshot nor
    // the token stream, so it says so in the request: `replay:false` + that
    // `kinds` list. Anything else was built, serialized and shipped only to be
    // dropped here.
    // Widen the `kinds` list whenever `handle_wait_event` starts reading another
    // variant.
    for sid in session_ids {
        http.subscribe_live_kinds(sid, &client_id, &["turn_result", "ask"])
            .await
            .map_err(|e| anyhow::anyhow!("Failed to subscribe to {sid}: {e}"))?;
    }

    // 5. Initialize tracking state.
    let mut pending: HashSet<String> = session_ids.iter().cloned().collect();
    let mut results: Vec<SessionResult> = Vec::new();
    // The last thing the probe said about each session — what a `timeout` row
    // adds to `timed out after Ns` (see [`LastSeen`]). Cleared for a session by
    // the success that follows a failure, since both halves write one entry.
    let mut last = LastSeen::default();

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
                    } else if is_waiting(&st.status) {
                        // Already blocked on an Ask — no tick needed: this
                        // session is not going to turn idle on this wait's
                        // clock. `waiting_result` is synchronous, so the two
                        // writes below have no await between them (the
                        // `mark_timeouts` invariant).
                        pending.remove(sid);
                        results.push(waiting_result(sid.clone(), Vec::new()));
                    } else {
                        // Still working: nothing to end the wait on, but a
                        // timeout that arrives before the first tick must still
                        // be able to say what the probe saw.
                        last.saw_status(sid, &st.status);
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
                        pending_asks: Vec::new(),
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
            mark_timeouts(&mut pending, &mut results, timeout_secs, &last);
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
            // A session blocked on an Ask (`waiting`) is done too — waiting
            // will not turn it idle; the backfill below names the question.
            // Only the lightweight endpoint: this runs once per second per
            // pending session, and it only ever reads `status`.
            _ = poll_timer.tick() => {
                let to_check: Vec<String> = pending.iter().cloned().collect();
                // The whole sweep shares the leftover budget: deadlines are
                // checked per await, so one hanging probe used to add its full
                // client timeout (× pending sessions) to the wait.
                let _ = tokio::time::timeout_at(deadline, async {
                    for sid in to_check {
                        match http.get_session_status(&sid).await {
                            Ok(st) if is_idle(&st.status) => {
                                // Compute first, then write: while `idle_result`
                                // awaits, `sid` is still in `pending`, so a drop at
                                // the deadline leaves it for `mark_timeouts` (see
                                // the invariant there). `pending.remove` before the
                                // await would lose the session outright.
                                let res = idle_result(&http, &sid, st).await;
                                pending.remove(&sid);
                                results.push(res);
                            }
                            Ok(st) if is_waiting(&st.status) => {
                                // The safety net for an ask this process never saw
                                // on the socket (the subscription came after the
                                // question, or the frame was lost): `waiting` alone
                                // is enough to know more waiting will not settle
                                // it.
                                // `waiting_result` is synchronous — no await between
                                // the two writes, so the sid is always in exactly
                                // one of pending / results. The detail is filled in
                                // after the loop (`fill_waiting_details`).
                                pending.remove(&sid);
                                results.push(waiting_result(sid, Vec::new()));
                            }
                            // Still working: record what the probe saw and keep
                            // waiting — this is what a `timeout` row reports.
                            Ok(st) => last.saw_status(&sid, &st.status),
                            // 404 is a verdict, not a hiccup: the session is not
                            // in memory and not on disk (deleted / archived /
                            // another gateway holds this home). Waiting out
                            // `--timeout` on it used to produce a row that was
                            // byte-for-byte the one for "still working".
                            // Synchronous: no await between the two writes (the
                            // `mark_timeouts` invariant).
                            Err(e) if e.is_not_found() => {
                                pending.remove(&sid);
                                results.push(gone_result(&sid, &e));
                            }
                            // Every other failure (5xx, transport, 401/403) is
                            // recorded and the wait keeps going: the session may
                            // still be fine, and the next probe can say so.
                            Err(e) => last.saw_error(&sid, &e),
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
        mark_timeouts(&mut pending, &mut results, timeout_secs, &last);
    }

    // 7.5 Ask detail backfill (best effort, bounded).
    //
    // A `waiting` result that came from the 1 Hz poll (or from the initial
    // check) knows *that* the session asked but not *what* — the status probe
    // is the lightweight one. One snapshot per such session fills in the
    // `tool_call_id` / questions the caller needs to answer it. This runs on
    // the rare path only: a wait subscribed before the ask ends on the event.
    // Any failure keeps the detail-less result (whose `result` line then points
    // at `wing asks <sid>`), so the answer survives a slow or unhappy gateway.
    //
    // It also runs on the timeout exit — a waiting result recorded before the
    // deadline still has detail to fill in — which is why the waiting budget in
    // the module docs is `N + CLEANUP_CAP + ASK_DETAIL_CAP`.
    if fatal.is_none() {
        fill_waiting_details(&mut gateway, &http, &client_id, &mut results).await;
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

/// A session is `waiting` when an Ask is outstanding for it — the state a wait
/// does not resolve by waiting. Spelled through the enum's own wire name, not a
/// literal, and not through a serializer: `is_waiting("")` must stay false even
/// if some future serialization step returns nothing.
fn is_waiting(status: &str) -> bool {
    status == SessionStatus::Waiting.as_str()
}

/// Upper bound on the best-effort unsubscribe sweep that ends a wait.
///
/// Unsubscribing is best-effort (dropping the connection clears the
/// subscription anyway), and it is the only work that runs after the deadline:
/// this cap is what makes `wing wait --timeout N` end within `N + CLEANUP_CAP`
/// no matter how many sessions are being cleaned up or how slow the gateway is.
const CLEANUP_CAP: Duration = Duration::from_millis(500);

/// What the last probe said about a session — the sentence a `timeout` row adds
/// to `timed out after Ns`.
///
/// One map, not two halves: a success overwrites the error a previous probe
/// recorded (the session answered, so the hiccup is not its last word), and a
/// failure overwrites the status. Whichever happened last is what the timeout
/// reports, which is the whole point — "still working" and "the gateway could
/// not answer" used to produce the same row.
///
/// Every method is synchronous (formatting only): the poll sweep records into it
/// inside the `timeout_at(deadline, …)` block, where the write must not sit
/// across an await (the [`mark_timeouts`] invariant).
#[derive(Default)]
struct LastSeen {
    seen: HashMap<String, String>,
}

impl LastSeen {
    /// The probe answered: `last poll: status=working`. Recorded for a status
    /// that is neither `idle` nor `waiting` — those leave `pending` instead.
    fn saw_status(&mut self, sid: &str, status: &str) {
        self.seen
            .insert(sid.to_string(), format!("last poll: status={status}"));
    }

    /// The probe failed (and not with a 404, which is a verdict of its own).
    ///
    /// The message is the client's Display, flattened and capped: `detail` on an
    /// `ApiClientError::Api` is the response body verbatim (a proxy's HTML error
    /// page can be multi-line and kilobytes long), and the row has to stay one
    /// line — [`common::single_line`] is what this file already does to foreign
    /// text (`waiting_result`'s question), and the cap matches the 200 chars the
    /// text renderer shows.
    fn saw_error(&mut self, sid: &str, error: &ApiClientError) {
        let sentence = common::single_line(&error.to_string());
        let sentence = common::truncate_chars(&sentence, 200);
        self.seen
            .insert(sid.to_string(), format!("last poll error: {sentence}"));
    }

    /// `" (last poll: status=working)"`, or `""` when the probe never answered
    /// and never failed (a `--timeout 0` that spent its budget before the first
    /// probe). The empty case is the pre-existing wording, byte for byte.
    fn suffix(&self, sid: &str) -> String {
        self.seen
            .get(sid)
            .map(|sentence| format!(" ({sentence})"))
            .unwrap_or_default()
    }
}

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
///
/// `last` is what makes the row say *why* it timed out: `timed out after 20s
/// (last poll: status=working)` / `(last poll error: API error (503): …)`, and
/// the bare `timed out after 20s` when nothing was observed.
fn mark_timeouts(
    pending: &mut HashSet<String>,
    results: &mut Vec<SessionResult>,
    timeout_secs: u64,
    last: &LastSeen,
) {
    for sid in pending.drain() {
        let seen = last.suffix(&sid);
        results.push(SessionResult {
            session_id: sid,
            status: "timeout".into(),
            subtype: "timeout".into(),
            is_error: true,
            result: format!("timed out after {timeout_secs}s{seen}"),
            num_messages: 0,
            last_turn_end: None,
            pending_asks: Vec::new(),
        });
    }
}

/// The result of a session the poll found **gone**: the status endpoint answered
/// 404, so the session is neither in memory nor on disk — waiting out
/// `--timeout` on it would end in a `timeout` row indistinguishable from a
/// session that is still working.
///
/// `subtype` is one value (`not_found`) for both halves: an archived session is
/// a 404 tagged `error="session_archived"`, and the difference lives in
/// `result`, which is [`common::session_error`]'s sentence — the same wording
/// `wing info` / `wing interrupt` print (`wing archive --restore <sid>` for the
/// archived one, `wing ps --all` for a session that is simply not there).
/// Callers that need to tell the two apart read `result`; `status=gone` +
/// `is_error` is enough to know that waiting again will not help.
///
/// Synchronous on purpose: every call site pairs it with `pending.remove(&sid)`,
/// and the invariant in [`mark_timeouts`] needs those writes to have no await
/// between them.
fn gone_result(sid: &str, error: &ApiClientError) -> SessionResult {
    SessionResult {
        session_id: sid.to_string(),
        status: "gone".into(),
        subtype: "not_found".into(),
        is_error: true,
        result: common::session_error(sid, error).to_string(),
        num_messages: 0,
        last_turn_end: None,
        pending_asks: Vec::new(),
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
        pending_asks: Vec::new(),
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
                    pending_asks: Vec::new(),
                });
            }
            Ok(())
        }
        // The session asked a question: it is `waiting` and no amount of
        // waiting will make it idle. Report it now instead of blocking to the
        // timeout — the `tool_call_id` in the result is what unblocks it.
        Some(WingEvent::Ask {
            tool_call_id,
            questions,
            meta,
        }) => {
            let sid = meta.session_id.unwrap_or_default();
            if pending.remove(&sid) {
                results.push(waiting_result(
                    sid,
                    vec![PendingAsk {
                        tool_call_id,
                        questions,
                    }],
                ));
            }
            Ok(())
        }
        // Other events are ignored: the subscription's `kinds` keeps the live
        // stream to `turn_result` + `ask` already, and the direct pushes it
        // cannot filter (`session_init` / `context_stats` from `_push_sync`)
        // are not wait's business either.
        Some(_) => Ok(()),
        None => Err(ws_stream_ended_error(close_reason, pending)),
    }
}

/// Fill in the ask detail for `waiting` results that only know the status.
///
/// One snapshot per such session, under one shared budget (`ASK_DETAIL_CAP`):
/// the snapshot is a loopback round trip, and a wait with several blocked
/// sessions should not pay it once per session. Best effort by construction —
/// a failure leaves the detail-less result in place.
async fn fill_waiting_details(
    gateway: &mut GatewayClient,
    http: &GatewayApiClient,
    client_id: &str,
    results: &mut [SessionResult],
) {
    let deadline = tokio::time::Instant::now() + ASK_DETAIL_CAP;
    for result in results.iter_mut() {
        if result.subtype != SUBTYPE_ASK_PENDING || !result.pending_asks.is_empty() {
            continue;
        }
        // One shared budget for the whole backfill: once it is spent the
        // remaining results keep the detail-less answer (which points at
        // `wing asks <sid>`) instead of paying another round trip.
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let asks = fetch_pending_asks(gateway, http, client_id, &result.session_id, deadline).await;
        match asks {
            Some(asks) if !asks.is_empty() => {
                *result = waiting_result(result.session_id.clone(), asks);
            }
            // The snapshot answered and there is no open ask left: the one the
            // probe saw was settled in the gap. Claiming "waiting on an Ask" or
            // pointing at `wing asks` would send the caller to a session with
            // nothing to answer.
            Some(_) => *result = ask_settled_result(result.session_id.clone()),
            // No snapshot came: keep the detail-less `waiting` result whose
            // `result` line points at `wing asks <sid>`.
            None => {}
        }
    }
}

/// One `sync_session` snapshot for `sid` → its still-open asks.
///
/// This is `wing asks`'s read, done once and only for a session the poll has
/// already told us is `waiting`. The (re-)subscribe is the default one
/// (`replay` absent → snapshot, `kinds` absent → all): the subscription intent
/// for this session is replaced, which is harmless because the session has just
/// left `pending` and step 8 unsubscribes from every `session_id` anyway.
///
/// `None` means the snapshot never came (budget spent, subscribe refused,
/// stream gone, or a payload this build cannot decode) — every one of those is
/// logged, because the caller is about to see a result with no `tool_call_id`
/// and this is the only place that can say why.
async fn fetch_pending_asks(
    gateway: &mut GatewayClient,
    http: &GatewayApiClient,
    client_id: &str,
    sid: &str,
    deadline: tokio::time::Instant,
) -> Option<Vec<PendingAsk>> {
    // The subscribe is inside the same budget: a gateway that stops answering
    // must not charge the client's own request timeout here, or the backfill's
    // 1 s cap would be no cap at all.
    match tokio::time::timeout_at(deadline, http.subscribe(sid, client_id)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            tracing::warn!("wing wait: ask detail unavailable for {sid}: subscribe failed: {e}");
            return None;
        }
        Err(_) => {
            tracing::warn!(
                "wing wait: ask detail unavailable for {sid}: subscribe spent the ask-detail budget"
            );
            return None;
        }
    }
    loop {
        let event = match tokio::time::timeout_at(deadline, gateway.recv_event()).await {
            Ok(Some(event)) => event,
            // `recv_event()` yields `None` once the read task ends — no snapshot
            // is coming, and the stream's own fatal path already reported it.
            Ok(None) => {
                tracing::warn!("wing wait: ask detail unavailable for {sid}: event stream closed");
                return None;
            }
            Err(_) => {
                tracing::warn!(
                    "wing wait: ask detail unavailable for {sid}: no snapshot within the ask-detail budget"
                );
                return None;
            }
        };
        if let WingEvent::SyncSession(SessionSnapshot {
            session_id, events, ..
        }) = event
            && session_id == sid
        {
            // A `kinds`-less subscribe can also deliver other sessions'
            // events; only this session's snapshot answers the question.
            // `collect_asks` refuses a known type that does not decode (a
            // gateway / CLI drift). The detail is best effort: the drift is
            // reported, not turned into a failed wait that already has its
            // answer.
            return match collect_asks(events) {
                Ok(asks) => Some(asks),
                Err(e) => {
                    tracing::warn!("wing wait: ask detail unavailable for {sid}: {e}");
                    None
                }
            };
        }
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
        // The `waiting` outcome's actionable bit: `result` repeats it, but the
        // line below is truncated at 200 chars and the command sits at its end —
        // an ask with more than one question would cut it off. Print the ids on
        // their own lines so the human surface never loses the handle.
        for ask in &r.pending_asks {
            println!("  tool_call_id:  {}", ask.tool_call_id);
        }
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
            pending_asks: Vec::new(),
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

    /// The wire shape of one `ask`: the live event the subscription's `kinds`
    /// list lets through, and the same record the snapshot carries in `events`.
    fn ask_value(sid: &str, tool_call_id: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "ask",
            "session_id": sid,
            "created_at": "2026-01-01T00:00:00+00:00",
            "request_id": "r",
            "tool_call_id": tool_call_id,
            "questions": [
                {
                    "id": "flavor",
                    "header": "Flavor",
                    "question": "Which flavor?",
                    "multiSelect": false,
                    "options": [{"label": "vanilla", "description": ""}]
                }
            ]
        })
    }

    #[test]
    fn ask_event_stops_the_wait_with_the_pending_ask() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();
        let event: WingEvent = serde_json::from_value(ask_value("s1", "call_ask")).unwrap();

        handle_wait_event(Some(event), &mut pending, &mut results, None).unwrap();

        assert_eq!(
            pending,
            pending_of(&["s2"]),
            "the other session keeps waiting"
        );
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, "waiting");
        assert_eq!(results[0].subtype, "ask_pending");
        assert!(
            results[0].is_error,
            "a session that cannot settle is a failure"
        );
        assert_eq!(results[0].pending_asks.len(), 1);
        assert_eq!(results[0].pending_asks[0].tool_call_id, "call_ask");
        assert!(
            results[0].result.contains("--tool-call-id call_ask"),
            "the result carries the command that unblocks it: {}",
            results[0].result
        );
    }

    /// The poll arm's criterion: `waiting` is the one status a wait cannot
    /// resolve by waiting, and it is spelled through the enum (not a literal).
    #[test]
    fn waiting_status_is_recognised_and_idle_is_not_waiting() {
        assert!(is_waiting("waiting"));
        for other in ["idle", "inactive", "working", ""] {
            assert!(!is_waiting(other), "{other} must not read as waiting");
        }
        // Going through the enum's own accessor (not a serializer that could
        // answer "") is what keeps the empty string above out of the waiting
        // branch for good.
        assert_eq!(SessionStatus::Waiting.as_str(), "waiting");
        assert!(is_waiting(SessionStatus::Waiting.as_str()));
    }

    /// A `waiting` result with no detail still says how to get one.
    #[test]
    fn waiting_result_without_detail_points_at_wing_asks() {
        let result = waiting_result("s1".into(), Vec::new());
        assert_eq!(result.status, "waiting");
        assert!(result.pending_asks.is_empty());
        assert!(
            result.result.contains("wing asks s1"),
            "no detail → the result names the command that has it: {}",
            result.result
        );
    }

    /// The reply is one `-p` line per question, so an ask with several
    /// questions has to name them all — a one-line template would answer only
    /// the first one.
    #[test]
    fn waiting_result_names_every_question_of_a_multi_question_ask() {
        let questions = serde_json::from_value(serde_json::json!([
            {"id": "flavor", "header": "Flavor", "question": "Which flavor?"},
            {"id": "size", "question": "Which size?"}
        ]))
        .unwrap();
        let result = waiting_result(
            "s1".into(),
            vec![PendingAsk {
                tool_call_id: "call_multi".into(),
                questions,
            }],
        );
        assert!(
            result.result.contains("-p \"Flavor: <answer>\""),
            "the template starts with the first question's label: {}",
            result.result
        );
        assert!(
            result
                .result
                .contains("2 questions, one line each in this order: Flavor, size"),
            "every question is named (header, or the id when it has none): {}",
            result.result
        );
    }

    /// The snapshot said "no open ask": the `waiting` verdict it was meant to
    /// detail is stale, and the result must not send the caller to answer a
    /// question that is gone.
    #[test]
    fn settled_ask_does_not_claim_a_pending_question() {
        let result = ask_settled_result("s1".into());
        assert_eq!(result.status, "waiting");
        assert_eq!(result.subtype, "ask_settled");
        assert!(result.is_error, "the session still did not settle");
        assert!(result.pending_asks.is_empty());
        assert!(
            result.result.contains("wing wait s1"),
            "the move that makes progress is waiting again: {}",
            result.result
        );
        assert!(
            !result.result.contains("wing asks"),
            "there is nothing to answer: {}",
            result.result
        );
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

    /// The one sentence a timeout row gains: what the last probe said. The empty
    /// case is the pre-existing wording, byte for byte — a wait that never got
    /// an answer must not start saying something it did not observe.
    #[test]
    fn last_seen_suffix_reports_the_last_observation() {
        let mut last = LastSeen::default();
        assert_eq!(last.suffix("s1"), "", "nothing observed → no suffix");

        last.saw_status("s1", "working");
        assert_eq!(last.suffix("s1"), " (last poll: status=working)");
        assert_eq!(
            last.suffix("s2"),
            "",
            "one session's observation is its own"
        );

        // A probe that failed speaks up ...
        last.saw_error(
            "s2",
            &ApiClientError::Api {
                status: 503,
                detail: "gateway in setup mode".into(),
                body: None,
            },
        );
        assert_eq!(
            last.suffix("s2"),
            " (last poll error: API error (503): gateway in setup mode)"
        );

        // ... and a later success overwrites it: the session answered, so the
        // hiccup is not its last word.
        last.saw_status("s2", "working");
        assert_eq!(last.suffix("s2"), " (last poll: status=working)");
        // The other direction too: the newest failure is the report, whatever
        // kind of failure it is (a non-API error keeps its own wording).
        last.saw_error(
            "s1",
            &ApiClientError::Deserialize(serde_json::from_str::<i32>("x").unwrap_err()),
        );
        assert!(
            last.suffix("s1")
                .starts_with(" (last poll error: failed to deserialize"),
            "a transport-level failure is reported as it reads: {}",
            last.suffix("s1")
        );

        // The detail of an `Api` error is the response body verbatim: a proxy's
        // multi-line, kilobyte HTML page must not turn the row into a paragraph.
        last.saw_error(
            "s3",
            &ApiClientError::Api {
                status: 502,
                detail: format!("<html>\n<body>{}</body>\n</html>", "x".repeat(500)),
                body: None,
            },
        );
        let flattened = last.suffix("s3");
        assert!(
            flattened.starts_with(" (last poll error: API error (502): <html> "),
            "newlines are flattened: {flattened}"
        );
        assert!(
            !flattened.contains('\n') && !flattened.contains('\r'),
            "the row stays one line: {flattened}"
        );
        assert!(
            flattened.ends_with("...)"),
            "and the message is capped at the 200 chars the text surface shows: {flattened}"
        );
        assert!(
            flattened.chars().count() < 260,
            "capped, not kilobytes long: {} chars",
            flattened.chars().count()
        );
    }

    /// A timeout row that has an observation names it; one that has none keeps
    /// the wording `wing wait` has always printed.
    #[test]
    fn timeout_row_carries_the_last_observation() {
        let mut last = LastSeen::default();
        last.saw_status("s1", "working");

        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();
        mark_timeouts(&mut pending, &mut results, 20, &last);

        let s1 = results.iter().find(|r| r.session_id == "s1").unwrap();
        assert_eq!(s1.result, "timed out after 20s (last poll: status=working)");
        assert_eq!(s1.status, "timeout", "the ending itself does not change");
        assert_eq!(s1.subtype, "timeout");
        assert!(s1.is_error, "a timeout is still exit 1");

        let s2 = results.iter().find(|r| r.session_id == "s2").unwrap();
        assert_eq!(
            s2.result, "timed out after 20s",
            "no observation → the exact pre-existing sentence"
        );
    }

    /// The result of a session the poll found gone: `status=gone` /
    /// `subtype=not_found` / `is_error`, and `result` is `common::session_error`'s
    /// sentence — the same wording `wing info` / `wing interrupt` print. An
    /// archived session is the same verdict with the restore command in `result`
    /// (one `subtype` for both halves on purpose).
    #[test]
    fn gone_result_reuses_the_session_error_wording() {
        let missing = gone_result(
            "s1",
            &ApiClientError::Api {
                status: 404,
                detail: "session not found".into(),
                body: None,
            },
        );
        assert_eq!(missing.session_id, "s1");
        assert_eq!(missing.status, "gone");
        assert_eq!(missing.subtype, "not_found");
        assert!(
            missing.is_error,
            "a session that is not there is a failed wait"
        );
        assert_eq!(missing.num_messages, 0);
        assert!(missing.last_turn_end.is_none());
        assert!(missing.pending_asks.is_empty());
        assert!(
            missing.result.contains("not found")
                && missing.result.contains("wing ps --all")
                && missing.result.contains("s1"),
            "the row names the session and the way out: {}",
            missing.result
        );

        let archived = gone_result(
            "s1",
            &ApiClientError::Api {
                status: 404,
                detail: "session archived".into(),
                body: Some(wing_api_client::models::ErrorResponse {
                    error: "session_archived".into(),
                    detail: None,
                    session_id: None,
                    uuid: None,
                }),
            },
        );
        assert_eq!(archived.status, "gone");
        assert_eq!(
            archived.subtype, "not_found",
            "one subtype for both halves — `result` carries which one"
        );
        assert!(
            archived.result.contains("wing archive --restore s1"),
            "an archived session points at the restore command: {}",
            archived.result
        );
    }

    /// Every session still pending when time runs out is accounted for — one
    /// `timeout` / `is_error` result each, no `last_turn_end` (only an idle exit
    /// knows when a turn closed), and no session is dropped.
    #[test]
    fn mark_timeouts_accounts_for_every_remaining_session() {
        let mut pending = pending_of(&["s1", "s2"]);
        let mut results = Vec::new();

        mark_timeouts(&mut pending, &mut results, 2, &LastSeen::default());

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

        mark_timeouts(&mut pending, &mut results, 1, &LastSeen::default());
        mark_timeouts(&mut pending, &mut results, 1, &LastSeen::default());

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].session_id, "s1");
    }

    /// A row an idle exit already recorded is not touched, and the pending half
    /// still gets its timeout: one row per requested session, mixed verdicts.
    #[test]
    fn mark_timeouts_keeps_already_recorded_results() {
        let mut pending = pending_of(&["s2"]);
        let mut results = vec![idle_row("s1")];

        mark_timeouts(&mut pending, &mut results, 2, &LastSeen::default());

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

        mark_timeouts(&mut pending, &mut results, 2, &LastSeen::default());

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
        mark_timeouts(&mut pending, &mut results, 0, &LastSeen::default());
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r.subtype == "timeout"));
        assert!(results[0].result.contains("after 0s"));
    }
}
