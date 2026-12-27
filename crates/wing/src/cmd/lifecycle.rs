//! `wing new` / `wing resume` — session creation and hydration.
//!
//! `wing new` creates an **empty** session and prints its id — the building
//! block for "make me a session, I will drive it myself" (`wing update` to
//! shape it, `wing run -r` to prompt it). Without `--workspace`, `wing new`
//! uses the current directory. It fails before connecting if the directory
//! cannot be read or represented as UTF-8.
//!
//! The empty session is a **draft**: nothing hits the disk until the first
//! user message, so the id is only
//! valid while the gateway process keeps it in memory — drive it from the
//! same session of work, not after a restart, and not after the idle reaper
//! evicts it.
//!
//! `wing resume` is the explicit hydration entry: it loads an evicted session
//! back into gateway memory and prints the state summary. The 404→resume
//! convention already hydrates on demand for `wing tail` / `info` /
//! `branches` / `fork` / …; `resume` makes the step itself a command, which
//! is what a script wants when it needs the session loaded *before* it does
//! something else.
//!
//! ```sh
//! SID=$(wing new --agent executor --tag nightly --json | jq -r .session_id)
//! wing resume "$SID"          # → status / model / token summary
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use anyhow::Result;
use clap::Args;
use serde::Serialize;
use wing_api_client::models::CreateSessionRequest;

use super::common;

// ============================================================
// wing new
// ============================================================

/// `wing new` arguments.
#[derive(Args, Debug, Clone)]
pub struct NewArgs {
    /// Workspace (working directory) for the session. If omitted, the current directory must be readable and representable as UTF-8.
    #[arg(long)]
    pub workspace: Option<String>,

    /// Agent to use for the session (name from `wing agents`; default: the
    /// gateway's default agent).
    #[arg(long = "agent")]
    pub agent: Option<String>,

    /// Tags attached at creation (repeatable / comma-separated).
    #[arg(long = "tag", value_delimiter = ',')]
    pub tag: Vec<String>,

    /// Name the session at creation (born named: the title lands in the same
    /// request as the session, so `wing ps` shows it immediately). Must be a
    /// single line of at most 100 characters — blank / multi-line / longer /
    /// non-UTF-8 is a 400 and creates nothing.
    #[arg(long = "title")]
    pub title: Option<String>,
}

/// Output of `wing new`.
#[derive(Serialize)]
struct NewOutput {
    session_id: String,
    /// The **recorded** creator of this session (read back; `null` for a root
    /// — a requested parent the gateway dropped is logged, never fatal).
    parent_session_id: Option<String>,
    /// The **recorded** session title (read back; `null` = the session has no
    /// name yet — a requested `--title` the gateway dropped is logged, never
    /// fatal).
    title: Option<String>,
    template_name: String,
    workspace: Option<String>,
    /// Storage backend ("file" = durable, "memory" = ephemeral).
    backend: String,
    /// The session's resulting tags (read back, not echoed).
    tags: Vec<String>,
}

/// Entry point for `wing new`.
pub async fn run_new(args: NewArgs, json: bool) -> ExitCode {
    match new_inner(&args).await {
        Ok(output) => {
            if json {
                common::print_json_compact(&output);
            } else {
                print_new(&output);
            }
            ExitCode::SUCCESS
        }
        Err(e) => common::fail("new", e),
    }
}

async fn new_inner(args: &NewArgs) -> Result<NewOutput> {
    let workspace = match &args.workspace {
        Some(path) => path.clone(),
        None => std::env::current_dir()
            .map_err(|error| {
                anyhow::anyhow!(
                    "cannot read the current directory: {error}. Change to a valid directory or pass --workspace <PATH>"
                )
            })?
            .into_os_string()
            .into_string()
            .map_err(|_| {
                anyhow::anyhow!(
                    "the current directory cannot be represented as UTF-8. Change to a UTF-8 directory or pass --workspace <PATH>"
                )
            })?,
    };
    let http = common::connect().await?;

    // 血缘采集：Bash 工具给 agent 的 shell 注入了 `WING_SESSION_ID`，于是"由谁
    // 创建"随创建请求带上；用户自己的 shell 里没有它 = 根会话（软信号：
    // 非法值丢弃 + 留痕，绝不阻断创建）。
    let requested_parent = common::session_id_from_env();
    let request = CreateSessionRequest {
        template_name: args.agent.clone(),
        workspace: Some(workspace),
        // Atomic: the session is born tagged (no dispatch-without-tags window).
        tags: (!args.tag.is_empty()).then(|| args.tag.clone()),
        // 出生即带名（同一条"原子"理由：没有"已可见但还没名字"的窗口）。
        title: args.title.clone(),
        parent_session_id: requested_parent.clone(),
        ..Default::default()
    };
    let resp = http
        .create_session(&request)
        .await
        .map_err(|e| anyhow::anyhow!("failed to create session: {e}"))?;
    // 创建即带标；读回校验——丢标在这里响亮失败，而不是静默让调用方以为
    // 会话已按标签登记。
    let tags = common::ensure_tags_applied(&http, &resp.session_id, &args.tag).await?;
    // 血缘是软机制：请求了但读回没带只记日志，不吵。
    common::warn_if_parent_dropped(
        requested_parent.as_deref(),
        resp.parent_session_id.as_deref(),
    );
    // 标题同理（老网关对未知请求字段是 extra='ignore'：会被静默吞掉）。
    common::warn_if_title_dropped(args.title.as_deref(), resp.title.as_deref());

    Ok(NewOutput {
        session_id: resp.session_id,
        parent_session_id: resp.parent_session_id,
        title: resp.title,
        template_name: resp.template_name,
        workspace: resp.workspace,
        backend: resp.backend,
        tags,
    })
}

fn print_new(output: &NewOutput) {
    println!("session_id:  {}", output.session_id);
    if let Some(parent) = &output.parent_session_id {
        println!("parent:      {parent}");
    }
    if let Some(title) = &output.title {
        println!("title:       {title}");
    }
    println!("template:    {}", output.template_name);
    println!("backend:     {}", output.backend);
    if !output.tags.is_empty() {
        println!("tags:        {}", output.tags.join(", "));
    }
    if let Some(workspace) = &output.workspace {
        println!("workspace:   {workspace}");
    }
}

// ============================================================
// wing resume
// ============================================================

/// Output of `wing resume`.
#[derive(Serialize)]
struct ResumeOutput {
    session_id: String,
    template_name: Option<String>,
    workspace: Option<String>,
    /// Runtime state after hydration (idle / working / waiting); empty when
    /// the info read failed (the hydrate itself succeeded).
    status: String,
    /// Call name of the bound model.
    model: String,
    /// Reference word of the bound model (null when unresolvable).
    model_id: Option<String>,
    message_count: i64,
    total_tokens: i64,
}

/// Entry point for `wing resume`.
pub async fn run_resume(session_id: &str, json: bool) -> ExitCode {
    match resume_inner(session_id).await {
        Ok(output) => {
            if json {
                common::print_json_compact(&output);
            } else {
                print_resume(&output);
            }
            ExitCode::SUCCESS
        }
        Err(e) => common::fail("resume", e),
    }
}

async fn resume_inner(session_id: &str) -> Result<ResumeOutput> {
    let http = common::connect().await?;
    let resp = http
        .resume_session(session_id)
        .await
        .map_err(|e| common::session_error(session_id, &e))?;

    // 状态摘要是尽力而为的附加值：水合已经成功，info 读失败不该把整条命令
    // 判失败——照常打印可确认的部分。
    let (status, model, model_id, message_count, total_tokens) =
        match http.get_session_info(session_id).await {
            Ok(info) => (
                info.status,
                info.model,
                info.model_id,
                info.context_stats.message_count,
                info.context_stats.total_tokens,
            ),
            Err(e) => {
                tracing::warn!("resume: session info unavailable: {e}");
                (String::new(), String::new(), None, 0, 0)
            }
        };

    Ok(ResumeOutput {
        session_id: resp.session_id,
        template_name: resp.template_name,
        workspace: resp.workspace,
        status,
        model,
        model_id,
        message_count,
        total_tokens,
    })
}

fn print_resume(output: &ResumeOutput) {
    print!("{}", format_resume(output));
}

/// The human summary (pure, so the fallbacks are testable).
fn format_resume(output: &ResumeOutput) -> String {
    let mut text = String::new();
    text.push_str(&format!("session_id:  {}\n", output.session_id));
    if !output.status.is_empty() {
        text.push_str(&format!("status:      {}\n", output.status));
    }
    if output.model.is_empty() {
        text.push_str("model:       -\n");
    } else if let Some(model_id) = &output.model_id {
        text.push_str(&format!("model:       {} ({model_id})\n", output.model));
    } else {
        text.push_str(&format!("model:       {}\n", output.model));
    }
    if let Some(template) = &output.template_name {
        text.push_str(&format!("template:    {template}\n"));
    }
    if let Some(workspace) = &output.workspace {
        text.push_str(&format!("workspace:   {workspace}\n"));
    }
    text.push_str(&format!("messages:    {}\n", output.message_count));
    text.push_str(&format!("tokens:      {}\n", output.total_tokens));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_text_shows_model_identity_and_skips_missing_parts() {
        let output = ResumeOutput {
            session_id: "s1".into(),
            template_name: Some("executor".into()),
            workspace: Some("/tmp/ws".into()),
            status: "idle".into(),
            model: "dfmodel-2026".into(),
            model_id: Some("ds-flash".into()),
            message_count: 12,
            total_tokens: 3456,
        };
        let text = format_resume(&output);
        assert!(text.contains("session_id:  s1"), "{text}");
        assert!(text.contains("status:      idle"), "{text}");
        assert!(
            text.contains("model:       dfmodel-2026 (ds-flash)"),
            "{text}"
        );
        assert!(text.contains("messages:    12"), "{text}");
        assert!(text.contains("tokens:      3456"), "{text}");

        // info 读失败的降级形态：status / model 行不出现，可确认的部分照常。
        let bare = ResumeOutput {
            session_id: "s1".into(),
            template_name: None,
            workspace: None,
            status: String::new(),
            model: String::new(),
            model_id: None,
            message_count: 0,
            total_tokens: 0,
        };
        let text = format_resume(&bare);
        assert!(!text.contains("status:"), "{text}");
        assert!(text.contains("session_id:  s1"), "{text}");
        assert!(text.contains("messages:    0"), "{text}");
    }

    /// `wing new` 的文本回执带读回的标题（`title:` 那一行只在有名字时出现）。
    #[test]
    fn the_new_receipt_prints_the_read_back_title() {
        let base = NewOutput {
            session_id: "s1".into(),
            parent_session_id: None,
            title: None,
            template_name: "default".into(),
            workspace: None,
            backend: "file".into(),
            tags: Vec::new(),
        };
        print_new(&base);
        print_new(&NewOutput {
            title: Some("p-46 提案".into()),
            ..base
        });
    }
}
