use std::{
    future::Future,
    sync::{Arc, Weak},
};

use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};

use super::{ConfigService, Snapshot};
use crate::platform::{AccessMode, error_response};

#[derive(Clone)]
struct Publication {
    owner: Weak<ConfigService>,
    access: AccessMode,
    snapshot: Option<Arc<Snapshot>>,
}

tokio::task_local! {
    static REQUEST: Publication;
}

fn pinned<T>(service: &ConfigService, project: impl FnOnce(&Publication) -> T) -> Option<T> {
    REQUEST
        .try_with(|publication| {
            std::ptr::eq(publication.owner.as_ptr(), service).then(|| project(publication))
        })
        .ok()
        .flatten()
}

pub(super) fn request_access(service: &ConfigService) -> Option<AccessMode> {
    pinned(service, |publication| publication.access.clone())
}

pub(super) fn request_snapshot(service: &ConfigService) -> Option<Arc<Snapshot>> {
    pinned(service, |publication| publication.snapshot.clone()).flatten()
}

pub(crate) fn inherit_request<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let publication = REQUEST.try_with(Clone::clone).ok();
    async move {
        match publication {
            Some(publication) => REQUEST.scope(publication, work).await,
            None => work.await,
        }
    }
}

impl ConfigService {
    /// Wrap the platform router before its HTTP and WS policy layers run. Dispatch using the
    /// attached `ActiveRuntime` and wire both policy entry points through `access_mode`.
    pub fn pin_transport(self: &Arc<Self>, platform: Router) -> Router {
        platform.layer(middleware::from_fn_with_state(Arc::downgrade(self), pin))
    }
}

async fn pin(
    State(owner): State<Weak<ConfigService>>,
    mut request: Request,
    next: Next,
) -> Response {
    let publication = owner.upgrade().map(|service| service.transport_view());
    let Some(Ok((access, active))) = publication else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            Some("Gateway policy unavailable"),
        );
    };
    let snapshot = active.as_ref().map(|active| active.snapshot.clone());
    if let Some(active) = active {
        request.extensions_mut().insert(active.snapshot.clone());
        request.extensions_mut().insert(active);
    } else {
        request.extensions_mut().remove::<super::ActiveRuntime>();
        request.extensions_mut().remove::<Arc<super::Snapshot>>();
    }
    REQUEST
        .scope(
            Publication {
                owner,
                access,
                snapshot,
            },
            next.run(request),
        )
        .await
}
