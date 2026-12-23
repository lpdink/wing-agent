use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::boundary::{ErrorKind, GatewayError, Result};

pub(super) const UNIT: usize = 64 << 10;
pub(super) const RESPONSE_UNITS: usize = (512 << 20) / UNIT;
pub(super) const JSON_STRUCTURE_LIMIT: &str = "upstream JSON exceeds the provider structure limit";

// Charge the wire body, decoded state, copies retained for progress, and queued frames together.
const RESPONSE_WEIGHT: usize = 8;

pub(super) struct ResponseBudget {
    pool: Arc<Semaphore>,
    charge: Mutex<Charge>,
}

#[derive(Default)]
struct Charge {
    bytes: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl ResponseBudget {
    pub(super) fn new(pool: Arc<Semaphore>) -> Self {
        Self {
            pool,
            charge: Mutex::new(Charge::default()),
        }
    }

    pub(super) fn charge(&self, bytes: usize) -> Result<()> {
        self.charge_memory(bytes.saturating_mul(RESPONSE_WEIGHT))
    }

    pub(super) fn charge_json(&self, raw: &str) -> Result<()> {
        let nodes = json_nodes(raw)
            .ok_or_else(|| GatewayError::new(ErrorKind::Overloaded, JSON_STRUCTURE_LIMIT))?;
        self.charge_nodes(nodes)
    }

    pub(super) fn charge_nodes(&self, nodes: usize) -> Result<()> {
        self.charge_memory(nodes * 192)
    }

    fn charge_memory(&self, bytes: usize) -> Result<()> {
        let mut charge = self.charge.lock().expect("response byte budget lock");
        let next = charge.bytes.saturating_add(bytes);
        let units = next
            .div_ceil(UNIT)
            .saturating_sub(charge.bytes.div_ceil(UNIT));
        if units != 0 {
            let extra = self
                .pool
                .clone()
                .try_acquire_many_owned(units as u32)
                .map_err(|_| {
                    GatewayError::new(
                        ErrorKind::Overloaded,
                        "model provider response byte budget is full",
                    )
                })?;
            if let Some(permit) = charge.permit.as_mut() {
                permit.merge(extra);
            } else {
                charge.permit = Some(extra);
            }
        }
        charge.bytes = next;
        Ok(())
    }
}

/// Counts values and keys before serde allocates a tree. Serde validates syntax separately.
pub(super) fn json_nodes(raw: &str) -> Option<usize> {
    let mut tail = raw.as_bytes();
    let mut nodes = 0;
    let mut depth = 0usize;
    while let Some((&byte, rest)) = tail.split_first() {
        tail = rest;
        match byte {
            b'{' | b'[' => {
                depth += 1;
                if depth > 96 {
                    return None;
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                continue;
            }
            b'"' => {
                while let Some(offset) = memchr::memchr2(b'"', b'\\', tail) {
                    let end = tail[offset] == b'"';
                    tail = &tail[(offset + if end { 1 } else { 2 }).min(tail.len())..];
                    if end {
                        break;
                    }
                }
            }
            b'-' | b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' => {
                let end = tail.iter().position(|ch| {
                    matches!(
                        ch,
                        b',' | b']'
                            | b'}'
                            | b':'
                            | b' '
                            | b'\t'
                            | b'\r'
                            | b'\n'
                            | b'{'
                            | b'['
                            | b'"'
                    )
                });
                tail = &tail[end.unwrap_or(tail.len())..];
            }
            _ => continue,
        }
        nodes += 1;
        if nodes > 65_536 {
            return None;
        }
    }
    Some(nodes)
}
