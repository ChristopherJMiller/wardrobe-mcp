//! The HTTP surface: `/healthz` and `/metrics` (no auth), and `/mcp` (token required).

use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio_util::sync::CancellationToken;

use crate::auth::{require_token, Verifier};
use crate::server::{App, WardrobeServer};

async fn healthz() -> &'static str {
    "ok\n"
}

async fn metrics(State(app): State<Arc<App>>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        app.saver.metrics.render(),
    )
}

/// Build the router. `allowed_hosts` empty means any `Host` header is accepted (every MCP request
/// needs a valid token regardless). `max_request_bytes` replaces rmcp's 4 MiB cap on an MCP
/// request body, which base64 images can pass; the body is read only after the token is checked.
pub fn router(
    app: Arc<App>,
    verifier: Arc<Verifier>,
    allowed_hosts: &[String],
    max_request_bytes: usize,
    cancel: CancellationToken,
) -> Router {
    let mut cfg = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_sse_keep_alive(None)
        .with_max_request_body_bytes(max_request_bytes)
        .with_cancellation_token(cancel);
    cfg = if allowed_hosts.is_empty() {
        cfg.disable_allowed_hosts()
    } else {
        cfg.with_allowed_hosts(allowed_hosts.iter().cloned())
    };
    let factory_app = app.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(WardrobeServer::new(factory_app.clone())),
        Arc::new(NeverSessionManager::default()),
        cfg,
    );
    let protected = Router::new()
        .route_service("/mcp", mcp)
        .layer(axum::middleware::from_fn_with_state(verifier, require_token));
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .with_state(app)
        .merge(protected)
}
