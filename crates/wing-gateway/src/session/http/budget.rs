use std::io::{self, Write};

use serde::{Serialize, ser::SerializeMap};
use serde_json::Value;

use crate::boundary::event::Event;

pub(crate) const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_HTTP_HISTORY_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_WS_EVENT_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_PROJECTION_SOURCE_BYTES: usize = 160 * 1024 * 1024;
pub(crate) const MAX_RESIDENT_EVENT_BYTES: usize = 96 * 1024 * 1024;

pub(crate) struct JsonBudget(usize);

impl JsonBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self(limit)
    }

    pub(crate) fn charge(&mut self, value: &impl Serialize) -> io::Result<()> {
        serde_json::to_writer(self, value).map_err(io::Error::other)
    }

    pub(crate) fn charge_event(&mut self, event: &Event) -> io::Result<()> {
        self.charge(&WsEvent(event))
    }

    pub(crate) fn spend(&mut self, bytes: usize) -> io::Result<()> {
        let Some(remaining) = self.0.checked_sub(bytes) else {
            return Err(io::Error::other("session JSON exceeds its byte budget"));
        };
        self.0 = remaining;
        Ok(())
    }

    pub(crate) fn remaining(&self) -> usize {
        self.0
    }
}

impl Write for JsonBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.spend(bytes.len())?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn check_replay_event(event: &Event) -> io::Result<()> {
    let limit = if matches!(
        event.kind.as_str(),
        "sync_session" | "session_history_refreshed"
    ) {
        MAX_WS_EVENT_BYTES
    } else {
        MAX_SNAPSHOT_BYTES
    };
    JsonBudget::new(limit).charge_event(event)
}

// Match the flattened platform WS envelope, including its null and reserved-field rules.
struct WsEvent<'a>(&'a Event);

impl Serialize for WsEvent<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let event = self.0;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("type", &event.kind)?;
        let stamp = event.created_at;
        let format = if stamp.and_utc().timestamp_subsec_micros() == 0 {
            "%Y-%m-%dT%H:%M:%S"
        } else {
            "%Y-%m-%dT%H:%M:%S%.6f"
        };
        map.serialize_entry("created_at", &stamp.format(format).to_string())?;
        map.serialize_entry("request_id", &event.request_id)?;
        if let Some(sid) = &event.session_id {
            map.serialize_entry("session_id", sid)?;
        }
        if let Some(uuid) = &event.uuid {
            map.serialize_entry("uuid", uuid)?;
        }
        for (key, value) in &event.fields {
            if !value.is_null()
                && !matches!(
                    key.as_str(),
                    "type"
                        | "created_at"
                        | "request_id"
                        | "session_id"
                        | "uuid"
                        | "role"
                        | "target"
                        | "parent_uuid"
                        | "unzip_last_uuid"
                )
            {
                map.serialize_entry(key, value)?;
            }
        }
        map.end()
    }
}

pub(crate) fn event_resident_bytes(event: &Event, limit: usize) -> Option<usize> {
    fn fields_cost(
        budget: &mut JsonBudget,
        fields: &crate::boundary::Document,
        depth: usize,
    ) -> io::Result<()> {
        fields.iter().try_for_each(|(key, value)| {
            budget.spend(48 + key.capacity())?;
            value_cost(budget, value, depth + 1)
        })
    }

    fn value_cost(budget: &mut JsonBudget, value: &Value, depth: usize) -> io::Result<()> {
        if depth > 128 {
            return Err(io::Error::other("session event is too deeply nested"));
        }
        match value {
            Value::String(text) => budget.spend(text.capacity()),
            Value::Array(values) => {
                budget.spend(
                    values
                        .capacity()
                        .saturating_mul(std::mem::size_of::<Value>()),
                )?;
                values
                    .iter()
                    .try_for_each(|value| value_cost(budget, value, depth + 1))
            }
            Value::Object(fields) => fields_cost(budget, fields, depth),
            _ => Ok(()),
        }
    }

    let mut budget = JsonBudget::new(limit);
    budget
        .spend(
            128 + event.kind.capacity()
                + event.request_id.capacity()
                + event.session_id.as_ref().map_or(0, String::capacity)
                + event.uuid.as_ref().map_or(0, String::capacity),
        )
        .ok()?;
    fields_cost(&mut budget, &event.fields, 0).ok()?;
    Some(limit - budget.remaining())
}

pub(super) fn encode(
    value: &impl Serialize,
    limit: usize,
) -> Result<Vec<u8>, super::wire::HttpError> {
    struct Limited {
        bytes: Vec<u8>,
        budget: JsonBudget,
        limit: usize,
    }

    impl Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.budget.spend(bytes.len())?;
            let required = self.bytes.len() + bytes.len();
            let capacity = self.bytes.capacity();
            if required > capacity {
                let target = required.max(capacity.saturating_mul(2)).min(self.limit);
                self.bytes.reserve_exact(target - self.bytes.len());
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut output = Limited {
        bytes: Vec::new(),
        budget: JsonBudget::new(limit),
        limit,
    };
    serde_json::to_writer(&mut output, value).map_err(|error| {
        if error.is_io() {
            super::wire::HttpError::snapshot_size()
        } else {
            tracing::error!(%error, "Session response could not be encoded");
            super::wire::HttpError::new(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
            )
        }
    })?;
    Ok(output.bytes)
}

#[cfg(test)]
mod tests;
