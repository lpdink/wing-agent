use std::time::Duration;

use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::{self, Instant},
};

use crate::boundary::{
    storage::{SpillStore, SpillWriter},
    tools::ToolEvent,
};

use super::{
    Arguments, CancellationToken, ErrorKind, State, ToolOutput, ToolRequest, ToolResult, ask,
    cancelled, check_cancel, output, overloaded,
    process::{self, End, Process},
    rejected, warning,
};

const HEADER: &str = "Dangerous command";
const HARD_CAP: usize = 8 * 1024 * 1024;
const DRAIN_GRACE: Duration = Duration::from_millis(500);

pub(super) async fn execute(
    state: &State,
    request: &ToolRequest,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    let command = args.text("command");
    let seconds = args.integer("timeout");
    let start_budget = Duration::from_secs(seconds.max(0) as u64);
    if Instant::now().checked_add(start_budget).is_none() || command.contains('\0') {
        return Err(rejected(
            "Bash: timeout is out of range or command contains a NUL byte",
        ));
    }
    let config = state.config.snapshot()?;
    let effective = config.effective();
    if !request.yolo
        && !command.trim().is_empty()
        && !allowed(command.trim(), effective.get("safe_command_patterns"))
    {
        confirm(request, command, cancel).await?;
    }
    check_cancel(cancel)?;
    let _permit = state
        .processes
        .try_acquire()
        .map_err(|_| overloaded("builtin subprocesses"))?;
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
    timing(request, 0, seconds, true).await?;
    check_cancel(cancel)?;
    let start = Instant::now();
    let deadline = start
        .checked_add(start_budget)
        .ok_or_else(|| rejected("Bash: timeout is out of range"))?;
    let mut child = match Process::spawn(&mut shell) {
        Ok(child) => child,
        Err(error) => {
            timing(request, start.elapsed().as_millis(), seconds, false).await?;
            return Err(rejected(format!(
                "[exit code: -1]\nError executing command: {error}"
            )));
        }
    };
    let stdout = child.child().stdout.take().expect("piped stdout");
    let stderr = child.child().stderr.take().expect("piped stderr");
    let limits = Limits::from_config(effective.get("tool_result_truncate"));
    let stop = CancellationToken::new();
    let cut = cancel.child_token();
    let drains = async {
        tokio::join!(
            pump(stdout, limits, &*state.spills, &cut),
            pump(stderr, limits, &*state.spills, &cut),
        )
    };
    let settle = child.settle(deadline, cancel, &stop);
    tokio::pin!(drains, settle);
    let (settled, (mut out, mut err)) = tokio::select! {
        first = &mut drains => (settle.await, first),
        settled = &mut settle => {
            let drained = match time::timeout(DRAIN_GRACE, &mut drains).await {
                Ok(drained) => drained,
                Err(_) => {
                    cut.cancel();
                    drains.await
                }
            };
            (settled, drained)
        }
    };
    let (end, status) = match settled {
        Ok(settled) => settled,
        Err(error) => {
            out.discard().await;
            err.discard().await;
            return Err(error.into());
        }
    };
    if matches!(end, End::Cancelled) || cancel.is_cancelled() {
        out.discard().await;
        err.discard().await;
        return Err(cancelled().into());
    }
    let elapsed = start.elapsed();
    let timing_result = timing(request, elapsed.as_millis(), seconds, false).await;
    if let Err(error) = timing_result {
        out.discard().await;
        err.discard().await;
        return Err(error.into());
    }
    if cancel.is_cancelled() {
        out.discard().await;
        err.discard().await;
        return Err(cancelled().into());
    }
    let (out, err) = tokio::join!(out.finish(), err.finish());
    let elapsed = elapsed.as_secs();
    if matches!(end, End::TimedOut) {
        let mut result = format!(
            "[exit code: -1]\nError: Command timed out after {elapsed}s (budget {seconds}s).\nThe process group was killed. Re-run with a larger `timeout` argument (seconds) if it needs longer, or narrow the command if it scans a large tree."
        );
        append(&mut result, "\n--- partial stdout ---\n", &out);
        append(&mut result, "\n--- partial stderr ---\n", &err);
        return Ok(output(result, false));
    }
    let code = process::status_code(status);
    let mut result = format!("[exit code: {code} | {elapsed}s]");
    append(&mut result, "", &out);
    append(&mut result, "[stderr] ", &err);
    Ok(output(result, code == 0))
}

fn allowed(command: &str, patterns: Option<&Value>) -> bool {
    if !command.is_ascii() || command.bytes().any(|byte| (0x1c..=0x1f).contains(&byte)) {
        return false;
    }
    patterns.and_then(Value::as_array).into_iter().flatten().any(|value| {
        let Some(pattern) = value.as_str() else { return false; };
        if !supported_pattern(pattern) {
            tracing::warn!("safe_command_patterns entry is outside the supported Python regex subset");
            return false;
        }
        match RegexBuilder::new(pattern).size_limit(256 * 1024).build() {
            Ok(regex) => regex.is_match(command),
            Err(_) => {
                tracing::warn!("unsupported safe_command_patterns entry, requiring confirmation unless another pattern matches");
                false
            }
        }
    })
}

fn supported_pattern(pattern: &str) -> bool {
    let mut class = false;
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '[' if class => return false,
            '[' => class = true,
            ']' => class = false,
            '&' | '-' | '~' if class && chars.peek() == Some(&ch) => return false,
            _ => {}
        }
    }
    true
}

async fn confirm(
    request: &ToolRequest,
    command: &str,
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
                warning(request, "This command was approved. Session-wide yolo could not be updated by the tool executor.").await?;
                return Ok(());
            }
            _ => prompt = "⚠️ Please choose one of the options.".into(),
        }
    }
}

fn approval(answer: &str) -> Option<String> {
    let answer = answer.trim();
    let mut lines = answer
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .peekable();
    if answer == ask::CANCEL_TOKEN
        || (lines.peek().is_some()
            && lines.clone().all(|line| {
                line.strip_prefix("Dangerous command: ")
                    .unwrap_or(line)
                    .trim()
                    == ask::UNANSWERED
            }))
    {
        return Some("n".into());
    }
    lines
        .last()
        .and_then(|line| line.strip_prefix("Dangerous command: "))
        .map(|value| value.trim().to_ascii_lowercase())
}

async fn timing(
    request: &ToolRequest,
    elapsed_ms: u128,
    seconds: i64,
    running: bool,
) -> crate::boundary::Result<()> {
    request.events.emit(ToolEvent::Notice {
        kind: "tool_execution_timing".into(),
        fields: json!({
            "tool_call_id": request.call.id,
            "timing": {"elapsed_ms": elapsed_ms, "running": running, "timeout_secs": seconds as f64},
        }).as_object().unwrap().clone(),
    }).await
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
                .unwrap_or(HARD_CAP as u64)
                .min(HARD_CAP as u64) as usize,
        };
        let keep = value
            .and_then(|value| value.get("keep_chars"))
            .and_then(Value::as_u64)
            .unwrap_or(200);
        Self {
            max,
            keep: keep.min((HARD_CAP / 2) as u64) as usize,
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
            match spills.open(cancel).await {
                Ok(writer) => self.writer = Some(writer),
                Err(error) => self.spill_error = Some(error.to_string()),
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
            && let Err(error) = writer.write(text, cancel).await
        {
            self.spill_error = Some(error.to_string());
            self.discard().await;
        }
    }

    async fn discard(&mut self) {
        if let Some(writer) = self.writer.take()
            && let Err(error) = writer.discard().await
        {
            tracing::warn!(%error, "could not discard builtin Bash spill");
            self.spill_error.get_or_insert_with(|| error.to_string());
        }
    }

    async fn finish(mut self) -> String {
        if self.chars <= self.limits.max {
            if let Some(error) = self.pipe_error {
                self.head.push_str(&format!(
                    "\n[stream cut off after {} chars: {error}]",
                    self.chars
                ));
            }
            return self.head;
        }
        let note = match self.writer.take() {
            Some(writer) => match writer.finish().await {
                Ok(report) if report.capped => format!(
                    "full result saved to: {} but capped at the spill limit. Use Read tool to view it.",
                    report.path.display(),
                ),
                Ok(report) => format!(
                    "full result saved to: {}. Use Read tool to view it.",
                    report.path.display()
                ),
                Err(error) => {
                    format!("full result could not be saved to disk. Spill error: {error}")
                }
            },
            None => format!(
                "full result could not be saved to disk. Spill error: {}",
                self.spill_error.as_deref().unwrap_or("spill unavailable")
            ),
        };
        let note = match self.pipe_error {
            Some(error) => format!("stream cut off after {} chars: {error}; {note}", self.chars),
            None => note,
        };
        let keep = self.limits.keep.min(self.chars / 2);
        format!(
            "{}\n... [truncated, original length: {} chars, {}]\n{}",
            &self.head[..prefix(&self.head, keep)],
            self.chars,
            note,
            &self.tail[suffix(&self.tail, keep)..]
        )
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
        };
        match read {
            Ok(0) => break,
            Ok(read) => {
                let total = carried + read;
                let end = complete_utf8(&bytes[..total]);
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
