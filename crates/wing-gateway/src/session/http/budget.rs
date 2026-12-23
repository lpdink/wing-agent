use std::io::{self, Write};

use serde::Serialize;

use crate::boundary::event::Event;

pub(crate) const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct JsonBudget(usize);

impl JsonBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self(limit)
    }

    pub(crate) fn charge(&mut self, value: &impl Serialize) -> io::Result<()> {
        serde_json::to_writer(self, value).map_err(io::Error::other)
    }

    pub(crate) fn charge_event(&mut self, event: &Event) -> io::Result<()> {
        // Fixed envelope keys and the longest emitted timestamp fit in 128 bytes.
        self.spend(128)?;
        self.charge(&(
            &event.kind,
            &event.request_id,
            &event.session_id,
            &event.uuid,
        ))?;
        self.charge(&event.fields)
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

pub(super) fn encode(value: &impl Serialize) -> Result<Vec<u8>, super::wire::HttpError> {
    struct Limited {
        bytes: Vec<u8>,
        budget: JsonBudget,
    }

    impl Write for Limited {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.budget.spend(bytes.len())?;
            let required = self.bytes.len() + bytes.len();
            let capacity = self.bytes.capacity();
            if required > capacity {
                let target = required
                    .max(capacity.saturating_mul(2))
                    .min(MAX_SNAPSHOT_BYTES);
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
        budget: JsonBudget::new(MAX_SNAPSHOT_BYTES),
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
