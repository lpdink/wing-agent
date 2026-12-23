//! Cross-session service assembly. The composition root starts and joins each worker.

use std::sync::{Arc, OnceLock};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, services::ServiceDependencies,
    storage::SessionStore,
};

pub mod dream;
pub mod memory;
pub mod ops;
mod wake;

pub use memory::{open_memory, open_memory_with_dream};
pub use wake::{WakeService, new_wake};

use ops::{Maintenance, MetricsSource, Ops};

pub struct Services {
    deps: ServiceDependencies,
    wake: Arc<WakeService>,
    operational: OnceLock<OperationalServices>,
}

pub struct OperationalServices {
    pub ops: Arc<Ops>,
    /// Stop and join maintenance and finish in-flight archives before stopping Wake.
    pub maintenance: Arc<Maintenance>,
    metrics_source: Arc<dyn MetricsSource>,
}

/// Attach the same Wake already passed to the session domain. This starts no workers.
pub fn new(deps: ServiceDependencies, wake: Arc<WakeService>) -> Result<Arc<Services>> {
    if !wake.uses_database(&deps.database) {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "services and wake must share the main database port",
        ));
    }
    wake.attach_sessions(deps.wake_sessions.clone())?;
    Ok(Arc::new(Services {
        deps,
        wake,
        operational: OnceLock::new(),
    }))
}

/// Mount all first-batch service routes. Ops checks its binding at request time.
pub fn routes(services: Arc<Services>) -> axum::Router {
    memory::routes(services.deps.memory.clone())
        .merge(services.wake.routes())
        .merge(ops::gateway_routes(services))
}

impl Services {
    pub fn wake(&self) -> &Arc<WakeService> {
        &self.wake
    }

    /// Take the same Ops used by the producers, with S2's file store and S0's live metrics source.
    pub fn bind_ops(
        &self,
        ops: Arc<Ops>,
        file_store: Arc<dyn SessionStore>,
        metrics_source: Arc<dyn MetricsSource>,
    ) -> Result<()> {
        let already_bound = || GatewayError::new(ErrorKind::Conflict, "services ops already bound");
        if self.operational.get().is_some() {
            return Err(already_bound());
        }
        if !ops.matches_dependencies(&self.deps.config, &self.deps.database) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "services and ops must share the config and main database ports",
            ));
        }
        let maintenance = Maintenance::new(ops.clone(), &self.deps, vec![file_store])?;
        self.operational
            .set(OperationalServices {
                ops,
                maintenance,
                metrics_source,
            })
            .map_err(|_| already_bound())
    }

    pub fn operational(&self) -> Result<&OperationalServices> {
        self.operational.get().ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "services ops dependencies are not bound",
            )
        })
    }

    /// Check admission readiness while S0 supervises both worker joins.
    /// Wake may settle in BASE degraded mode.
    pub async fn wait_ready(&self, stop: &CancellationToken) -> Result<()> {
        let operational = self.operational()?;
        let ready = async {
            tokio::try_join!(
                self.wake.wait_started(stop),
                operational.ops.audit.wait_ready(stop)
            )?;
            self.wake.check_running()?;
            operational.ops.audit.check_ready()
        };
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "services startup cancelled")),
            result = ready => result,
        }
    }
}

#[cfg(test)]
mod tests;
