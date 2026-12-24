use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures_util::future::try_join_all;
use tokio::{
    sync::oneshot,
    time::{Instant, timeout_at},
};
use uuid::Uuid;

use crate::boundary::{
    ErrorKind, GatewayError, Result,
    event::{ConnectionKey, DeliveryFence},
};

use super::{io::Probe, registry::Client};

pub(super) type Sender = oneshot::Sender<Result<Option<Probe>>>;
const MAX_FENCES: usize = 256;

#[derive(Default)]
pub(super) struct Deliveries(Mutex<HashMap<String, HashMap<ConnectionKey, Sender>>>);

impl Deliveries {
    pub(super) fn register(
        self: &Arc<Self>,
        clients: Vec<Arc<Client>>,
        deadline: Instant,
    ) -> Result<(String, DeliveryFence)> {
        let mut entries = self.0.lock().unwrap();
        if entries.len() >= MAX_FENCES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "WebSocket delivery fence limit exceeded",
            ));
        }
        let unique: std::collections::HashSet<_> =
            clients.iter().map(|client| &client.key).collect();
        if unique.len() != clients.len() {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "duplicate WebSocket delivery recipient",
            ));
        }
        let id = Uuid::new_v4().simple().to_string();
        let mut senders = HashMap::with_capacity(clients.len());
        let waits: Vec<_> = clients
            .into_iter()
            .map(|client| {
                let (send, wait) = oneshot::channel::<Result<Option<Probe>>>();
                senders.insert(client.key.clone(), send);
                let closed = client.closed.clone();
                async move {
                    let written = tokio::select! {
                        biased;
                        result = wait => result.map_err(|_| lost())??,
                        () = closed.cancelled() => return Err(lost()),
                    };
                    // Once the write is settled, closing the socket ends optional confirmation.
                    if let Some(probe) = written {
                        tokio::select! {
                            () = closed.cancelled() => {},
                            () = probe.wait(deadline) => {},
                        }
                    }
                    Ok::<(), GatewayError>(())
                }
            })
            .collect();
        entries.insert(id.clone(), senders);
        let guard = Registration {
            deliveries: self.clone(),
            id: id.clone(),
        };
        let wait = Box::pin(async move {
            let _guard = guard;
            timeout_at(deadline, try_join_all(waits))
                .await
                .map_err(|_| {
                    GatewayError::new(ErrorKind::TimedOut, "WebSocket delivery fence elapsed")
                })??;
            Ok(())
        });
        Ok((id, wait))
    }

    pub(super) fn take(&self, id: &str, key: &ConnectionKey) -> Option<Sender> {
        self.0.lock().unwrap().get_mut(id)?.remove(key)
    }

    pub(super) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
}

struct Registration {
    deliveries: Arc<Deliveries>,
    id: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.deliveries.0.lock().unwrap().remove(&self.id);
    }
}

fn lost() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "WebSocket event was not written")
}
