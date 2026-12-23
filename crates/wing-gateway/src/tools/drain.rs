use std::{collections::BTreeMap, time::Duration};

use tokio::sync::watch;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::boundary::{ErrorKind, GatewayError, Result};

pub(super) const RETRY_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Default)]
struct State {
    pending: BTreeMap<Uuid, String>,
    warning: Option<String>,
}

#[derive(Default)]
pub(super) struct Cleanup(watch::Sender<State>);

impl Cleanup {
    pub(super) fn pending(&self, owner: Uuid, error: &str) {
        self.0.send_if_modified(|state| {
            if state
                .pending
                .get(&owner)
                .is_some_and(|prior| prior == error)
            {
                return false;
            }
            tracing::error!(%owner, %error, "tool process cleanup is pending");
            state.pending.insert(owner, error.to_owned());
            true
        });
    }

    pub(super) fn settled(&self, owner: Uuid, warning: Option<&str>) {
        self.0.send_if_modified(|state| {
            let pending = state.pending.remove(&owner);
            if let Some(warning) = warning.or(pending.as_deref()) {
                state.warning.get_or_insert_with(|| warning.to_owned());
                true
            } else {
                false
            }
        });
    }

    pub(super) async fn drain(&self, tasks: &TaskTracker) -> Result<Option<GatewayError>> {
        let mut updates = self.0.subscribe();
        let state = tokio::select! {
            biased;
            () = tasks.wait() => self.0.borrow(),
            pending = updates.wait_for(|state| !state.pending.is_empty()) => {
                pending.expect("cleanup state sender is retained")
            }
        };
        if let Some(error) = state.pending.values().next() {
            return Err(GatewayError::new(ErrorKind::Unavailable, error.clone()));
        }
        Ok(state
            .warning
            .as_ref()
            .map(|error| GatewayError::new(ErrorKind::Internal, error.clone())))
    }
}
