use std::sync::{Arc, Weak};

use axum::{
    Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};

use super::ConfigService;
use crate::platform::{AccessMode, error_response};

tokio::task_local! {
    static REQUEST_ACCESS: (Weak<ConfigService>, AccessMode);
}

pub(super) fn request_access(service: &ConfigService) -> Option<AccessMode> {
    REQUEST_ACCESS
        .try_with(|(owner, access)| std::ptr::eq(owner.as_ptr(), service).then(|| access.clone()))
        .ok()
        .flatten()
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
    if let Some(active) = active {
        request.extensions_mut().insert(active.snapshot.clone());
        request.extensions_mut().insert(active);
    } else {
        request.extensions_mut().remove::<super::ActiveRuntime>();
        request.extensions_mut().remove::<Arc<super::Snapshot>>();
    }
    REQUEST_ACCESS
        .scope((owner, access), next.run(request))
        .await
}
