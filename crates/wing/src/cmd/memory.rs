//! Maintain and recall cross-session memories through the gateway.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand};
use wing_api_client::models::{
    MemoryCreateRequest, MemoryDetail, MemoryListRequest, MemoryOrigin, MemoryPage, MemoryReceipt,
    MemorySearchRequest, MemorySource, MemoryUpdateRequest,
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
    /// Delete one note by ID.
    Delete {
        #[arg(allow_negative_numbers = true)]
        id: i64,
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
