use serde_json::Value;

use crate::boundary::event::Event;

// Bounds only the inline estimate. The caller offloads when the estimate stops early.
pub(crate) fn event_resident_bytes_bounded(
    event: &Event,
    limit: usize,
    visits: usize,
) -> Result<Option<usize>, ()> {
    struct Cost {
        remaining: usize,
        visits: usize,
    }
    enum Limit {
        Payload,
        Visits,
    }
    impl Cost {
        fn spend(&mut self, bytes: usize) -> Result<(), Limit> {
            self.remaining = self.remaining.checked_sub(bytes).ok_or(Limit::Payload)?;
            Ok(())
        }

        fn fields(
            &mut self,
            fields: &crate::boundary::Document,
            depth: usize,
        ) -> Result<(), Limit> {
            for (key, value) in fields {
                self.spend(48 + key.capacity())?;
                self.value(value, depth + 1)?;
            }
            Ok(())
        }

        fn value(&mut self, value: &Value, depth: usize) -> Result<(), Limit> {
            if depth > 128 {
                return Err(Limit::Payload);
            }
            self.visits = self.visits.checked_sub(1).ok_or(Limit::Visits)?;
            match value {
                Value::String(text) => self.spend(text.capacity()),
                Value::Array(values) => {
                    self.spend(
                        values
                            .capacity()
                            .saturating_mul(std::mem::size_of::<Value>()),
                    )?;
                    for value in values {
                        self.value(value, depth + 1)?;
                    }
                    Ok(())
                }
                Value::Object(fields) => self.fields(fields, depth),
                _ => Ok(()),
            }
        }
    }

    let mut cost = Cost {
        remaining: limit,
        visits,
    };
    let result = cost
        .spend(
            128 + event.kind.capacity()
                + event.request_id.capacity()
                + event.session_id.as_ref().map_or(0, String::capacity)
                + event.uuid.as_ref().map_or(0, String::capacity),
        )
        .and_then(|()| cost.fields(&event.fields, 0));
    match result {
        Ok(()) => Ok(Some(limit - cost.remaining)),
        Err(Limit::Payload) => Ok(None),
        Err(Limit::Visits) => Err(()),
    }
}

#[cfg(test)]
mod tests;
