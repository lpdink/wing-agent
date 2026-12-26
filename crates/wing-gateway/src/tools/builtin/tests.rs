use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::AsyncWriteExt,
    sync::{Notify, Semaphore},
    time,
};

use crate::boundary::{
    config::{AgentTemplate, ConfigSnapshot, ModelBinding, ProviderConfig},
    message::RequestContext,
    model::ToolCall,
    storage::{FileRef, MediaReader, SessionFiles, SpillReport, SpillWriter},
    tools::{Ask, ToolEvents, ToolFeedback},
};

use super::*;

fn doc(value: Value) -> Document {
    value.as_object().unwrap().clone()
}

fn failure(kind: ErrorKind, message: &str) -> GatewayError {
    GatewayError::new(kind, message)
}

struct Settings(Document);

impl ConfigSource for Settings {
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        Ok(Arc::new(Self(self.0.clone())))
    }
}

impl ConfigSnapshot for Settings {
    fn model(&self, _: &str) -> Result<ModelBinding> {
        unreachable!()
    }
    fn provider(&self, _: &str) -> Result<Arc<ProviderConfig>> {
        unreachable!()
    }
    fn template(&self, _: Option<&str>) -> Result<AgentTemplate> {
        unreachable!()
    }
    fn expand_prompt(&self, _: &str, _: &str) -> Option<String> {
        unreachable!()
    }
    fn effective(&self) -> &Document {
        &self.0
    }
}

enum Reply {
    Value(&'static str),
    Failure(ErrorKind),
    Pending,
}

#[derive(Default)]
struct Ports {
    asks: Mutex<Vec<Ask>>,
    replies: Mutex<VecDeque<Reply>>,
    hints: Mutex<Vec<(String, String)>>,
    facts: Mutex<Vec<(String, Document)>>,
    notices: Mutex<Vec<(String, Document)>>,
    entered: Notify,
    process_settled: Notify,
    pending: AtomicUsize,
    reject_fact: usize,
    reject_notice: bool,
    timing_lag_start: Option<Duration>,
    reject_timing_end: bool,
    gate: Option<Semaphore>,
}

struct Pending<'a>(&'a AtomicUsize);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ToolFeedback for Ports {
    async fn ask(&self, request: Ask, cancel: &CancellationToken) -> Result<String> {
        self.asks.lock().unwrap().push(request);
        let next = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("test reply");
        match next {
            Reply::Value(answer) => Ok(answer.into()),
            Reply::Failure(kind) => Err(failure(kind, "injected feedback failure")),
            Reply::Pending => {
                self.pending.fetch_add(1, Ordering::SeqCst);
                let _pending = Pending(&self.pending);
                self.entered.notify_one();
                cancel.cancelled().await;
                Err(cancelled())
            }
        }
    }

    fn interruption_hint(&self, call: &str, detail: String) {
        self.hints.lock().unwrap().push((call.into(), detail));
    }
}

#[async_trait]
impl ToolEvents for Ports {
    async fn emit(&self, event: ToolEvent) -> Result<()> {
        match event {
            ToolEvent::Fact { kind, fields } => {
                let index = {
                    let mut facts = self.facts.lock().unwrap();
                    facts.push((kind, fields));
                    facts.len()
                };
                if let Some(gate) = &self.gate {
                    self.entered.notify_one();
                    gate.acquire().await.unwrap().forget();
                }
                if index == self.reject_fact {
                    return Err(failure(ErrorKind::Unavailable, "injected history failure"));
                }
            }
            ToolEvent::Notice { kind, fields } => {
                let timing_ends =
                    kind == "tool_execution_timing" && fields["timing"]["running"] == false;
                if kind == "tool_execution_timing"
                    && !timing_ends
                    && let Some(delay) = self.timing_lag_start
                {
                    time::sleep(delay).await;
                }
                self.notices.lock().unwrap().push((kind, fields));
                if timing_ends {
                    self.process_settled.notify_one();
                }
                if timing_ends && self.reject_timing_end {
                    return Err(failure(ErrorKind::Lagged, "injected final timing failure"));
                }
                if self.reject_notice {
                    return Err(failure(ErrorKind::Unavailable, "injected notice failure"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
enum SpillFault {
    #[default]
    None,
    Open,
    Write,
    Finish,
    SlowOpen,
    SlowWrite,
    SlowFinish,
    SlowDiscard,
}

struct Stall {
    entered: Notify,
    release: Semaphore,
}

impl Default for Stall {
    fn default() -> Self {
        Self {
            entered: Notify::new(),
            release: Semaphore::new(0),
        }
    }
}

impl Stall {
    async fn wait(&self) {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
    }
}

struct Spills {
    path: PathBuf,
    opens: AtomicUsize,
    fault: SpillFault,
    cap: usize,
    stall: Arc<Stall>,
}

struct Spill {
    path: tempfile::TempPath,
    file: tokio::fs::File,
    fault: SpillFault,
    stall: Arc<Stall>,
    cap: usize,
    size: usize,
    capped: bool,
}

#[async_trait]
impl SpillStore for Spills {
    async fn open(&self, cancel: &CancellationToken) -> Result<Box<dyn SpillWriter>> {
        check_cancel(cancel)?;
        self.opens.fetch_add(1, Ordering::SeqCst);
        if matches!(self.fault, SpillFault::SlowOpen) {
            self.stall.wait().await;
        }
        if matches!(self.fault, SpillFault::Open) {
            return Err(failure(
                ErrorKind::Unavailable,
                "injected spill open failure",
            ));
        }
        let (file, path) = tempfile::Builder::new()
            .prefix("spill-")
            .suffix(".txt")
            .tempfile_in(&self.path)
            .map_err(|io| {
                let mut error = GatewayError::new(ErrorKind::Unavailable, io.to_string());
                error.source = Some(io.into());
                error
            })?
            .into_parts();
        Ok(Box::new(Spill {
            path,
            file: tokio::fs::File::from_std(file),
            fault: self.fault,
            stall: self.stall.clone(),
            cap: self.cap,
            size: 0,
            capped: false,
        }))
    }
}

#[async_trait]
impl SpillWriter for Spill {
    async fn write(&mut self, text: &str, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        if matches!(self.fault, SpillFault::SlowWrite) {
            self.stall.wait().await;
        }
        if matches!(self.fault, SpillFault::Write | SpillFault::SlowDiscard) {
            return Err(failure(
                ErrorKind::Unavailable,
                "injected spill write failure",
            ));
        }
        let mut count = self.cap.saturating_sub(self.size).min(text.len());
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.file
            .write_all(&text.as_bytes()[..count])
            .await
            .unwrap();
        self.size += count;
        self.capped |= count < text.len();
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<SpillReport> {
        if matches!(self.fault, SpillFault::Finish) {
            self.discard().await?;
            return Err(failure(
                ErrorKind::Unavailable,
                "injected spill finish failure",
            ));
        }
        if matches!(self.fault, SpillFault::SlowFinish) {
            self.stall.wait().await;
        }
        self.file.flush().await.unwrap();
        Ok(SpillReport {
            path: self.path.keep().unwrap(),
            capped: self.capped,
        })
    }

    async fn discard(self: Box<Self>) -> Result<()> {
        if matches!(self.fault, SpillFault::SlowDiscard) {
            self.stall.wait().await;
        }
        drop(self.file);
        self.path.close().unwrap();
        Ok(())
    }
}

struct Rig {
    root: TempDir,
    tools: Arc<Builtins>,
    ports: Arc<Ports>,
    spills: Arc<Spills>,
}

impl Rig {
    fn new(config: Value, ports: Ports) -> Self {
        Self::with_spills(config, ports, SpillFault::None, 1 << 20)
    }

    fn with_spills(config: Value, ports: Ports, fault: SpillFault, cap: usize) -> Self {
        let root = tempfile::tempdir().unwrap();
        let spill_path = root.path().join("spills");
        std::fs::create_dir(&spill_path).unwrap();
        let spills = Arc::new(Spills {
            path: spill_path,
            opens: AtomicUsize::new(0),
            fault,
            cap,
            stall: Arc::new(Stall::default()),
        });
        Self {
            tools: Arc::new(Builtins::new_with_bash_timing(
                Arc::new(Settings(doc(config))),
                spills.clone(),
            )),
            root,
            ports: Arc::new(ports),
            spills,
        }
    }

    fn request(&self, name: &str, args: Value, yolo: bool) -> ToolRequest {
        ToolRequest {
            context: RequestContext {
                session_id: "s6-isolated".into(),
                request_id: "request-1".into(),
                client_id: None,
            },
            definition: self.tools.resolve(name).unwrap(),
            call: ToolCall {
                id: "tool-1".into(),
                name: name.into(),
                arguments: doc(args),
                arguments_error: None,
            },
            workspace: Some(self.root.path().into()),
            model: ModelBinding {
                model_id: Some("public-model".into()),
                model_name: "model-test".into(),
                provider_name: "mock-provider".into(),
                display_name: None,
                vision: false,
                context_window_tokens: 0,
                keep_recent_tokens: 0,
            },
            yolo,
            files: None,
            memory: None,
            feedback: self.ports.clone(),
            events: self.ports.clone(),
        }
    }

    async fn call(&self, name: &str, args: Value) -> ToolOutput {
        self.tools
            .execute(self.request(name, args, true), CancellationToken::new())
            .await
            .unwrap()
    }

    async fn launch(
        &self,
        request: ToolRequest,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<Result<ToolOutput>> {
        let tools = self.tools.clone();
        tokio::spawn(async move { tools.execute(request, cancel).await })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }
}

fn expect_error(result: Result<ToolOutput>, kind: ErrorKind) -> GatewayError {
    let error = result.err().expect("gateway error expected");
    assert_eq!(error.kind, kind, "{error}");
    error
}

#[tokio::test]
async fn registry_and_argument_and_permission_short_circuits() {
    let rig = Rig::new(json!({}), Ports::default());
    let names: Vec<_> = rig
        .tools
        .definitions()
        .map(|item| item.name.as_str())
        .collect();
    assert_eq!(
        names,
        [
            "AskUserQuestion",
            "Bash",
            "Edit",
            "Glob",
            "Grep",
            "MemoryQuery",
            "MemoryWrite",
            "Read",
            "ReadImage",
            "TodoWrite",
            "Write"
        ]
    );
    let port: &dyn ToolExecutor = &*rig.tools;
    let def = port.resolve("default.Bash").unwrap();
    assert_eq!(def.effective_llm_name(), "Bash");
    assert_eq!(def.params[1]["default"], 120);
    assert_eq!(def.params[2]["name"], "description");
    for name in ["", "default.", ".Bash", "remote.Write", "default.Unknown"] {
        assert!(port.resolve(name).is_err());
    }
    let args = json!({"path":"late", "content":"wrong"});
    let mut request = rig.request("Write", args.clone(), true);
    request.call.arguments_error = Some("malformed JSON".into());
    let output = port
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.contains("malformed JSON"));
    let mut request = rig.request("Write", args.clone(), true);
    request.definition = rig.tools.resolve("Read").unwrap();
    let output = port
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(!output.success && output.content.contains("permission"));
    let mut request = rig.request("Write", args.clone(), true);
    request.definition.namespace = "remote".into();
    assert!(
        !port
            .execute(request, CancellationToken::new())
            .await
            .unwrap()
            .success
    );
    let cancel = CancellationToken::new();
    cancel.cancel();
    expect_error(
        port.execute(rig.request("Write", args, true), cancel).await,
        ErrorKind::Cancelled,
    );
    assert!(
        !rig.call("Write", json!({"path":"late", "content":null}))
            .await
            .success
    );
    assert!(!rig.call("Read", json!({"path":false})).await.success);
    assert!(
        !rig.call("Read", json!({"path":"late", "offset":1.2}))
            .await
            .success
    );
    assert!(
        !rig.call("Read", json!({"path":"late", "line_numbers":"true"}))
            .await
            .success
    );
    assert!(!rig.file("late").exists());
    assert!(rig.ports.facts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn workspace_real_io_and_diff_wire_shapes() {
    let rig = Rig::new(json!({}), Ports::default());
    let created = rig
        .call(
            "Write",
            json!({"path":"nested/data.txt", "content":"x\nb\nx\nd\ne\nf\nx\n", "ignored":true}),
        )
        .await;
    assert!(created.success);
    let read = rig
        .call(
            "Read",
            json!({"path":"nested/data.txt", "offset":-2,"line_numbers":true}),
        )
        .await;
    let edited = rig.call("Edit", json!({"path":rig.file("nested/data.txt"),"old_string":"x", "new_string":"wide\nrow", "replace_all":true})).await;
    assert!(edited.success);
    let overwritten = rig
        .call(
            "Write",
            json!({"path":"nested/data.txt","content":"final\n"}),
        )
        .await;
    assert!(overwritten.success);
    assert_eq!(
        std::fs::read_to_string(rig.file("nested/data.txt")).unwrap(),
        "final\n"
    );
    let facts = rig.ports.facts.lock().unwrap();
    assert_eq!(facts.len(), 5);
    assert!(
        facts
            .iter()
            .all(|(kind, fields)| kind == "diff_content" && fields["tool_call_id"] == "tool-1")
    );
    assert!(!facts[0].1.contains_key("old_text"));
    assert_eq!(facts[3].1["old_start_line"], 4);
    assert_eq!(facts[3].1["new_start_line"], 6);
    assert_eq!(facts[3].1["new_text"], "d\ne\nf\nwide\nrow");
    let relative = rig.root.path().to_string_lossy();
    let normalized_facts: Vec<_> = facts
        .iter()
        .map(|(kind, fields)| {
            let mut fields = fields.clone();
            fields["path"] = fields["path"]
                .as_str()
                .unwrap()
                .replace(relative.as_ref(), "<workspace>")
                .into();
            json!({"type":kind, "fields":fields})
        })
        .collect();
    let (read_header, read_body) = read.content.split_once('\n').unwrap();
    let read = format!(
        "{} | mtime <time>]\n{read_body}",
        read_header
            .split(" | mtime ")
            .next()
            .unwrap()
            .replace(relative.as_ref(), "<workspace>")
    );
    let trace = json!({"write":created.content,"read":read,"edit":edited.content,"overwrite":overwritten.content,"facts":normalized_facts});
    println!("S6_BASE_COMPARISON {trace}");
}

#[tokio::test]
async fn read_edge_cases_use_real_files_and_gate() {
    use std::io::Write;
    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("empty"), b"").unwrap();
    assert!(
        rig.call("Read", json!({"path":"empty"}))
            .await
            .content
            .ends_with("| empty | utf-8]")
    );
    std::fs::write(rig.file("latin"), b"a\r\n\xe9\x85last").unwrap();
    let latin = rig
        .call("Read", json!({"path":"latin","offset":0,"limit":0}))
        .await;
    assert!(
        latin.content.contains("lines 1-1/3 | latin-1")
            && latin.content.ends_with("a\n[... 2 more lines]")
    );
    let beyond = rig.call("Read", json!({"path":"latin","offset":4})).await;
    assert!(beyond.content.contains("offset 4 beyond EOF (3 lines)"));
    std::fs::write(rig.file("bom"), "\u{feff}你好\u{2028}ok\r").unwrap();
    let bom = rig.call("Read", json!({"path":"bom","offset":-90})).await;
    assert!(bom.content.ends_with("你好\nok"));
    let mut file = std::fs::File::create(rig.file("long")).unwrap();
    file.write_all(&vec![b'a'; 65_535]).unwrap();
    writeln!(file, "界{}", "b".repeat((1 << 20) - 65_533)).unwrap();
    let long = rig.call("Read", json!({"path":"long","limit":1})).await;
    assert!(
        long.content.contains("界")
            && long
                .content
                .ends_with("… [line truncated: +3 chars over MAX_LINE_BYTES]")
    );
    file.set_len((64 << 20) + 1).unwrap();
    let gate = rig.call("Read", json!({"path":"long"})).await;
    assert!(!gate.success && gate.content.contains("read gate (MAX_READ_BYTES)"));
    std::fs::write(rig.file("image.png"), b"\x89PNG\r\n\x1a\n\0").unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(rig.file("image.png"))
        .unwrap();
    file.set_len((64 << 20) + 1).unwrap();
    assert!(
        rig.call("Read", json!({"path":"image.png"}))
            .await
            .content
            .contains("Binary file (image/png) — use ReadImage")
    );
    file.flush().unwrap();
    std::fs::write(rig.file("blob"), b"\0x").unwrap();
    assert!(
        rig.call("Read", json!({"path":"blob"}))
            .await
            .content
            .ends_with("Binary file (unknown)")
    );
    for (path, reason) in [
        ("missing", "No such file"),
        ("spills", "Is a directory"),
        ("/dev/null", "Not a regular file"),
    ] {
        let out = rig.call("Read", json!({"path":path})).await;
        assert!(
            !out.success && out.content.ends_with(reason),
            "{}",
            out.content
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn file_target_modes_links_and_failure_without_mutation() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let rig = Rig::new(json!({}), Ports::default());
    let actual = rig.file("actual");
    std::fs::write(&actual, b"one\r\nx\r\nx\r\n").unwrap();
    std::fs::set_permissions(&actual, std::fs::Permissions::from_mode(0o751)).unwrap();
    symlink("actual", rig.file("link")).unwrap();
    let ambiguous = rig
        .call(
            "Edit",
            json!({"path":"link", "old_string":"x", "new_string":"z"}),
        )
        .await;
    assert!(!ambiguous.success && ambiguous.content.contains("at lines: 2, 3"));
    let missing = rig
        .call(
            "Edit",
            json!({"path":"link", "old_string":"missing", "new_string":"z"}),
        )
        .await;
    assert!(!missing.success && missing.content.contains("not found in 3 lines"));
    assert!(
        !rig.call(
            "Edit",
            json!({"path":"link", "old_string":"", "new_string":"z"})
        )
        .await
        .success
    );
    assert_eq!(std::fs::read(&actual).unwrap(), b"one\r\nx\r\nx\r\n");
    let fixed = rig
        .call(
            "Edit",
            json!({"path":"link", "old_string":"x\n", "new_string":"", "replace_all":true}),
        )
        .await;
    assert!(fixed.success);
    assert_eq!(std::fs::read(&actual).unwrap(), b"one\n");
    assert_eq!(
        actual.metadata().unwrap().permissions().mode() & 0o777,
        0o751
    );
    assert!(rig.file("link").is_symlink());
    symlink("new-target", rig.file("dangling")).unwrap();
    assert!(
        rig.call("Write", json!({"path":"dangling","content":"ok"}))
            .await
            .success
    );
    assert_eq!(std::fs::read(rig.file("new-target")).unwrap(), b"ok");
    symlink("gone/inner", rig.file("bad")).unwrap();
    symlink("cycle", rig.file("cycle")).unwrap();
    for (path, reason) in [
        ("bad", "No such file or directory"),
        ("actual/no", "Not a directory"),
        ("spills", "Is a directory"),
        ("cycle", "too many symbolic links"),
        ("a\0b", "embedded null character in path"),
    ] {
        let out = rig.call("Write", json!({"path":path,"content":"no"})).await;
        assert!(
            !out.success && out.content.contains(reason),
            "{}",
            out.content
        );
    }
    assert!(!rig.file("gone").exists());
    assert_eq!(std::fs::read(&actual).unwrap(), b"one\n");
    std::fs::write(rig.file("binary"), b"\xff").unwrap();
    assert!(
        rig.call("Write", json!({"path":"binary","content":"safe"}))
            .await
            .success
    );
    assert!(
        !rig.ports
            .facts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .contains_key("old_text")
    );
    if unsafe { libc::geteuid() } != 0 {
        std::fs::set_permissions(&actual, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(
            !rig.call("Write", json!({"path":"link", "content":"unexpected"}))
                .await
                .success
        );
        assert!(
            !rig.call(
                "Edit",
                json!({"path":"link", "old_string":"one", "new_string":"unexpected"})
            )
            .await
            .success
        );
    }
    assert_eq!(std::fs::read(&actual).unwrap(), b"one\n");
}

#[tokio::test]
async fn commit_survives_cancellation_and_fact_and_notice_failures() {
    let rig = Rig::new(
        json!({}),
        Ports {
            reject_fact: 1,
            reject_notice: true,
            gate: Some(Semaphore::new(0)),
            ..Ports::default()
        },
    );
    std::fs::write(rig.file("data"), "a\nb\na\n").unwrap();
    let cancel = CancellationToken::new();
    let task = rig.launch(rig.request("Edit", json!({"path":"data", "old_string":"a", "new_string":"changed", "replace_all":true}), true), cancel.clone()).await;
    rig.ports.entered.notified().await;
    assert_eq!(
        std::fs::read_to_string(rig.file("data")).unwrap(),
        "changed\nb\nchanged\n"
    );
    cancel.cancel();
    let owner = rig.tools.clone();
    let shutdown = tokio::spawn(async move { owner.shutdown().await });
    assert!(!shutdown.is_finished());
    rig.ports.gate.as_ref().unwrap().add_permits(2);
    let error = expect_error(task.await.unwrap(), ErrorKind::WriteUncertain);
    assert!(
        error.detail.contains("File change already committed")
            && error.detail.contains("1 of 2")
            && error.detail.contains("Warning delivery also failed")
    );
    assert_eq!(rig.ports.facts.lock().unwrap().len(), 2);
    assert!(
        rig.ports.hints.lock().unwrap()[0]
            .1
            .contains("already committed")
    );
    shutdown.await.unwrap().unwrap();
    expect_error(
        rig.tools
            .execute(
                rig.request("Write", json!({"path":"new", "content":"no"}), true),
                CancellationToken::new(),
            )
            .await,
        ErrorKind::Unavailable,
    );
    assert!(!rig.file("new").exists());
}

#[tokio::test]
async fn drop_after_file_commit_still_delivers_and_acquires_no_late_work() {
    let rig = Rig::new(
        json!({}),
        Ports {
            gate: Some(Semaphore::new(0)),
            ..Ports::default()
        },
    );
    let task = rig
        .launch(
            rig.request("Write", json!({"path":"new", "content":"committed"}), true),
            CancellationToken::new(),
        )
        .await;
    rig.ports.entered.notified().await;
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    rig.ports.gate.as_ref().unwrap().add_permits(1);
    rig.tools.shutdown().await.unwrap();
    assert_eq!(
        rig.ports.facts.lock().unwrap()[0].1["new_text"],
        "committed"
    );
    assert_eq!(
        std::fs::read_to_string(rig.file("new")).unwrap(),
        "committed"
    );
}

#[tokio::test]
async fn ask_normalization_replies_failures_and_local_cancellation() {
    let rig = Rig::new(
        json!({}),
        Ports {
            replies: Mutex::new(VecDeque::from([
                Reply::Value("Decision: A: why\nq2: (user did not answer)"),
                Reply::Value(ask::CANCEL_TOKEN),
                Reply::Value("   "),
                Reply::Failure(ErrorKind::TimedOut),
                Reply::Failure(ErrorKind::Unavailable),
                Reply::Pending,
            ])),
            ..Ports::default()
        },
    );
    let args = json!({"questions":[{"id":"first","header":" Decision ","question":"Which one?", "multi_select":true,"options":["A",{"label":"B","description":" second "}]},{"question":"Why?"}]});
    let results = [
        "A: why\n(user did not answer)",
        "User cancelled the questions. Proceed with your best judgment.",
        "(user gave no answer)",
    ];
    for result in results {
        assert_eq!(
            rig.call("AskUserQuestion", args.clone()).await.content,
            result
        );
    }
    let timed = rig.call("AskUserQuestion", args.clone()).await;
    assert!(!timed.success && timed.content.contains("Feedback timeout"));
    expect_error(
        rig.tools
            .execute(
                rig.request("AskUserQuestion", args.clone(), true),
                CancellationToken::new(),
            )
            .await,
        ErrorKind::Unavailable,
    );
    let token = CancellationToken::new();
    let waiting = rig
        .launch(rig.request("AskUserQuestion", args, true), token.clone())
        .await;
    rig.ports.entered.notified().await;
    token.cancel();
    expect_error(waiting.await.unwrap(), ErrorKind::Cancelled);
    assert_eq!(rig.ports.pending.load(Ordering::SeqCst), 0);
    {
        let asks = rig.ports.asks.lock().unwrap();
        assert_eq!(asks[0].tool_call_id, "tool-1");
        assert_eq!(asks[0].timeout, Duration::from_secs(6000));
        assert_eq!(
            asks[0].questions[0],
            doc(
                json!({"id":"first","header":"Decision","question":"Which one?","multiSelect":true,"options":[{"label":"A","description":""},{"label":"B","description":"second"}]})
            )
        );
        assert_eq!(asks[0].questions[1]["header"], "q2");
    }
    for questions in [
        json!([]),
        json!([1]),
        json!([{}]),
        json!([{}, {}, {}, {}, {}]),
        json!([{"question":"x", "options":"bad"}]),
        json!([{"question":"x", "options":[1]}]),
        json!([{"question":"x", "options":[""]}]),
        json!([{"question":"x", "options":["a", "a"]}]),
        json!([{"question":"x", "options":["a","b","c","d","e"]}]),
        json!([{"id":"q", "question":"x"},{"id":"q", "question":"y"}]),
    ] {
        assert!(
            !rig.call("AskUserQuestion", json!({"questions":questions}))
                .await
                .success
        );
    }
    assert_eq!(rig.ports.asks.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn shutdown_cancels_dropped_and_live_asks_above_old_cap() {
    const COUNT: usize = 40;
    let rig = Rig::new(
        json!({}),
        Ports {
            replies: Mutex::new((0..COUNT).map(|_| Reply::Pending).collect()),
            ..Ports::default()
        },
    );
    let mut tasks = Vec::new();
    let args = json!({"questions":[{"header":"test","question":"continue?"}]});
    for _ in 0..COUNT {
        tasks.push(
            rig.launch(
                rig.request("AskUserQuestion", args.clone(), true),
                CancellationToken::new(),
            )
            .await,
        );
        time::timeout(Duration::from_secs(2), rig.ports.entered.notified())
            .await
            .unwrap();
    }
    assert_eq!(rig.ports.pending.load(Ordering::SeqCst), COUNT);
    let dropped = tasks.pop().unwrap();
    dropped.abort();
    assert!(dropped.await.err().unwrap().is_cancelled());
    time::timeout(Duration::from_secs(2), rig.tools.shutdown())
        .await
        .unwrap()
        .unwrap();
    for task in tasks {
        expect_error(task.await.unwrap(), ErrorKind::Cancelled);
    }
    assert_eq!(rig.ports.pending.load(Ordering::SeqCst), 0);
    assert_eq!(rig.tools.state.tasks.len(), 0);
    rig.tools.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bash_workdir_model_env_stdout_stderr_and_timing() {
    let rig = Rig::new(
        json!({"safe_command_patterns":["^printf "]}),
        Ports::default(),
    );
    let command = "printf '%s|%s|%s|%s' \"$WING_SESSION_ID\" \"$WING_MODEL_NAME\" \"$WING_WORKSPACE\" \"$PWD\"; printf err >&2; exit 7";
    let result = rig
        .tools
        .execute(
            rig.request(
                "Bash",
                json!({"command":command,"description":"label only"}),
                false,
            ),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!result.success);
    assert!(result.content.starts_with("[exit code: 7 | "));
    assert!(result.content.ends_with(&format!(
        "s6-isolated|model-test|{0}|{0}\n[stderr] err",
        rig.root.path().display()
    )));
    let notices = rig.ports.notices.lock().unwrap();
    assert_eq!(notices.len(), 2);
    assert_eq!(notices[0].0, "tool_execution_timing");
    assert_eq!(notices[0].1["timing"]["timeout_secs"], 120.0);
    assert_eq!(notices[0].1["timing"]["running"], true);
    assert_eq!(notices[1].1["timing"]["running"], false);
}

#[cfg(unix)]
#[tokio::test]
async fn bash_confirmation_options_reprompt_and_never_run_rejected_calls() {
    let rig = Rig::new(
        json!({"safe_command_patterns":["^[a&&b]", "(?<=unsupported)yes"]}),
        Ports {
            replies: Mutex::new(VecDeque::from([
                Reply::Value("Dangerous command: n"),
                Reply::Value(ask::CANCEL_TOKEN),
                Reply::Value("Dangerous command: (user did not answer)"),
                Reply::Failure(ErrorKind::TimedOut),
                Reply::Failure(ErrorKind::Unavailable),
                Reply::Value("y"),
                Reply::Value("Dangerous command: y"),
                Reply::Value("Dangerous command: yolo"),
            ])),
            ..Ports::default()
        },
    );
    let execute = |file: &str| {
        let request = rig.request(
            "Bash",
            json!({"command":format!("printf yes > {file}")}),
            false,
        );
        rig.tools.execute(request, CancellationToken::new())
    };
    for scenario in ["denied", "cancelled", "unanswered", "timeout"] {
        let result = execute(scenario).await.unwrap();
        assert!(!result.success && !rig.file(scenario).exists());
        assert!(result.content.contains(if scenario == "timeout" {
            "Feedback timeout"
        } else {
            "Command rejected"
        }));
    }
    expect_error(execute("feedback-failure").await, ErrorKind::Unavailable);
    assert!(!rig.file("feedback-failure").exists());
    let approved = execute("approved").await.unwrap();
    assert!(approved.success && rig.file("approved").is_file());
    let blocked = expect_error(execute("approved-yolo").await, ErrorKind::Unavailable);
    assert!(blocked.detail.contains("Session-wide yolo"));
    assert!(!rig.file("approved-yolo").exists());
    let asked = rig.ports.asks.lock().unwrap();
    assert_eq!(asked.len(), 8);
    assert_eq!(asked[0].questions[0]["options"][2]["label"], "yolo");
    assert!(
        asked[6].questions[0]["question"]
            .as_str()
            .unwrap()
            .contains("choose one")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_missing_cwd_invalid_budget_and_closed_timing_channel() {
    let rig = Rig::new(json!({}), Ports::default());
    let mut request = rig.request("Bash", json!({"command":"printf unexpected > late"}), true);
    request.workspace = Some(rig.file("missing"));
    let out = rig
        .tools
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(!out.success && out.content.contains("Error executing command"));
    assert!(
        !rig.call("Bash", json!({"command":"printf x\u{0000} > late"}))
            .await
            .success
    );
    assert!(
        !rig.call(
            "Bash",
            json!({"command":"echo x > late","timeout":i64::MAX})
        )
        .await
        .success
    );
    let deny = Rig::new(
        json!({}),
        Ports {
            reject_notice: true,
            ..Ports::default()
        },
    );
    let request = deny.request("Bash", json!({"command":"printf known-output"}), true);
    let out = deny
        .tools
        .execute(request, CancellationToken::new())
        .await
        .unwrap();
    assert!(out.success && out.content.ends_with("known-output"));
    assert!(!rig.file("late").exists());
}

#[cfg(unix)]
const TREE: &str = "printf '%s\\n' $$ > leader; /bin/sh -c '\
    printf \"%s\\n\" $$ > worker; sleep 2 & printf \"%s\\n\" $! > leaf; wait; printf late > late' & wait";

#[cfg(unix)]
async fn pids(rig: &Rig) -> [i32; 3] {
    time::timeout(Duration::from_secs(4), async {
        loop {
            let read = |name| {
                std::fs::read_to_string(rig.file(name))
                    .ok()?
                    .trim()
                    .parse::<i32>()
                    .ok()
            };
            if let (Some(leader), Some(worker), Some(leaf)) =
                (read("leader"), read("worker"), read("leaf"))
            {
                return [leader, worker, leaf];
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[cfg(target_os = "linux")]
fn running(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(") ")
                .and_then(|(_, values)| values.as_bytes().first().copied())
        })
        .is_some_and(|state| !matches!(state, b'Z' | b'X'))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn running(pid: i32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "state=", "-p", &pid.to_string()])
        .output()
        .ok()
        .is_some_and(|output| {
            output.status.success()
                && !String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .starts_with('Z')
        })
}

#[cfg(unix)]
async fn reclaimed(ids: [i32; 3], rig: &Rig) {
    time::timeout(Duration::from_secs(1), async {
        while ids.iter().copied().any(running) {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no executable process remains in the owned tree");
    #[cfg(target_os = "linux")]
    assert!(
        !Path::new(&format!("/proc/{}", ids[0])).exists(),
        "shell was reaped by the executor"
    );
    assert!(!rig.file("late").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn bash_real_timeout_kills_and_reaps_group_with_partial_output() {
    let rig = Rig::new(json!({}), Ports::default());
    let task = rig.launch(rig.request("Bash", json!({"command":format!("printf partial; printf diagnostic >&2; {TREE}"),"timeout":1}), true), CancellationToken::new()).await;
    let ids = pids(&rig).await;
    assert!(ids.iter().copied().all(running));
    let result = time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!result.success);
    assert!(result.content.contains("timed out after 1s (budget 1s)"));
    assert!(
        result.content.contains("partial stdout ---\npartial")
            && result.content.contains("partial stderr ---\ndiagnostic")
    );
    reclaimed(ids, &rig).await;
}

#[cfg(unix)]
#[tokio::test]
async fn bash_real_cancellation_drop_and_shutdown_kill_grandchildren() {
    for mode in ["cancel", "drop", "shutdown"] {
        let rig = Rig::new(
            json!({"tool_result_truncate":{"max_length":20,"keep_chars":5}}),
            Ports::default(),
        );
        let cancel = CancellationToken::new();
        let command = format!("printf '%0100d' 0; {TREE}");
        let task = rig
            .launch(
                rig.request("Bash", json!({"command":command}), true),
                cancel.clone(),
            )
            .await;
        let ids = pids(&rig).await;
        assert!(ids.iter().copied().all(running));
        time::timeout(Duration::from_secs(1), async {
            while rig.spills.opens.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        match mode {
            "cancel" => {
                cancel.cancel();
                expect_error(task.await.unwrap(), ErrorKind::Cancelled);
            }
            "drop" => {
                task.abort();
                assert!(task.await.err().unwrap().is_cancelled());
            }
            _ => {
                time::timeout(Duration::from_secs(1), rig.tools.shutdown())
                    .await
                    .unwrap()
                    .unwrap();
                expect_error(task.await.unwrap(), ErrorKind::Cancelled);
            }
        }
        rig.tools.shutdown().await.unwrap();
        reclaimed(ids, &rig).await;
        assert_eq!(std::fs::read_dir(&rig.spills.path).unwrap().count(), 0);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_leader_exit_preserves_background_with_bounded_pipe_drain() {
    for redirect in ["", "</dev/null >/dev/null 2>&1"] {
        for exit in [0, 7] {
            let rig = Rig::new(json!({}), Ports::default());
            let command = format!(
                "sleep 10 {redirect} & printf '%s' $! > background; printf done; exit {exit}"
            );
            let result = time::timeout(
                Duration::from_secs(2),
                rig.call("Bash", json!({"command":command})),
            )
            .await
            .unwrap();
            assert_eq!(result.success, exit == 0);
            assert!(
                result.content.contains(&format!("[exit code: {exit} ")),
                "{}",
                result.content
            );
            if redirect.is_empty() {
                assert!(
                    result.content.contains("done\n[stream cut off"),
                    "{}",
                    result.content
                );
            } else {
                assert!(result.content.ends_with("done"), "{}", result.content);
            }
            let pid = std::fs::read_to_string(rig.file("background"))
                .unwrap()
                .parse()
                .unwrap();
            assert!(running(pid));
            rig.tools.shutdown().await.unwrap();
            let alive_after_shutdown = running(pid);
            unsafe { libc::kill(pid, libc::SIGKILL) };
            assert!(alive_after_shutdown);
            time::timeout(Duration::from_secs(1), async {
                while running(pid) {
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_cancellation_before_approval_never_spawns_process() {
    let rig = Rig::new(
        json!({}),
        Ports {
            replies: Mutex::new(VecDeque::from([Reply::Pending])),
            ..Ports::default()
        },
    );
    let task = rig
        .launch(
            rig.request(
                "Bash",
                json!({"command":"printf should-not-run > late"}),
                false,
            ),
            CancellationToken::new(),
        )
        .await;
    rig.ports.entered.notified().await;
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    rig.tools.shutdown().await.unwrap();
    assert!(!rig.file("late").exists());
    assert_eq!(rig.ports.pending.load(Ordering::SeqCst), 0);
    assert!(rig.ports.notices.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn bash_large_both_streams_utf8_bounded_spill_and_failure_visibility() {
    let command = "head -c 200000 /dev/zero | tr '\\000' a; printf '尾'; head -c 200000 /dev/zero | tr '\\000' b >&2; printf '\\303' >&2";
    for (fault, cap, note, spills) in [
        (SpillFault::None, 300_000, "full result saved to:", 2),
        (SpillFault::None, 100_000, "capped at the spill limit", 2),
        (SpillFault::Open, 300_000, "injected spill open failure", 0),
        (
            SpillFault::Write,
            300_000,
            "injected spill write failure",
            0,
        ),
        (
            SpillFault::Finish,
            300_000,
            "injected spill finish failure",
            0,
        ),
    ] {
        let rig = Rig::with_spills(
            json!({"tool_result_truncate":{"max_length":128,"keep_chars":4}}),
            Ports::default(),
            fault,
            cap,
        );
        let out = time::timeout(
            Duration::from_secs(5),
            rig.call("Bash", json!({"command":command})),
        )
        .await
        .unwrap();
        assert!(out.success, "{}", out.content);
        assert_eq!(out.content.matches(note).count(), 2, "{}", out.content);
        assert_eq!(
            out.content.matches("original length: 200001 chars").count(),
            2
        );
        assert!(out.content.contains("aaa尾") && out.content.ends_with("bbb�"));
        assert!(out.content.len() < 1000);
        let files = std::fs::read_dir(&rig.spills.path)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(files.len(), spills);
        if spills != 0 {
            let mut sizes: Vec<_> = files
                .iter()
                .map(|file| file.metadata().unwrap().len())
                .collect();
            sizes.sort_unstable();
            assert_eq!(sizes, vec![200_003.min(cap as u64); 2]);
        }
    }
    let rig = Rig::new(
        json!({"tool_result_truncate":{"max_length":null,"keep_chars":0}}),
        Ports::default(),
    );
    let out = rig
        .call(
            "Bash",
            json!({"command":"printf '\\342'; printf '\\202\\254'"}),
        )
        .await;
    assert!(out.success && out.content.ends_with('€'));
}

#[cfg(unix)]
#[tokio::test]
async fn glob_grep_real_subprocesses_modes_ignores_and_limits() {
    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("notes.txt"), "alpha\nBeta\nalpha\n").unwrap();
    std::fs::write(rig.file(".ignore"), "ignored.txt\n").unwrap();
    std::fs::write(rig.file("ignored.txt"), "alpha\n").unwrap();
    let out = rig.call("Grep", json!({"pattern":"alpha"})).await;
    assert!(out.success && out.content == "notes.txt", "{}", out.content);
    let out = rig
        .call(
            "Grep",
            json!({"pattern":"alpha","output_mode":"count","respect_gitignore":false}),
        )
        .await;
    assert!(
        out.success
            && out.content.contains("notes.txt: 2")
            && out.content.contains("ignored.txt: 1")
    );
    let out = rig.call("Grep", json!({"pattern":"beta","path":"notes.txt","output_mode":"content","context":1,"i":true})).await;
    assert!(out.success && out.content.contains("notes.txt:2:Beta"));
    let out = rig
        .call(
            "Grep",
            json!({"pattern":"alpha","path":"notes.txt","output_mode":"count"}),
        )
        .await;
    assert_eq!(out.content, "notes.txt: 2");
    let out = rig
        .call(
            "Grep",
            json!({"pattern":"alpha","output_mode":"content","glob":"*.txt","head_limit":1}),
        )
        .await;
    assert!(out.content.ends_with("[... truncated at 1 results]"));
    assert!(
        rig.call("Grep", json!({"pattern":"alpha","head_limit":-5}))
            .await
            .content
            .ends_with("[... truncated at 0 results]")
    );
    assert!(
        rig.call("Grep", json!({"pattern":"not-found"}))
            .await
            .content
            .ends_with("no matches found")
    );
    assert!(
        rig.call("Grep", json!({"pattern":"[bad"}))
            .await
            .content
            .contains("invalid regex")
    );
    assert!(
        !rig.call("Grep", json!({"pattern":"alpha","path":"missing"}))
            .await
            .success
    );
    assert!(
        !rig.call("Glob", json!({"pattern":"*.txt","path":"notes.txt"}))
            .await
            .success
    );
    assert_eq!(
        rig.call("Glob", json!({"pattern":"*.nope"})).await.content,
        "glob: no matches found"
    );
    assert!(
        !rig.call("Glob", json!({"pattern":"*.txt","path":"missing"}))
            .await
            .success
    );
    for i in 0..101 {
        std::fs::write(rig.file(&format!("match-{i}.data")), b"").unwrap();
    }
    let out = rig.call("Glob", json!({"pattern":"*.data"})).await;
    assert!(out.success && out.content.ends_with("[... 1 more files]"));
}

#[tokio::test]
async fn todo_state_is_scoped_and_batch_warning_uses_previous_state() {
    let rig = Rig::new(json!({}), Ports::default());
    let list = json!({"todos":[{"content":"first","status":"in_progress"},{"content":"second","activeForm":"Testing tools","status":"in_progress"},{"content":"next","status":"pending"},{"content":"skip","status":"bad"},{"status":"pending"}]});
    let out = rig.call("TodoWrite", list).await;
    assert!(
        out.success
            && out.content.contains("Currently Testing tools")
            && out.content.contains("Downgraded to pending: ['first'].")
            && out.content.contains("invalid status")
            && out.content.contains("missing or empty")
    );
    let done = json!({"todos":[{"content":"first","status":"completed"},{"content":"second","status":"completed"},{"content":"next","status":"completed"}]});
    let mut other = rig.request("TodoWrite", done.clone(), true);
    other.context.session_id = "other-session".into();
    let other = rig
        .tools
        .execute(other, CancellationToken::new())
        .await
        .unwrap();
    assert!(!other.content.contains("3 tasks"));
    assert!(
        rig.call("TodoWrite", done.clone())
            .await
            .content
            .contains("3 tasks")
    );
    assert!(
        !rig.call("TodoWrite", done)
            .await
            .content
            .contains("3 tasks")
    );
    assert!(
        rig.call(
            "TodoWrite",
            json!({"todos":[{"content":"first","status":"pending"}]})
        )
        .await
        .content
        .contains("Next task: first")
    );
    assert!(
        !rig.call("TodoWrite", json!({"todos":[false]}))
            .await
            .success
    );
    let long = "x".repeat(1025);
    let mut todos = vec![json!({"content":long,"status":"pending"})];
    todos.extend((0..256).map(|idx| json!({"content":format!("item-{idx}"),"status":"pending"})));
    let pending = rig.call("TodoWrite", json!({"todos": todos})).await;
    assert!(pending.success && pending.content.contains(&long));
    for index in 0..1024 {
        let mut request = rig.request(
            "TodoWrite",
            json!({"todos":[{"content":"later","status":"pending"}]}),
            true,
        );
        request.context.session_id = format!("todo-{index}");
        assert!(
            rig.tools
                .execute(request, CancellationToken::new())
                .await
                .unwrap()
                .success
        );
    }
    for item in &mut todos {
        item["status"] = json!("completed");
    }
    let completed = rig.call("TodoWrite", json!({"todos": todos})).await;
    assert!(completed.success && completed.content.contains("257 tasks"));
}

struct Media {
    path: PathBuf,
    writes: AtomicUsize,
    error: bool,
}

#[async_trait]
impl MediaReader for Media {
    async fn read(&self, _: &str, _: &CancellationToken) -> Result<Option<Bytes>> {
        unreachable!()
    }
    async fn path(&self, _: &str, _: &CancellationToken) -> Result<Option<PathBuf>> {
        unreachable!()
    }
}

#[async_trait]
impl SessionFiles for Media {
    async fn media_exists(&self, _: &str, _: &CancellationToken) -> Result<bool> {
        unreachable!()
    }
    async fn write_media(&self, id: &str, data: Bytes, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.error {
            return Err(failure(ErrorKind::Unavailable, "media store failed"));
        }
        tokio::fs::write(self.path.join(id), data).await.unwrap();
        Ok(())
    }
    async fn write_file(&self, _: &str, _: Bytes, _: &CancellationToken) -> Result<FileRef> {
        unreachable!()
    }
}

#[tokio::test]
async fn read_image_proves_vision_gates_valid_formats_and_media_commit() {
    let rig = Rig::new(
        json!({"images":{"max_edge":9,"max_bytes":128}}),
        Ports::default(),
    );
    let store = Arc::new(Media {
        path: rig.spills.path.clone(),
        writes: AtomicUsize::new(0),
        error: false,
    });
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03";
    let gif = b"GIF89a\x02\0\x03\0";
    let jpeg = b"\xff\xd8\xff\xe0\x00\x02\xff\xc0\x00\x07\x08\x00\x03\x00\x02";
    let extended = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0\x01\0\0\x02\0\0";
    let lossy = b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0\0\0\0\x9d\x01\x2a\x02\0\x03\0";
    let lossless = b"RIFF\0\0\0\0WEBPVP8L\0\0\0\0\x2f\x01\x80\0\0";
    let input: [(&str, &[u8]); 6] = [
        ("png", png),
        ("gif", gif),
        ("jpeg", jpeg),
        ("webp", extended),
        ("webp", lossy),
        ("webp", lossless),
    ];
    let request = |file: &str, store: Arc<Media>| {
        let mut request = rig.request("ReadImage", json!({"path":file}), true);
        request.model.vision = true;
        request.files = Some(store);
        request
    };
    let disabled = rig
        .call("ReadImage", json!({"path":"does-not-exist"}))
        .await;
    assert!(!disabled.success && disabled.content.contains("No file was read"));
    for (i, (mime, bytes)) in input.iter().enumerate() {
        let name = format!("picture-{i}.wrong-extension");
        std::fs::write(rig.file(&name), bytes).unwrap();
        let out = rig
            .tools
            .execute(request(&name, store.clone()), CancellationToken::new())
            .await
            .unwrap();
        assert!(out.success, "{}", out.content);
        let media = &out.media[0];
        assert_eq!(media.mime, format!("image/{mime}"));
        assert_eq!((media.width, media.height), (2, 3));
        assert_eq!(std::fs::read(store.path.join(&media.id)).unwrap(), *bytes);
        assert!(out.content.contains(&media.id[..8]));
    }
    let errors: [(&[u8], &str); 6] = [
        (b"", "empty file"),
        (b"not an image", "not a supported image"),
        (b"\x89PNG\r\n\x1a\n\0\0\0\0CgBI", "Apple CgBI"),
        (b"GIF89a\x02", "header is truncated"),
        (b"GIF89a\x10\0\x03\0", "long-edge limit"),
        (&[b'x'; 129], "per-image limit"),
    ];
    for (data, message) in errors {
        std::fs::write(rig.file("invalid"), data).unwrap();
        let out = rig
            .tools
            .execute(request("invalid", store.clone()), CancellationToken::new())
            .await
            .unwrap();
        assert!(
            !out.success && out.content.contains(message),
            "{}",
            out.content
        );
    }
    assert_eq!(store.writes.load(Ordering::SeqCst), 6);
    let mut no_store = request("picture-0.wrong-extension", store.clone());
    no_store.files = None;
    assert!(
        !rig.tools
            .execute(no_store, CancellationToken::new())
            .await
            .unwrap()
            .success
    );
    let bad = Arc::new(Media {
        path: store.path.clone(),
        writes: AtomicUsize::new(0),
        error: true,
    });
    let out = rig
        .tools
        .execute(
            request("picture-0.wrong-extension", bad),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        !out.success
            && out.media.is_empty()
            && out
                .content
                .contains("failed to persist image bytes: media store failed")
    );
    let recovered = rig
        .tools
        .execute(
            request("picture-0.wrong-extension", store),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(recovered.success && recovered.media.len() == 1);
}

async fn until_call_admitted(rig: &Rig, count: usize) {
    time::timeout(Duration::from_secs(2), async {
        while rig.tools.state.tasks.len() < count {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn writes_on_one_path_wait_for_earlier_fact_and_shutdown_prevents_queued_mutation() {
    let rig = Rig::new(
        json!({}),
        Ports {
            gate: Some(Semaphore::new(0)),
            ..Ports::default()
        },
    );
    let first = rig
        .launch(
            rig.request("Write", json!({"path":"data", "content":"one"}), true),
            CancellationToken::new(),
        )
        .await;
    rig.ports.entered.notified().await;
    let second = rig
        .launch(
            rig.request("Write", json!({"path":"data", "content":"two"}), true),
            CancellationToken::new(),
        )
        .await;
    until_call_admitted(&rig, 2).await;
    assert_eq!(std::fs::read(rig.file("data")).unwrap(), b"one");
    rig.ports.gate.as_ref().unwrap().add_permits(1);
    assert!(first.await.unwrap().unwrap().success);
    rig.ports.entered.notified().await;
    assert_eq!(std::fs::read(rig.file("data")).unwrap(), b"two");
    let third = rig
        .launch(
            rig.request("Write", json!({"path":"data", "content":"late"}), true),
            CancellationToken::new(),
        )
        .await;
    until_call_admitted(&rig, 2).await;
    rig.tools.stop();
    rig.ports.gate.as_ref().unwrap().add_permits(1);
    assert!(second.await.unwrap().unwrap().success);
    expect_error(third.await.unwrap(), ErrorKind::Cancelled);
    rig.tools.shutdown().await.unwrap();
    {
        let facts = rig.ports.facts.lock().unwrap();
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].1["new_text"], "one");
        assert_eq!(facts[1].1["old_text"], "one");
        assert_eq!(facts[1].1["new_text"], "two");
    }
    assert_eq!(std::fs::read(rig.file("data")).unwrap(), b"two");
}

#[tokio::test]
async fn accepts_a_normal_parallel_read_batch_with_bounded_workers() {
    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("data"), "entry\n").unwrap();
    let busy = rig
        .tools
        .state
        .read_scans
        .acquire_many(READ_SCAN_WORKERS as u32)
        .await
        .unwrap();
    let mut waiting = Vec::new();
    for _ in 0..20 {
        waiting.push(
            rig.launch(
                rig.request("Read", json!({"path":"data"}), true),
                CancellationToken::new(),
            )
            .await,
        );
    }
    until_call_admitted(&rig, 20).await;
    let written = time::timeout(
        Duration::from_secs(2),
        rig.call("Write", json!({"path":"other", "content":"independent"})),
    )
    .await
    .unwrap();
    assert!(written.success);
    assert_eq!(std::fs::read(rig.file("other")).unwrap(), b"independent");
    assert!(waiting.iter().all(|task| !task.is_finished()));
    drop(busy);
    for task in waiting {
        let result = task.await.unwrap().unwrap();
        assert!(result.success && result.content.ends_with("entry"));
    }
}

#[tokio::test]
async fn write_large_input_and_previous_revision_are_complete() {
    let rig = Rig::new(json!({}), Ports::default());
    let old = "x".repeat((16 << 20) + 1);
    std::fs::write(rig.file("large"), &old).unwrap();
    let first = rig
        .call("Write", json!({"path":"large", "content":old}))
        .await;
    assert!(first.success, "{}", first.content);
    assert_eq!(std::fs::read(rig.file("large")).unwrap(), old.as_bytes());
    {
        let mut facts = rig.ports.facts.lock().unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].1["new_text"], old);
        facts.clear();
    }

    let written = rig
        .call("Write", json!({"path":"large", "content":"small"}))
        .await;
    assert!(written.success && written.content.contains("1 → 1 lines, 5 bytes"));
    assert_eq!(std::fs::read(rig.file("large")).unwrap(), b"small");
    {
        let facts = rig.ports.facts.lock().unwrap();
        assert_eq!(facts.len(), 1);
        let (kind, fields) = &facts[0];
        assert_eq!(kind, "diff_content");
        assert_eq!(fields["old_text"], old);
        assert_eq!(fields["new_text"], "small");
        assert_eq!(fields["old_start_line"], 1);
        assert_eq!(fields["new_start_line"], 1);
    }
    std::fs::write(rig.file("empty"), b"").unwrap();
    let out = rig
        .call("Write", json!({"path":"empty", "content":"small"}))
        .await;
    assert!(out.success && out.content.contains("0 → 1 lines, 5 bytes"));
    assert_eq!(std::fs::read(rig.file("empty")).unwrap(), b"small");
    let facts = rig.ports.facts.lock().unwrap();
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[1].1["old_text"], "");
    assert_eq!(facts[1].1["new_text"], "small");
}

#[cfg(unix)]
#[tokio::test]
async fn bash_whitelist_flags_and_possessive_repetitions_keep_confirmation() {
    let cases = [
        ("(?x)^printf[^x ]yes", "printf yes > denied"),
        ("^printf.*+yes", "printf yes > denied"),
        ("^printf(?: x)??", "printf yes > denied"),
    ];
    for (pattern, command) in cases {
        let rig = Rig::new(
            json!({"safe_command_patterns":[pattern]}),
            Ports {
                replies: Mutex::new(VecDeque::from([Reply::Value("Dangerous command: n")])),
                ..Ports::default()
            },
        );
        let request = rig.request("Bash", json!({"command":command}), false);
        let output = rig
            .tools
            .execute(request, CancellationToken::new())
            .await
            .unwrap();
        assert!(!output.success && !rig.file("denied").exists());
        assert_eq!(rig.ports.asks.lock().unwrap().len(), 1);
    }
    let rig = Rig::new(
        json!({"safe_command_patterns":[r"^printf\s+(?:yes|no){1,2}"]}),
        Ports::default(),
    );
    let request = rig.request("Bash", json!({"command":"printf yes > allowed"}), false);
    assert!(
        rig.tools
            .execute(request, CancellationToken::new())
            .await
            .unwrap()
            .success
    );
    assert!(rig.file("allowed").exists());
}

#[cfg(unix)]
#[derive(Default)]
struct TestYolo {
    sessions: Mutex<std::collections::HashSet<String>>,
    fail: bool,
}

#[cfg(unix)]
#[async_trait]
impl SessionYolo for TestYolo {
    async fn enable(&self, context: &RequestContext, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        if self.fail {
            return Err(failure(ErrorKind::Conflict, "session owner changed"));
        }
        self.sessions
            .lock()
            .unwrap()
            .insert(context.session_id.clone());
        Ok(())
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_yolo_approval_is_confirmed_by_the_session_owner_and_isolated() {
    let rig = Rig::new(
        json!({}),
        Ports {
            replies: Mutex::new(VecDeque::from([
                Reply::Value("Dangerous command: yolo"),
                Reply::Value("Dangerous command: n"),
                Reply::Value("Dangerous command: yolo"),
            ])),
            ..Ports::default()
        },
    );
    let permissions = Arc::new(TestYolo::default());
    for (name, id) in [
        ("first", "s6-isolated"),
        ("second", "s6-isolated"),
        ("other", "new-session"),
    ] {
        let enabled = permissions.sessions.lock().unwrap().contains(id);
        let mut request = rig.request(
            "Bash",
            json!({"command":format!("printf marker > {name}")}),
            enabled,
        );
        request.context.session_id = id.into();
        let result = rig
            .tools
            .execute_with_session_yolo(request, CancellationToken::new(), permissions.clone())
            .await
            .unwrap();
        assert_eq!(result.success, name != "other");
        assert_eq!(rig.file(name).is_file(), name != "other");
    }
    let request = rig.request(
        "Bash",
        json!({"command":"printf should-not-run > failed"}),
        false,
    );
    let permissions = Arc::new(TestYolo {
        fail: true,
        ..TestYolo::default()
    });
    expect_error(
        rig.tools
            .execute_with_session_yolo(request, CancellationToken::new(), permissions)
            .await,
        ErrorKind::Conflict,
    );
    assert!(!rig.file("failed").exists());
    assert_eq!(rig.ports.asks.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn read_image_no_vision_reports_sibling_and_ambiguous_providers() {
    let qualified = json!({"name":"probe","models":["model-test",{"name":"sibling","capabilities":{"vision":true}}]});
    let rig = Rig::new(json!({"providers":[qualified.clone()]}), Ports::default());
    let result = rig.call("ReadImage", json!({"path":"missing"})).await;
    assert!(
        !result.success
            && result.content.contains("'sibling' in provider 'probe'")
            && result.content.contains("No file was read.")
    );
    let rig = Rig::new(
        json!({"providers":[qualified, {"name":"probe2","models":[{"name":"model-test"}]}]}),
        Ports::default(),
    );
    let result = rig.call("ReadImage", json!({"path":"missing"})).await;
    assert!(
        !result.success
            && result.content.contains("<your-provider>")
            && result.content.contains("declared by several providers")
    );
}

#[tokio::test]
async fn ask_and_todo_preserve_python_text_for_rejected_items_and_warnings() {
    let rig = Rig::new(json!({}), Ports::default());
    let out = rig
        .call("AskUserQuestion", json!({"questions":["not-an-object"]}))
        .await;
    assert_eq!(out.content, "Question #1 is malformed: 'not-an-object'");
    assert!(!out.success && rig.ports.asks.lock().unwrap().is_empty());
    let out = rig
        .call(
            "AskUserQuestion",
            json!({"questions":[{"id":"bad","question":"q", "options":[[false, null]]}]}),
        )
        .await;
    assert_eq!(
        out.content,
        "Question 'bad' has a malformed option: [False, None]"
    );
    let out = rig
        .call(
            "TodoWrite",
            json!({"todos":[
                {"content":"first task","status":"in_progress"},
                {"content":"a's task\ncontinued","status":"in_progress"},
                {"content":"last task","status":"in_progress"}
            ]}),
        )
        .await;
    assert!(
        out.success
            && out
                .content
                .contains("Downgraded to pending: ['first task', \"a's task\\ncontinued\"].")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn glob_newest_file_beyond_original_scan_limit_is_returned_first() {
    let rig = Rig::new(json!({}), Ports::default());
    for index in 0..50_010 {
        std::fs::File::create(rig.file(&format!("entry-{index}.data"))).unwrap();
    }
    let enumeration = std::process::Command::new("rg")
        .current_dir(rig.root.path())
        .args(["--hidden", "--files", "--glob", "*.data"])
        .output()
        .unwrap();
    assert!(enumeration.status.success());
    let paths = String::from_utf8(enumeration.stdout).unwrap();
    let newest = paths.lines().nth(50_004).unwrap();
    std::fs::File::open(rig.file(newest))
        .unwrap()
        .set_modified(std::time::SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    let out = rig.call("Glob", json!({"pattern":"*.data"})).await;
    assert!(
        out.success
            && out.content.lines().next() == Some(newest)
            && out.content.ends_with("[... 49910 more files]")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn spill_committing_at_cancellation_or_drop_is_reclaimed_before_shutdown() {
    for mode in ["cancel", "drop", "shutdown"] {
        let rig = Rig::with_spills(
            json!({"tool_result_truncate":{"max_length":5,"keep_chars":3}}),
            Ports::default(),
            SpillFault::SlowFinish,
            1 << 20,
        );
        let active = CancellationToken::new();
        let task = rig
            .launch(
                rig.request("Bash", json!({"command":"printf '0123456789'"}), true),
                active.clone(),
            )
            .await;
        time::timeout(Duration::from_secs(2), rig.spills.stall.entered.notified())
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(&rig.spills.path).unwrap().count(), 1);
        match mode {
            "cancel" => active.cancel(),
            "drop" => {
                task.abort();
                assert!(task.await.err().unwrap().is_cancelled());
                rig.spills.stall.release.add_permits(1);
                time::timeout(Duration::from_secs(2), rig.tools.shutdown())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(std::fs::read_dir(&rig.spills.path).unwrap().count(), 0);
                continue;
            }
            _ => rig.tools.stop(),
        }
        rig.spills.stall.release.add_permits(1);
        expect_error(task.await.unwrap(), ErrorKind::Cancelled);
        time::timeout(Duration::from_secs(2), rig.tools.shutdown())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(std::fs::read_dir(&rig.spills.path).unwrap().count(), 0);
        assert!(rig.tools.state.tasks.is_empty());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_waits_for_spill_completion_and_reports_real_failures() {
    for fault in [
        SpillFault::SlowOpen,
        SpillFault::SlowWrite,
        SpillFault::SlowFinish,
        SpillFault::SlowDiscard,
    ] {
        let rig = Rig::with_spills(
            json!({"tool_result_truncate":{"max_length":8,"keep_chars":4}}),
            Ports::default(),
            fault,
            1 << 20,
        );
        let cancel = CancellationToken::new();
        let _stop_on_drop = cancel.clone().drop_guard();
        let command = "printf 0123456789tail";
        let mut task = rig
            .launch(
                rig.request("Bash", json!({"command":command}), true),
                cancel,
            )
            .await;
        time::timeout(Duration::from_secs(2), rig.spills.stall.entered.notified())
            .await
            .unwrap();
        time::timeout(Duration::from_secs(2), rig.ports.process_settled.notified())
            .await
            .unwrap();
        assert!(
            time::timeout(Duration::from_millis(1250), &mut task)
                .await
                .is_err()
        );
        rig.spills.stall.release.add_permits(1);
        let out = time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            out.success && out.content.ends_with("tail") && !out.content.contains("stream cut off"),
            "{}",
            out.content
        );
        let paths = std::fs::read_dir(&rig.spills.path)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        if matches!(fault, SpillFault::SlowDiscard) {
            assert!(out.content.contains("injected spill write failure"));
            assert!(paths.is_empty());
        } else {
            assert!(out.content.contains("full result saved to:"));
            assert_eq!(paths.len(), 1);
            assert_eq!(std::fs::read(paths[0].path()).unwrap(), b"0123456789tail");
        }
        rig.tools.shutdown().await.unwrap();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn bash_stalled_spill_operations_do_not_prevent_process_group_cancellation() {
    for fault in [
        SpillFault::SlowOpen,
        SpillFault::SlowWrite,
        SpillFault::SlowDiscard,
    ] {
        let rig = Rig::with_spills(
            json!({"tool_result_truncate":{"max_length":8,"keep_chars":4}}),
            Ports::default(),
            fault,
            1 << 20,
        );
        let active = CancellationToken::new();
        let command = format!("printf 0123456789; {TREE}");
        let task = rig
            .launch(
                rig.request("Bash", json!({"command":command}), true),
                active.clone(),
            )
            .await;
        let ids = pids(&rig).await;
        time::timeout(Duration::from_secs(2), rig.spills.stall.entered.notified())
            .await
            .unwrap();
        active.cancel();
        let result = time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        expect_error(result, ErrorKind::Cancelled);
        reclaimed(ids, &rig).await;
        assert_eq!(std::fs::read_dir(&rig.spills.path).unwrap().count(), 0);
        rig.tools.shutdown().await.unwrap();
    }
}

#[test]
fn workspace_default_uses_base_abspath_shape() {
    let cwd = std::env::current_dir().unwrap();
    assert_eq!(
        path_for(None, "missing/.././file").ok().unwrap(),
        cwd.join("file")
    );
    assert_eq!(
        path_for(Some(&cwd), "./file").ok().unwrap(),
        cwd.join("file")
    );
}

async fn memory_storage(root: &Path) -> crate::storage::Storage {
    crate::storage::open(
        crate::boundary::config::Paths {
            core: root.join("core"),
            sessions: root.join("sessions"),
        },
        CancellationToken::new(),
    )
    .await
    .unwrap()
}

type MemoryHandle = crate::boundary::Managed<dyn crate::boundary::services::MemoryAccess>;

async fn memory_handle(
    db: Arc<dyn crate::boundary::storage::Database>,
    reads: Arc<dyn crate::boundary::storage::Database>,
    history: bool,
) -> MemoryHandle {
    crate::services::open_memory(
        Arc::new(Settings(doc(json!({"memory":{"index_history": history}})))),
        db,
        reads,
    )
    .await
    .unwrap()
}

fn with_memory(rig: &Rig, handle: &MemoryHandle, name: &str, args: Value) -> ToolRequest {
    let mut request = rig.request(name, args, false);
    request.memory = Some(handle.port.clone());
    request.workspace = Some(PathBuf::from("/fixture/attributed workspace"));
    request
}

async fn use_memory(rig: &Rig, handle: &MemoryHandle, name: &str, args: Value) -> ToolOutput {
    rig.tools
        .execute(
            with_memory(rig, handle, name, args),
            CancellationToken::new(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn memory_tools_use_real_s2_and_s8_and_reopen_with_origin() {
    let rig = Rig::new(json!({}), Ports::default());
    let root = rig.file("storage");
    let storage = memory_storage(&root).await;
    let memory = memory_handle(
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
        true,
    )
    .await;
    let first = use_memory(&rig, &memory, "MemoryWrite", json!({"action":"create", "summary":"Street   Quartz 北京", "content":"Keep this line.\n  Keep formatting."})).await;
    assert!(
        first.success && first.content == "Created 1",
        "{}",
        first.content
    );
    assert_eq!(
        use_memory(
            &rig,
            &memory,
            "MemoryWrite",
            json!({"action":"create", "summary":"Temporary record", "content":"Delete me."})
        )
        .await
        .content,
        "Created 2"
    );
    let page = use_memory(
        &rig,
        &memory,
        "MemoryQuery",
        json!({"limit":1,"session_id":"s6-isolated"}),
    )
    .await;
    assert!(
        page.success
            && page.content.starts_with("Warning · ")
            && page.content.contains("1 条 · next_offset=1"),
        "{}",
        page.content
    );
    assert!(page.content.contains("[2] explicit") && page.content.contains("Temporary record"));
    let page = use_memory(&rig, &memory, "MemoryQuery", json!({"text":"Quartz", "sources":["explicit"],"workspace":"/fixture/attributed workspace"})).await;
    assert!(
        page.success
            && page.content.contains("Street Quartz 北京")
            && !page.content.contains("Temporary record")
    );
    let detail = use_memory(&rig, &memory, "MemoryQuery", json!({"id":1})).await;
    for expected in [
        "[1] explicit",
        "session_id=s6-isolated",
        "workspace=/fixture/attributed workspace",
        "model_name=model-test",
        "Street   Quartz 北京",
        "Keep this line.\n  Keep formatting.",
    ] {
        assert!(detail.content.contains(expected), "{}", detail.content);
    }
    for args in [
        json!({"id":1,"offset":0}),
        json!({"id":null,"text":"Quartz"}),
        json!({"limit":null}),
        json!({"text":false}),
    ] {
        let result = use_memory(&rig, &memory, "MemoryQuery", args).await;
        assert!(!result.success, "{}", result.content);
    }
    let unknown = use_memory(&rig, &memory, "MemoryWrite", json!({"action":"create", "summary":"bad", "content":"bad", "origin":{"session_id":"spoof"}})).await;
    assert_eq!(
        unknown.content,
        "Unknown argument 'origin' for MemoryWrite. Use only action, id, summary, content."
    );
    assert!(
        !use_memory(
            &rig,
            &memory,
            "MemoryWrite",
            json!({"action":"delete", "id":1, "content":null})
        )
        .await
        .success
    );
    assert!(
        !use_memory(
            &rig,
            &memory,
            "MemoryWrite",
            json!({"summary":"missing action"})
        )
        .await
        .success
    );
    assert_eq!(
        use_memory(
            &rig,
            &memory,
            "MemoryWrite",
            json!({"action":"update","id":1,"content":"Changed body."})
        )
        .await
        .content,
        "Updated 1"
    );
    assert_eq!(
        use_memory(
            &rig,
            &memory,
            "MemoryWrite",
            json!({"action":"delete","id":2})
        )
        .await
        .content,
        "Deleted 2"
    );
    assert_eq!(
        use_memory(&rig, &memory, "MemoryQuery", json!({"id":2}))
            .await
            .content,
        "Memory not found."
    );
    assert!(
        rig.ports
            .notices
            .lock()
            .unwrap()
            .iter()
            .any(|(event, fields)| event == "notice" && fields["level"] == "warning")
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    drop((memory, storage));

    let storage = memory_storage(&root).await;
    let memory = memory_handle(
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
        false,
    )
    .await;
    let detail = use_memory(&rig, &memory, "MemoryQuery", json!({"id":1})).await;
    assert!(
        detail.success
            && detail.content.contains("updated_at=")
            && detail.content.ends_with("Changed body.")
    );
    let page = use_memory(&rig, &memory, "MemoryQuery", json!({})).await;
    assert!(
        page.success
            && page.content.starts_with("1 条\n[1] explicit ")
            && page.content.ends_with("Street Quartz 北京 · 已编辑")
    );
    println!(
        "S6_MEMORY_TRACE {}",
        json!({"detail":detail.content, "page":page.content})
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    if let Some(path) = std::env::var_os("S6_MEMORY_DB_CAPTURE") {
        tokio::fs::copy(root.join("core/memory/memory.db"), path)
            .await
            .unwrap();
    }
}

struct CommitGate {
    actual: Arc<dyn crate::boundary::storage::Database>,
    fault: AtomicUsize,
    stall: Stall,
}

#[async_trait]
impl crate::boundary::storage::Database for CommitGate {
    async fn execute(
        &self,
        job: crate::boundary::storage::SqliteJob,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.actual.execute(job, cancel).await?;
        match self.fault.swap(0, Ordering::SeqCst) {
            1 => Err(failure(
                ErrorKind::WriteUncertain,
                "injected loss of real commit receipt",
            )),
            2 => {
                self.stall.wait().await;
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[tokio::test]
async fn memory_uncertain_confirmation_and_cancelled_receipt_can_be_read_back() {
    let rig = Rig::new(json!({}), Ports::default());
    let storage = memory_storage(&rig.file("storage")).await;
    let port = Arc::new(CommitGate {
        actual: storage.memory_db.clone(),
        fault: AtomicUsize::new(0),
        stall: Stall::default(),
    });
    let memory = memory_handle(port.clone(), storage.memory_reads.clone(), false).await;
    assert!(
        use_memory(&rig, &memory, "MemoryQuery", json!({}))
            .await
            .success
    );
    port.fault.store(1, Ordering::SeqCst);
    let uncertain = use_memory(
        &rig,
        &memory,
        "MemoryWrite",
        json!({"action":"create", "summary":"Uncertain quartz", "content":"Verify."}),
    )
    .await;
    assert!(
        !uncertain.success
            && uncertain
                .content
                .contains("Check by ID or search before retrying")
    );
    assert_eq!(
        rig.ports.notices.lock().unwrap()[0].1["message"],
        uncertain.content
    );
    assert!(
        use_memory(&rig, &memory, "MemoryQuery", json!({"id":1}))
            .await
            .content
            .contains("Uncertain quartz")
    );

    port.fault.store(2, Ordering::SeqCst);
    let active = CancellationToken::new();
    let task = rig.launch(with_memory(&rig, &memory, "MemoryWrite", json!({"action":"create","summary":"Cancelled receipt quartz","content":"Actual commit."})), active.clone()).await;
    time::timeout(Duration::from_secs(4), port.stall.entered.notified())
        .await
        .unwrap();
    active.cancel();
    let err = expect_error(
        time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap(),
        ErrorKind::Cancelled,
    );
    assert!(err.detail.contains("Check by ID or search before retrying"));
    assert!(
        rig.ports
            .hints
            .lock()
            .unwrap()
            .iter()
            .all(|(_, hint)| hint.contains("may have committed"))
    );
    port.stall.release.add_permits(1);
    assert!(
        use_memory(&rig, &memory, "MemoryQuery", json!({"id":2}))
            .await
            .content
            .contains("Actual commit.")
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn memory_cancel_before_sql_start_does_not_write() {
    use crate::boundary::storage::Database;
    let rig = Rig::new(json!({}), Ports::default());
    let storage = memory_storage(&rig.file("storage")).await;
    let memory = memory_handle(
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
        false,
    )
    .await;
    assert_eq!(
        use_memory(&rig, &memory, "MemoryQuery", json!({}))
            .await
            .content,
        "0 条"
    );
    let (entered, parked) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let database = storage.memory_db.clone();
    let blocked = tokio::spawn(async move {
        Database::execute(
            database.as_ref(),
            Box::new(move |_| {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(())
            }),
            &CancellationToken::new(),
        )
        .await
    });
    parked.await.unwrap();
    let cancel = CancellationToken::new();
    let task = rig.launch(with_memory(&rig, &memory, "MemoryWrite", json!({"action":"create","summary":"never written", "content":"cancel during queue"})), cancel.clone()).await;
    time::timeout(Duration::from_secs(3), async {
        while rig.ports.hints.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    expect_error(task.await.unwrap(), ErrorKind::Cancelled);
    release.send(()).unwrap();
    blocked.await.unwrap().unwrap();
    assert_eq!(
        use_memory(&rig, &memory, "MemoryQuery", json!({}))
            .await
            .content,
        "0 条"
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn bash_runs_with_current_s4_notice_contract_and_real_s2_spill() {
    struct NoTiming;

    #[async_trait]
    impl ToolEvents for NoTiming {
        async fn emit(&self, _: ToolEvent) -> Result<()> {
            Err(failure(
                ErrorKind::InvalidInput,
                "unexpected event on this S4 channel",
            ))
        }
    }

    let rig = Rig::new(json!({}), Ports::default());
    let storage = memory_storage(&rig.file("storage")).await;
    let tools = Builtins::new(
        Arc::new(Settings(doc(
            json!({"tool_result_truncate":{"max_length":1024,"keep_chars":4}}),
        ))),
        storage.spills.clone(),
    );
    let mut request = rig.request(
        "Bash",
        json!({"command":"head -c 524288 /dev/zero | tr '\\000' z"}),
        true,
    );
    request.events = Arc::new(NoTiming);
    let result = time::timeout(
        Duration::from_secs(6),
        tools.execute(request, CancellationToken::new()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        result.success
            && result.content.contains("original length: 524288 chars")
            && result.content.ends_with("zzzz")
    );
    let path = result
        .content
        .split_once("full result saved to: ")
        .unwrap()
        .1
        .split_once(". Use Read tool")
        .unwrap()
        .0;
    assert_eq!(tokio::fs::read(path).await.unwrap(), vec![b'z'; 524288]);
    tools.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn write_preserves_special_inodes_and_reports_actual_partial_fifo_bytes() {
    use nix::{sys::stat::Mode, unistd::mkfifo};
    use std::io::Read;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    let rig = Rig::new(json!({}), Ports::default());
    let sink = rig.file("sink-link");
    std::os::unix::fs::symlink("/dev/null", &sink).unwrap();
    let before = std::fs::metadata(&sink).unwrap();
    let result = rig
        .call("Write", json!({"path":sink,"content":"discarded"}))
        .await;
    assert!(result.success && result.content == "write: ok (overwritten)\n  0 → 1 lines, 9 bytes");
    let after = std::fs::metadata(&sink).unwrap();
    assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
    assert!(sink.is_symlink() && after.file_type().is_char_device());

    let fifo = rig.file("fifo");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let text = "€".repeat(400_000);
    let cancel = CancellationToken::new();
    let mut task = rig
        .launch(
            rig.request("Write", json!({"path":fifo,"content":text}), true),
            cancel.clone(),
        )
        .await;
    let mut accepted = Vec::new();
    time::timeout(Duration::from_secs(2), async {
        let mut byte = [0];
        loop {
            match reader.read(&mut byte) {
                Ok(1) => {
                    accepted.push(byte[0]);
                    break;
                }
                Ok(0) => tokio::task::yield_now().await,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await
                }
                outcome => panic!("unexpected FIFO read: {outcome:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert!(
        time::timeout(Duration::from_millis(1250), &mut task)
            .await
            .is_err()
    );
    cancel.cancel();
    let result = task.await.unwrap().unwrap();
    reader.read_to_end(&mut accepted).unwrap();
    let valid = std::str::from_utf8(&accepted).unwrap_err().valid_up_to();
    assert!(
        !result.success
            && result
                .content
                .contains(&format!("{}/{} bytes", accepted.len(), text.len()))
            && result.content.contains("incomplete UTF-8 character")
    );
    assert!(!accepted.is_empty() && accepted.len() < text.len());
    assert_eq!(accepted.as_slice(), &text.as_bytes()[..accepted.len()]);
    assert!(fifo.metadata().unwrap().file_type().is_fifo());
    {
        let facts = rig.ports.facts.lock().unwrap();
        assert_eq!(facts[0].1["old_text"], "");
        assert_eq!(facts[1].1["new_text"], &text[..valid]);
    }
    drop(reader);
    // A concurrent fork can briefly inherit the first FIFO's reader before exec.
    let unread = rig.file("no-reader");
    mkfifo(&unread, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let cancel = CancellationToken::new();
    let request = rig.request("Write", json!({"path":unread,"content":"no reader"}), true);
    let waiter = rig.launch(request, cancel.clone()).await;
    until_call_admitted(&rig, 1).await;
    cancel.cancel();
    expect_error(waiter.await.unwrap(), ErrorKind::Cancelled);
    assert_eq!(rig.ports.facts.lock().unwrap().len(), 2);
    assert!(unread.metadata().unwrap().file_type().is_fifo());
}

#[cfg(unix)]
#[tokio::test]
async fn bash_uses_verified_python_regex_flags_and_unicode_literals() {
    let cases = [
        ("(?aim)^printf[ ]YES", "printf yes > proof"),
        ("真实内容", "printf 真实内容 > proof"),
        ("(?s)^printf .+$", "printf yes > proof\ntrue"),
        ("(?i:^printf hello$)", "printf HELLO"),
        ("^printf (?ii:hello)$", "printf HELLO"),
        (r"^printf \w+\Z", "printf hello"),
        ("^printf café$", "printf café"),
    ];
    for (pattern, command) in cases {
        let rig = Rig::new(json!({"safe_command_patterns":[pattern]}), Ports::default());
        let request = rig.request("Bash", json!({"command":command}), false);
        let result = rig
            .tools
            .execute(request, CancellationToken::new())
            .await
            .unwrap();
        assert!(result.success, "{}", result.content);
        if command.contains('>') {
            assert!(rig.file("proof").exists());
        }
        assert!(rig.ports.asks.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn base_memory_disk_import_preserves_trusted_source_and_trace_permissions() {
    let snapshot = include_bytes!("../../services/memory/fixtures/base.db");
    let rig = Rig::new(json!({}), Ports::default());
    let root = rig.file("base-import");
    let memory_dir = root.join("core/memory");
    tokio::fs::create_dir_all(&memory_dir).await.unwrap();
    tokio::fs::write(memory_dir.join("memory.db"), snapshot)
        .await
        .unwrap();
    let storage = memory_storage(&root).await;
    let memory = memory_handle(
        storage.memory_db.clone(),
        storage.memory_reads.clone(),
        false,
    )
    .await;
    let trace = use_memory(&rig, &memory, "MemoryQuery", json!({"id":4})).await;
    assert!(
        trace.success && trace.content.contains("[4] trace") && trace.content.contains("segment=1")
    );
    assert!(trace.content.contains("message_uuid=trace-u1"));
    let denied = use_memory(
        &rig,
        &memory,
        "MemoryWrite",
        json!({"action":"delete","id":4}),
    )
    .await;
    assert!(!denied.success && denied.content.contains("read-only"));
    assert_eq!(
        rig.ports.notices.lock().unwrap().last().unwrap().1["message"],
        denied.content
    );
    let query = use_memory(
        &rig,
        &memory,
        "MemoryQuery",
        json!({"text":"STRASSEN", "sources":["explicit"]}),
    )
    .await;
    assert!(query.success && query.content.contains("BASE stored Straßen"));
    println!(
        "S6_MEMORY_BASE_IMPORT real Python bytes, FTS source, trace detail and read-only notice verified"
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn read_image_uses_generation_bound_s2_file_store() {
    let rig = Rig::new(json!({}), Ports::default());
    let storage = memory_storage(&rig.file("media-store")).await;
    let cancel = CancellationToken::new();
    let stored = storage.file.claim("media-tools", &cancel).await.unwrap();
    storage
        .file
        .save_metadata(&stored, doc(json!({})), &cancel)
        .await
        .unwrap();
    let files = storage.file.files(&stored, &cancel).await.unwrap();
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x03";
    tokio::fs::write(rig.file("image.dat"), png).await.unwrap();
    let request = |path: &str| {
        let mut request = rig.request("ReadImage", json!({"path": path}), false);
        request.model.vision = true;
        request.files = Some(files.clone());
        request
    };
    let out = rig
        .tools
        .execute(request("image.dat"), cancel.clone())
        .await
        .unwrap();
    assert!(out.success && out.media.len() == 1);
    let media = &out.media[0];
    assert_eq!(
        (media.mime.as_str(), media.width, media.height),
        ("image/png", 2, 3)
    );
    assert_eq!(
        files.read(&media.id, &cancel).await.unwrap().unwrap(),
        &png[..]
    );
    let media_dir = rig.file("media-store/sessions/media-tools/media");
    let backup = media_dir.with_extension("original");
    tokio::fs::rename(&media_dir, &backup).await.unwrap();
    tokio::fs::write(&media_dir, b"occupied").await.unwrap();
    let failure = rig
        .tools
        .execute(request("image.dat"), cancel.clone())
        .await
        .unwrap();
    assert!(!failure.success && failure.media.is_empty());
    assert!(
        failure
            .content
            .contains("failed to persist image bytes: Not a directory")
    );
    assert_eq!(tokio::fs::read(&media_dir).await.unwrap(), b"occupied");
    tokio::fs::remove_file(&media_dir).await.unwrap();
    tokio::fs::rename(&backup, &media_dir).await.unwrap();

    let mut paths = Vec::new();
    for index in 0..16 {
        let path = format!("parallel-{index}.png");
        let mut data = png.to_vec();
        data.push(index);
        tokio::fs::write(rig.file(&path), data).await.unwrap();
        paths.push(path);
    }
    let results = futures_util::future::join_all(
        paths
            .iter()
            .map(|path| rig.tools.execute(request(path), cancel.clone())),
    )
    .await;
    for (index, result) in results.into_iter().enumerate() {
        let out = result.unwrap();
        assert!(out.success, "{}", out.content);
        let bytes = files
            .read(&out.media[0].id, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes.last().copied(), Some(index as u8));
    }
    storage.shutdown.shutdown().await.unwrap();
}

#[tokio::test]
async fn ask_handles_base_scalar_labels_and_non_ascii_line_delimiters() {
    let rig = Rig::new(
        json!({}),
        Ports {
            replies: Mutex::new(VecDeque::from([Reply::Value("First: 123\u{2028}2: True")])),
            ..Ports::default()
        },
    );
    let result = rig
        .call(
            "AskUserQuestion",
            json!({"questions":[
                {"id":1,"header":"First","question":"Choose","options":[{"label":123}]},
                {"id":2,"question":true,"multiSelect":1,"options":false}
            ]}),
        )
        .await;
    assert!(result.success && result.content == "123\nTrue");
    let asks = rig.ports.asks.lock().unwrap();
    assert_eq!(asks[0].questions[1]["question"], "True");
    assert_eq!(asks[0].questions[1]["options"], json!([]));
    assert_eq!(asks[0].questions[1]["multiSelect"], true);
}

#[tokio::test]
async fn memory_unavailable_and_malformed_replies_are_distinct() {
    use crate::boundary::services::MemoryAccess;

    struct Malformed;
    #[async_trait]
    impl MemoryAccess for Malformed {
        async fn write(&self, _: &str, _: Document, _: &CancellationToken) -> Result<Value> {
            Ok(json!({"id":0}))
        }
        async fn query(&self, _: Document, _: &CancellationToken) -> Result<Document> {
            Ok(doc(json!({"items":[1]})))
        }
    }

    let rig = Rig::new(json!({}), Ports::default());
    let absent = rig.call("MemoryQuery", json!({})).await;
    assert!(!absent.success && absent.content == "Memory storage is unavailable.");
    assert_eq!(
        rig.ports.notices.lock().unwrap()[0].1["message"],
        absent.content
    );
    for (name, args) in [
        ("MemoryQuery", json!({})),
        (
            "MemoryWrite",
            json!({"action":"create", "summary":"one", "content":"note"}),
        ),
        ("MemoryWrite", json!({"action":"delete", "id":1})),
    ] {
        let mut request = rig.request(name, args, false);
        request.memory = Some(Arc::new(Malformed));
        expect_error(
            rig.tools.execute(request, CancellationToken::new()).await,
            ErrorKind::Internal,
        );
    }
    assert_eq!(rig.ports.notices.lock().unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn bash_slow_and_failed_timing_notices_preserve_output_spill_and_side_effect() {
    for (ports, fail) in [
        (
            Ports {
                timing_lag_start: Some(Duration::from_millis(1300)),
                ..Ports::default()
            },
            false,
        ),
        (
            Ports {
                reject_timing_end: true,
                ..Ports::default()
            },
            true,
        ),
    ] {
        let rig = Rig::new(
            json!({"tool_result_truncate":{"max_length":128,"keep_chars":8}}),
            ports,
        );
        let out = rig.call("Bash", json!({"command":"head -c 200000 /dev/zero | tr '\\000' x; printf known-output; printf committed > marker"})).await;
        assert!(
            out.success
                && out.content.starts_with("[exit code: 0 | ")
                && out.content.ends_with("n-output")
        );
        assert_eq!(std::fs::read(rig.file("marker")).unwrap(), b"committed");
        let path = out
            .content
            .split_once("full result saved to: ")
            .unwrap()
            .1
            .split_once(". Use Read tool")
            .unwrap()
            .0;
        assert!(std::fs::read(path).unwrap().ends_with(b"known-output"));
        let notices = rig.ports.notices.lock().unwrap();
        if fail {
            assert!(notices.iter().any(|(kind, fields)| {
                kind == "notice"
                    && fields["message"]
                        .as_str()
                        .unwrap()
                        .contains("Bash timing could not be published")
            }));
        } else {
            assert_eq!(notices.len(), 2);
            assert_eq!(notices[0].1["timing"]["running"], true);
            assert_eq!(notices[1].1["timing"]["running"], false);
        }
    }
}

#[tokio::test]
async fn memory_uncertain_still_returns_recovery_hint_if_notice_is_lost() {
    let rig = Rig::new(
        json!({}),
        Ports {
            reject_notice: true,
            ..Ports::default()
        },
    );
    let storage = memory_storage(&rig.file("storage")).await;
    let port = Arc::new(CommitGate {
        actual: storage.memory_db.clone(),
        fault: AtomicUsize::new(0),
        stall: Stall::default(),
    });
    let memory = memory_handle(port.clone(), storage.memory_reads.clone(), false).await;
    assert!(
        use_memory(&rig, &memory, "MemoryQuery", json!({}))
            .await
            .success
    );
    port.fault.store(1, Ordering::SeqCst);
    let result = use_memory(
        &rig,
        &memory,
        "MemoryWrite",
        json!({"action":"create","summary":"committed reality","content":"actual stored note"}),
    )
    .await;
    assert!(
        !result.success
            && result
                .content
                .contains("Check by ID or search before retrying.")
    );
    assert_eq!(
        rig.ports.notices.lock().unwrap()[0].1["message"],
        result.content
    );
    assert!(
        use_memory(&rig, &memory, "MemoryQuery", json!({"id":1}))
            .await
            .content
            .contains("actual stored note")
    );
    memory.shutdown.shutdown().await.unwrap();
    storage.shutdown.shutdown().await.unwrap();
    let no_port = rig.call("MemoryWrite", json!({"action":null})).await;
    assert!(!no_port.success && no_port.content == "Memory storage is unavailable.");
}

#[cfg(unix)]
#[tokio::test]
async fn grep_and_todo_preserve_narrow_base_value_coercions() {
    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("alpha"), "needle").unwrap();
    std::fs::write(rig.file("beta"), "needle").unwrap();
    let grep = rig
        .call("Grep", json!({"pattern":"needle","head_limit":true}))
        .await;
    assert!(grep.success && grep.content.ends_with("[... truncated at 1 results]"));
    let todo = rig
        .call(
            "TodoWrite",
            json!({"todos":[{"content":"fallback","activeForm":42,"status":"in_progress"}]}),
        )
        .await;
    assert!(todo.success && todo.content.contains("Currently 42"));
}

#[cfg(unix)]
#[tokio::test]
async fn whitelist_avoids_unproven_unicode_character_classes_and_case_folding() {
    for (pattern, command) in [
        (r"^printf \w+\Z", "printf café"),
        ("(?i:^printf Café$)", "printf café"),
        ("^printf café$", "printf cafe"),
    ] {
        let rig = Rig::new(
            json!({"safe_command_patterns":[pattern]}),
            Ports {
                replies: Mutex::new(VecDeque::from([Reply::Value("Dangerous command: n")])),
                ..Ports::default()
            },
        );
        let result = rig
            .tools
            .execute(
                rig.request("Bash", json!({"command": command}), false),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!result.success && rig.ports.asks.lock().unwrap().len() == 1);
    }
}

#[tokio::test]
async fn memory_warning_is_delivered_before_the_model_result() {
    struct Delayed(Stall);
    #[async_trait]
    impl ToolEvents for Delayed {
        async fn emit(&self, _: ToolEvent) -> Result<()> {
            self.0.wait().await;
            Err(failure(ErrorKind::Unavailable, "notice receiver closed"))
        }
    }
    let rig = Rig::new(json!({}), Ports::default());
    let port = Arc::new(Delayed(Stall::default()));
    let mut request = rig.request("MemoryQuery", json!({}), false);
    request.events = port.clone();
    let result = rig.launch(request, CancellationToken::new()).await;
    time::timeout(Duration::from_secs(2), port.0.entered.notified())
        .await
        .unwrap();
    assert!(!result.is_finished());
    port.0.release.add_permits(1);
    let result = time::timeout(Duration::from_secs(2), result)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!result.success && result.content == "Memory storage is unavailable.");
}

#[cfg(unix)]
#[tokio::test]
async fn bash_drain_retains_the_group_across_failed_cleanup() {
    let rig = Rig::new(json!({}), Ports::default());
    let resume = CancellationToken::new();
    let _resume_on_drop = resume.clone().drop_guard();
    let (ready, installed) = oneshot::channel();
    *rig.tools.state.cleanup_gate.lock().unwrap() = Some(super::process::CleanupGate {
        ready,
        release: resume.clone(),
    });
    let cancel = CancellationToken::new();
    let call = rig
        .launch(
            rig.request("Bash", json!({"command": TREE}), true),
            cancel.clone(),
        )
        .await;
    // The shell can write its PIDs before the process owner receives the launch result.
    let (ids, installed) =
        tokio::join!(pids(&rig), time::timeout(Duration::from_secs(2), installed));
    installed.unwrap().unwrap();
    assert!(
        ids.iter()
            .all(|&pid| unsafe { libc::getpgid(pid) } == ids[0])
    );
    cancel.cancel();
    let reported = time::timeout(Duration::from_secs(2), rig.tools.wait_for_pending_cleanup())
        .await
        .unwrap();
    assert_eq!(reported.kind, ErrorKind::Unavailable);
    assert!(
        reported
            .detail
            .contains("subprocess cleanup temporarily blocked"),
        "{reported}"
    );
    assert!(
        !call.is_finished(),
        "invocation released ownership before its process group settled"
    );
    let pending = time::timeout(Duration::from_secs(2), rig.tools.drain())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(pending.kind, ErrorKind::Unavailable);
    assert_eq!(pending.detail, reported.detail);
    assert!(ids.iter().copied().all(running));

    resume.cancel();
    let warning = time::timeout(Duration::from_secs(3), async {
        rig.tools.state.tasks.wait().await;
        rig.tools.drain().await.unwrap().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(warning.kind, ErrorKind::Internal);
    assert!(
        warning
            .detail
            .contains("subprocess cleanup temporarily blocked")
    );
    let error = expect_error(call.await.unwrap(), ErrorKind::Internal);
    assert!(
        error
            .detail
            .contains("subprocess cleanup temporarily blocked")
    );
    reclaimed(ids, &rig).await;
}

#[cfg(unix)]
#[tokio::test]
async fn cancelled_launch_reaps_a_late_child_and_does_not_block_the_worker() {
    let rig = Rig::new(json!({}), Ports::default());
    let (started, launching) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    let (pid, observed) = oneshot::channel();
    *rig.tools.state.spawn_gate.lock().unwrap() = Some(super::process::SpawnGate {
        started,
        release: blocked,
        pid,
    });
    let task = rig
        .launch(
            rig.request("Bash", json!({"command": TREE}), true),
            CancellationToken::new(),
        )
        .await;
    time::timeout(Duration::from_secs(2), launching)
        .await
        .unwrap()
        .unwrap();
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    let error = time::timeout(Duration::from_secs(1), rig.tools.wait_for_pending_cleanup())
        .await
        .unwrap();
    assert!(error.detail.contains("launch still pending"));
    std::fs::write(rig.file("small"), "worker remains responsive").unwrap();
    let read = time::timeout(
        Duration::from_millis(300),
        rig.call("Read", json!({"path":"small"})),
    )
    .await
    .unwrap();
    assert!(read.success && read.content.contains("worker remains responsive"));
    assert_eq!(
        rig.tools.drain().await.unwrap_err().kind,
        ErrorKind::Unavailable
    );
    release.send(()).unwrap();
    let pid = observed.await.unwrap();
    let warning = time::timeout(Duration::from_secs(2), async {
        loop {
            match rig.tools.drain().await {
                Ok(warning) => break warning.unwrap(),
                Err(error) => assert_eq!(error.kind, ErrorKind::Unavailable),
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(warning.detail.contains("launch still pending"));
    assert!(!running(pid));
    assert_eq!(unsafe { libc::getsid(pid) }, -1);
}

#[tokio::test]
async fn slow_glob_consumers_keep_all_paths_without_starving_small_reads() {
    let rig = Rig::new(json!({}), Ports::default());
    let gate = CancellationToken::new();
    let _release_on_drop = gate.clone().drop_guard();
    const COUNT: usize = 9;
    let (ready, mut producers) = tokio::sync::mpsc::channel(COUNT);
    *rig.tools.state.glob_gate.lock().unwrap() = Some((ready, gate.clone()));
    for n in 0..160 {
        std::fs::write(rig.file(&format!("sample-{n:03}.txt")), "data").unwrap();
    }
    let mut jobs = Vec::new();
    for _ in 0..COUNT {
        jobs.push(
            rig.launch(
                rig.request("Glob", json!({"pattern":"sample-*.txt"}), true),
                CancellationToken::new(),
            )
            .await,
        );
    }
    for _ in 0..COUNT {
        time::timeout(Duration::from_secs(2), producers.recv())
            .await
            .unwrap()
            .unwrap();
    }
    let small = time::timeout(
        Duration::from_millis(300),
        rig.call("Read", json!({"path":"sample-159.txt"})),
    )
    .await
    .unwrap();
    assert!(small.success && small.content.contains("data"));
    gate.cancel();
    for job in jobs {
        let result = time::timeout(Duration::from_secs(3), job)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            result.success && result.content.ends_with("[... 60 more files]"),
            "{}",
            result.content
        );
        assert_eq!(result.content.lines().count(), 101);
    }
}

#[test]
fn glob_metadata_failure_uses_original_order_and_exact_total() {
    let inputs = ["older", "vanished", "newer"].map(String::from).to_vec();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("older"), b"old").unwrap();
    let (count, paths) = super::search::glob_results(inputs, &CancellationToken::new(), |name| {
        if name == "vanished" {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        std::fs::metadata(dir.path().join(name))
    })
    .ok()
    .unwrap();
    assert_eq!(count, 3);
    assert_eq!(paths, ["older", "vanished", "newer"]);
}

#[test]
fn literal_lookaround_matches_base_without_permitting_uncertain_rules() {
    use super::bash::allowed;
    let long = "x".repeat(4097);
    let literal = json!([long]);
    assert!(matches!(
        allowed(&format!("printf {long}"), Some(&literal)),
        Ok(true)
    ));
    assert!(matches!(
        allowed(&format!("printf {}y", &long[..4096]), Some(&literal)),
        Ok(false)
    ));
    for (rule, yes, no) in [
        (r"^printf (?=yes$)yes$", "printf yes", "printf yes; :"),
        (r"^printf (?!no$)", "printf yes", "printf no"),
        (r"(?<=printf )yes$", "printf yes", "echo yes"),
        (r"(?<!printf )yes$", "echo yes", "printf yes"),
        (r"(?<=a)aba", "aaba", "aba"),
    ] {
        let rules = json!([rule]);
        assert!(
            matches!(allowed(yes, Some(&rules)), Ok(true)),
            "{rule} / {yes}"
        );
        assert!(
            matches!(allowed(no, Some(&rules)), Ok(false)),
            "{rule} / {no}"
        );
    }
    for rule in [
        "^printf (?=yes.*)",
        "(?i)^printf (?=yes)",
        "(?<=yes|no)ok",
        "(?<=[a-z])ok",
    ] {
        assert!(matches!(
            allowed("printf yesok", Some(&json!([rule]))),
            Ok(false)
        ));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn detached_subprocess_launch_reclaims_the_group() {
    let rig = Rig::new(json!({}), Ports::default());
    let state = &rig.tools.state;
    let (entered, entering) = oneshot::channel();
    let (unblock, blocked) = std::sync::mpsc::channel();
    let (pid, launched) = oneshot::channel();
    *state.spawn_gate.lock().unwrap() = Some(super::process::SpawnGate {
        started: entered,
        release: blocked,
        pid,
    });
    let cancel = CancellationToken::new();
    let stop = CancellationToken::new();
    let mut command = tokio::process::Command::new("/bin/sh");
    command.args(["-c", "exec sleep 30"]);
    let mut request = Box::pin(super::process::start(
        state,
        command,
        time::Instant::now() + Duration::from_secs(5),
        &cancel,
        &stop,
        false,
    ));
    assert!(futures_util::poll!(&mut request).is_pending());
    time::timeout(Duration::from_secs(2), entering)
        .await
        .unwrap()
        .unwrap();
    drop(request);
    stop.cancel();
    let pending = time::timeout(Duration::from_secs(2), rig.tools.wait_for_pending_cleanup())
        .await
        .unwrap();
    assert!(pending.detail.contains("caller disconnected"));
    unblock.send(()).unwrap();
    let pid = time::timeout(Duration::from_secs(2), launched)
        .await
        .unwrap()
        .unwrap();
    rig.tools.stop();
    time::timeout(Duration::from_secs(2), state.tasks.wait())
        .await
        .unwrap();
    reclaimed([pid; 3], &rig).await;
    assert_eq!(unsafe { libc::getsid(pid) }, -1);

    let stopped = CancellationToken::new();
    stopped.cancel();
    let result = super::process::start(
        state,
        tokio::process::Command::new("/bin/sleep"),
        time::Instant::now() + Duration::from_secs(2),
        &stopped,
        &CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        result.err().unwrap().kind(),
        std::io::ErrorKind::Interrupted
    );
}

#[tokio::test]
async fn failed_diff_delivery_keeps_committed_edit_and_reports_later_windows() {
    let rig = Rig::new(
        json!({}),
        Ports {
            reject_fact: 2,
            reject_notice: true,
            ..Ports::default()
        },
    );
    std::fs::write(rig.file("three"), b"old\nold\nold\n").unwrap();
    let request = rig.request(
        "Edit",
        json!({"path":"three","old_string":"old","new_string":"new","replace_all":true}),
        true,
    );
    let result = rig.tools.execute(request, CancellationToken::new()).await;
    let error = result.err().unwrap();
    assert_eq!(error.kind, ErrorKind::WriteUncertain);
    assert!(
        error
            .detail
            .contains("Diff delivery failed for 1 of 3 fact(s)")
    );
    assert!(error.detail.contains("Warning delivery also failed"));
    assert_eq!(
        std::fs::read(rig.file("three")).unwrap(),
        b"new\nnew\nnew\n"
    );
    assert_eq!(rig.ports.facts.lock().unwrap().len(), 3);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelled_fifo_write_only_reports_the_bytes_already_accepted() {
    use nix::{sys::stat::Mode, unistd::mkfifo};
    use std::{io::Read, os::unix::fs::OpenOptionsExt};

    let rig = Rig::new(json!({}), Ports::default());
    let fifo = rig.file("cancelled-fifo");
    mkfifo(&fifo, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
    let mut reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)
        .unwrap();
    let text = "z".repeat(2 << 20);
    let cancel = CancellationToken::new();
    let call = rig
        .launch(
            rig.request("Write", json!({"path":fifo,"content":text}), true),
            cancel.clone(),
        )
        .await;
    let mut observed = [0u8];
    time::timeout(Duration::from_millis(900), async {
        loop {
            match reader.read(&mut observed) {
                Ok(1) => break,
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                other => panic!("unexpected FIFO read {other:?}"),
            }
            time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    let result = call.await.unwrap().unwrap();
    let mut accepted = observed.to_vec();
    reader.read_to_end(&mut accepted).unwrap();
    assert!(!result.success && result.content.contains("cancelled"));
    assert!(
        result
            .content
            .contains(&format!("{}/{} bytes", accepted.len(), text.len()))
    );
    assert_eq!(accepted, text.as_bytes()[..accepted.len()]);
    let facts = rig.ports.facts.lock().unwrap();
    assert_eq!(facts.len(), 1);
    assert_eq!(facts[0].1["new_text"], &text[..accepted.len()]);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn rejected_special_file_writes_emit_no_facts_and_keep_the_device() {
    use std::os::unix::fs::MetadataExt;

    let rig = Rig::new(json!({}), Ports::default());
    let full = rig.file("full-device");
    std::os::unix::fs::symlink("/dev/full", &full).unwrap();
    let identity = std::fs::metadata(&full).unwrap().rdev();
    let result = rig
        .call("Write", json!({"path":full,"content":"nothing accepted"}))
        .await;
    assert!(!result.success && rig.ports.facts.lock().unwrap().is_empty());
    assert!(full.is_symlink());
    assert_eq!(std::fs::metadata(&full).unwrap().rdev(), identity);
}

#[cfg(unix)]
#[tokio::test]
async fn bash_reports_lossy_output_and_rejects_an_unrepresentable_deadline() {
    let rig = Rig::new(json!({}), Ports::default());
    let result = rig
        .call("Bash", json!({"command":r"printf 'a\377b\342\202'"}))
        .await;
    assert!(result.success && result.content.contains("a�b�"));
    let result = rig
        .call(
            "Bash",
            json!({"command":"printf unexpected > output", "timeout":i64::MAX}),
        )
        .await;
    assert!(
        !result.success && result.content.contains("timeout is out of range"),
        "{}",
        result.content
    );
    assert!(!rig.file("output").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn public_write_rechecks_a_symlink_after_awaiting_the_resolved_path_lock() {
    let rig = Rig::new(json!({}), Ports::default());
    let first = rig.file("first");
    let second = rig.file("second");
    let link = rig.file("link");
    std::fs::write(&first, b"first revision").unwrap();
    std::fs::write(&second, b"external retarget").unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let lock = Arc::new(tokio::sync::Mutex::new(()));
    let held = lock.clone().lock_owned().await;
    rig.tools
        .state
        .files
        .lock()
        .unwrap()
        .insert(first.canonicalize().unwrap(), Arc::downgrade(&lock));
    let request = rig.request("Write", json!({"path":link,"content":"stale write"}), true);
    let call = rig.launch(request, CancellationToken::new()).await;
    time::timeout(Duration::from_secs(2), async {
        while Arc::strong_count(&lock) < 3 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&second, &link).unwrap();
    drop(held);
    let error = call.await.unwrap().err().unwrap();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert_eq!(std::fs::read(first).unwrap(), b"first revision");
    assert_eq!(std::fs::read(link).unwrap(), b"external retarget");
    assert!(rig.ports.facts.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn failed_bash_spill_preserves_the_public_truncation_marker_and_kept_output() {
    let rig = Rig::new(
        json!({"tool_result_truncate":{"max_length":8,"keep_chars":4}}),
        Ports::default(),
    );
    std::fs::remove_dir(&rig.spills.path).unwrap();
    std::fs::write(&rig.spills.path, b"blocks spill creation").unwrap();
    let result = rig
        .call("Bash", json!({"command":"printf '0123456789abcdef'"}))
        .await;
    let (_, body) = result.content.split_once('\n').unwrap();
    assert!(result.success);
    assert_eq!(
        body,
        "0123\n... [truncated, original length: 16 chars, full result could not be saved to disk.]\ncdef"
    );
    assert_eq!(
        std::fs::read(&rig.spills.path).unwrap(),
        b"blocks spill creation"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn bash_large_explicit_threshold_and_disabled_default_use_python_character_limits() {
    const EIGHT_MIB: usize = 8 * 1024 * 1024;
    let count = EIGHT_MIB + 1;
    let command = format!("head -c {count} /dev/zero | tr '\\000' x");
    let explicit = Rig::new(
        json!({"tool_result_truncate":{"max_length":count,"keep_chars":7}}),
        Ports::default(),
    );
    let out = explicit.call("Bash", json!({"command":command})).await;
    assert!(out.success);
    assert_eq!(out.content.split_once('\n').unwrap().1, "x".repeat(count));
    assert_eq!(explicit.spills.opens.load(Ordering::SeqCst), 0);
    let disabled = Rig::with_spills(
        json!({"tool_result_truncate":{"max_length":null,"keep_chars":7}}),
        Ports::default(),
        SpillFault::None,
        count + 1,
    );
    let out = disabled.call("Bash", json!({"command":command})).await;
    assert!(
        out.success
            && out
                .content
                .contains(&format!("original length: {count} chars"))
    );
    assert!(out.content.ends_with("xxxxxxx"));
    let spill = std::fs::read_dir(&disabled.spills.path)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(spill.metadata().unwrap().len(), count as u64);
}

#[cfg(unix)]
#[tokio::test]
async fn mutation_admission_orders_aliases_without_holding_independent_targets_until_commit() {
    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("target"), b"original").unwrap();
    std::os::unix::fs::symlink("target", rig.file("alias")).unwrap();
    let (old_ready, old_reached) = oneshot::channel();
    let (release_old, wait_old) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("target"),
        reached: old_ready,
        release: wait_old,
    });
    let facts = Arc::new(Ports {
        gate: Some(Semaphore::new(0)),
        ..Ports::default()
    });
    let mut write = rig.request("Write", json!({"path":"target","content":"first"}), true);
    write.events = facts.clone();
    let older = rig.launch(write, CancellationToken::new()).await;
    time::timeout(Duration::from_secs(2), old_reached)
        .await
        .unwrap()
        .unwrap();

    let (new_ready, new_reached) = oneshot::channel();
    let (release_new, wait_new) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("alias"),
        reached: new_ready,
        release: wait_new,
    });
    let later = rig
        .launch(
            rig.request(
                "Edit",
                json!({"path":"alias","old_string":"first","new_string":"second"}),
                true,
            ),
            CancellationToken::new(),
        )
        .await;
    time::timeout(Duration::from_secs(2), new_reached)
        .await
        .unwrap()
        .unwrap();
    release_new.send(()).unwrap();
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"original");
    release_old.send(()).unwrap();
    time::timeout(Duration::from_secs(2), facts.entered.notified())
        .await
        .unwrap();
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"first");

    let independent = time::timeout(
        Duration::from_secs(2),
        rig.call("Write", json!({"path":"unrelated","content":"independent"})),
    )
    .await
    .unwrap();
    assert!(independent.success);
    assert_eq!(
        std::fs::read(rig.file("unrelated")).unwrap(),
        b"independent"
    );
    assert!(!older.is_finished() && !later.is_finished());
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"first");
    facts.gate.as_ref().unwrap().add_permits(1);
    assert!(older.await.unwrap().unwrap().success);
    assert!(later.await.unwrap().unwrap().success);
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"second");
    let emitted = rig.ports.facts.lock().unwrap();
    let edit = emitted
        .iter()
        .find(|(_, fields)| fields["new_text"] == "second")
        .unwrap();
    assert_eq!(edit.1["old_text"], "first");
}

#[tokio::test]
async fn cancelling_a_mutation_releases_order_while_its_read_only_resolution_is_tracked() {
    let rig = Rig::new(json!({}), Ports::default());
    let (ready, reached) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("cancelled"),
        reached: ready,
        release: blocked,
    });
    let cancel = CancellationToken::new();
    let earlier = rig
        .launch(
            rig.request(
                "Write",
                json!({"path":"cancelled","content":"must not commit"}),
                true,
            ),
            cancel.clone(),
        )
        .await;
    time::timeout(Duration::from_secs(2), reached)
        .await
        .unwrap()
        .unwrap();
    cancel.cancel();
    let later = time::timeout(
        Duration::from_secs(2),
        rig.call("Write", json!({"path":"healthy","content":"okay"})),
    )
    .await
    .unwrap();
    assert!(later.success);
    expect_error(earlier.await.unwrap(), ErrorKind::Cancelled);
    assert!(!rig.file("cancelled").exists());
    assert_eq!(std::fs::read(rig.file("healthy")).unwrap(), b"okay");
    let close = rig.tools.shutdown();
    tokio::pin!(close);
    assert!(futures_util::poll!(&mut close).is_pending());
    release.send(()).unwrap();
    time::timeout(Duration::from_secs(2), close)
        .await
        .unwrap()
        .unwrap();
    assert!(!rig.file("cancelled").exists());
    assert_eq!(rig.ports.facts.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_session_todos_apply_in_call_admission_order() {
    let rig = Rig::new(json!({}), Ports::default());
    let update = |status| {
        let todos: Vec<_> = (0..3)
            .map(|n| json!({"content": n.to_string(), "status": status}))
            .collect();
        rig.request("TodoWrite", json!({"todos":todos}), true)
    };
    let cancel = CancellationToken::new();
    let calls = (0..64).map(|index| {
        rig.tools.execute(
            update(if index % 2 == 0 {
                "pending"
            } else {
                "completed"
            }),
            cancel.clone(),
        )
    });
    let results = time::timeout(
        Duration::from_secs(3),
        futures_util::future::join_all(calls),
    )
    .await
    .unwrap();
    for (index, result) in results.into_iter().enumerate() {
        let result = result.unwrap();
        assert!(result.success);
        assert_eq!(
            result.content.contains("marked 3 tasks"),
            index % 2 == 1,
            "result {index}: {}",
            result.content
        );
    }
}

#[test]
fn verified_bash_regex_branches_accept_long_patterns_and_inputs() {
    use super::bash::allowed;

    let repeated = "x".repeat(4097);
    let command = format!("printf {repeated}");
    let regex = json!([format!("^printf {repeated}$")]);
    assert!(matches!(allowed(&command, Some(&regex)), Ok(true)));
    assert!(matches!(
        allowed(&format!("{command}y"), Some(&regex)),
        Ok(false)
    ));
    let lookaround = json!([r"^printf (?=yes)yes"]);
    let suffix = "x".repeat(64 * 1024);
    assert!(matches!(
        allowed(&format!("printf yes{suffix}"), Some(&lookaround)),
        Ok(true)
    ));
    assert!(matches!(
        allowed(&format!("printf no{suffix}"), Some(&lookaround)),
        Ok(false)
    ));
}

#[test]
fn bash_whitelist_accepts_large_compiled_and_deep_patterns() {
    use super::bash::allowed;

    let repeated = json!([r"^printf yes(?:[xy]{500000})?$"]);
    assert!(matches!(allowed("printf yes", Some(&repeated)), Ok(true)));
    assert!(matches!(allowed("printf no", Some(&repeated)), Ok(false)));
    assert!(matches!(allowed("printf yesx", Some(&repeated)), Ok(false)));

    for depth in [300, 490] {
        let nested = json!([format!(
            "^printf {}yes{}$",
            "(".repeat(depth),
            ")".repeat(depth)
        )]);
        assert!(matches!(allowed("printf yes", Some(&nested)), Ok(true)));
        assert!(matches!(allowed("printf no", Some(&nested)), Ok(false)));
    }
    let nested = json!([
        format!("^printf {}yes{}$", "(".repeat(491), ")".repeat(491)),
        "printf yes"
    ]);
    assert!(
        matches!(allowed("printf yes", Some(&nested)), Err(Failure::Tool(error)) if error.contains("maximum recursion depth"))
    );
}

#[test]
fn bash_whitelist_large_counted_repetitions_preserve_matches() {
    use super::bash::allowed;

    for (pattern, yes, no) in [
        (
            r"^printf yes(?:[xy]{2147483648})?$",
            "printf yes",
            "printf yesx",
        ),
        (
            r"^printf (?:yes){2,4294967294}$",
            "printf yesyes",
            "printf yes",
        ),
        (r"^printf (?:x?){30}yes$", "printf xxyes", "printf no"),
        (
            r"^printf x(?:\b|x){30}-?yes$",
            "printf x-yes",
            "printf xyes",
        ),
        (r"^printf (?:\B|x){30}yes$", "printf xyes", "printf yes"),
        (
            r"^printf yes(?:$|xxxxxxxxxxxxxxxxxxxx){30}$",
            "printf yes",
            "printf yesx",
        ),
        (r"^printf x{0,2}yes$", "printf xxyes", "printf xxxyes"),
    ] {
        let patterns = json!([pattern]);
        assert!(
            matches!(allowed(yes, Some(&patterns)), Ok(true)),
            "{pattern} / {yes}"
        );
        assert!(
            matches!(allowed(no, Some(&patterns)), Ok(false)),
            "{pattern} / {no}"
        );
    }
}

#[test]
fn malformed_bash_whitelist_rules_report_an_error_in_evaluation_order() {
    use super::bash::allowed;

    let decimal = |digits| format!("^printf yesx{{{}}}$", "0".repeat(digits));
    let patterns = json!([decimal(4300)]);
    assert!(matches!(allowed("printf yes", Some(&patterns)), Ok(true)));
    let oversized_decimal = decimal(4301);
    for (invalid, reason) in [
        (
            oversized_decimal.as_str(),
            "integer string conversion limit",
        ),
        (r"^printf [", "unterminated character set"),
        (r"^printf [z-a]", "range"),
        (r"^printf y{3,2}", "range"),
        (r"^printf y{4294967295}", "MAXREPEAT"),
        (r"^printf yes(?:[xy]{500000})?$*", "nothing to repeat"),
        (r"^printf yes\b{1,2}", "nothing to repeat"),
        (r"\q", "bad escape"),
        (r"[\q]", "bad escape"),
        (r"a**", "multiple repeat"),
        (r"a+?*", "multiple repeat"),
    ] {
        let patterns = json!([invalid, "printf yes"]);
        let Err(Failure::Tool(error)) = allowed("printf yes", Some(&patterns)) else {
            panic!("expected a tool error for {invalid}");
        };
        assert!(error.contains(reason), "{error}");
        let patterns = json!(["printf yes", invalid]);
        assert!(matches!(allowed("printf yes", Some(&patterns)), Ok(true)));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_earlier_write_can_create_the_parent_of_a_later_leaf_alias() {
    let rig = Rig::new(json!({}), Ports::default());
    std::os::unix::fs::symlink("new/target", rig.file("alias")).unwrap();
    let (ready, reached) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("new/target"),
        reached: ready,
        release: blocked,
    });
    let make = rig
        .launch(
            rig.request(
                "Write",
                json!({"path":"new/target","content":"created"}),
                true,
            ),
            CancellationToken::new(),
        )
        .await;
    time::timeout(Duration::from_secs(2), reached)
        .await
        .unwrap()
        .unwrap();
    let (key_found, later_reached) = oneshot::channel();
    let (release_later, later_blocked) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("alias"),
        reached: key_found,
        release: later_blocked,
    });
    let edit = rig
        .launch(
            rig.request(
                "Edit",
                json!({"path":"alias","old_string":"created","new_string":"edited"}),
                true,
            ),
            CancellationToken::new(),
        )
        .await;
    time::timeout(Duration::from_secs(2), later_reached)
        .await
        .unwrap()
        .unwrap();
    release_later.send(()).unwrap();
    assert!(!rig.file("new").exists());
    release.send(()).unwrap();
    assert!(make.await.unwrap().unwrap().success);
    assert!(edit.await.unwrap().unwrap().success);
    assert_eq!(std::fs::read(rig.file("new/target")).unwrap(), b"edited");
    assert!(rig.file("alias").is_symlink());
}

#[cfg(unix)]
#[tokio::test]
async fn model_batch_reservations_order_aliases_prepared_before_the_first_write() {
    use super::mutation_order::{Orders, Turn};

    let rig = Rig::new(json!({}), Ports::default());
    std::fs::write(rig.file("target"), "original").unwrap();
    std::os::unix::fs::symlink("target", rig.file("alias")).unwrap();
    let facts = Arc::new(Ports {
        gate: Some(Semaphore::new(0)),
        ..Ports::default()
    });
    let mut write = rig.request("Write", json!({"path":"target","content":"first"}), true);
    write.events = facts.clone();
    let edit = rig.request(
        "Edit",
        json!({"path":"alias","old_string":"first","new_string":"second"}),
        true,
    );
    let independent = rig.request(
        "Write",
        json!({"path":"other","content":"independent"}),
        true,
    );
    let order = Orders::default();
    let earlier = order.reserve(&write.context, "Write");
    let later = order.reserve(&edit.context, "Edit");
    let other = order.reserve(&independent.context, "Write");
    let cancel = CancellationToken::new();
    let (ready, resolved) = oneshot::channel();
    let (release, hold) = std::sync::mpsc::channel();
    *rig.tools.state.target_gate.lock().unwrap() = Some(files::TargetGate {
        path: rig.file("alias"),
        reached: ready,
        release: hold,
    });
    let later = tokio::spawn({
        let tools = rig.tools.clone();
        let cancel = cancel.clone();
        async move { Turn::scope(later, tools.execute(edit, cancel)).await }
    });
    time::timeout(Duration::from_secs(3), resolved)
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"original");

    let earlier = tokio::spawn({
        let tools = rig.tools.clone();
        let cancel = cancel.clone();
        async move { Turn::scope(earlier, tools.execute(write, cancel)).await }
    });
    time::timeout(Duration::from_secs(3), facts.entered.notified())
        .await
        .unwrap();
    let result = time::timeout(
        Duration::from_secs(3),
        Turn::scope(other, rig.tools.execute(independent, cancel)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(result.success);
    assert_eq!(std::fs::read(rig.file("other")).unwrap(), b"independent");
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"first");
    assert!(!earlier.is_finished() && !later.is_finished());
    facts.gate.as_ref().unwrap().add_permits(1);
    assert!(earlier.await.unwrap().unwrap().success);
    assert!(later.await.unwrap().unwrap().success);
    assert_eq!(std::fs::read(rig.file("target")).unwrap(), b"second");
    let first = &facts.facts.lock().unwrap()[0].1;
    assert_eq!(first["old_text"], "original");
    assert_eq!(first["new_text"], "first");
    let emitted = rig.ports.facts.lock().unwrap();
    let edit = &emitted
        .iter()
        .find(|(_, fields)| fields["new_text"] == "second")
        .unwrap()
        .1;
    assert_eq!(edit["old_text"], "first");
}

#[tokio::test]
async fn model_batch_reservations_release_on_drop_rejection_and_cancellation() {
    use super::mutation_order::{Orders, Turn};

    time::timeout(Duration::from_secs(3), async {
        let rig = Rig::new(json!({}), Ports::default());
        let update = |status| {
            let todos: Vec<_> = (0..3)
                .map(|n| json!({"content":n.to_string(),"status":status}))
                .collect();
            rig.request("TodoWrite", json!({"todos":todos}), true)
        };
        let pending = update("pending");
        let completed = update("completed");
        let mut invalid = update("pending");
        invalid.call.arguments_error = Some("invalid JSON".into());
        let order = Orders::default();
        let reserve = || order.reserve(&pending.context, "TodoWrite");
        let mut abandoned = Box::pin(Turn::scope(reserve(), std::future::pending::<()>()));
        assert!(futures_util::poll!(&mut abandoned).is_pending());
        let invalid_turn = reserve();
        let cancelled_turn = reserve();
        let pending_turn = reserve();
        let completed_turn = reserve();
        let cancelled = CancellationToken::new();
        let mut blocked = Box::pin(Turn::scope(
            cancelled_turn,
            rig.tools.execute(update("completed"), cancelled.clone()),
        ));
        assert!(futures_util::poll!(&mut blocked).is_pending());
        let cancel = CancellationToken::new();
        let mut last = Box::pin(Turn::scope(
            completed_turn,
            rig.tools.execute(completed, cancel.clone()),
        ));
        assert!(futures_util::poll!(&mut last).is_pending());

        let mut peer = update("completed");
        peer.context.session_id = "peer".into();
        let peer_result = Turn::scope(
            order.reserve(&peer.context, "TodoWrite"),
            rig.tools.execute(peer, cancel.clone()),
        )
        .await
        .unwrap();
        assert!(peer_result.success && !peer_result.content.contains("marked"));
        assert!(
            rig.call(
                "Write",
                json!({"path":"while-pending","content":"committed"})
            )
            .await
            .success
        );
        assert_eq!(
            std::fs::read(rig.file("while-pending")).unwrap(),
            b"committed"
        );
        assert!(
            !Turn::scope(invalid_turn, rig.tools.execute(invalid, cancel.clone()))
                .await
                .unwrap()
                .success
        );
        cancelled.cancel();
        expect_error(blocked.await, ErrorKind::Cancelled);
        assert!(futures_util::poll!(&mut last).is_pending());
        drop(abandoned);
        assert!(
            Turn::scope(pending_turn, rig.tools.execute(pending, cancel))
                .await
                .unwrap()
                .success
        );
        assert!(last.await.unwrap().content.contains("marked 3 tasks"));
    })
    .await
    .unwrap();
}
