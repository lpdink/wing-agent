//! Upstream model transport and session cache accounting.

mod decode;
mod fingerprint;
mod ledger;
mod media;
mod observe;
mod pool;
pub(crate) mod token_count;
mod tool_json;
mod transport;
mod wire;

use std::{
    io,
    sync::{Arc, Mutex},
    time::Instant,
};

use async_trait::async_trait;
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio_util::task::TaskTracker;
use tracing::{Instrument, instrument::WithSubscriber};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Managed, Result, Shutdown,
    config::{ConfigSnapshot, ConfigSource, ModelBinding, ProviderConfig},
    provider::{CacheLedger, ModelCall, ModelLease, ModelProvider, ModelRequest, StreamSnapshot},
    storage::Database,
};

use crate::platform::blocking;

use self::{
    decode::Progress,
    media::{ImagePolicy, MediaPlan},
    observe::Observation,
    pool::Registry,
    transport::{Call, Transport},
};

pub use crate::boundary::provider::{
    FailureClass, ProviderCall, ProviderFrame, RetryDelivery, RetryNotice, RetryPolicy,
};
pub(crate) use observe::observe_generation;
pub use observe::{CallIdentity, CallObservation, ProviderObserver};
pub use pool::PreparedReload;

pub fn new(config: Arc<dyn ConfigSource>) -> Result<Managed<dyn ModelProvider>> {
    let mut registry = Registry::default();
    registry.current = config.snapshot().ok();
    Ok(Arc::new(Provider::make(Some(config), registry, None)).managed())
}

/// Pins the runtime to an explicitly published configuration generation.
pub fn new_with_admin(
    initial: Arc<dyn ConfigSnapshot>,
    generation: u64,
    observer: Option<Arc<dyn ProviderObserver>>,
) -> Arc<Provider> {
    Arc::new(Provider::make(
        None,
        Registry::new(initial, generation),
        observer,
    ))
}

pub fn cache_ledger(db: Arc<dyn Database>) -> Arc<dyn CacheLedger> {
    Arc::new(ledger::Ledger::new(db))
}

/// Safe metadata for an installed routing choice, suitable for the public session projection.
#[derive(Clone, Debug)]
pub struct ProviderView {
    pub base_url: String,
    pub generation: Option<u64>,
    pub retry_policy: RetryPolicy,
    pub protocol: crate::boundary::config::ProviderProtocol,
    pub reasoning_effort: Option<String>,
}

pub struct ProviderLease {
    owner: Arc<Provider>,
    model: ModelBinding,
    selected: SelectedTransport,
}

#[derive(Clone)]
struct SelectedTransport {
    transport: Arc<Transport>,
    images: ImagePolicy,
}

/// Checks the same HTTP transport construction used by prepared reloads. No network request is sent.
pub async fn validate_transport(config: Arc<ProviderConfig>, preset: &str) -> Result<()> {
    let preset = preset.to_owned();
    blocking::spawn((), move || {
        Transport::prepared(config, &preset, None).map(drop)
    })
    .await
    .map_err(|error| worker_failed("provider validation task failed", error))?
}

impl ProviderLease {
    pub fn model(&self) -> &ModelBinding {
        &self.model
    }

    pub fn view(&self) -> ProviderView {
        provider_view(&self.selected.transport)
    }

    pub async fn generate_observed(
        &self,
        mut request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        if request.model.provider_name != self.model.provider_name
            || request.model.model_name != self.model.model_name
        {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "model request does not match its provider lease",
            ));
        }
        request.model = self.model.clone();
        self.owner
            .generate_call(
                request,
                request_id,
                cancel,
                true,
                Some(self.selected.clone()),
            )
            .await
    }
}

#[async_trait]
impl ModelLease for ProviderLease {
    fn model(&self) -> &ModelBinding {
        self.model()
    }

    fn retry_policy(&self) -> Option<RetryPolicy> {
        Some(self.selected.transport.retry_policy.clone())
    }

    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        ProviderLease::generate_observed(self, request, request_id, cancel).await
    }
}

fn provider_view(transport: &Transport) -> ProviderView {
    let mut url = reqwest::Url::parse(&transport.config.base_url).expect("validated provider URL");
    url.set_query(None);
    url.set_fragment(None);
    ProviderView {
        base_url: url.into(),
        generation: transport.generation,
        retry_policy: transport.retry_policy.clone(),
        protocol: transport.config.protocol,
        reasoning_effort: transport
            .config
            .options
            .get("reasoning_effort")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    }
}

pub struct Provider {
    source: Option<Arc<dyn ConfigSource>>,
    registry: Arc<Mutex<Registry>>,
    observer: Option<Arc<dyn ProviderObserver>>,
    stopping: CancellationToken,
    workers: TaskTracker,
}

impl Provider {
    fn make(
        source: Option<Arc<dyn ConfigSource>>,
        registry: Registry,
        observer: Option<Arc<dyn ProviderObserver>>,
    ) -> Self {
        Self {
            source,
            registry: Arc::new(Mutex::new(registry)),
            observer,
            stopping: CancellationToken::new(),
            workers: TaskTracker::new(),
        }
    }

    pub fn managed(self: &Arc<Self>) -> Managed<dyn ModelProvider> {
        Managed {
            port: self.clone(),
            shutdown: self.clone(),
        }
    }

    /// Resolves an already installed session binding against one accepted pool cut.
    pub async fn lease_model(
        self: &Arc<Self>,
        installed: &ModelBinding,
        cancel: &CancellationToken,
    ) -> Result<ProviderLease> {
        self.follow_source(cancel).await?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut registry = self.registry.lock().expect("provider pool lock");
        self.check_open()?;
        let snapshot = registry
            .current
            .as_ref()
            .expect("initialized provider configuration");
        let model = installed.model_id.as_deref().and_then(|id| {
            snapshot
                .model(id)
                .ok()
                .filter(|resolved| resolved.provider_name == installed.provider_name)
        });
        let selected = registry.transport(&installed.provider_name)?;
        let model = model
            .or_else(|| {
                installed
                    .model_id
                    .as_deref()
                    .and_then(|id| crate::config::provider_model(&selected.transport.config, id))
            })
            .unwrap_or_else(|| installed.clone());
        Ok(ProviderLease {
            owner: self.clone(),
            model,
            selected,
        })
    }

    /// Projects a known pool name, including one that was removed from the latest directory.
    pub fn provider_view(&self, name: &str) -> Result<ProviderView> {
        let registry = self.registry.lock().expect("provider pool lock");
        self.check_open()?;
        if registry.current.is_none() {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "provider configuration is unavailable",
            ));
        }
        registry.view(name)
    }

    /// The stream carries retry notices in order with ordinary frames.
    pub async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        self.generate_call(request, request_id, cancel, true, None)
            .await
    }

    async fn generate_call(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
        acknowledge_retry: bool,
        selected: Option<SelectedTransport>,
    ) -> Result<ProviderCall> {
        let started = Instant::now();
        let evidence = observe::take_generation_evidence();
        let identity = CallIdentity {
            provider: request.model.provider_name.clone(),
            model: request.model.model_name.clone(),
            session_id: request.session_id.clone(),
            request_id,
            main: request.tail.is_none(),
        };
        let observer = self.observer.clone();
        let observation = Observation {
            observer: observer.as_deref(),
            identity: &identity,
            started,
        };
        if let Err(error) = self.prepare_call(&cancel, selected.is_none()).await {
            observation.failed(&error);
            return Err(error);
        }
        let mut registry = self.registry.lock().expect("provider pool lock");
        let resolved = self.check_open().and_then(|()| {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            let SelectedTransport {
                images: policy,
                transport,
            } = match selected {
                Some(selected) => selected,
                None => registry.transport(&identity.provider)?,
            };
            let inflight = registry.admit(self.registry.clone(), identity.provider.clone());
            Ok((policy, transport, inflight))
        });
        let (policy, transport, inflight) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => {
                drop(registry);
                observation.failed(&error);
                return Err(error);
            }
        };
        let progress = Arc::new(Progress::default());
        let worker_progress = progress.clone();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let (settle, settled) = oneshot::channel();
        let service_stop = self.stopping.clone();
        let call_stop = cancel.child_token();
        let stream_stop = call_stop.clone().drop_guard();
        let tracker = self.workers.clone();
        let parent = tracing::Span::current();
        let span = if let Some(session) = &identity.session_id {
            tracing::info_span!(parent: &parent, "wing_session", session_id = session.as_str(), request_id = identity.request_id.as_deref().unwrap_or_default())
        } else {
            parent
        };
        self.workers.spawn(async move {
            let observation = Observation { observer:observer.as_deref(), identity:&identity, started };
            let result = tokio::select! {
                biased;
                () = service_stop.cancelled() => Err(cancelled()),
                () = call_stop.cancelled() => Err(cancelled()),
                () = sender.closed() => Err(cancelled()),
                result = async {
                    let streaming = request.stream;
                    let build_transport = transport.clone();
                    let (request, plan) = blocking::spawn(tracker.token(), move || {
                        let plan = MediaPlan::new(&request, &build_transport, policy);
                        (request, plan)
                    }).await.map_err(|error| worker_failed("model request preflight task failed", error))?;
                    let slots = media::load(&request, plan, &call_stop).await;
                    let build_transport = transport.clone();
                    let payload = blocking::spawn(tracker.token(), move || {
                        build_transport.prepare()?;
                        wire::build(request, &build_transport.config, slots)
                    }).await.map_err(|error| worker_failed("model request preparation task failed", error))??;
                    worker_progress.1.get_or_init(|| payload.parts.clone());
                    transport.run(Call { progress: &worker_progress, frames: &sender, payload: &payload, streaming, tracker: &tracker, observation: &observation, acknowledge_retry }).await
                } => result,
            };
            call_stop.cancel();
            worker_progress.seal();
            drop(inflight);
            let terminal = match result {
                Ok((completed, facts)) => {
                    if let Some(evidence) = evidence {
                        let _ = evidence.set(facts);
                    }
                    Ok(completed.publish(&observation))
                }
                Err(error) => {
                    observation.failed(&error);
                    Err(error)
                }
            };
            drop(sender);
            let _ = settle.send(terminal);
        }.instrument(span).with_current_subscriber());
        drop(registry);
        let frames = async_stream::stream! {
            let _stream_stop = stream_stop;
            while let Some(frame) = receiver.recv().await {
                yield Ok(frame.frame);
                if let Some(resume) = frame.resume {
                    let _ = resume.send(());
                }
            }
            match settled.await {
                Ok(Ok(completed)) => yield Ok(completed),
                Ok(Err(error)) => yield Err(error),
                Err(_) => yield Err(GatewayError::new(ErrorKind::Internal, "model provider task stopped before settling the call")),
            }
        };
        Ok(ProviderCall {
            frames: Box::pin(frames),
            progress,
        })
    }

    async fn prepare_call(&self, cancel: &CancellationToken, follow: bool) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        self.check_open()?;
        if follow {
            self.follow_source(cancel).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl ModelProvider for Provider {
    async fn prepare_model(
        self: Arc<Self>,
        installed: &ModelBinding,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn ModelLease>> {
        Ok(Arc::new(self.lease_model(installed, cancel).await?))
    }

    async fn generate(
        &self,
        request: ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.generate_model_frames(request, None, cancel).await
    }

    async fn generate_for_request(
        &self,
        request: ModelRequest,
        request_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.generate_model_frames(request, request_id.map(str::to_owned), cancel)
            .await
    }

    async fn generate_observed(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ProviderCall> {
        Provider::generate_observed(self, request, request_id, cancel).await
    }

    async fn generation_retry_policy(
        &self,
        configured: &crate::boundary::config::ProviderConfig,
        cancel: &CancellationToken,
    ) -> Result<RetryPolicy> {
        self.follow_source(cancel).await?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        self.retry_policy(&configured.name)
    }
}

impl Provider {
    async fn generate_model_frames(
        &self,
        request: ModelRequest,
        request_id: Option<String>,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        let ProviderCall { frames, progress } = self
            .generate_call(request, request_id, cancel, false, None)
            .await?;
        let frames = frames.filter_map(|frame| {
            std::future::ready(match frame {
                Ok(ProviderFrame::Model(frame)) => Some(Ok(frame)),
                Ok(ProviderFrame::Retry(_)) => None,
                Err(error) => Some(Err(error)),
            })
        });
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

/// Identifies a protocol error explicitly reporting an exhausted context window.
pub fn is_context_overflow(error: &GatewayError) -> bool {
    error
        .source
        .as_ref()
        .is_some_and(|source| source.is::<transport::ContextOverflow>())
}

fn worker_failed(detail: &'static str, error: io::Error) -> GatewayError {
    let mut failure = GatewayError::new(ErrorKind::Internal, detail);
    failure.source = Some(error.into());
    failure
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "model provider call cancelled")
}

#[async_trait]
impl Shutdown for Provider {
    async fn shutdown(&self) -> Result<()> {
        let transports = {
            let mut registry = self.registry.lock().expect("provider pool lock");
            self.stopping.cancel();
            self.workers.close();
            registry.stop()
        };
        drop(transports);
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
