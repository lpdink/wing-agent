//! One JSON-RPC stream per activation. The worker owns both pipes and reaps the process.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};

use super::Result;
use super::StdioSpec;
use super::input::{INVALID_LIST, rejected_page};

const CLOSED: &str = "MCP process disconnected. Reactivate the session to reconnect.";
const QUEUE_LIMIT: usize = 64;
const FRAME_LIMIT: u64 = 16 * 1024 * 1024;
type Reply = oneshot::Sender<Result<Value>>;

enum Outgoing {
    Request(String, Value, Reply),
    Notification(Value),
    Cancel(String),
}

#[derive(Clone)]
pub(crate) struct Process {
    tx: mpsc::Sender<Outgoing>,
    stop: watch::Sender<()>,
    closed: watch::Receiver<bool>,
}

struct Pending<'a> {
    process: &'a Process,
    id: Option<String>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // If the child has stopped draining its pipe, revoke the connection instead.
        if let Some(id) = self.id.take()
            && self.process.tx.try_send(Outgoing::Cancel(id)).is_err()
        {
            self.process.stop.send_replace(());
        }
    }
}

impl Process {
    pub fn spawn(program: &StdioSpec, changed: Arc<AtomicBool>) -> Result<Self> {
        let mut command = Command::new(&program.command);
        command
            .args(&program.args)
            .current_dir("/")
            .env_clear()
            .envs(program.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        let exits = {
            command.process_group(0);
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
                .map_err(|_| "Cannot monitor MCP process")?
        };
        let mut child = command.spawn().map_err(|_| "Cannot start MCP process")?;
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel(QUEUE_LIMIT);
        let (stop, mut stopped) = watch::channel(());
        let (closed, closed_rx) = watch::channel(false);
        tokio::spawn(async move {
            #[cfg(unix)]
            let pid = child.id().expect("new child has a PID");
            #[cfg(unix)]
            let exited = leader_exited(pid, exits);
            #[cfg(not(unix))]
            let exited = child.wait();
            tokio::select! {
                _ = stopped.changed() => (),
                _ = exited => (),
                _ = serve(input, output, rx, changed) => (),
            }
            #[cfg(unix)]
            // SAFETY: process_group(0) made the child its own leader. WNOWAIT keeps its PID reserved until wait below.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
            let _ = child.start_kill();
            let _ = child.wait().await;
            closed.send_replace(true);
            drop(stopped);
        });
        Ok(Self {
            tx,
            stop,
            closed: closed_rx,
        })
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    pub async fn closed(&self) {
        let mut closed = self.closed.clone();
        if *closed.borrow() {
            return;
        }
        let _ = closed.wait_for(|closed| *closed).await;
    }

    pub async fn close(&self) {
        self.stop.send_replace(());
        self.stop.closed().await;
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.tx
            .send(Outgoing::Notification(
                json!({"jsonrpc":"2.0","method":method,"params":params}),
            ))
            .await
            .map_err(|_| CLOSED)
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = crate::protocol::generate_request_id();
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Outgoing::Request(id.clone(), request, tx))
            .await
            .map_err(|_| CLOSED)?;
        let mut pending = Pending {
            process: self,
            id: Some(id),
        };
        let result = rx.await.map_err(|_| CLOSED)?;
        pending.id = None;
        result
    }
}

// A helper can keep both pipes open after the leader exits. Observe SIGCHLD without reaping the leader.
#[cfg(unix)]
async fn leader_exited(pid: u32, mut exits: tokio::signal::unix::Signal) {
    while exits.recv().await.is_some() {
        // SAFETY: waitid accepts a zeroed output buffer. WNOHANG leaves si_signo zero for an unrelated exit.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        let status = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) };
        if status != 0 || info.si_signo != 0 {
            return;
        }
    }
}

async fn serve(
    mut input: ChildStdin,
    output: ChildStdout,
    mut outgoing: mpsc::Receiver<Outgoing>,
    changed: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut pending = HashMap::<String, Reply>::new();
    let mut reader = BufReader::new(output);
    let mut line = Vec::new();
    let mut frames = VecDeque::<Vec<u8>>::new();
    let mut offset = 0;
    loop {
        // read_until retains partial bytes when a concurrent request wins the select.
        let mut limited = (&mut reader).take(FRAME_LIMIT - line.len() as u64);
        let current = frames.front().map_or(&[][..], |frame| &frame[offset..]);
        let message = tokio::select! {
            // Only write is cancellation safe. Retain the exact suffix across reads.
            written = input.write(current), if !current.is_empty() => {
                let n = written?;
                if n == 0 { break; }
                if n == current.len() {
                    frames.pop_front();
                    offset = 0;
                } else {
                    offset += n;
                }
                continue;
            }
            next = outgoing.recv() => match next {
                None => break,
                Some(Outgoing::Notification(value)) => value,
                Some(Outgoing::Request(id, request, reply)) => {
                    if reply.is_closed() { continue; }
                    pending.insert(id, reply);
                    request
                }
                Some(Outgoing::Cancel(id)) => {
                    if pending.remove(&id).is_none() { continue; }
                    // A blocked pipe cannot accept a cancellation without first completing
                    // a possibly revoked request. Retire this stream and its process group.
                    if !frames.is_empty() { break; }
                    json!({"jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":id}})
                }
            },
            bytes = limited.read_until(b'\n', &mut line) => {
                if bytes? == 0 || !line.ends_with(b"\n") { break; }
                let raw=std::str::from_utf8(&line).map_err(std::io::Error::other)?;
                if let Some(id) = rejected_page(raw) {
                    let id=serde_json::from_str::<String>(id.get())?;
                    if let Some(reply)=pending.remove(&id){let _=reply.send(Err(INVALID_LIST));}
                    line.clear();
                    continue;
                }
                let frame: Value = serde_json::from_str(raw)?;
                line.clear();
                if frame["jsonrpc"] != "2.0" { break; }
                let Some(response) = receive(frame, &mut pending, &changed) else { continue };
                response
            }
        };
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        if frames.len() == QUEUE_LIMIT {
            break;
        }
        frames.push_back(bytes);
    }
    Ok(())
}

fn receive(
    mut frame: Value,
    pending: &mut HashMap<String, Reply>,
    changed: &AtomicBool,
) -> Option<Value> {
    if let Some(method) = frame.get("method") {
        if let Some(id) = frame.get("id") {
            return Some(if method == "ping" {
                json!({"jsonrpc":"2.0", "id":id, "result":{}})
            } else {
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Unsupported MCP request"}})
            });
        }
        if method == "notifications/tools/list_changed" {
            changed.store(true, Ordering::Release);
        }
        return None;
    }
    let reply = pending.remove(frame["id"].as_str()?)?;
    let result = if frame.get("result").is_some() && frame.get("error").is_none() {
        Ok(frame["result"].take())
    } else {
        Err("MCP server request failed")
    };
    let _ = reply.send(result);
    None
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn observing_leader_exit_still_leaves_the_status_for_wait() {
    let exits = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).unwrap();
    let mut child = Command::new("/bin/sh")
        .args(["-c", "exit 23"])
        .process_group(0)
        .spawn()
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        leader_exited(child.id().unwrap(), exits),
    )
    .await
    .unwrap();
    assert_eq!(child.wait().await.unwrap().code(), Some(23));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::mcp::{Activation, Connection, transport::Endpoint};

    #[tokio::test]
    async fn a_stalled_reaper_cannot_block_other_disconnects() {
        let mut activation = Activation::default();
        let mut stops = Vec::new();
        for name in ["one", "two"] {
            let (tx, _) = mpsc::channel(1);
            let (stop, stopped) = watch::channel(());
            let (_closed, stop_closed) = watch::channel(false);
            stops.push(stopped);
            activation.connections.push(Connection {
                name: name.into(),
                endpoint: Endpoint::Stdio(Process {
                    tx,
                    stop,
                    closed: stop_closed,
                }),
                changed: Arc::default(),
            });
        }
        let slot = tokio::sync::Mutex::new(activation);
        {
            let close = Activation::close(&slot, None, "");
            tokio::pin!(close);
            assert!(futures_util::poll!(&mut close).is_pending());
            assert!(stops.iter().all(|s| s.has_changed().unwrap()));
        }
        // Dropping the SDK driver mid-shutdown must leave the outer cleanup able to wait for both workers.
        assert_eq!(slot.lock().await.connections.len(), 2);
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(4),
            Activation::close(&slot, None, ""),
        )
        .await
        .unwrap();
        assert_eq!(result, Err("MCP disconnect timed out"));
        assert!(slot.lock().await.connections.is_empty());
    }
}
