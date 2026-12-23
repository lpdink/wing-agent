//! Upstream model transport and session cache accounting.

mod budget;
mod decode;
mod fingerprint;
mod ledger;
mod media;
mod transport;
mod wire;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Managed, Result, Shutdown,
    config::{ConfigSnapshot, ConfigSource},
    provider::{CacheLedger, ModelCall, ModelProvider, ModelRequest, StreamSnapshot},
    storage::Database,
};

use self::{
    decode::Progress,
    media::ImagePolicy,
    transport::{Call, Transport},
};

const MAX_REQUEST_BYTES: usize = 128 << 20;
const MAX_ACTIVE_CALLS: usize = 4096;
const MAX_PREPARATIONS: usize = 4;
const MAX_MEDIA_LOADS: usize = 4;
const REQUEST_BUDGET: usize = (512 << 20) / budget::UNIT;
const FRAME_CAPACITY: usize = 8;

pub fn new(config: Arc<dyn ConfigSource>) -> Result<Managed<dyn ModelProvider>> {
    let provider = Arc::new(Provider {
        config,
        pools: Mutex::new(None),
        stopping: CancellationToken::new(),
        workers: TaskTracker::new(),
        admission: Arc::new(Semaphore::new(MAX_ACTIVE_CALLS)),
        preparation: Arc::new(Semaphore::new(MAX_PREPARATIONS)),
        media_load: Arc::new(Semaphore::new(MAX_MEDIA_LOADS)),
        outgoing_bytes: Arc::new(Semaphore::new(REQUEST_BUDGET)),
        incoming_bytes: Arc::new(Semaphore::new(budget::RESPONSE_UNITS)),
    });
    Ok(Managed {
        port: provider.clone(),
        shutdown: provider,
    })
}

pub fn cache_ledger(db: Arc<dyn Database>) -> Arc<dyn CacheLedger> {
    Arc::new(ledger::Ledger(db))
}

struct Pools {
    snapshot: Weak<dyn ConfigSnapshot>,
    transports: HashMap<String, Arc<Transport>>,
}

struct Provider {
    config: Arc<dyn ConfigSource>,
    pools: Mutex<Option<Pools>>,
    stopping: CancellationToken,
    workers: TaskTracker,
    admission: Arc<Semaphore>,
    preparation: Arc<Semaphore>,
    media_load: Arc<Semaphore>,
    outgoing_bytes: Arc<Semaphore>,
    incoming_bytes: Arc<Semaphore>,
}

#[async_trait]
impl ModelProvider for Provider {
    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut registry = self.pools.lock().expect("provider pool lock");
        if self.stopping.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "model provider has shut down",
            ));
        }
        let slot = self.admission.clone().try_acquire_owned().map_err(|_| {
            GatewayError::new(ErrorKind::Overloaded, "model provider admission is full")
        })?;
        let snapshot = self.config.snapshot()?;
        let key = Arc::downgrade(&snapshot);
        if registry
            .as_ref()
            .is_none_or(|pools| !pools.snapshot.ptr_eq(&key))
        {
            *registry = Some(Pools {
                snapshot: key,
                transports: HashMap::new(),
            });
        }
        let pools = registry.as_mut().expect("current provider generation");
        let name = &request.model.provider_name;
        let effective = snapshot.effective();
        let policy = ImagePolicy::from_config(effective);
        let transport = if let Some(transport) = pools.transports.get(name) {
            transport.clone()
        } else {
            let config = snapshot.provider(name)?;
            let preset = effective
                .get("user_agent")
                .and_then(|config| config["preset"].as_str())
                .unwrap_or("qwen-code");
            let transport = Arc::new(Transport::new(config, preset)?);
            pools.transports.insert(name.clone(), transport.clone());
            transport
        };

        let progress = Arc::new(Progress::default());
        let worker_progress = progress.clone();
        let (sender, mut receiver) = mpsc::channel(FRAME_CAPACITY);
        let (settle, settled) = oneshot::channel();
        let service_stop = self.stopping.clone();
        let call_stop = cancel.child_token();
        let stream_stop = call_stop.clone().drop_guard();
        let preparation = self.preparation.clone();
        let media_load = self.media_load.clone();
        let outgoing_bytes = self.outgoing_bytes.clone();
        let incoming_bytes = self.incoming_bytes.clone();
        let tracker = self.workers.clone();
        self.workers.spawn(async move {
            let result = tokio::select! {
                biased;
                () = service_stop.cancelled() => Err(cancelled()),
                () = call_stop.cancelled() => Err(cancelled()),
                () = sender.closed() => Err(cancelled()),
                result = async {
                    let model = request.model.model_name.clone();
                    let streaming = request.stream;
                    let media_slot = if media::has_attachments(&request) {
                        Some(media_load.acquire_owned().await.expect("media loading remains open"))
                    } else { None };
                    let slots = media::load(&request, &transport.config, policy, &call_stop).await;
                    let prep_slot = preparation.clone().acquire_owned().await.expect("preparation remains open");
                    let build_transport = transport.clone();
                    let (payload, _body_slot) = tracker.spawn_blocking(move || {
                        let _prep_slot = prep_slot;
                        let _media_slot = media_slot;
                        build_transport.prepare()?;
                        let payload = wire::build(request, &build_transport.config, slots)?;
                        let units = payload.body.len().div_ceil(budget::UNIT) as u32;
                        let slot = outgoing_bytes.try_acquire_many_owned(units).map_err(|_| {
                            GatewayError::new(ErrorKind::Overloaded, "model provider request byte budget is full")
                        })?;
                        Ok::<_, GatewayError>((payload, slot))
                    }).await.map_err(|_| GatewayError::new(ErrorKind::Internal, "model request preparation task failed"))??;
                    transport.run(Call { progress: &worker_progress, frames: &sender, payload: &payload, model: &model, streaming, tracker: &tracker, preparation: &preparation, incoming_bytes: &incoming_bytes }).await
                } => result,
            };
            call_stop.cancel();
            worker_progress.seal();
            drop(slot);
            drop(sender);
            let _ = settle.send(result);
        });
        let frames = async_stream::stream! {
            let _stream_stop = stream_stop;
            while let Some(frame) = receiver.recv().await {
                yield Ok(frame.frame);
            }
            match settled.await {
                Ok(Ok(())) => (),
                Ok(Err(error)) => yield Err(error),
                Err(_) => yield Err(GatewayError::new(ErrorKind::Internal, "model provider task stopped before settling the call")),
            }
        };
        Ok(ModelCall {
            frames: Box::pin(frames),
            progress,
        })
    }
}

/// Cancels a call and returns the sealed snapshot after its producer has settled.
/// Pass the call's own token and consume this from the same owner as its frames.
pub async fn interrupt_snapshot(
    call: &mut ModelCall,
    token: &CancellationToken,
) -> Result<StreamSnapshot> {
    token.cancel();
    while let Some(frame) = call.frames.next().await {
        if let Err(error) = frame
            && error.kind != ErrorKind::Cancelled
        {
            return Err(error);
        }
    }
    Ok(call.progress.snapshot())
}

/// Identifies an orderly upstream EOF without an authoritative generation result.
pub fn is_incomplete_generation(error: &GatewayError) -> bool {
    error
        .source
        .as_ref()
        .is_some_and(|source| source.is::<transport::IncompleteGeneration>())
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "model provider call cancelled")
}

#[async_trait]
impl Shutdown for Provider {
    async fn shutdown(&self) -> Result<()> {
        {
            let mut registry = self.pools.lock().expect("provider pool lock");
            self.stopping.cancel();
            *registry = None;
            self.workers.close();
        }
        self.workers.wait().await;
        Ok(())
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stopping.cancel();
    }
}

#[cfg(test)]
mod tests;
