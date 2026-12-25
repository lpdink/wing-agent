use serde_json::{Value, json};

use crate::boundary::{CancellationToken, Result, message::RequestContext};

use super::{
    Runtime,
    history::{compute, event, object},
};

const DEFAULT_TRIGGER: usize = 100_000;
const DEFAULT_KEEP: usize = 200;
const MARKER: &str = "... [truncated, original length: ";

impl Runtime {
    pub(super) async fn prepare_tool_result(
        &self,
        context: &RequestContext,
        content: String,
    ) -> Result<(String, Option<String>)> {
        let config = self.factory.deps.config.snapshot();
        if let Err(error) = &config {
            tracing::warn!(kind = ?error.kind, "could not load tool output policy; using default limits");
        }
        let policy = config
            .as_ref()
            .ok()
            .and_then(|config| config.effective().get("tool_result_truncate"));
        let trigger = match policy.and_then(|policy| policy.get("max_length")) {
            Some(value) => value.as_u64().and_then(|value| usize::try_from(value).ok()),
            None => Some(DEFAULT_TRIGGER),
        };
        let Some(trigger) = trigger.filter(|&trigger| content.len() > trigger) else {
            return Ok((content, None));
        };
        let keep = policy
            .and_then(|policy| policy.get("keep_chars"))
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(DEFAULT_KEEP);
        let token = CancellationToken::new();
        let (content, preview) = compute(&token, move || {
            let preview = preview_parts(&content, trigger, keep);
            Ok((content, preview))
        })
        .await?;
        let Some((length, head, tail)) = preview else {
            return Ok((content, None));
        };
        let report = async {
            let mut writer = self.factory.deps.spills.open(&token).await?;
            if let Err(error) = writer.write(&content, &token).await {
                if let Err(discard) = writer.discard().await {
                    tracing::warn!(kind = ?discard.kind, "could not discard incomplete tool result spill");
                }
                return Err(error);
            }
            writer.finish().await
        }
        .await;
        let note = match report {
            Ok(report) if report.capped => format!(
                "full result saved to: {} but capped at the 67108864 bytes spill cap. Use Read tool to view it.",
                report.path.display()
            ),
            Ok(report) => format!(
                "full result saved to: {}. Use Read tool to view it.",
                report.path.display()
            ),
            Err(error) => {
                tracing::warn!(kind = ?error.kind, "tool result spill failed");
                let _ = self.journal.publish(event(context, "notice", object(json!({
                    "level": "warning", "message": "Truncated tool result could not be saved to disk.",
                }))));
                "full result could not be saved to disk.".into()
            }
        };
        compute(&token, move || {
            let preview = format!(
                "{}\n{MARKER}{length} chars, {note}]\n{}",
                &content[..head],
                &content[tail..]
            );
            Ok((content, Some(preview)))
        })
        .await
    }
}

fn preview_parts(content: &str, trigger: usize, keep: usize) -> Option<(usize, usize, usize)> {
    let length = content.chars().count();
    if length <= trigger {
        return None;
    }
    let marker_budget = content
        .split('\n')
        .filter(|line| line.starts_with(MARKER))
        .map(|line| {
            line.chars()
                .count()
                .saturating_add(keep.saturating_mul(2))
                .saturating_add(64)
        })
        .fold(0_usize, usize::saturating_add);
    if marker_budget != 0 && length <= marker_budget.saturating_add(64) {
        return None;
    }
    let keep = keep.min(length / 2);
    let head = content
        .char_indices()
        .nth(keep)
        .map_or(content.len(), |(i, _)| i);
    let tail = if keep == 0 {
        content.len()
    } else {
        content.char_indices().rev().nth(keep - 1).unwrap().0
    };
    Some((length, head, tail))
}
