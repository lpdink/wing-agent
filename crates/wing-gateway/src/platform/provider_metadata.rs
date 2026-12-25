use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};

use crate::{
    boundary::{
        ErrorKind, GatewayError, Result,
        config::{ConfigSnapshot, ProviderConfig},
    },
    config::{ActiveRuntime, Snapshot, public_url},
    provider::Provider,
};

type Residents = HashMap<String, Arc<ProviderConfig>>;
pub(super) type Published = Arc<std::sync::Mutex<Publications>>;

struct View {
    models: Weak<Snapshot>,
    configured: Residents,
    removed: Residents,
}

impl View {
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        self.configured
            .get(name)
            .or_else(|| self.removed.get(name))
            .cloned()
            .ok_or_else(|| {
                let detail = if name.is_empty() {
                    "provider name is required".into()
                } else {
                    format!("provider '{name}' not found")
                };
                GatewayError::new(ErrorKind::InvalidInput, detail)
            })
    }
}

pub(super) struct Publications {
    accepted: Arc<View>,
    by_generation: HashMap<u64, (Weak<Snapshot>, Arc<View>)>,
    pending: Option<(Arc<Snapshot>, Residents)>,
}

impl Publications {
    pub(super) fn new(snapshot: Arc<Snapshot>) -> Published {
        let accepted = Arc::new(View {
            models: Arc::downgrade(&snapshot),
            configured: catalog(&snapshot),
            removed: HashMap::new(),
        });
        Arc::new(std::sync::Mutex::new(Self {
            by_generation: HashMap::from([(
                snapshot.generation(),
                (Arc::downgrade(&snapshot), accepted.clone()),
            )]),
            accepted,
            pending: None,
        }))
    }

    pub(super) fn stage(&mut self, snapshot: Arc<Snapshot>) {
        let configured = catalog(&snapshot);
        self.pending = Some((snapshot, configured));
    }

    pub(super) fn publish(&mut self, accepted_generation: u64, provider: &Provider) {
        let Some((snapshot, configured)) = self.pending.take() else {
            return;
        };
        let generation = snapshot.generation();
        if generation == accepted_generation {
            let mut removed = self.accepted.removed.clone();
            removed.retain(|name, _| !configured.contains_key(name));
            for name in self.accepted.configured.keys() {
                if !configured.contains_key(name)
                    && let Ok(resident) = provider.runtime_config(name)
                {
                    removed.insert(name.clone(), public_config(resident));
                }
            }
            self.accepted = Arc::new(View {
                models: Arc::downgrade(&snapshot),
                configured,
                removed,
            });
        }
        self.by_generation
            .retain(|_, (model, _)| model.strong_count() != 0);
        self.by_generation.insert(
            generation,
            (Arc::downgrade(&snapshot), self.accepted.clone()),
        );
    }
}

fn catalog(snapshot: &Snapshot) -> Residents {
    snapshot.effective()["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry["name"].as_str()?;
            Some((
                name.to_owned(),
                public_config(snapshot.provider(name).expect("validated provider catalog")),
            ))
        })
        .collect()
}

struct ReadView {
    models: Arc<Snapshot>,
    providers: Arc<View>,
}

tokio::task_local! {
    static SESSION_INFO: ReadView;
}

pub(super) fn pinned_models() -> Option<Arc<dyn ConfigSnapshot>> {
    SESSION_INFO
        .try_with(|view| view.models.clone() as Arc<dyn ConfigSnapshot>)
        .ok()
}

pub(super) fn pinned_provider(name: &str) -> Option<Result<Arc<ProviderConfig>>> {
    SESSION_INFO
        .try_with(|view| view.providers.provider(name))
        .ok()
}

pub(super) async fn pin_info(
    State(publications): State<Published>,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() != "/api/session/info" {
        return next.run(request).await;
    }
    let view = request
        .extensions()
        .get::<ActiveRuntime>()
        .and_then(|runtime| {
            publications
                .lock()
                .unwrap()
                .by_generation
                .get(&runtime.snapshot.generation())
                .map(|(_, view)| view.clone())
        });
    let pinned = view.and_then(|providers| {
        // ActiveRuntime holds the last accepted Provider snapshot even when a draft was rejected.
        providers
            .models
            .upgrade()
            .map(|models| ReadView { models, providers })
    });
    match pinned {
        Some(view) => SESSION_INFO.scope(view, next.run(request)).await,
        None => super::gateway_error(GatewayError::new(
            ErrorKind::Unavailable,
            "session metadata publication is unavailable",
        )),
    }
}

pub(super) fn public_config(provider: Arc<ProviderConfig>) -> Arc<ProviderConfig> {
    let base_url = public_url(&provider.base_url);
    if base_url == provider.base_url {
        provider
    } else {
        Arc::new(ProviderConfig {
            extensions_from_catalog: false,
            name: provider.name.clone(),
            protocol: provider.protocol,
            base_url,
            api_key: provider.api_key.clone(),
            options: provider.options.clone(),
        })
    }
}
