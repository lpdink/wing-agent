use std::{
    cmp::Reverse, collections::BinaryHeap, ffi::OsString, io, path::Path, sync::Arc, time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
    time::{self, Instant},
};

use super::{
    Arguments, CancellationToken, State, Tool, ToolOutput, ToolRequest, ToolResult, cancelled,
    check_cancel, output, path_for,
    process::{self, End, Running},
    rejected,
};

const SEARCH_BUDGET: Duration = Duration::from_secs(60);
const MAX_LINE: usize = 1 << 20;
const GLOB_RESULTS: usize = 100;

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
        .native_io(cancel, move || {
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
    let mut limit = None;
    let mut mode = "";
    if tool == Tool::Glob {
        command.args(["--files", "--glob", args.text("pattern")]);
    } else {
        mode = args.text("output_mode");
        limit = args.head_limit();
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
    let run = run(state, command, limit, cancel).await?;
    let RgResult {
        lines,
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
    if tool == Tool::Glob {
        if code == Some(1) || lines.is_empty() {
            return Ok(output(glob_text(0, Vec::new()), true));
        }
        let active = cancel.clone();
        #[cfg(test)]
        let gate = state
            .glob_gate
            .lock()
            .unwrap()
            .clone()
            .map(|(started, release)| (started, release, tokio::runtime::Handle::current()));
        let (count, paths) = state
            .shared_blocking(cancel, move || {
                glob_results(lines, &active, |line| {
                    #[cfg(test)]
                    if let Some((started, release, runtime)) = &gate
                        && !release.is_cancelled()
                    {
                        let _ = started.try_send(());
                        runtime.block_on(release.cancelled());
                    }
                    path.join(line).metadata()
                })
            })
            .await?;
        check_cancel(cancel)?;
        return Ok(output(glob_text(count, paths), true));
    }
    if code == Some(1) || (lines.is_empty() && !truncated) {
        return Ok(output("grep: no matches found", true));
    }
    let mode = mode.to_owned();
    let active = cancel.clone();
    let result = state
        .native_io(cancel, move || {
            use std::fmt::Write;

            let basename = path.file_name().unwrap_or_default().to_string_lossy();
            let mut result = String::new();
            for (index, line) in lines.iter().enumerate() {
                check_cancel(&active)?;
                if index != 0 {
                    result.push('\n');
                }
                let relative = line.strip_prefix("./").unwrap_or(line);
                match (mode.as_str(), single) {
                    ("count", true) => write!(result, "{basename}: {line}").unwrap(),
                    ("count", false) => match relative.rsplit_once(':') {
                        Some((file, count)) => write!(result, "{file}: {count}").unwrap(),
                        None => result.push_str(relative),
                    },
                    ("files_with_matches", _) | (_, false) => result.push_str(relative),
                    (_, true) => write!(result, "{basename}:{line}").unwrap(),
                }
            }
            if truncated {
                write!(result, "\n[... truncated at {} results]", lines.len()).unwrap();
            }
            Ok(result)
        })
        .await?;
    check_cancel(cancel)?;
    Ok(output(result, true))
}

pub(super) fn glob_results(
    lines: Vec<String>,
    cancel: &CancellationToken,
    metadata: impl Fn(&str) -> io::Result<std::fs::Metadata>,
) -> ToolResult<(usize, Vec<String>)> {
    let mut newest = BinaryHeap::new();
    let mut count = 0;
    let mut fallback = false;
    let mut first = Vec::new();
    let mut total = 0;
    for line in lines {
        check_cancel(cancel)?;
        total += 1;
        if first.len() < GLOB_RESULTS {
            first.push(line.clone());
        }
        if fallback {
            continue;
        }
        let modified = match metadata(&line) {
            Ok(meta) if meta.is_file() => meta.modified(),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => Err(error),
        };
        let Ok(modified) = modified else {
            fallback = true;
            continue;
        };
        let entry = Reverse((modified, Reverse(count), line));
        count += 1;
        if newest.len() < GLOB_RESULTS {
            newest.push(entry);
        } else if let Some(mut oldest) = newest.peek_mut()
            && entry < *oldest
        {
            *oldest = entry;
        }
    }
    if fallback {
        return Ok((total, first));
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

struct RgResult {
    lines: Vec<String>,
    truncated: bool,
    code: Option<i32>,
    stderr: String,
}

async fn run(
    state: &Arc<State>,
    command: Command,
    limit: Option<usize>,
    cancel: &CancellationToken,
) -> ToolResult<RgResult> {
    check_cancel(cancel)?;
    let deadline = Instant::now() + SEARCH_BUDGET;
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let Running {
        stdout,
        stderr,
        mut owner,
    } = process::start(state, command, deadline, cancel, &stop, false)
        .await
        .map_err(|error| {
            if cancel.is_cancelled() {
                cancelled().into()
            } else if error.kind() == io::ErrorKind::NotFound {
                rejected("ripgrep (rg) not found. Please install ripgrep.")
            } else {
                rejected(format!("ripgrep: {error}"))
            }
        })?;
    let cut = cancel.child_token();
    let read = async {
        tokio::join!(
            read_lines(stdout, limit, &stop, &cut),
            read_tail(stderr, &cut)
        )
    };
    tokio::pin!(read);
    let (settled, (lines, stderr)) = tokio::select! {
        pipes = &mut read => (process::outcome(owner.await), pipes),
        joined = &mut owner => {
            let settled = process::outcome(joined);
            let pipes = match settled {
                Ok((End::Exited | End::Stopped, _)) => match time::timeout_at(deadline, &mut read).await {
                    Ok(pipes) => pipes,
                    Err(_) => return Err(rejected("ripgrep command timed out")),
                },
                _ => {
                    cut.cancel();
                    read.await
                }
            };
            (settled, pipes)
        }
    };
    let (end, status) = settled?;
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
    limit: Option<usize>,
    stop: &CancellationToken,
    cut: &CancellationToken,
) -> ToolResult<(Vec<String>, bool)> {
    let mut stream = BufReader::new(stream);
    let mut lines = Vec::new();
    let mut raw = Vec::new();
    loop {
        raw.clear();
        let mut capped = (&mut stream).take(MAX_LINE as u64 + 2);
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
        let line_bytes = read - usize::from(raw.ends_with(b"\n"));
        if line_bytes > MAX_LINE {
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
        if limit.is_some_and(|limit| lines.len() >= limit) {
            stop.cancel();
            return Ok((lines, true));
        }
        lines.push(line.to_owned());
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
