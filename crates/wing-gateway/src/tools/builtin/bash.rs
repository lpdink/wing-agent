use std::{future::Future, path::PathBuf, result, sync::Arc, time::Duration};

use regex_automata::{meta::Regex, util::syntax};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::oneshot,
    time::{self, Instant},
};

use crate::boundary::{
    storage::{SpillStore, SpillWriter},
    tools::ToolEvent,
};

use super::{
    Arguments, CancellationToken, Completion, ErrorKind, GatewayError, Result, SessionYolo, State,
    ToolRequest, ToolResult, ask, cancelled, check_cancel, output,
    process::{self, End, Running},
    python_lines, python_space, rejected, warning,
};

const HEADER: &str = "Dangerous command";
const HARD_CAP: usize = 8 * 1024 * 1024;
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(1);
const DRAIN_AFTER_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) async fn execute(
    state: &Arc<State>,
    request: &ToolRequest,
    args: &Arguments,
    session: Option<&dyn SessionYolo>,
    cancel: &CancellationToken,
) -> ToolResult<Completion> {
    let command = args.text("command");
    let seconds = args.integer("timeout");
    let start_budget = Duration::from_secs(seconds.max(0) as u64);
    if Instant::now().checked_add(start_budget).is_none() || command.contains('\0') {
        return Err(rejected(
            "Bash: timeout is out of range or command contains a NUL byte",
        ));
    }
    let config = state.config.snapshot()?;
    let command_for_check = command.trim_matches(python_space);
    if !request.yolo && !command_for_check.is_empty() {
        let command_for_check = command_for_check.to_owned();
        let config = config.clone();
        let safe = state
            .blocking(cancel, move || {
                allowed(
                    &command_for_check,
                    config.effective().get("safe_command_patterns"),
                )
            })
            .await?;
        if !safe {
            confirm(request, command, session, cancel).await?;
        }
    }
    check_cancel(cancel)?;
    let mut shell = Command::new("/bin/sh");
    shell
        .arg("-c")
        .arg(command)
        .env("WING_SESSION_ID", &request.context.session_id)
        .env_remove("WING_MODEL_NAME")
        .env_remove("WING_WORKSPACE");
    if !request.model.model_name.is_empty() {
        shell.env("WING_MODEL_NAME", &request.model.model_name);
    }
    if let Some(workspace) = request
        .workspace
        .as_ref()
        .filter(|p| !p.as_os_str().is_empty())
    {
        shell
            .current_dir(workspace)
            .env("WING_WORKSPACE", workspace);
    }
    check_cancel(cancel)?;
    let start = Instant::now();
    let deadline = start
        .checked_add(start_budget)
        .ok_or_else(|| rejected("Bash: timeout is out of range"))?;
    let limits = Limits::from_config(config.effective().get("tool_result_truncate"));
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let Running {
        stdout,
        stderr,
        owner,
    } = process::start(state, shell, deadline, cancel, &stop, true)
        .await
        .map_err(|error| {
            if cancel.is_cancelled() {
                cancelled().into()
            } else {
                rejected(format!("[exit code: -1]\nError executing command: {error}"))
            }
        })?;
    let drain_ended = CancellationToken::new();
    let drains = async {
        tokio::join!(
            pump(stdout, limits, &*state.spills, cancel, &drain_ended),
            pump(stderr, limits, &*state.spills, cancel, &drain_ended),
        )
    };
    let (finished, measured) = oneshot::channel();
    let settle = async {
        let result = process::outcome(owner.await);
        let elapsed = start.elapsed();
        let publish = matches!(result, Ok((End::Exited | End::TimedOut, _)));
        let _ = finished.send(publish.then_some(elapsed));
        (result, elapsed)
    };
    let execution = async {
        tokio::pin!(drains, settle);
        tokio::select! {
            first = &mut drains => (settle.await, first),
            settled = &mut settle => {
                let grace = if matches!(settled.0, Ok((End::Exited, _))) {
                    DRAIN_AFTER_EXIT
                } else {
                    DRAIN_AFTER_TIMEOUT
                };
                let drained = match time::timeout(grace, &mut drains).await {
                    Ok(drained) => drained,
                    Err(_) => {
                        drain_ended.cancel();
                        drains.await
                    }
                };
                (settled, drained)
            }
        }
    };
    let telemetry = report_timing(state.bash_timing, request, seconds, measured, cancel);
    let (((settled, elapsed), (mut out, mut err)), ()) = tokio::join!(execution, telemetry);
    let (end, status) = match settled {
        Ok(settled) => settled,
        Err(error) => {
            out.discard(cancel).await;
            err.discard(cancel).await;
            return Err(error.into());
        }
    };
    if matches!(end, End::Cancelled) || cancel.is_cancelled() {
        out.discard(cancel).await;
        err.discard(cancel).await;
        return Err(cancelled().into());
    }
    let ((out, out_path), (err, err_path)) = tokio::join!(out.finish(cancel), err.finish(cancel));
    let spills: Vec<_> = out_path.into_iter().chain(err_path).collect();
    if spills.is_empty() {
        check_cancel(cancel)?;
    }
    let elapsed = elapsed.as_secs();
    if matches!(end, End::TimedOut) {
        let mut result = format!(
            "[exit code: -1]\nError: Command timed out after {elapsed}s (budget {seconds}s).\nThe process group was killed. Re-run with a larger `timeout` argument (seconds) if it needs longer, or narrow the command if it scans a large tree."
        );
        append(&mut result, "\n--- partial stdout ---\n", &out);
        append(&mut result, "\n--- partial stderr ---\n", &err);
        return Ok(Completion {
            output: output(result, false),
            spills,
        });
    }
    let code = process::status_code(status);
    let mut result = format!("[exit code: {code} | {elapsed}s]");
    append(&mut result, "", &out);
    append(&mut result, "[stderr] ", &err);
    Ok(Completion {
        output: output(result, code == 0),
        spills,
    })
}

pub(super) fn allowed(command: &str, patterns: Option<&Value>) -> ToolResult<bool> {
    let patterns = patterns.and_then(Value::as_array).into_iter().flatten();
    for (index, value) in patterns.enumerate() {
        let Some(pattern) = value.as_str() else {
            continue;
        };
        if !pattern.contains([
            '.', '^', '$', '*', '+', '?', '{', '}', '[', ']', '\\', '|', '(', ')',
        ]) {
            if command.contains(pattern) {
                return Ok(true);
            }
            continue;
        }
        if command.bytes().any(|byte| (0x1c..=0x1f).contains(&byte)) {
            continue;
        }
        let (flags, body) = global_flags(pattern);
        if flags.is_empty()
            && command.is_ascii()
            && body.is_ascii()
            && let Some(matched) = literal_lookaround(command, body)
        {
            if matched {
                return Ok(true);
            }
            continue;
        }
        let ascii = command.is_ascii() && body.is_ascii();
        let invalid = |error: &str| {
            rejected(format!(
                "Bash: safe_command_patterns entry {}: {error}",
                index + 1
            ))
        };
        let depth = match pattern_depth(body, ascii).map_err(invalid)? {
            Some(depth) if ascii || !flags.contains('i') => depth,
            _ => {
                tracing::warn!(
                    "safe_command_patterns entry is outside the supported Python regex subset"
                );
                continue;
            }
        };
        let body = end_anchor(body);
        if compile_pattern(&body, flags, depth)
            .map_err(|reason| invalid(&reason))?
            .is_match(command)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn compile_pattern(body: &str, flags: &str, depth: usize) -> result::Result<Regex, String> {
    let syntax = syntax::Config::new()
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        // The pattern length bounds AST depth, so only the parser's representation can overflow.
        .nest_limit(u32::try_from(body.len()).unwrap_or(u32::MAX));
    // Thompson compilation recurses through groups, repetitions, concatenations and alternatives.
    let stack_bytes = depth
        .saturating_add(1)
        .saturating_mul(16 * 1024)
        .saturating_add(64 * 1024);
    stacker::maybe_grow(stack_bytes, stack_bytes, || {
        Regex::builder()
            .configure(Regex::config().nfa_size_limit(None))
            .syntax(syntax)
            .build(body)
            .map_err(|error| match error.syntax_error() {
                Some(regex_syntax::Error::Parse(error)) => error.kind().to_string(),
                Some(regex_syntax::Error::Translate(error)) => error.kind().to_string(),
                _ => error.to_string(),
            })
    })
}

fn literal_lookaround(command: &str, rule: &str) -> Option<bool> {
    fn literal(raw: &str) -> Option<&str> {
        (!raw.is_empty()
            && raw
                .bytes()
                .all(|b| b.is_ascii() && !b".^$*+?[]\\|(){}".contains(&b)))
        .then_some(raw)
    }

    if let Some((prefix, tail)) = rule
        .strip_prefix('^')
        .and_then(|rule| rule.split_once("(?"))
    {
        let prefix = literal(prefix)?;
        let (positive, tail) = match tail.as_bytes().first()? {
            b'=' => (true, &tail[1..]),
            b'!' => (false, &tail[1..]),
            _ => return None,
        };
        let (assertion, suffix) = tail.split_once(')')?;
        let assertion_end = assertion.ends_with('$');
        let assertion = literal(assertion.strip_suffix('$').unwrap_or(assertion))?;
        let suffix_end = suffix.ends_with('$');
        let suffix = suffix.strip_suffix('$').unwrap_or(suffix);
        if !suffix.is_empty() {
            literal(suffix)?;
        }
        return Some(command.strip_prefix(prefix).is_some_and(|rest| {
            let asserted = if assertion_end {
                rest == assertion
            } else {
                rest.starts_with(assertion)
            };
            asserted == positive
                && if suffix_end {
                    rest == suffix
                } else {
                    rest.starts_with(suffix)
                }
        }));
    }
    let (positive, tail) = if let Some(tail) = rule.strip_prefix("(?<=") {
        (true, tail)
    } else {
        (false, rule.strip_prefix("(?<!")?)
    };
    let (assertion, suffix) = tail.split_once(')')?;
    let assertion = literal(assertion)?;
    let end = suffix.ends_with('$');
    let suffix = literal(suffix.strip_suffix('$').unwrap_or(suffix))?;
    Some(
        command
            .as_bytes()
            .windows(suffix.len())
            .enumerate()
            .any(|(at, bytes)| {
                bytes == suffix.as_bytes()
                    && (!end || at + bytes.len() == command.len())
                    && command[..at].ends_with(assertion) == positive
            }),
    )
}

fn global_flags(pattern: &str) -> (&str, &str) {
    if let Some((flags, body)) = pattern
        .strip_prefix("(?")
        .and_then(|rest| rest.split_once(')'))
        && !flags.is_empty()
        && flags
            .bytes()
            .all(|flag| matches!(flag, b'a' | b'i' | b'm' | b's'))
    {
        (flags, body)
    } else {
        ("", pattern)
    }
}

fn pattern_depth(pattern: &str, ascii: bool) -> result::Result<Option<usize>, &'static str> {
    let mut chars = pattern.bytes().peekable();
    let mut repeat = false;
    let mut assertion = false;
    let mut depth = 0usize;
    let mut max_depth = 0;
    while let Some(ch) = chars.next() {
        let previous_assertion = assertion;
        assertion = matches!(ch, b'^' | b'$');
        match ch {
            b'\\' => {
                let escape = chars.next();
                if !valid_escape(escape, false, ascii) {
                    return Ok(None);
                }
                assertion = matches!(escape, Some(b'A' | b'Z' | b'b' | b'B'));
            }
            b'[' if !valid_class(&mut chars, ascii)? => return Ok(None),
            b'(' => {
                if chars.next_if_eq(&b'?').is_some() && !valid_group(&mut chars, ascii) {
                    return Ok(None);
                }
                depth += 1;
                max_depth = max_depth.max(depth);
            }
            b')' => depth = depth.saturating_sub(1),
            b'*' | b'+' | b'?' | b'{' if repeat => return Ok(None),
            b'{' if !valid_count(&mut chars)? => return Ok(None),
            b'*' | b'+' | b'?' | b'{' if previous_assertion => {
                return Err("nothing to repeat after a zero-width assertion");
            }
            b']' | b'}' => return Ok(None),
            _ => {}
        }
        repeat = matches!(ch, b'*' | b'+' | b'?' | b'{');
    }
    Ok(Some(max_depth))
}

fn end_anchor(pattern: &str) -> std::borrow::Cow<'_, str> {
    if !pattern.contains(r"\Z") {
        return pattern.into();
    }
    let mut translated = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        translated.push(ch);
        if ch == '\\'
            && let Some(escape) = chars.next()
        {
            translated.push(if escape == 'Z' { 'z' } else { escape });
        }
    }
    translated.into()
}

fn valid_group(chars: &mut std::iter::Peekable<impl Iterator<Item = u8>>, ascii: bool) -> bool {
    while let Some(flag) = chars.next_if(|flag| matches!(flag, b'i' | b'm' | b's')) {
        if flag == b'i' && !ascii {
            return false;
        }
    }
    chars.next() == Some(b':')
}

fn valid_escape(escaped: Option<u8>, in_class: bool, ascii: bool) -> bool {
    match escaped {
        Some(b'b' | b'B') => ascii && !in_class,
        Some(b'A' | b'Z') => !in_class,
        Some(b'd' | b'D' | b's' | b'S' | b'w' | b'W') => ascii,
        Some(
            b'n' | b'r' | b't' | b'f' | b'v' | b'\\' | b'.' | b'^' | b'$' | b'*' | b'+' | b'?'
            | b'{' | b'}' | b'[' | b']' | b'(' | b')' | b'|' | b'-',
        ) => true,
        _ => false,
    }
}

fn valid_class(
    chars: &mut std::iter::Peekable<impl Iterator<Item = u8>>,
    ascii: bool,
) -> result::Result<bool, &'static str> {
    chars.next_if_eq(&b'^');
    let mut nonempty = false;
    while let Some(ch) = chars.next() {
        match ch {
            b']' => return Ok(nonempty),
            b'[' => return Ok(false),
            b'\\' if !valid_escape(chars.next(), true, ascii) => return Ok(false),
            b'&' | b'-' | b'~' if chars.peek() == Some(&ch) => return Ok(false),
            _ => {}
        }
        nonempty = true;
    }
    Err("unterminated character set")
}

fn valid_count(
    chars: &mut std::iter::Peekable<impl Iterator<Item = u8>>,
) -> result::Result<bool, &'static str> {
    fn count_fits(chars: &mut std::iter::Peekable<impl Iterator<Item = u8>>) -> Option<bool> {
        let first = chars.next_if(u8::is_ascii_digit)?;
        let mut count = u32::from(first - b'0');
        while let Some(digit) = chars.next_if(u8::is_ascii_digit) {
            count = count
                .saturating_mul(10)
                .saturating_add(u32::from(digit - b'0'));
        }
        // CPython reserves MAXREPEAT (u32::MAX) for an unbounded upper end.
        Some(count < u32::MAX)
    }

    let Some(min_fits) = count_fits(chars) else {
        return Ok(false);
    };
    let max_fits = chars.next_if_eq(&b',').is_none() || count_fits(chars).unwrap_or(true);
    if chars.next() != Some(b'}') {
        return Ok(false);
    }
    if !min_fits || !max_fits {
        return Err("repetition count exceeds Python's MAXREPEAT");
    }
    Ok(true)
}

async fn confirm(
    request: &ToolRequest,
    command: &str,
    session: Option<&dyn SessionYolo>,
    cancel: &CancellationToken,
) -> ToolResult<()> {
    let mut prompt = format!("⚠️ Dangerous command detected:\n```bash\n{command}\n```\nProceed?");
    let options = vec![
        json!({"label":"y", "description":"Run this command once."}),
        json!({"label":"n", "description":"Reject it; nothing is executed."}),
        json!({"label":"yolo", "description":"Run it and skip this check for the session."}),
    ];
    loop {
        let question = ask::question("dangerous_command", HEADER, &prompt, false, options.clone());
        let answer = match ask::feedback(request, vec![question], cancel).await {
            Ok(answer) => answer,
            Err(error) if error.kind == ErrorKind::TimedOut => {
                return Err(rejected(
                    "⚠️ Feedback timeout. The command was considered dangerous. Please try a different approach or ask user to respond in time.",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        match approval(&answer).as_deref() {
            Some("n") => return Err(rejected("❌ Command rejected by user.")),
            Some("y") => return Ok(()),
            Some("yolo") => {
                let session = session.ok_or_else(|| GatewayError::new(
                    ErrorKind::Unavailable,
                    "Session-wide yolo is unavailable. Choose 'y' to approve an individual command.",
                ))?;
                check_cancel(cancel)?;
                session.enable(&request.context, cancel).await?;
                return Ok(());
            }
            _ => prompt = "⚠️ Please choose one of the options.".into(),
        }
    }
}

fn approval(answer: &str) -> Option<String> {
    let answer = answer.trim_matches(python_space);
    let mut lines = python_lines(answer)
        .map(|line| line.trim_matches(python_space))
        .filter(|line| !line.is_empty())
        .peekable();
    if answer == ask::CANCEL_TOKEN
        || (lines.peek().is_some()
            && lines.clone().all(|line| {
                line.strip_prefix("Dangerous command: ")
                    .unwrap_or(line)
                    .trim_matches(python_space)
                    == ask::UNANSWERED
            }))
    {
        return Some("n".into());
    }
    lines
        .last()
        .and_then(|line| line.strip_prefix("Dangerous command: "))
        .map(|value| value.trim_matches(python_space).to_ascii_lowercase())
}

async fn report_timing(
    enabled: bool,
    request: &ToolRequest,
    seconds: i64,
    measured: oneshot::Receiver<Option<Duration>>,
    cancel: &CancellationToken,
) {
    if !enabled || !publish_timing(request, 0, seconds, true, cancel).await {
        return;
    }
    if let Ok(Some(duration)) = measured.await {
        publish_timing(request, duration.as_millis(), seconds, false, cancel).await;
    }
}

async fn publish_timing(
    request: &ToolRequest,
    elapsed_ms: u128,
    seconds: i64,
    running: bool,
    cancel: &CancellationToken,
) -> bool {
    let detail = match timing(request, elapsed_ms, seconds, running, cancel).await {
        Ok(()) => return true,
        Err(error) if error.kind == ErrorKind::Cancelled => return false,
        Err(error) => error.to_string(),
    };
    tracing::warn!(tool_call_id = %request.call.id, %detail, "Bash timing notice publication failed");
    let message = format!("Bash timing could not be published: {detail}");
    tokio::select! {
        biased;
        _ = cancel.cancelled() => {},
        _ = warning(request, &message) => {},
    }
    false
}

async fn timing(
    request: &ToolRequest,
    elapsed_ms: u128,
    seconds: i64,
    running: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let event = ToolEvent::Notice {
        kind: "tool_execution_timing".into(),
        fields: json!({
            "tool_call_id": request.call.id,
            "timing": {"elapsed_ms": elapsed_ms, "running": running, "timeout_secs": seconds as f64},
        }).as_object().unwrap().clone(),
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancelled()),
        result = request.events.emit(event) => result,
    }
}

fn append(result: &mut String, label: &str, text: &str) {
    if !text.is_empty() {
        result.push('\n');
        result.push_str(label);
        result.push_str(text);
    }
}

#[derive(Clone, Copy)]
struct Limits {
    max: usize,
    keep: usize,
}

impl Limits {
    fn from_config(value: Option<&Value>) -> Self {
        let max = match value.and_then(|value| value.get("max_length")) {
            None => 100_000,
            Some(value) => value
                .as_u64()
                .map_or(HARD_CAP, |max| usize::try_from(max).unwrap_or(usize::MAX)),
        };
        let keep = value
            .and_then(|value| value.get("keep_chars"))
            .and_then(Value::as_u64)
            .unwrap_or(200);
        Self {
            max,
            keep: usize::try_from(keep).unwrap_or(usize::MAX),
        }
    }
}

struct Capture {
    limits: Limits,
    chars: usize,
    head: String,
    tail: String,
    writer: Option<Box<dyn SpillWriter>>,
    spill_error: Option<String>,
    pipe_error: Option<String>,
}

impl Capture {
    async fn add(&mut self, text: &str, spills: &dyn SpillStore, cancel: &CancellationToken) {
        if text.is_empty() {
            return;
        }
        let old = self.chars;
        self.chars = old.saturating_add(text.chars().count());
        if self.chars <= self.limits.max {
            self.head.push_str(text);
            return;
        }
        if old <= self.limits.max {
            self.head.push_str(text);
            let buffered = std::mem::take(&mut self.head);
            let keep = self.limits.keep;
            self.tail = buffered[suffix(&buffered, keep)..].into();
            self.head = buffered[..prefix(&buffered, keep)].into();
            match cancellable_spill(spills.open(cancel), cancel).await {
                Ok(writer) => self.writer = Some(writer),
                Err(error) => {
                    let blocked = error
                        .source
                        .as_ref()
                        .and_then(|source| source.downcast_ref::<std::io::Error>())
                        .is_some_and(|error| {
                            matches!(
                                error.kind(),
                                std::io::ErrorKind::AlreadyExists
                                    | std::io::ErrorKind::NotADirectory
                            )
                        });
                    if blocked {
                        tracing::warn!(%error, "Bash spill directory is blocked");
                    } else {
                        self.spill_error = Some(error.to_string());
                    }
                }
            }
            self.write(&buffered, cancel).await;
            return;
        }
        let available = self.limits.keep.saturating_sub(self.head.chars().count());
        self.head.push_str(&text[..prefix(text, available)]);
        self.tail.push_str(text);
        let discard = suffix(&self.tail, self.limits.keep);
        self.tail.drain(..discard);
        self.write(text, cancel).await;
    }

    async fn write(&mut self, text: &str, cancel: &CancellationToken) {
        if let Some(writer) = &mut self.writer
            && let Err(error) = cancellable_spill(writer.write(text, cancel), cancel).await
        {
            self.spill_error = Some(error.to_string());
            self.discard(cancel).await;
        }
    }

    async fn discard(&mut self, cancel: &CancellationToken) {
        if let Some(writer) = self.writer.take()
            && let Err(error) = cancellable_spill(writer.discard(), cancel).await
            && error.kind != ErrorKind::Cancelled
        {
            tracing::warn!(%error, "could not discard builtin Bash spill");
            let detail = format!("spill discard failed: {error}");
            if let Some(prior) = &mut self.spill_error {
                prior.push_str(&format!("; {detail}"));
            } else {
                self.spill_error = Some(detail);
            }
        }
    }

    async fn finish(mut self, cancel: &CancellationToken) -> (String, Option<PathBuf>) {
        if self.chars <= self.limits.max {
            if let Some(error) = self.pipe_error {
                self.head.push_str(&format!(
                    "\n[stream cut off after {} chars: {error}]",
                    self.chars
                ));
            }
            return (self.head, None);
        }
        let (note, path) = match self.writer.take() {
            Some(writer) => match cancellable_spill(writer.finish(), cancel).await {
                Ok(report) => {
                    let suffix = if report.capped {
                        " but capped at the spill limit"
                    } else {
                        ""
                    };
                    (
                        format!(
                            "full result saved to: {}{suffix}. Use Read tool to view it.",
                            report.path.display()
                        ),
                        Some(report.path),
                    )
                }
                Err(error) => (
                    format!("full result could not be saved to disk. Spill error: {error}"),
                    None,
                ),
            },
            None => (
                match self.spill_error {
                    Some(error) => {
                        format!("full result could not be saved to disk. Spill error: {error}")
                    }
                    None => "full result could not be saved to disk.".into(),
                },
                None,
            ),
        };
        let note = match self.pipe_error {
            Some(error) => format!("stream cut off after {} chars: {error}; {note}", self.chars),
            None => note,
        };
        let keep = self.limits.keep.min(self.chars / 2);
        let text = format!(
            "{}\n... [truncated, original length: {} chars, {}]\n{}",
            &self.head[..prefix(&self.head, keep)],
            self.chars,
            note,
            &self.tail[suffix(&self.tail, keep)..]
        );
        (text, path)
    }
}

async fn cancellable_spill<T>(
    work: impl Future<Output = Result<T>>,
    cancel: &CancellationToken,
) -> Result<T> {
    tokio::select! {
        biased;
        result = work => result,
        _ = cancel.cancelled() => Err(cancelled()),
    }
}

fn prefix(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(pos, _)| pos)
}

fn suffix(text: &str, chars: usize) -> usize {
    if chars == 0 {
        text.len()
    } else {
        text.char_indices()
            .rev()
            .nth(chars - 1)
            .map_or(0, |(pos, _)| pos)
    }
}

async fn pump(
    mut stream: impl AsyncRead + Unpin,
    limits: Limits,
    spills: &dyn SpillStore,
    cancel: &CancellationToken,
    drain_ended: &CancellationToken,
) -> Capture {
    let mut capture = Capture {
        limits,
        chars: 0,
        head: String::new(),
        tail: String::new(),
        writer: None,
        spill_error: None,
        pipe_error: None,
    };
    let mut bytes = vec![0; 65_536 + 4];
    let mut carried = 0;
    loop {
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                capture.pipe_error = Some("pipe drain cancelled or timed out".into());
                break;
            }
            read = stream.read(&mut bytes[carried..]) => read,
            _ = drain_ended.cancelled() => {
                capture.pipe_error = Some("pipe drain cancelled or timed out".into());
                break;
            }
        };
        match read {
            Ok(0) => break,
            Ok(_) if drain_ended.is_cancelled() => {
                capture.pipe_error = Some("pipe drain cancelled or timed out".into());
                break;
            }
            Ok(read) => {
                let total = carried + read;
                let end = complete_utf8(&bytes[..total]);
                // The drain deadline can end further reads while these bytes are being persisted.
                capture
                    .add(&String::from_utf8_lossy(&bytes[..end]), spills, cancel)
                    .await;
                bytes.copy_within(end..total, 0);
                carried = total - end;
            }
            Err(error) => {
                capture.pipe_error = Some(error.to_string());
                break;
            }
        }
    }
    capture
        .add(&String::from_utf8_lossy(&bytes[..carried]), spills, cancel)
        .await;
    capture
}

fn complete_utf8(mut bytes: &[u8]) -> usize {
    let total = bytes.len();
    while let Err(error) = std::str::from_utf8(bytes) {
        let Some(size) = error.error_len() else {
            return total - bytes.len() + error.valid_up_to();
        };
        bytes = &bytes[error.valid_up_to() + size..];
    }
    total
}
