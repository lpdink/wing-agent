use axum::{Router, http::header, response::Html, routing::get};

// Produced by the BASE FastAPI routes in setup mode, with no lifespan or external services.
const OPENAPI: &str = include_str!("diagnostics/base-openapi.json");
const DOCS: &str = include_str!("diagnostics/base-docs.html");
const REDOC: &str = include_str!("diagnostics/base-redoc.html");

pub(super) fn routes() -> Router {
    Router::new()
        .route(
            "/openapi.json",
            get(|| async { ([(header::CONTENT_TYPE, "application/json")], OPENAPI) }),
        )
        .route("/docs", get(|| async { Html(DOCS) }))
        .route("/redoc", get(|| async { Html(REDOC) }))
}
