//! Save and recall cross-session memories through the gateway.

use std::io::{self, Read, Write};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use clap::{ArgGroup, Subcommand};
use wing_api_client::models::{
    MemoryItem, MemoryOrigin, MemoryQueryRequest, MemoryReceipt, MemorySaveRequest,
};
use wing_api_client::{ApiClientError, GatewayClient};

use super::{backend_config, common};

// A valid UTF-8 code point occupies at most four bytes.
const MAX_CONTENT_BYTES: usize = 8192 * 4;

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// Save a durable preference, decision, or reusable solution.
    Save {
        /// Standalone summary (1–240 characters).
        #[arg(long)]
        summary: String,
        /// Reusable details (1–8192 characters). Use '-' to read stdin.
        #[arg(long)]
        content: String,
    },
    /// Search summaries by keyword or read the full record for one ID.
    #[command(group(ArgGroup::new("selector").required(true).args(["text", "id"])))]
    Query {
        /// Keywords, a symbol, a path, or an error. Put text starting with '-' after '--'.
        text: Option<String>,
        /// ID returned by a previous query or save.
        #[arg(long)]
        id: Option<String>,
        /// Maximum number of summaries to return (default 5).
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=10))]
        limit: Option<u8>,
    },
}

pub async fn run(command: MemoryCommand, json: bool) -> ExitCode {
    let (name, result) = match command {
        MemoryCommand::Save { summary, content } => {
            ("memory save", save(summary, content, json).await)
        }
        MemoryCommand::Query { text, id, limit } => (
            "memory query",
            query(MemoryQueryRequest { text, id, limit }, json).await,
        ),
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

async fn save(summary: String, content: String, json: bool) -> Result<()> {
    let origin = origin_from_env()?;
    let content = if content == "-" {
        read_content()?
    } else {
        content
    };
    let receipt = client()?
        .memory_save(&MemorySaveRequest {
            summary,
            content,
            origin,
        })
        .await
        .map_err(save_error)?;
    if let Err(error) = write_save_receipt(&receipt, json) {
        let id = common::single_line(&receipt.id);
        let _ = writeln!(
            io::stderr(),
            "Saved [{id}], but could not write the receipt: {error}"
        );
    }
    Ok(())
}

fn write_save_receipt(receipt: &MemoryReceipt, json: bool) -> Result<()> {
    crate::util::sigpipe::ignore();
    let mut stdout = io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, receipt)?;
        writeln!(stdout)?;
    } else {
        writeln!(stdout, "Saved {}", format_receipt(receipt))?;
    }
    stdout.flush()?;
    Ok(())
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

fn save_error(error: ApiClientError) -> anyhow::Error {
    if error.memory_save_may_have_committed() {
        anyhow!("{error}. The save may have completed. Search by keyword before retrying.")
    } else {
        error.into()
    }
}

async fn query(request: MemoryQueryRequest, json: bool) -> Result<()> {
    let result = client()?.memory_query(&request).await?;
    if json {
        common::print_json_compact(&result);
        return Ok(());
    }
    for warning in result.warnings.iter().flatten() {
        println!("Warning: {}", common::single_line(warning));
    }
    if result.items.is_empty() {
        println!("No matching memories. Try a shorter identifier or the original error text.");
    } else if request.text.is_some() {
        println!(
            "{} result(s). Open a result with wing memory query --id <ID>.",
            result.items.len()
        );
    }
    for item in result.items {
        match item {
            MemoryItem::Hit { receipt, summary } => {
                println!("{}", format_receipt(&receipt));
                println!("{}", common::single_line(&summary));
            }
            MemoryItem::Detail {
                receipt,
                summary,
                content,
            } => {
                println!("{}", format_receipt(&receipt));
                if let Some(summary) = summary {
                    println!("{}", common::single_line(&summary));
                }
                let content: String = content
                    .chars()
                    .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
                    .collect();
                print!("{content}");
                if !content.ends_with('\n') {
                    println!();
                }
            }
        }
    }
    Ok(())
}

fn format_receipt(receipt: &MemoryReceipt) -> String {
    let mut header = format!("[{}] {}", common::single_line(&receipt.id), receipt.source);
    for value in [&receipt.ts, &receipt.session_id, &receipt.message_uuid]
        .into_iter()
        .flatten()
    {
        header.push_str(" · ");
        header.push_str(&common::single_line(value));
    }
    header
}
