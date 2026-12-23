use serde_json::{Value, json};

use crate::boundary::{CancellationToken, message::RequestContext};

use super::{
    Runtime,
    history::{Append, compute_projection, event, object},
};

const DEFAULT_TRIGGER: usize = 100_000;
const DEFAULT_KEEP: usize = 200;
const MAX_LIVE_RESULT: usize = 2 * 1024 * 1024;
const MAX_INLINE_RESULT: usize = 128 * 1024;
const MARKER: &str = "... [truncated, original length: ";

pub(super) struct Truncated {
    pub(super) live: String,
    pub(super) record: Option<String>,
}

impl Runtime {
    pub(super) async fn limit_tool_result(
        &self,
        context: &RequestContext,
        content: String,
    ) -> Truncated {
        let config = self.factory.deps.config.snapshot();
        if let Err(error) = &config {
            tracing::warn!(kind = ?error.kind, "could not load tool output policy; using default limits");
        }
        let policy = config
            .as_ref()
            .ok()
            .and_then(|config| config.effective().get("tool_result_truncate"));
        let trigger = match policy.and_then(|policy| policy.get("max_length")) {
            Some(Value::Null) => None,
            Some(value) => value.as_i64().and_then(|value| usize::try_from(value).ok()),
            None => Some(DEFAULT_TRIGGER),
        };
        let keep = policy
            .and_then(|policy| policy.get("keep_chars"))
            .and_then(Value::as_u64)
            .map_or(DEFAULT_KEEP, |keep| keep.min(8192) as usize);
        if content.len() <= trigger.unwrap_or(MAX_INLINE_RESULT).min(MAX_INLINE_RESULT) {
            return Truncated {
                live: content,
                record: None,
            };
        }
        let token = CancellationToken::new();
        let sized = compute_projection(&self.factory.workers, Append::Pair, &token, move || {
            let length = content.chars().count();
            let marker_budget = content
                .lines()
                .filter(|line| line.starts_with(MARKER))
                .map(|line| line.chars().count().saturating_add(2 * keep + 64))
                .fold(0_usize, usize::saturating_add);
            let truncate = content.len() > MAX_INLINE_RESULT
                || (trigger.is_some_and(|trigger| length > trigger)
                    && (marker_budget == 0 || length > marker_budget.saturating_add(64)));
            Ok((content, length, truncate))
        })
        .await;
        let Ok((content, length, true)) = sized else {
            return match sized {
                Ok((content, _, _)) => Truncated {
                    live: content,
                    record: None,
                },
                Err(error) => Truncated {
                    live: format!("Tool result could not be prepared: {error}"),
                    record: None,
                },
            };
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
        }.await;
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
        let keep = keep.min(length / 2);
        let head_end = content
            .char_indices()
            .nth(keep)
            .map_or(content.len(), |(i, _)| i);
        let tail_start = if keep == 0 {
            content.len()
        } else {
            content
                .char_indices()
                .rev()
                .nth(keep - 1)
                .map_or(0, |(i, _)| i)
        };
        let truncated = format!(
            "{}\n{MARKER}{length} chars, {note}]\n{}",
            &content[..head_end],
            &content[tail_start..]
        );
        if content.len() > MAX_LIVE_RESULT {
            Truncated {
                live: truncated,
                record: None,
            }
        } else {
            Truncated {
                live: content,
                record: Some(truncated),
            }
        }
    }
}
