use std::{
    cell::RefCell,
    future::Future,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use crate::boundary::{
    ErrorKind,
    provider::{FailureClass, RetryNotice, Usage},
};

pub struct CallIdentity {
    pub provider: String,
    pub model: String,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub main: bool,
}

pub enum CallObservation<'a> {
    Retry(&'a RetryNotice),
    Usage {
        usage: &'a Usage,
        elapsed: Duration,
    },
    Completed {
        usage: &'a Usage,
        elapsed: Duration,
        usage_elapsed: Option<Duration>,
    },
    Failed {
        class: FailureClass,
        elapsed: Duration,
    },
    Incomplete {
        elapsed: Duration,
    },
    Cancelled {
        elapsed: Duration,
    },
}

#[derive(Clone, Copy)]
pub(crate) struct GenerationEvidence {
    pub(crate) verified: bool,
    pub(crate) tool_attempted: bool,
}

type EvidenceSlot = Arc<OnceLock<GenerationEvidence>>;

tokio::task_local! {
    static GENERATION_EVIDENCE: RefCell<Option<EvidenceSlot>>;
}

pub(crate) async fn observe_generation<T>(call: impl Future<Output = T>) -> (T, EvidenceSlot) {
    let evidence = EvidenceSlot::default();
    let result = GENERATION_EVIDENCE
        .scope(RefCell::new(Some(evidence.clone())), call)
        .await;
    (result, evidence)
}

pub(super) fn take_generation_evidence() -> Option<EvidenceSlot> {
    GENERATION_EVIDENCE
        .try_with(|slot| slot.take())
        .ok()
        .flatten()
}

/// A synchronous, nonblocking handoff to a metrics owner.
pub trait ProviderObserver: Send + Sync {
    fn observe(&self, call: &CallIdentity, observation: CallObservation<'_>);
}

pub(super) struct Observation<'a> {
    pub(super) observer: Option<&'a dyn ProviderObserver>,
    pub(super) identity: &'a CallIdentity,
    pub(super) started: Instant,
}

impl Observation<'_> {
    pub(super) fn report(&self, observation: CallObservation<'_>) {
        if let Some(observer) = self.observer {
            observer.observe(self.identity, observation);
        }
    }

    pub(super) fn failed(&self, error: &crate::boundary::GatewayError) {
        let elapsed = self.started.elapsed();
        if error.kind == ErrorKind::Cancelled {
            self.report(CallObservation::Cancelled { elapsed });
        } else if super::is_incomplete_generation(error) {
            self.report(CallObservation::Incomplete { elapsed });
        } else {
            self.report(CallObservation::Failed {
                class: super::transport::failure_class(error),
                elapsed,
            });
        }
    }
}
