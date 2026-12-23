use std::{collections::BTreeMap, future::Future, io, panic::AssertUnwindSafe, time::Duration};

use futures_util::FutureExt;

use tokio::sync::watch;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::boundary::{ErrorKind, GatewayError, Result};

pub(super) const RETRY_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Default)]
struct State {
    pending: BTreeMap<Uuid, String>,
    warnings: BTreeMap<Uuid, String>,
    shutting_down: bool,
}

impl State {
    fn pending_error(&self) -> Option<GatewayError> {
        self.pending
            .values()
            .next()
            .map(|error| GatewayError::new(ErrorKind::Unavailable, error.clone()))
    }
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

    pub(super) fn begin_shutdown(&self) {
        self.0.send_if_modified(|state| {
            let started = !state.shutting_down;
            state.shutting_down = true;
            started
        });
    }

    pub(super) fn settled(&self, owner: Uuid, warning: Option<&str>) {
        self.0.send_if_modified(|state| {
            let pending = state.pending.remove(&owner);
            if state.shutting_down
                && let Some(warning) = warning.or(pending.as_deref())
            {
                state.warnings.insert(owner, warning.to_owned());
                true
            } else {
                pending.is_some()
            }
        });
    }

    pub(super) async fn wait_for_pending(&self) -> GatewayError {
        let mut updates = self.0.subscribe();
        let state = updates
            .wait_for(|state| !state.pending.is_empty())
            .await
            .expect("cleanup state sender is retained");
        state.pending_error().expect("pending cleanup observed")
    }

    pub(super) async fn drain(&self, tasks: &TaskTracker) -> Result<Option<GatewayError>> {
        tokio::select! {
            biased;
            () = tasks.wait() => {
                let state = self.0.borrow();
                if let Some(error) = state.pending_error() {
                    return Err(error);
                }
                let warning = (!state.warnings.is_empty()).then(|| {
                    let detail = state.warnings.values().map(String::as_str).collect::<Vec<_>>().join("\n");
                    GatewayError::new(ErrorKind::Internal, detail)
                });
                Ok(warning)
            },
            error = self.wait_for_pending() => Err(error),
        }
    }
}

// Keep the process owner outside each fallible worker operation so an unwind can be retried.
pub(super) async fn io_attempt<T>(
    operation: impl Future<Output = io::Result<T>>,
    failure: &'static str,
) -> io::Result<T> {
    AssertUnwindSafe(operation)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| Err(io::Error::other(failure)))
}
