use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
    sync::mpsc,
    time::{self, Instant},
};

use super::{
    Arguments, CancellationToken, State, Tool, ToolOutput, ToolRequest, ToolResult, cancelled,
    check_cancel, output, path_for,
    process::{self, End, Process},
    rejected,
};

const SEARCH_BUDGET: Duration = Duration::from_secs(60);
const MAX_LINE: usize = 1 << 20;
const MAX_BYTES: usize = 8 << 20;
const GREP_LIMIT: usize = 50_000;
const GLOB_RESULTS: usize = 100;
const PENDING_PATHS: usize = 64;

pub(super) async fn execute(
    state: &Arc<State>,
    tool: Tool,
    request: &ToolRequest,
    args: &Arguments,
    cancel: &CancellationToken,
) -> ToolResult<ToolOutput> {
    let path = path_for(request.workspace.as_deref(), args.text("path"))?;
    let probe = path.clone();
    let kind = state
        .blocking(cancel, move || {
            Ok(probe.metadata().map(|meta| meta.is_file()))
        })
        .await?;
    let command_name = if tool == Tool::Glob { "glob" } else { "grep" };
    let single = match kind {
        Ok(single) => single,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let target = if tool == Tool::Glob {
                "directory"
            } else {
                "file or directory"
            };
            return Err(rejected(format!(
                "{command_name}: {}: No such {target}",
                args.text("path")
            )));
        }
        Err(error) => {
            return Err(rejected(format!(
                "{command_name}: {}: {error}",
                args.text("path")
            )));
        }
    };
    if tool == Tool::Glob && single {
        return Err(rejected(format!(
            "glob: {}: Not a directory",
            args.text("path")
        )));
    }
    let (cwd, target) = if single {
        (
            path.parent().unwrap_or(Path::new(".")),
            path.file_name().unwrap().to_owned(),
        )
    } else {
        (path.as_path(), OsString::from("."))
    };
    let mut command = Command::new("rg");
    command.current_dir(cwd).arg("--hidden");
    if !args.flag("respect_gitignore") {
        command.arg("--no-ignore");
    }
    let mut limit = GREP_LIMIT;
    let mut mode = "";
    if tool == Tool::Glob {
        command.args(["--files", "--glob", args.text("pattern")]);
    } else {
        mode = args.text("output_mode");
        limit = args.integer("head_limit").clamp(0, GREP_LIMIT as i64) as usize;
        if args.flag("i") {
            command.arg("-i");
        }
        if !single && args.text("glob") != "*" {
            command.args(["--glob", args.text("glob")]);
        }
        match mode {
            "files_with_matches" => {
                command.arg("-l");
            }
            "count" => {
                command.arg("-c");
            }
            "content" => {
                command.args(["-n", "--max-columns=200"]);
                let context = args.integer("context");
                if context > 0 {
                    command.arg(format!("-C{context}"));
                }
            }
            _ => {}
        }
        command.args(["-e", args.text("pattern"), "--"]).arg(target);
    }
    let (run, glob) = if tool == Tool::Glob {
        let (paths, receive) = mpsc::channel(PENDING_PATHS);
        let worker_cancel = cancel.clone();
        let cwd = path.clone();
        let scan = state.blocking(cancel, move || glob_results(cwd, receive, &worker_cancel));
        let shell = async move { run(state, &mut command, Capture::Paths(&paths), cancel).await };
        let (run, glob) = tokio::join!(shell, scan);
        (run?, Some(glob?))
    } else {
        (
            run(state, &mut command, Capture::Lines(limit), cancel).await?,
            None,
        )
    };
    let RgResult {
        mut lines,
        truncated,
        code,
        stderr,
    } = run;
    let diagnostic = stderr.trim();
    if tool == Tool::Grep && code == Some(2) && diagnostic.starts_with("rg: regex parse error:") {
        return Err(rejected(format!("grep: invalid regex: {diagnostic}")));
    }
    if code.is_some_and(|code| !matches!(code, 0 | 1)) || (code.is_none() && !diagnostic.is_empty())
    {
        let diagnostic = if diagnostic.is_empty() {
            format!("ripgrep exited with status {}", code.unwrap_or(-1))
        } else {
            diagnostic.into()
        };
        return Err(rejected(format!("{command_name}: error: {diagnostic}")));
    }
    if let Some((count, paths)) = glob {
        return Ok(output(glob_text(count, paths), true));
    }
    if code == Some(1) || (lines.is_empty() && !truncated) {
        return Ok(output("grep: no matches found", true));
    }
    let basename = path.file_name().unwrap_or_default().to_string_lossy();
    for line in &mut lines {
        let relative = line.strip_prefix("./").unwrap_or(line);
        *line = match (mode, single) {
            ("count", true) => format!("{basename}: {line}"),
            ("count", false) => relative.rsplit_once(':').map_or_else(
                || relative.into(),
                |(file, count)| format!("{file}: {count}"),
            ),
            ("files_with_matches", _) | (_, false) => relative.into(),
            (_, true) => format!("{basename}:{line}"),
        };
    }
    let mut result = lines.join("\n");
    if truncated {
        let kept = lines.len();
        if kept == limit {
            result.push_str(&format!("\n[... truncated at {limit} results]"));
        } else {
            result.push_str(&format!(
                "\n[... truncated at {kept} results (output byte limit)]"
            ));
        }
    }
    Ok(output(result, true))
}

fn glob_results(
    path: PathBuf,
    mut receive: mpsc::Receiver<String>,
    cancel: &CancellationToken,
) -> ToolResult<(usize, Vec<String>)> {
    let mut newest = BinaryHeap::new();
    let mut count = 0;
    while let Some(line) = receive.blocking_recv() {
        check_cancel(cancel)?;
        let meta = match path.join(&line).metadata() {
            Ok(meta) if meta.is_file() => meta,
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(rejected(format!(
                    "glob: error reading metadata for '{line}': {error}"
                )));
            }
        };
        let entry = Reverse((meta.modified().ok(), Reverse(count), line));
        count += 1;
        if newest.len() < GLOB_RESULTS {
            newest.push(entry);
        } else if let Some(mut oldest) = newest.peek_mut()
            && entry < *oldest
        {
            *oldest = entry;
        }
    }
    let paths = newest
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse((_, _, path))| path)
        .collect();
    Ok((count, paths))
}

fn glob_text(count: usize, matches: Vec<String>) -> String {
    if count == 0 {
        return "glob: no matches found".into();
    }
    let mut text = matches.join("\n");
    if count > GLOB_RESULTS {
        text.push_str(&format!("\n[... {} more files]", count - GLOB_RESULTS));
    }
    text
}

enum Capture<'a> {
    Lines(usize),
    Paths(&'a mpsc::Sender<String>),
}

struct RgResult {
    lines: Vec<String>,
    truncated: bool,
    code: Option<i32>,
    stderr: String,
}

async fn run(
    state: &Arc<State>,
    command: &mut Command,
    capture: Capture<'_>,
    cancel: &CancellationToken,
) -> ToolResult<RgResult> {
    let permit = state.process_permit(cancel).await?;
    check_cancel(cancel)?;
    let mut child = Process::spawn(command).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            rejected("ripgrep (rg) not found. Please install ripgrep.")
        } else {
            rejected(format!("ripgrep: {error}"))
        }
    })?;
    let stdout = child.child().stdout.take().expect("piped stdout");
    let stderr = child.child().stderr.take().expect("piped stderr");
    let stop = CancellationToken::new();
    let cut = cancel.child_token();
    let read = async {
        tokio::join!(
            read_lines(stdout, capture, &stop, &cut),
            read_tail(stderr, &cut)
        )
    };
    let _stop_on_drop = stop.clone().drop_guard();
    let mut settle = child.start_cleanup(
        state,
        permit,
        Instant::now() + SEARCH_BUDGET,
        cancel.clone(),
        stop.clone(),
    );
    tokio::pin!(read);
    let (settled, (lines, stderr)) = tokio::select! {
        pipes = &mut read => (settle.await, pipes),
        settled = &mut settle => {
            let pipes = match time::timeout(Duration::from_millis(500), &mut read).await {
                Ok(pipes) => pipes,
                Err(_) => { cut.cancel(); read.await }
            };
            (settled, pipes)
        }
    };
    let (end, status) = settled
        .map_err(io::Error::other)
        .map_err(process::io_failure)??;
    check_cancel(cancel)?;
    let code = match end {
        End::TimedOut => return Err(rejected("ripgrep command timed out")),
        End::Cancelled => return Err(cancelled().into()),
        End::Stopped => None,
        End::Exited => Some(process::status_code(status)),
    };
    let (lines, truncated) = lines?;
    Ok(RgResult {
        lines,
        truncated,
        code,
        stderr: stderr?,
    })
}

async fn read_lines(
    stream: impl AsyncRead + Unpin,
    capture: Capture<'_>,
    stop: &CancellationToken,
    cut: &CancellationToken,
) -> ToolResult<(Vec<String>, bool)> {
    let mut stream = BufReader::new(stream);
    let mut lines = Vec::new();
    let mut raw = Vec::new();
    let mut bytes = 0;
    loop {
        raw.clear();
        let mut capped = (&mut stream).take(MAX_LINE as u64 + 1);
        let read = tokio::select! {
            biased;
            _ = cut.cancelled() => return Err(rejected("ripgrep stdout drain cut off")),
            read = capped.read_until(b'\n', &mut raw) => read,
        };
        let read = read.map_err(|error| {
            stop.cancel();
            process::io_failure(error)
        })?;
        if read == 0 {
            return Ok((lines, false));
        }
        if read > MAX_LINE {
            stop.cancel();
            return Err(rejected(format!(
                "ripgrep output line exceeded {MAX_LINE} bytes"
            )));
        }
        let decoded = String::from_utf8_lossy(&raw);
        let line = decoded.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        match capture {
            Capture::Lines(limit) => {
                if lines.len() >= limit || bytes + line.len() > MAX_BYTES {
                    stop.cancel();
                    return Ok((lines, true));
                }
                bytes += line.len();
                lines.push(line.to_owned());
            }
            Capture::Paths(sender) => {
                let sent = tokio::select! {
                    biased;
                    _ = cut.cancelled() => return Err(rejected("ripgrep path collection cut off")),
                    sent = sender.send(line.to_owned()) => sent,
                };
                if sent.is_err() {
                    stop.cancel();
                    return Ok((lines, false));
                }
            }
        }
    }
}

async fn read_tail(
    mut stream: impl AsyncRead + Unpin,
    cut: &CancellationToken,
) -> ToolResult<String> {
    let mut tail = Vec::new();
    let mut buffer = vec![0; 65_536];
    loop {
        let read = tokio::select! {
            biased;
            _ = cut.cancelled() => return Err(rejected("ripgrep stderr drain cut off")),
            read = stream.read(&mut buffer) => read,
        }
        .map_err(process::io_failure)?;
        if read == 0 {
            return Ok(String::from_utf8_lossy(&tail).into_owned());
        }
        tail.extend_from_slice(&buffer[..read]);
        let extra = tail.len().saturating_sub(65_536);
        tail.drain(..extra);
    }
}
