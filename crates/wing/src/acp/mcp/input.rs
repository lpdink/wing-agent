//! Check discovery replies on the original JSON line, before the SDK buffers numbers.

use std::collections::HashMap;
use std::io;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use agent_client_protocol::{Agent, DynConnectTo, Lines, Stdio};
use blocking::Unblock;
use futures_util::StreamExt;
use futures_util::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use serde_json::json;
use serde_json::value::RawValue;
use wing_api_client::models::parse_tool_json;

pub(super) const INVALID_LIST: &str =
    "MCP tools/list requires lossless JSON. Check numeric precision and reserved keys.";

// T3 and stdio both return a JSON-RPC result with a top-level tools array.
// Leave IDs, batch boundaries and unrelated responses to the existing protocol handlers.
pub(super) fn rejected_page(line: &str) -> Option<&RawValue> {
    type Fields<'a> = HashMap<String, &'a RawValue>;
    let frame = serde_json::from_str::<Fields>(line).ok()?;
    let result = frame.get("result")?.get();
    if !serde_json::from_str::<Fields>(result)
        .ok()?
        .contains_key("tools")
    {
        return None;
    }
    parse_tool_json(result).err()?;
    frame.get("id").copied()
}

fn check_reply(raw: &str) -> Option<String> {
    let id = rejected_page(raw)?;
    Some(
        json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32602,"message":INVALID_LIST}})
            .to_string(),
    )
}

fn checked(line: String) -> String {
    if line.trim_start().starts_with('[') {
        if let Ok(batch) = serde_json::from_str::<Vec<&RawValue>>(&line) {
            let entries: Vec<_> = batch
                .into_iter()
                .map(|entry| check_reply(entry.get()).unwrap_or_else(|| entry.get().to_owned()))
                .collect();
            return format!("[{}]", entries.join(","));
        }
        return line;
    }
    check_reply(&line).unwrap_or(line)
}

pub(in crate::acp) fn transport(
    check_lists: bool,
    broken_stdout: Option<Arc<AtomicBool>>,
) -> DynConnectTo<Agent> {
    if !check_lists && broken_stdout.is_none() {
        return DynConnectTo::new(Stdio::new());
    }
    // Match the SDK's blocking stdio adapter. A pending read must not prevent exit on WS loss.
    let input = BufReader::new(Unblock::new(io::stdin()))
        .lines()
        .map(move |line| if check_lists { line.map(checked) } else { line });
    let output = futures_util::sink::unfold(
        (Unblock::new(io::stdout()), broken_stdout),
        |(mut out, broken), mut line: String| async move {
            line.push('\n');
            let write = async {
                out.write_all(line.as_bytes()).await?;
                out.flush().await
            };
            write.await.inspect_err(|err| {
                if err.kind() == io::ErrorKind::BrokenPipe
                    && let Some(flag) = &broken
                {
                    flag.store(true, Ordering::Release);
                }
            })?;
            Ok::<_, io::Error>((out, broken))
        },
    );
    DynConnectTo::new(Lines::new(output, input))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_tool_pages_and_keeps_batch_ids_and_order() {
        let ok = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"inputSchema":{"const":9007199254740993}}]}}"#;
        let bad = r#"{"jsonrpc":"2.0","id":"page-2","result":{"t\u006fols":[{"inputSchema":{"enum":[1.0e500]}}]}}"#;
        let unrelated = r#"{"jsonrpc":"2.0","id":3,"result":{"other":0.123456789012345678901}}"#;
        let output = checked(format!("[{ok},{bad},{unrelated}]"));
        let entries: Vec<&RawValue> = serde_json::from_str(&output).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].get(), ok);
        let error: serde_json::Value = serde_json::from_str(entries[1].get()).unwrap();
        assert_eq!(error["id"], "page-2");
        assert_eq!(error["error"]["message"], INVALID_LIST);
        assert!(!entries[1].get().contains("1.0e500"));
        assert_eq!(entries[2].get(), unrelated);
    }
}
