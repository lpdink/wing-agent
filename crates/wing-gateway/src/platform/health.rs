use std::time::Instant;

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::get,
};
use serde::Serialize;

#[derive(Serialize)]
struct Health {
    service: &'static str,
    status: &'static str,
    version: &'static str,
    commit: Option<&'static str>,
    uptime: u64,
}

pub fn health_router() -> Router {
    health_router_since(Instant::now())
}

pub(super) fn health_router_since(started: Instant) -> Router {
    Router::new()
        .route(
            "/api/health",
            get(health)
                .head(method_not_allowed)
                .fallback(method_not_allowed),
        )
        .route("/api/health/", axum::routing::any(canonical_health))
        .fallback(super::error::not_found)
        .with_state(started)
}

pub(super) fn build_version() -> &'static str {
    option_env!("WING_BUILD_VERSION")
        .filter(|version| !version.is_empty())
        .unwrap_or(match env!("CARGO_PKG_VERSION") {
            "0.0.0" => "dev",
            version => version,
        })
}

pub(super) fn build_commit() -> Option<&'static str> {
    option_env!("WING_COMMIT_HASH").filter(|commit| !commit.is_empty())
}

async fn health(State(started): State<Instant>) -> Json<Health> {
    Json(Health {
        service: "wing-gateway",
        status: "ok",
        version: build_version(),
        commit: build_commit(),
        uptime: started.elapsed().as_secs(),
    })
}

async fn method_not_allowed() -> impl IntoResponse {
    (
        [(header::ALLOW, "GET")],
        super::error::method_not_allowed().await,
    )
}

async fn canonical_health(
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let mut location = String::new();
    let authority = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(|host| host.parse::<axum::http::uri::Authority>().ok())
        .filter(|host| !host.as_str().contains('@'));
    if let Some(host) = authority.as_ref().or_else(|| uri.authority()) {
        let scheme = uri
            .scheme_str()
            .filter(|scheme| *scheme == "https")
            .unwrap_or("http");
        location.push_str(scheme);
        location.push_str("://");
        location.push_str(host.as_str());
    }
    location.push_str("/api/health");
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, location)],
    )
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request, response::Response};
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    async fn request(method: &str, path: &str) -> Response {
        health_router()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn body_json(response: Response) -> Value {
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    #[tokio::test]
    async fn health_serializes_all_base_fields() {
        let response = request("GET", "/api/health").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        let payload = body_json(response).await;
        assert_eq!(payload.as_object().unwrap().len(), 5);
        assert_eq!(payload["service"], "wing-gateway");
        assert_eq!(payload["status"], "ok");
        assert!(!payload["version"].as_str().unwrap().is_empty());
        let commit = payload.get("commit").unwrap();
        assert!(commit.is_null() || commit.is_string());
        assert!(payload["uptime"].is_u64());

        let started = Instant::now() - std::time::Duration::from_secs(2);
        assert!(health(State(started)).await.0.uptime >= 2);
    }

    #[tokio::test]
    async fn unsupported_methods_and_absent_routes_are_visible() {
        let response = request("POST", "/api/health").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET");
        assert_eq!(body_json(response).await["error"], "method_not_allowed");

        let response = request("HEAD", "/api/health").await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()[header::ALLOW], "GET");
        assert!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .is_empty()
        );

        let response = request("POST", "/api/session/create").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body_json(response).await["error"], "not_found");
    }
}
