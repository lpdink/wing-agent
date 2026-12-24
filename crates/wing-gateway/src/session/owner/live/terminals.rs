use super::*;

pub(super) fn error_event(id: &str, request: &str, message: String) -> Event {
    event(
        id,
        request,
        "error",
        object(json!({"status_code":500,"message":message})),
        true,
    )
}

pub(super) fn matches_turn(id: &str, request: &str, record: &Document) -> bool {
    str_field(record, "role") == Some("event")
        && str_field(record, "type") == Some("turn_result")
        && str_field(record, "request_id") == Some(request)
        && str_field(record, "session_id") == Some(id)
}

pub(super) fn settled(
    id: &str,
    request: &str,
    record: &Document,
    mut fields: Document,
) -> Result<(Event, Option<Event>)> {
    let malformed = || {
        error(
            ErrorKind::Internal,
            "agent settlement does not match its committed turn_result",
        )
    };
    for key in ["uuid", "created_at", "type", "request_id", "session_id"] {
        if fields
            .shift_remove(key)
            .is_some_and(|value| record.get(key) != Some(&value))
        {
            return Err(malformed());
        }
    }
    for key in [
        "subtype",
        "is_error",
        "num_turns",
        "duration_ms",
        "errors",
        "usage",
    ] {
        if fields.get(key) != record.get(key) {
            return Err(malformed());
        }
    }
    let report = fields.shift_remove("error_event");
    for key in [
        "role",
        "ts",
        "target",
        "parent_uuid",
        "unzip_last_uuid",
        "usage_boundary_uuid",
    ] {
        fields.shift_remove(key);
    }
    let mut result = event(id, request, "turn_result", fields, false);
    result.uuid = Some(str_field(record, "uuid").ok_or_else(malformed)?.into());
    result.created_at = str_field(record, "created_at")
        .and_then(|text| text.parse().ok())
        .ok_or_else(malformed)?;
    let report = match report {
        Some(Value::Object(mut fields))
            if result.fields.get("subtype").and_then(Value::as_str)
                == Some("error_during_execution") =>
        {
            for (key, expected) in [
                ("type", "error"),
                ("session_id", id),
                ("request_id", request),
            ] {
                if fields
                    .shift_remove(key)
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .as_deref()
                    != Some(expected)
                {
                    return Err(malformed());
                }
            }
            let uuid = fields
                .shift_remove("uuid")
                .and_then(|value| {
                    value
                        .as_str()
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
                .ok_or_else(malformed)?;
            let created = fields
                .shift_remove("created_at")
                .and_then(|value| value.as_str()?.parse().ok())
                .ok_or_else(malformed)?;
            if fields.get("status_code").and_then(Value::as_u64) != Some(500)
                || str_field(&fields, "message").is_none()
            {
                return Err(malformed());
            }
            let mut event = event(id, request, "error", fields, false);
            event.uuid = Some(uuid);
            event.created_at = created;
            Some(event)
        }
        None => None,
        _ => return Err(malformed()),
    };
    Ok((result, report))
}

pub(super) fn unconfirmed(mut result: Event, detail: &str) -> Event {
    result.uuid = None;
    result
        .fields
        .insert("subtype".into(), UNCONFIRMED_TURN.into());
    result.fields.insert("is_error".into(), true.into());
    result.fields.insert("result".into(), detail.into());
    result.fields.insert("errors".into(), json!([detail]));
    result
}

pub(super) fn tool_draft(blocks: Vec<crate::boundary::model::ContentBlock>) -> Option<Document> {
    use crate::boundary::model::ContentBlock;
    if !blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolUse(_)))
    {
        return None;
    }
    let blocks: Vec<_> = blocks
        .into_iter()
        .map(|block| match block {
            ContentBlock::Text(text) => json!({"type":"text","text":text}),
            ContentBlock::Thinking { text, redacted, .. } => {
                json!({"type":"thinking","thinking":text,"redacted":redacted})
            }
            ContentBlock::ToolUse(call) => {
                json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.arguments})
            }
        })
        .collect();
    Some(object(json!({"role":"assistant","content_blocks":blocks})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::owner::history::event_record;

    #[test]
    fn terminal_ingress_rejects_mismatched_identity_and_protected_payloads() {
        let original = event(
            "session",
            "request",
            "turn_result",
            object(json!({"subtype":"error_during_execution","is_error":true,"errors":["failed"]})),
            true,
        );
        let record = event_record(&original, None);
        for (key, value) in [
            ("uuid", json!("different")),
            ("subtype", json!("success")),
            ("error_event", json!(100)),
        ] {
            let mut fields = original.fields.clone();
            fields.insert(key.into(), value);
            assert!(settled("session", "request", &record, fields).is_err());
        }
        let mut fields = original.fields.clone();
        let mut invalid = event_record(&error_event("elsewhere", "request", "failed".into()), None);
        fields.insert("error_event".into(), json!(invalid));
        assert!(settled("session", "request", &record, fields.clone()).is_err());
        invalid.insert("session_id".into(), "session".into());
        invalid.insert("status_code".into(), 400.into());
        fields.insert("error_event".into(), json!(invalid));
        assert!(settled("session", "request", &record, fields).is_err());
    }
}
