//! Maintain and recall cross-session memories through the gateway.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};
use wing_api_client::models::{
    MemoryCreateRequest, MemoryDetail, MemoryListRequest, MemoryOrigin, MemoryPage, MemoryReceipt,
    MemorySearchRequest, MemorySource, MemoryTraceRepairRequest, MemoryUpdateRequest,
    TraceRepairResponse, TraceStatusResponse,
};
use wing_api_client::{ApiClientError, GatewayClient};

use super::{backend_config, common};

// A valid UTF-8 code point occupies at most four bytes.
const MAX_CONTENT_BYTES: usize = 8192 * 4;

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// Create a durable preference, decision, or reusable solution.
    Create {
        /// Standalone summary (1–240 characters).
        #[arg(long)]
        summary: String,
        /// Reusable details (1–8192 characters). Use '-' to read stdin.
        #[arg(long)]
        content: String,
    },
    /// List memory summaries in time order.
    List(MemoryBrowseArgs),
    /// Search memory summaries by keyword.
    Search {
        /// Keywords, a symbol, a path, or an error. Put text starting with '-' after '--'.
        text: String,
        #[command(flatten)]
        browse: MemoryBrowseArgs,
    },
    /// Read a complete memory and its provenance by ID.
    Get {
        #[arg(allow_negative_numbers = true)]
        id: i64,
    },
    /// Replace the summary or content of a note by ID.
    Update {
        #[arg(allow_negative_numbers = true)]
        id: i64,
        /// Replacement summary (1–240 characters).
        #[arg(long)]
        summary: Option<String>,
        /// Replacement content (1–8192 characters). Use '-' to read stdin.
        #[arg(long)]
        content: Option<String>,
    },
    /// Inspect structured trace projection status.
    Doctor {
        /// Memory source. The first phase supports trace.
        #[arg(long, default_value = "trace", value_parser = parse_source)]
        source: MemorySource,
        /// Inspect one history session instead of a page of sources.
        #[arg(long)]
        session_id: Option<String>,
        /// Resume a paginated source listing after this session ID.
        #[arg(long)]
        after: Option<String>,
        /// Maximum number of source statuses to return.
        #[arg(long)]
        limit: Option<i64>,
    },
    /// Preview or confirm a trace projection repair.
    Repair {
        #[command(subcommand)]
        command: MemoryRepairCommand,
    },
    /// Delete one note by ID.
    Delete {
        #[arg(allow_negative_numbers = true)]
        id: i64,
    },
}

#[derive(Debug, Subcommand)]
pub enum MemoryRepairCommand {
    /// Reset and reindex one trace history source.
    Trace {
        /// History session to repair.
        #[arg(long)]
        session_id: String,
        /// Exact configured history root. Omit to use the gateway's current root.
        #[arg(long)]
        history_root: Option<String>,
        /// Execute the reset. Without this flag the command only prints a plan.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Debug, Args)]
pub struct MemoryBrowseArgs {
    /// Source to include (explicit, dream, or trace). Repeat to include multiple sources.
    #[arg(long = "source", value_parser = parse_source)]
    sources: Vec<MemorySource>,
    /// Match the originating session ID.
    #[arg(long)]
    session_id: Option<String>,
    /// Match the exact recorded workspace path.
    #[arg(long)]
    workspace: Option<String>,
    /// Match the recorded model name.
    #[arg(long)]
    model_name: Option<String>,
    /// Match the originating message UUID.
    #[arg(long)]
    message_uuid: Option<String>,
    /// Include records on or after this ISO timestamp with time zone.
    #[arg(long)]
    since: Option<String>,
    /// Include records before this ISO timestamp with time zone.
    #[arg(long)]
    until: Option<String>,
    /// Maximum number of summaries to return.
    #[arg(long, allow_negative_numbers = true)]
    limit: Option<i64>,
    /// Number of matching records to skip.
    #[arg(long, allow_negative_numbers = true)]
    offset: Option<i64>,
}

fn parse_source(value: &str) -> Result<MemorySource, &'static str> {
    match value {
        "explicit" => Ok(MemorySource::Explicit),
        "dream" => Ok(MemorySource::Dream),
        "trace" => Ok(MemorySource::Trace),
        _ => Err("expected explicit, dream, or trace"),
    }
}

impl From<MemoryBrowseArgs> for MemoryListRequest {
    fn from(args: MemoryBrowseArgs) -> Self {
        Self {
            sources: (!args.sources.is_empty()).then_some(args.sources),
            session_id: args.session_id,
            workspace: args.workspace,
            model_name: args.model_name,
            message_uuid: args.message_uuid,
            since: args.since,
            until: args.until,
            limit: args.limit,
            offset: args.offset,
        }
    }
}

pub async fn run(command: MemoryCommand, json: bool) -> ExitCode {
    let (name, result) = match command {
        MemoryCommand::Create { summary, content } => {
            ("memory create", create(summary, content, json).await)
        }
        MemoryCommand::List(browse) => ("memory list", list(browse.into(), json).await),
        MemoryCommand::Search { text, browse } => (
            "memory search",
            search(
                MemorySearchRequest {
                    text,
                    browse: browse.into(),
                },
                json,
            )
            .await,
        ),
        MemoryCommand::Get { id } => ("memory get", get(id, json).await),
        MemoryCommand::Doctor {
            source,
            session_id,
            after,
            limit,
        } => (
            "memory doctor",
            doctor(source, session_id, after, limit, json).await,
        ),
        MemoryCommand::Repair { command } => match command {
            MemoryRepairCommand::Trace {
                session_id,
                history_root,
                confirm,
            } => (
                "memory repair trace",
                repair_trace(session_id, history_root, confirm, json).await,
            ),
        },
        MemoryCommand::Update {
            id,
            summary,
            content,
        } => ("memory update", update(id, summary, content, json).await),
        MemoryCommand::Delete { id } => ("memory delete", delete(id, json).await),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => common::fail(name, common::single_line(&error.to_string())),
    }
}

fn client() -> Result<GatewayClient> {
    let gateway = backend_config::read_backend_gateway_config();
    common::create_api_client(&gateway.host, gateway.port)
}

async fn create(summary: String, content: String, json: bool) -> Result<()> {
    let origin = origin_from_env()?;
    let content = resolve_content(content)?;
    let receipt = client()?
        .memory_create(&MemoryCreateRequest {
            summary,
            content,
            origin,
        })
        .await
        .map_err(|error| write_error(error, None))?;
    let human = format!("Created {}", format_metadata(&receipt));
    print_confirmed_write("Created", receipt.id, &receipt, &human, json);
    Ok(())
}

async fn list(request: MemoryListRequest, json: bool) -> Result<()> {
    let page = client()?.memory_list(&request).await?;
    print_page(page, json);
    Ok(())
}

async fn search(request: MemorySearchRequest, json: bool) -> Result<()> {
    let page = client()?.memory_search(&request).await?;
    print_page(page, json);
    Ok(())
}

async fn get(id: i64, json: bool) -> Result<()> {
    let detail = client()?.memory_get(id).await?;
    print_detail(detail, json);
    Ok(())
}

async fn doctor(
    source: MemorySource,
    session_id: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
    json: bool,
) -> Result<()> {
    if source != MemorySource::Trace {
        bail!("memory doctor only supports --source trace")
    }
    let gateway = client()?;
    doctor_with_client(gateway, session_id, after, limit, json).await
}

async fn doctor_with_client(
    gateway: GatewayClient,
    session_id: Option<String>,
    after: Option<String>,
    limit: Option<i64>,
    json: bool,
) -> Result<()> {
    let status = gateway
        .memory_trace_status(session_id.as_deref(), after.as_deref(), limit)
        .await?;
    print_trace_status(status, json);
    Ok(())
}

async fn repair_trace(
    session_id: String,
    history_root: Option<String>,
    confirm: bool,
    json: bool,
) -> Result<()> {
    let gateway = client()?;
    repair_trace_with_client(gateway, session_id, history_root, confirm, json).await
}

async fn repair_trace_with_client(
    gateway: GatewayClient,
    session_id: String,
    history_root: Option<String>,
    confirm: bool,
    json: bool,
) -> Result<()> {
    let response = gateway
        .memory_trace_repair(&MemoryTraceRepairRequest {
            history_root,
            session_id: session_id.clone(),
            confirm,
            dry_run: !confirm,
        })
        .await
        .map_err(|error| repair_error(error, &session_id))?;
    let needs_confirmation = !response.executed;
    print_trace_repair(response, json);
    if needs_confirmation {
        bail!("confirmation required: rerun with --confirm")
    }
    Ok(())
}

fn print_trace_status(status: TraceStatusResponse, json: bool) {
    if json {
        common::print_json_compact(&status);
        return;
    }
    println!("Trace source status: {} source(s)", status.items.len());
    for item in status.items {
        let reason = item
            .reason
            .map(|value| format!(" · {}", common::single_line(&value)))
            .unwrap_or_default();
        println!(
            "{} {} · rows={} · cursor={} · source_exists={}{}",
            item.session_id,
            item.state,
            item.indexed_segments,
            item.cursor_offset,
            item.source_exists,
            reason
        );
    }
    if let Some(next) = status.next_session_id {
        println!("next_session_id={next}");
    }
}

fn print_trace_repair(response: TraceRepairResponse, json: bool) {
    if json {
        common::print_json_compact(&response);
        return;
    }
    if response.executed {
        println!(
            "Trace repair reset {} row(s), cursor_deleted={}, queued={}",
            response.trace_rows_deleted, response.cursor_deleted, response.queued
        );
    } else {
        println!(
            "Dry run: reset {} row(s), cursor_present={}, rerun with --confirm",
            response.trace_rows, response.cursor_present
        );
    }
}

async fn update(
    id: i64,
    summary: Option<String>,
    content: Option<String>,
    json: bool,
) -> Result<()> {
    let content = content.map(resolve_content).transpose()?;
    let receipt = client()?
        .memory_update(id, &MemoryUpdateRequest { summary, content })
        .await
        .map_err(|error| write_error(error, Some(id)))?;
    let human = format!("Updated {}", format_metadata(&receipt));
    print_confirmed_write("Updated", id, &receipt, &human, json);
    Ok(())
}

async fn delete(id: i64, json: bool) -> Result<()> {
    let deleted = client()?
        .memory_delete(id)
        .await
        .map_err(|error| write_error(error, Some(id)))?;
    let human = format!("Deleted [{id}]");
    print_confirmed_write("Deleted", id, &deleted, &human, json);
    Ok(())
}

fn print_confirmed_write(
    action: &str,
    id: i64,
    receipt: &impl serde::Serialize,
    human: &str,
    json: bool,
) {
    if let Err(error) = write_receipt(receipt, human, json) {
        let _ = writeln!(
            io::stderr(),
            "{action} [{id}], but could not write the receipt: {error}"
        );
    }
}

fn write_receipt(receipt: &impl serde::Serialize, human: &str, json: bool) -> Result<()> {
    crate::util::sigpipe::ignore();
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, receipt)?;
        writeln!(stdout)?;
    } else {
        writeln!(stdout, "{human}")?;
    }
    stdout.flush()?;
    Ok(())
}

fn resolve_content(content: String) -> Result<String> {
    if content == "-" {
        read_content()
    } else {
        Ok(content)
    }
}

fn read_content() -> Result<String> {
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_CONTENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("failed to read content from stdin")?;
    if bytes.len() > MAX_CONTENT_BYTES {
        bail!("content exceeds 8192 characters. Split it into separate memories.");
    }
    String::from_utf8(bytes).context("stdin content must be valid UTF-8")
}

fn origin_from_env() -> Result<Option<MemoryOrigin>> {
    if !common::in_agent_shell() {
        return Ok(None);
    }
    let session_id = common::session_id_from_env()
        .context("memory origin is incomplete: WING_SESSION_ID is invalid")?;
    let model_name = std::env::var("WING_MODEL_NAME")
        .ok()
        .filter(|model| !model.trim().is_empty())
        .context("memory origin is incomplete: WING_MODEL_NAME must be nonempty UTF-8")?;
    let workspace = std::env::var_os("WING_WORKSPACE")
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .into_string()
                .ok()
                .context("WING_WORKSPACE must be valid UTF-8")
        })
        .transpose()?;
    Ok(Some(MemoryOrigin {
        session_id,
        model_name,
        workspace,
    }))
}

fn repair_error(error: ApiClientError, session_id: &str) -> anyhow::Error {
    if error.memory_write_may_have_committed() || error.is_gateway_timeout() {
        return anyhow!(
            "{error}\nTo verify, run wing memory doctor --source trace --session-id {session_id}."
        );
    }
    error.into()
}

fn write_error(error: ApiClientError, id: Option<i64>) -> anyhow::Error {
    if !error.memory_write_may_have_committed() {
        return error.into();
    }
    let command = match id {
        Some(id) => format!("wing memory get {id}"),
        None => "wing memory search <keyword>".to_owned(),
    };
    let reported = (error.is_memory_write_unconfirmed() || error.is_gateway_timeout())
        && matches!(&error, ApiClientError::Api { body: Some(body), .. }
            if body.detail.as_deref().is_some_and(|detail| !detail.trim().is_empty()));
    if reported {
        anyhow!("{error}\nTo verify, run {command}.")
    } else {
        anyhow!("{error}\nThe write may have committed. Run {command} before retrying.")
    }
}

fn print_warnings(warnings: Option<&[String]>) {
    for warning in warnings.into_iter().flatten() {
        println!("Warning: {}", common::single_line(warning));
    }
}

fn print_page(page: MemoryPage, json: bool) {
    if json {
        common::print_json_compact(&page);
        return;
    }
    print_warnings(page.warnings.as_deref());
    match page.next_offset {
        Some(offset) => println!("{} result(s) · next_offset={offset}", page.items.len()),
        None if page.items.is_empty() => println!("No matching memories."),
        None => println!("{} result(s)", page.items.len()),
    }
    for hit in page.items {
        let receipt = hit.receipt;
        let ts = receipt.ts.as_deref().unwrap_or_default();
        let date = ts.split_once('T').map_or(ts, |(date, _)| date);
        let edited = if receipt.updated_at.is_some() {
            " · edited"
        } else {
            ""
        };
        let date = if date.is_empty() {
            String::new()
        } else {
            format!(" · {}", common::single_line(date))
        };
        println!(
            "[{}] {}{date}{edited}  {}",
            receipt.id,
            receipt.source,
            common::single_line(&hit.summary)
        );
    }
}

fn print_detail(detail: MemoryDetail, json: bool) {
    if json {
        common::print_json_compact(&detail);
        return;
    }
    print_warnings(detail.warnings.as_deref());
    let header = format_metadata(&detail.receipt);
    match detail.segment {
        Some(segment) => println!("{header} · segment={segment}"),
        None => println!("{header}"),
    }
    if let Some(summary) = detail.summary {
        println!("{}", common::single_line(&summary));
    }
    let content: String = detail
        .content
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    print!("{content}");
    if !content.ends_with('\n') {
        println!();
    }
}

fn format_metadata(receipt: &MemoryReceipt) -> String {
    let mut header = format!("[{}] {}", receipt.id, receipt.source);
    for (name, value) in [
        ("ts", &receipt.ts),
        ("updated_at", &receipt.updated_at),
        ("session_id", &receipt.session_id),
        ("workspace", &receipt.workspace),
        ("model_name", &receipt.model_name),
        ("message_uuid", &receipt.message_uuid),
    ] {
        if let Some(value) = value {
            header.push_str(&format!(" · {name}={}", common::single_line(value)));
        }
    }
    header
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn maintenance_client() -> (GatewayClient, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 4096];
                let size = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]);
                let (status, body) = if request.contains("/api/memory/status") {
                    (
                        200,
                        r#"{"source":"trace","items":[],"next_session_id":null}"#,
                    )
                } else if request.contains("\"confirm\":true") {
                    (
                        200,
                        r#"{"history_root":"/history","session_id":"s1","trace_rows":1,"cursor_present":true,"action":"reset_and_reindex","requires_confirmation":false,"executed":true,"trace_rows_deleted":1,"cursor_deleted":true,"queued":true,"source_exists":true}"#,
                    )
                } else {
                    (
                        200,
                        r#"{"history_root":"/history","session_id":"s1","trace_rows":1,"cursor_present":true,"action":"reset_and_reindex","requires_confirmation":true,"executed":false,"trace_rows_deleted":0,"cursor_deleted":false,"queued":false,"source_exists":true}"#,
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (GatewayClient::new(url, None).unwrap(), task)
    }

    #[tokio::test]
    async fn maintenance_network_wrappers_cover_status_and_confirm_paths() {
        let (gateway, task) = maintenance_client().await;
        doctor_with_client(gateway.clone(), None, None, None, true)
            .await
            .unwrap();
        let dry_run = repair_trace_with_client(
            gateway.clone(),
            "s1".into(),
            Some("/history".into()),
            false,
            true,
        )
        .await;
        assert!(dry_run.is_err());
        repair_trace_with_client(gateway, "s1".into(), None, true, true)
            .await
            .unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn doctor_rejects_an_unsupported_source_before_network_access() {
        let error = doctor(MemorySource::Explicit, None, None, None, true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("only supports --source trace"));
    }

    #[test]
    fn repair_error_points_to_doctor_after_an_ambiguous_failure() {
        let error = ApiClientError::Api {
            status: 504,
            detail: "timed out".into(),
            body: None,
        };
        let message = repair_error(error, "s1").to_string();
        assert!(message.contains("wing memory doctor --source trace --session-id s1"));
    }

    #[test]
    fn trace_outputs_cover_human_and_json_paths() {
        let status = TraceStatusResponse {
            source: MemorySource::Trace,
            items: vec![wing_api_client::models::TraceSourceStatus {
                history_root: "/history".into(),
                session_id: "s1".into(),
                state: "paused".into(),
                reason: Some("changed".into()),
                cursor_offset: 12,
                pending_offset: 0,
                indexed_segments: 2,
                projection_version: 1,
                source_exists: true,
            }],
            next_session_id: Some("s1".into()),
        };
        print_trace_status(status.clone(), false);
        print_trace_status(status, true);
        let response = TraceRepairResponse {
            history_root: "/history".into(),
            session_id: "s1".into(),
            trace_rows: 2,
            cursor_present: true,
            action: "reset_and_reindex".into(),
            requires_confirmation: true,
            executed: false,
            trace_rows_deleted: 0,
            cursor_deleted: false,
            queued: false,
            source_exists: true,
        };
        print_trace_repair(response.clone(), false);
        print_trace_repair(response, true);
        assert_eq!(parse_source("trace"), Ok(MemorySource::Trace));
        assert!(parse_source("explicit").is_ok());
    }
}
