//! `wing run` — non-blocking task launch.
//!
//! Creates a session, sends the prompt, and returns immediately with
//! the session ID. Unlike `wing -p` (blocking, Claude Code compatible),
//! `wing run` does not wait for the task to complete.
//!
//! # Wake-up notification (default on)
//!
//! The spawned session also registers a wake-up back to MINE when it settles
//! (or asks a question) — inside an agent's shell (`WING_SESSION_ID`) that is
//! the non-blocking replacement for `wing wait`. "Settles" = it will not run
//! again on its own: a completion is held while sessions it spawned are still
//! running, so a middle layer that has only dispatched its subs does not wake
//! you:
//!
//! ```sh
//! SID=$(wing run -p "fix the bug" --json | jq -r .session_id)
//! wing watch "$SID"            # explicit, if you turned the default off
//! # ... do other work; my session is woken when $SID settles ...
//! wing wait "$SID"             # still the "I insist on blocking" option
//! ```
//!
//! `--no-notify` turns it off, `--notify-to <SID>` redirects it, `--notify-on`
//! / `--notify-prompt` shape the payload. With no target (`WING_SESSION_ID`
//! absent and no `--notify-to`) it is silently off — a root shell has nobody to
//! notify.
//!
//! A **self-directed** registration — target is the caller itself, whether
//! resolved from `WING_SESSION_ID` or named via `--notify-to $WING_SESSION_ID`
//! — is cycle-guarded: a child reporting back with `wing run -r <parent> -p
//! "..."` would otherwise subscribe the parent's settle back to itself while
//! the dispatch-time trigger (child settles → wake parent) is still armed —
//! the two would wake each other forever. The gateway rejects such a
//! registration (409 `wake_cycle`); the prompt is still delivered and the
//! receipt says `notify: off (wake cycle: ...)`. The danger lives in the edge,
//! not in how it was named. Explicit intent aimed elsewhere — `--notify-to
//! <other>`, `wing watch`, `wing wake` — is never cycle-checked.
//!
//! # Sender attribution (inside an agent's shell)
//!
//! A `wing run` issued from a session reports the caller as `origin_session_id`
//! — both normal sends and `--tool-call-id` replies, with the caller's exact ID
//! (no trimming). IDs the gateway's single-line origin gate would reject are
//! omitted with a warning so the message still gets delivered. Both routes
//! send the prompt verbatim over HTTP. The receipt reports the declared caller
//! separately from the requested prompt.
//!
//! It is a **hint, not a credential**: any client can declare any well-formed
//! session id, so a receiver should check lineage (`wing ps --parent`,
//! `wing info`) before routing on it — same soft-mechanism posture as
//! `parent_session_id` and the wake-ups.
//!
//! # Example (agent orchestrator pattern)
//!
//! ```sh
//! SID=$(wing run -p "fix the bug" --json | jq -r .session_id)
//! # ... do other work ...
//! wing wait "$SID"
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::process::ExitCode;

use anyhow::Result;
use serde::Serialize;
use wing_api_client::ApiClientError;
use wing_api_client::GatewayClient as GatewayApiClient;
use wing_api_client::models::{AgentOverride, CreateSessionRequest, WakeCreateRequest};

use super::args::RunArgs;
use super::common;
use super::wake;

/// Output of `wing run`.
#[derive(Serialize)]
struct RunOutput {
    session_id: String,
    /// The **recorded** creator of this session (read back; `null` for a root
    /// — a requested parent the gateway dropped is logged, never fatal).
    parent_session_id: Option<String>,
    /// The **recorded** session title (read back: the create response on the
    /// create path, session info on `-r`; `null` = the session has no name yet
    /// — a requested `--title` the gateway dropped is logged, never fatal).
    title: Option<String>,
    template_name: String,
    /// 当前模型的调用名（发给上游的值）。
    model: String,
    /// 当前模型的引用词（∈ 配置声明的 id 空间；不可用时 None）。
    model_id: Option<String>,
    /// 提供该模型的 provider（运行期事实，来自 session info）。
    provider: Option<String>,
    /// 声明的展示名（未声明 / 不可用时 None）。
    model_display_name: Option<String>,
    tools: Vec<String>,
    /// Resulting tags reported by session info (on `-r`: existing + newly
    /// added); falls back to the requested `--tag` list if info is unavailable.
    tags: Vec<String>,
    workspace: Option<String>,
    prompt: String,
    /// 本次声明的发送方会话 id（`origin_session_id`）；没声明时整键缺席。
    ///
    /// `prompt` 恒为**调用者给的原文**——回执说的是「我请求了什么」，声明了谁发的
    /// 由本字段单独表达（正文一个字节都没改）。
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<String>,
    started_at: String,
    /// 唤醒登记（成功时）；`None` = 没登记（见 `notify_off`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    notify: Option<NotifyOutput>,
    /// 没登记的原因（`off (no parent session)` / `off (--no-notify)` /
    /// `off (wake cycle: ...)` / 失败文案）。
    #[serde(skip_serializing_if = "Option::is_none")]
    notify_off: Option<String>,
}

/// 唤醒登记的回执（`wing run` 的 JSON 与文本输出共用）。
#[derive(Serialize, Clone)]
struct NotifyOutput {
    id: i64,
    target_session_id: String,
    on_events: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
}

/// notify 的决策（纯逻辑，单测覆盖）。
#[derive(Debug, PartialEq, Eq)]
enum NotifyPlan {
    /// 要登记，目标会话是它。`self_directed` = 目标就是调用者自己（env 缺省解析，
    /// 或 `--notify-to` 点名自己）——闭环的危险由**边的形状**决定，不由命名方式
    /// 决定，所以这种登记带防环（`cycle_guard`）；指向别的会话是显式意图，不带。
    Register { target: String, self_directed: bool },
    /// 不登记，原因是这一句（单行，进文本输出的 `notify:` 行）。
    Off(String),
}

/// Resolve the wake target. A targeted reply uses the subscription already
/// registered when the task was dispatched.
fn plan_notify(
    no_notify: bool,
    answering: bool,
    notify_to: Option<&str>,
    parent: Option<&str>,
) -> NotifyPlan {
    if no_notify {
        return NotifyPlan::Off("off (--no-notify)".to_string());
    }
    if answering {
        return NotifyPlan::Off(
            "off (answering an ask: the dispatch-time trigger is still armed)".to_string(),
        );
    }
    if let Some(target) = notify_to.map(str::trim).filter(|value| !value.is_empty()) {
        return NotifyPlan::Register {
            // `--notify-to $WING_SESSION_ID` 与缺省写法是同一条边：同样防环，
            // 否则等价形状的显式写法一步绕过防环，把环原样建回来。
            self_directed: parent.is_some_and(|caller| caller == target),
            target: target.to_string(),
        };
    }
    match parent.filter(|value| !value.is_empty()) {
        Some(target) => NotifyPlan::Register {
            target: target.to_string(),
            self_directed: true,
        },
        None => NotifyPlan::Off("off (no parent session)".to_string()),
    }
}

/// 登记失败 → `notify_off` 的一行（纯逻辑，单测覆盖）。
///
/// 防环拒绝（409 `wake_cycle`）是指向自己的登记的**预期结局**，不是事故：单说原因，
/// 不与网络 / 校验失败混进同一句 "registration failed"。
fn notify_failure_reason(error: &anyhow::Error) -> String {
    if let Some(api) = error.downcast_ref::<ApiClientError>()
        && api.is_wake_cycle()
        && let ApiClientError::Api { detail, .. } = api
    {
        return format!("off (wake cycle: {detail})");
    }
    format!("off (registration failed: {error})")
}

/// 创建期旗标在 `-r`（resume）上没有作用面：给了就必须出声。
///
/// 静默忽略是仓库明令禁止的形状——`--agent`（resume 的会话保持自己的 agent）与
/// `--title`（名字是创建时写一次的事实）同属这一类，每条都附带可行动的改写路径。
fn ignored_on_resume_warnings(agent: Option<&str>, title: Option<&str>) -> Vec<&'static str> {
    let mut warnings = Vec::new();
    if agent.is_some() {
        warnings.push(
            "--agent is ignored on resume: the resumed session keeps its agent \
             (switch it with `wing update <sid> --agent <name>`)",
        );
    }
    if title.is_some() {
        warnings.push(
            "--title is ignored on resume: the resumed session keeps its title \
             (rename it with `wing update <sid> --title <title>`)",
        );
    }
    warnings
}

/// Entry point for `wing run`.
pub async fn run(args: RunArgs, json: bool) -> ExitCode {
    match run_inner(args).await {
        Ok(output) => {
            if json {
                common::print_json_compact(&output);
            } else {
                print_text(&output);
            }
            ExitCode::SUCCESS
        }
        Err(e) => common::fail("run", e),
    }
}

async fn run_inner(args: RunArgs) -> Result<RunOutput> {
    // 1. Ensure gateway is running.
    let http = common::connect().await?;

    // 2. Create session (with agent override).
    let workspace = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().to_string());

    let tools = args.tools.as_deref().map(super::args::parse_tool_list);

    let started_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    let (session_id, template_name, resolved_workspace, created_parent, created_title) =
        if let Some(ref resume_id) = args.resume {
            // `--agent` / `--title` 只作用在创建路径：resume 的会话保持自己的
            // agent / 名字。给了没反应必须可诊断（与 stdio 路径的
            // resume-ignored 警告同口径）。
            for warning in ignored_on_resume_warnings(args.agent.as_deref(), args.title.as_deref())
            {
                tracing::warn!("{warning}");
            }
            // 恢复失败（含"已归档"）走统一的会话错误文案：`wing run -r <归档 id>`
            // 拿到的是一句可行动的提示，不是裸的网关 detail。
            let resp = http
                .resume_session(resume_id)
                .await
                .map_err(|e| common::session_error(resume_id, &e))?;
            common::add_resume_tags(&http, &resp.session_id, &args.tag).await?;
            // 恢复不是创建：不读 env（既有会话的 parent 是它出生时的事实）。
            // resume 响应不带标题：这一行的标题下面从 session info 读回。
            (
                resp.session_id,
                resp.template_name.unwrap_or_default(),
                resp.workspace,
                None,
                None,
            )
        } else {
            let override_ = AgentOverride {
                model_id: args.model.clone(),
                system_prompt: args.system_prompt.clone(),
                append_system_prompt: args.append_system_prompt.clone(),
                tools,
                max_turns: args.max_turns,
                effort: args.effort.clone(),
                yolo: Some(true),
            };

            // 血缘采集：Bash 工具给 agent 的 shell 注入了 `WING_SESSION_ID`，
            // 于是"由谁创建"在创建请求里带上（软信号，非法值丢弃 + 留痕）。
            let requested_parent = common::session_id_from_env();
            let create_req = CreateSessionRequest {
                template_name: args.agent.clone(),
                workspace: workspace.clone(),
                agent: Some(override_),
                thinking: None,
                backend: None,
                // Atomic: the session is born tagged (no dispatch-without-tags window).
                tags: (!args.tag.is_empty()).then(|| args.tag.clone()),
                // 出生即带名：与 --tag 同一条"原子"理由（没有"已可见但还没名字"
                // 的窗口，也省掉一次 `wing update --title`）。
                title: args.title.clone(),
                // `wing run` 不暴露 --session-id：id 由后端生成（stdio 前端才有
                // create-or-adopt，见 crates/wing/src/stdio/mod.rs）。
                session_id: None,
                parent_session_id: requested_parent.clone(),
            };

            let resp = http.create_session(&create_req).await?;
            // 创建即带标；读回校验——丢标在这里响亮失败，而不是静默继续把
            // prompt 发出去。
            common::ensure_tags_applied(&http, &resp.session_id, &args.tag).await?;
            // 血缘是软机制：请求了但读回没带只记日志，不吵。
            common::warn_if_parent_dropped(
                requested_parent.as_deref(),
                resp.parent_session_id.as_deref(),
            );
            // 标题同样读回：请求了却没带回来就是"失败可见"的那只眼。
            common::warn_if_title_dropped(args.title.as_deref(), resp.title.as_deref());
            (
                resp.session_id,
                resp.template_name,
                resp.workspace,
                resp.parent_session_id,
                resp.title,
            )
        };

    // 3. Register the wake-up BEFORE sending the prompt: a fast child could otherwise finish between the
    //    send and the registration and we would lose the only notification we care about. Failures are
    //    warnings — notify is a soft mechanism, and an explicit `--notify-to` mistake is reported verbatim.
    let answering = args.tool_call_id.is_some();
    // One read of the caller env feeds both the wake target and attribution.
    let caller = common::session_id_from_env();
    let parent = if answering { None } else { caller.clone() };
    // `created` 决定 send 失败时能不能撤：只有**本次新建**的那一行才是我们的东西。
    let mut created_by_us = false;
    let (notify, notify_off) = match plan_notify(
        args.no_notify,
        answering,
        args.notify_to.as_deref(),
        parent.as_deref(),
    ) {
        NotifyPlan::Off(reason) => (None, Some(reason)),
        NotifyPlan::Register {
            target,
            self_directed,
        } => match register_notify(&http, &args, &session_id, &target, self_directed).await {
            Ok((notify, created)) => {
                created_by_us = created;
                (Some(notify), None)
            }
            Err(e) => (None, Some(notify_failure_reason(&e))),
        },
    };

    // 4. Send prompt (non-blocking — the HTTP call returns immediately, the agent processes asynchronously).
    //    Always sent, including on resume. `--tool-call-id` routes the prompt to a pending Ask's feedback
    //    waiter instead of the session inbox; inside an agent's shell it also reports `origin_session_id`.
    let attribution = common::plan_attribution(caller);
    if let Err(e) = http
        .send_message(
            &session_id,
            &args.prompt,
            args.tool_call_id.clone(),
            attribution.clone(),
        )
        .await
    {
        let rejected = send_was_not_accepted(&e);
        let cause = dispatch_error_reason(e);
        if rejected {
            if let Some(registered) = notify.as_ref().filter(|_| created_by_us)
                && let Err(cancel_error) = http.cancel_wake(registered.id).await
            {
                let reason = dispatch_error_reason(cancel_error);
                let warning = format!("failed to cancel wake #{}: {reason}", registered.id);
                tracing::warn!("{warning}");
                return Err(anyhow::anyhow!("Failed to send prompt: {cause}\n{warning}"));
            }
            return Err(anyhow::anyhow!("Failed to send prompt: {cause}"));
        }

        let mut message = format!(
            "Failed to send prompt: delivery outcome unknown for session {session_id}. {cause}\n\
             Check this session ID with `wing info` or `wing tail` before retrying."
        );
        if let Some(registered) = &notify {
            use std::fmt::Write;
            let _ = write!(
                message,
                " This command did not cancel wake #{}. Check it with `wing watch --list --all --json`.",
                registered.id
            );
        }
        return Err(anyhow::anyhow!(message));
    }

    // 4. Fetch session info for model/tools/tags display (resulting state — on `-r` this includes tags the
    //    session already had). The model identity comes from the session itself (`model_id` + call name +
    //    provider fact + declared label).
    let (model, model_id, provider, model_display_name, tools_list, tags, info_parent, info_title) =
        match http.get_session_info(&session_id).await {
            Ok(info) => (
                info.model,
                info.model_id,
                info.provider_name,
                info.model_display_name,
                info.tools,
                info.tags,
                info.parent_session_id,
                info.session_name,
            ),
            Err(e) => {
                // Non-fatal: the session was created and the prompt was sent; we just couldn't get display metadata.
                // The requested `--model` is the best available identity here (it is what was sent as `model_id`).
                tracing::warn!("Failed to get session info: {e}");
                let requested = args.model.clone();
                (
                    requested.clone().unwrap_or_default(),
                    requested,
                    None,
                    None,
                    vec![],
                    args.tag,
                    None,
                    None,
                )
            }
        };

    // 血缘（读回）：创建路径以 create 响应为准（对账的权威通道，上面已比对）；
    // `-r` 没有 create 响应，取 info 读回的既有事实。
    let parent_session_id = created_parent.or(info_parent);
    // 标题（读回）：创建路径以 create 响应为准，`-r` 取 info 读回的既有事实。
    let title = created_title.or(info_title);

    Ok(RunOutput {
        session_id,
        parent_session_id,
        title,
        template_name,
        model,
        model_id,
        provider,
        model_display_name,
        tools: tools_list,
        tags,
        workspace: resolved_workspace,
        prompt: args.prompt,
        attribution,
        started_at,
        notify,
        notify_off,
    })
}

fn send_was_not_accepted(error: &ApiClientError) -> bool {
    match error {
        ApiClientError::Transport(error) => error.is_builder(),
        // These /api/session/send errors reject the request before delivery.
        ApiClientError::Api {
            status: 400 | 404 | 409 | 422,
            ..
        } => true,
        ApiClientError::Api {
            status,
            body: Some(body),
            ..
        } if matches!(status, 401 | 403) => {
            matches!(
                (*status, body.error.as_str()),
                (401, "unauthorized") | (403, "forbidden")
            )
        }
        _ => error.is_setup_mode(),
    }
}

fn dispatch_error_reason(error: ApiClientError) -> String {
    // A gateway error body or redirect URL can contain the original prompt.
    match error {
        ApiClientError::Api { status, .. } => {
            let reason = match status {
                400 => "bad request",
                401 => "unauthorized",
                403 => "forbidden",
                404 => "not found",
                408 => "request timeout",
                409 => "conflict",
                422 => "validation error",
                500 => "internal server error",
                503 if error.is_setup_mode() => "gateway is in setup mode",
                503 => "service unavailable",
                504 => "gateway timeout",
                _ => return format!("API error ({status})"),
            };
            format!("API error ({status}): {reason}")
        }
        ApiClientError::Transport(error) if error.is_timeout() => "HTTP request timed out".into(),
        ApiClientError::Transport(error) => format!("HTTP request failed: {}", error.without_url()),
        ApiClientError::Deserialize(_) => "failed to deserialize response".into(),
        ApiClientError::Connection(_) => "connection error".into(),
        error => error.to_string(),
    }
}

/// 注册唤醒登记（失败只回错误，由调用方降级为警告）。
/// 注册唤醒；返回值里的 `bool` 是"本次新建"（`CreateWake.created`）。
///
/// `self_directed` = 目标就是调用者自己（env 缺省解析或 `--notify-to` 点名自己）：
/// 只有这种登记带 `cycle_guard`（防环）；指向别的会话是显式意图，不做防环。
async fn register_notify(
    http: &GatewayApiClient,
    args: &RunArgs,
    session_id: &str,
    target: &str,
    self_directed: bool,
) -> Result<(NotifyOutput, bool)> {
    let on_events = match args.notify_on.as_deref() {
        Some(raw) => Some(wake::parse_on_events(raw)?),
        None => None,
    };
    let request = WakeCreateRequest {
        kind: "session".into(),
        target_session_id: target.to_string(),
        source_session_id: Some(session_id.to_string()),
        on_events: on_events.clone(),
        spec: None,
        prompt: args
            .notify_prompt
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
        times: None,
        cycle_guard: self_directed.then_some(true),
    };
    let resp = http.create_wake(&request).await?;
    Ok((
        NotifyOutput {
            id: resp.wake.id,
            target_session_id: resp.wake.target_session_id,
            on_events: resp.wake.on_events,
            prompt: resp.wake.prompt,
        },
        resp.created,
    ))
}

fn print_text(output: &RunOutput) {
    println!("session_id:  {}", output.session_id);
    if let Some(ref parent) = output.parent_session_id {
        println!("parent:      {parent}");
    }
    if let Some(ref title) = output.title {
        println!("title:       {title}");
    }
    println!("model:       {}", output.model);
    if let Some(ref id) = output.model_id {
        println!("model_id:    {id}");
    }
    if let Some(ref label) = output.model_display_name {
        println!("model_label: {label}");
    }
    if let Some(ref p) = output.provider {
        println!("provider:    {p}");
    }
    println!("template:    {}", output.template_name);
    println!("tools:       {}", output.tools.join(", "));
    if !output.tags.is_empty() {
        println!("tags:        {}", output.tags.join(", "));
    }
    if let Some(ref ws) = output.workspace {
        println!("workspace:   {ws}");
    }
    // Truncate prompt for display if too long.
    let prompt_display = common::truncate_chars(&output.prompt, 80);
    // 「到底声明了没有」可被脚本断言：只在真的声明时出现，且贴在 `prompt:` 之上。
    if let Some(ref from) = output.attribution {
        println!("attributed:  from {from}");
    }
    println!("prompt:      {prompt_display}");
    // 每一行都在说"登记了没有、为什么"：`notify` 与 `notify_off` 恒有一侧在场
    // （`plan_notify` 只有这两种结局），所以不需要第三臂。
    if let Some(notify) = &output.notify {
        println!(
            "notify:      #{} → {} (on {})",
            notify.id, notify.target_session_id, notify.on_events
        );
    } else if let Some(reason) = &output.notify_off {
        println!("notify:      {reason}");
    }
    println!("started_at:  {}", output.started_at);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wing_api_client::models::ErrorResponse;

    #[tokio::test]
    async fn send_request_construction_failure_is_definitive() {
        let client = GatewayApiClient::new("not an absolute URL", None).unwrap();
        let error = client
            .send_message("session", "test", None, None)
            .await
            .unwrap_err();
        assert!(matches!(&error, ApiClientError::Transport(error) if error.is_builder()));
        assert!(send_was_not_accepted(&error));
    }

    #[test]
    fn send_rejection_requires_a_defined_status_or_setup_error() {
        for (status, rejected) in [
            (302, false),
            (400, true),
            (401, false),
            (403, false),
            (404, true),
            (408, false),
            (409, true),
            (422, true),
            (429, false),
            (500, false),
            (503, false),
            (504, false),
        ] {
            let error = ApiClientError::Api {
                status,
                detail: String::new(),
                body: None,
            };
            assert_eq!(send_was_not_accepted(&error), rejected, "HTTP {status}");
        }
    }

    /// `-r` + 创建期旗标（`--agent` / `--title`）：给了必须有话说，且每条都指到
    /// 可行动的改写路径（静默忽略是明令禁止的形状）。
    #[test]
    fn create_time_flags_are_announced_on_resume() {
        assert!(ignored_on_resume_warnings(None, None).is_empty());

        let titled = ignored_on_resume_warnings(None, Some("p-46 提案"));
        assert_eq!(titled.len(), 1, "{titled:?}");
        assert!(
            titled[0].contains("--title is ignored on resume"),
            "{titled:?}"
        );
        assert!(
            titled[0].contains("wing update <sid> --title"),
            "{titled:?}"
        );

        let both = ignored_on_resume_warnings(Some("executor"), Some("p-46 提案"));
        assert_eq!(both.len(), 2, "{both:?}");
        assert!(both[0].contains("--agent is ignored on resume"), "{both:?}");
        assert!(both[1].contains("--title is ignored on resume"), "{both:?}");
    }

    #[test]
    fn notify_defaults_to_the_parent_session() {
        // env 缺省解析 = 指向自己（带防环）。
        assert_eq!(
            plan_notify(false, false, None, Some("parent-1")),
            NotifyPlan::Register {
                target: "parent-1".into(),
                self_directed: true
            }
        );
    }

    #[test]
    fn notify_to_wins_over_the_parent() {
        // 点名别的会话 = 显式意图（不带防环）。
        assert_eq!(
            plan_notify(false, false, Some("  other  "), Some("parent-1")),
            NotifyPlan::Register {
                target: "other".into(),
                self_directed: false
            }
        );
    }

    #[test]
    fn notify_to_the_caller_itself_is_still_guarded() {
        // `--notify-to $WING_SESSION_ID` 与缺省写法是同一条边：同样防环，
        // 否则等价形状的显式写法一步绕过防环。
        assert_eq!(
            plan_notify(false, false, Some("parent-1"), Some("parent-1")),
            NotifyPlan::Register {
                target: "parent-1".into(),
                self_directed: true
            }
        );
        // 没有调用者会话时谈不上"指向自己"（root shell 的显式目标照建）。
        assert_eq!(
            plan_notify(false, false, Some("parent-1"), None),
            NotifyPlan::Register {
                target: "parent-1".into(),
                self_directed: false
            }
        );
    }

    #[test]
    fn a_cycle_rejection_reads_as_an_expected_outcome() {
        // 409 + wake_cycle：预期结局，单说原因（prompt 照发，不是事故）。
        let cycle = ApiClientError::Api {
            status: 409,
            detail: "active wakes already lead child back to parent".into(),
            body: Some(ErrorResponse {
                error: "wake_cycle".into(),
                detail: None,
                session_id: None,
                uuid: None,
            }),
        };
        assert_eq!(
            notify_failure_reason(&anyhow::Error::new(cycle)),
            "off (wake cycle: active wakes already lead child back to parent)"
        );
        // 其余失败如实报（含无结构化码的裸 409——不嗅探状态码猜语义）。
        let other = ApiClientError::Api {
            status: 409,
            detail: "conflict".into(),
            body: None,
        };
        assert!(
            notify_failure_reason(&anyhow::Error::new(other))
                .starts_with("off (registration failed:")
        );
    }

    #[test]
    fn no_target_means_silently_off() {
        assert_eq!(
            plan_notify(false, false, None, None),
            NotifyPlan::Off("off (no parent session)".into())
        );
        // 显式 --notify-to 的空白值视作没给；parent 缺席 → off。
        assert_eq!(
            plan_notify(false, false, Some("   "), None),
            NotifyPlan::Off("off (no parent session)".into())
        );
    }

    #[test]
    fn a_whitespace_parent_is_a_legal_wake_target() {
        // 会话 id 合法地可含空格：env 读出的值原样当目标，不 trim。
        assert_eq!(
            plan_notify(false, false, None, Some("  ")),
            NotifyPlan::Register {
                target: "  ".into(),
                self_directed: true
            }
        );
    }

    #[test]
    fn no_notify_wins_over_every_target() {
        assert_eq!(
            plan_notify(true, false, Some("other"), Some("parent-1")),
            NotifyPlan::Off("off (--no-notify)".into())
        );
    }

    #[test]
    fn answering_an_ask_never_registers_another_trigger() {
        // 定向回答（`-r <child> --tool-call-id <id>`）：派发时那条触发器还在武装，
        // 再登记一次会让同一个 ask / 同一个 done 被投递多次。
        let plan = plan_notify(false, true, None, Some("parent-1"));
        assert_eq!(
            plan,
            NotifyPlan::Off(
                "off (answering an ask: the dispatch-time trigger is still armed)".into()
            )
        );
        // 显式 --notify-to 也不改变这一点（输出里会说清为什么没登记）
        assert!(matches!(
            plan_notify(false, true, Some("other"), Some("parent-1")),
            NotifyPlan::Off(_)
        ));
    }

    /// 回执的两个字段各说各的事：`prompt` 是**请求的原文**，声明了谁发的由
    /// `attribution` 单独表达；没声明时整键缺席（`notify_off` 同款）。
    #[test]
    fn the_receipt_reports_the_request_and_the_sender_separately() {
        let declared = serde_json::to_value(receipt("task", Some("sched"))).expect("serialize");
        assert_eq!(declared["prompt"], "task");
        assert_eq!(declared["attribution"], "sched");

        let plain = serde_json::to_value(receipt("task", None)).expect("serialize");
        assert_eq!(plain["prompt"], "task");
        assert!(
            plain.get("attribution").is_none(),
            "没声明就没有这个键：{plain}"
        );
    }

    /// 文本回执把读回的标题打出来（`title:` 那一行只在有名字时出现）。
    #[test]
    fn the_text_receipt_prints_the_read_back_title() {
        let mut output = receipt("task", None);
        print_text(&output);
        output.title = Some("p-46 提案".into());
        print_text(&output);
    }

    /// 一份最小回执（只有 `prompt` / `attribution` 与断言相关）。
    fn receipt(prompt: &str, attribution: Option<&str>) -> RunOutput {
        RunOutput {
            session_id: "sess-1".into(),
            parent_session_id: None,
            title: None,
            template_name: "default".into(),
            model: "call-name".into(),
            model_id: None,
            provider: None,
            model_display_name: None,
            tools: Vec::new(),
            tags: Vec::new(),
            workspace: None,
            prompt: prompt.into(),
            attribution: attribution.map(str::to_string),
            started_at: "2026-01-01 00:00:00".into(),
            notify: None,
            notify_off: None,
        }
    }

    #[test]
    fn resuming_without_answering_still_registers() {
        // `-r <sid> -p "next task"`（不是回答 ask）：网关对同源订阅做刷新，
        // 所以重复登记是幂等的，`run` 照旧登记。
        assert_eq!(
            plan_notify(false, false, None, Some("parent-1")),
            NotifyPlan::Register {
                target: "parent-1".into(),
                self_directed: true
            }
        );
    }
}
