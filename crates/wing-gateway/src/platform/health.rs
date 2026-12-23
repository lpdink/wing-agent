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

#[derive(Serialize)]
struct RouteError {
    error: &'static str,
    detail: &'static str,
}

pub fn health_router() -> Router {
    Router::new()
        .route(
            "/api/health",
            get(health)
                .head(method_not_allowed)
                .fallback(method_not_allowed),
        )
        .fallback(not_found)
        .with_state(Instant::now())
}

async fn health(State(started): State<Instant>) -> Json<Health> {
    let version = option_env!("WING_BUILD_VERSION")
        .filter(|version| !version.is_empty())
        .unwrap_or(match env!("CARGO_PKG_VERSION") {
            "0.0.0" => "dev",
            version => version,
        });
    Json(Health {
        service: "wing-gateway",
        status: "ok",
        version,
        commit: option_env!("WING_COMMIT_HASH").filter(|commit| !commit.is_empty()),
        uptime: started.elapsed().as_secs(),
    })
}

async fn method_not_allowed() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET")],
        Json(RouteError {
            error: "method_not_allowed",
            detail: "Method Not Allowed",
        }),
    )
}

async fn not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(RouteError {
            error: "not_found",
            detail: "Not Found",
        }),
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
