//! HTTP transport: the router, the request envelope and the shared context.

pub mod assets;
pub mod dispatch;
pub mod events;
pub mod guard;
pub mod upload;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderValue};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use serde::Serialize;
use serde_json::Value;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::state::AppState;
use assets::Assets;
use events::Bus;

/// Largest command payload. `save_tasks` / `save_runs_history` are capped at
/// 16 MB after serialization, so the request that carries one must fit.
const MAX_COMMAND_BODY: usize = 24 * 1024 * 1024;

/// Largest multipart upload. A key list is measured in kilobytes; this is a
/// backstop, not a target.
const MAX_UPLOAD_BODY: usize = 64 * 1024 * 1024;

pub struct Config {
    pub bind: SocketAddr,
    /// Values the `Host` header may take. Derived from `bind`.
    pub allowed_hosts: Vec<String>,
    /// Shared secret, if the operator set one.
    pub token: Option<String>,
    /// Random per-boot session value handed out in exchange for `token`.
    /// `None` when no token is configured, which disables the check entirely.
    pub session_id: Option<String>,
}

pub struct Ctx {
    pub state: Arc<AppState>,
    pub bus: Arc<Bus>,
    pub assets: Assets,
    pub cfg: Config,
}

/// Command errors travel as HTTP 200 with `ok: false`.
///
/// The shim turns `error` into a rejected promise, which is what `app.js`
/// already handles (it reads `e.message ?? e`). Reserving 4xx/5xx for transport
/// problems keeps a locked vault out of the browser's error console.
#[derive(Serialize)]
pub struct Envelope {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Envelope {
    pub fn ok(data: Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }
    pub fn err(error: String) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(error),
        }
    }
}

async fn api(State(ctx): State<Arc<Ctx>>, Path(cmd): Path<String>, body: Bytes) -> Json<Envelope> {
    let args: Value = if body.is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return Json(Envelope::err(format!("bad request body: {e}"))),
        }
    };

    let state = ctx.state.clone();
    // `tokio::spawn` detaches the work from the connection.
    //
    // Under Tauri a command future runs to completion no matter what the
    // webview does. In axum, a client disconnect drops the response future and
    // with it the handler — which would cancel `run_opensea_mint_cancellable`
    // mid-flight, possibly after some wallets had already broadcast. Closing
    // the tab, the laptop sleeping, or the tunnel dropping during a scheduled
    // sniper would silently abort the run. Detaching restores the desktop's
    // semantics: the run finishes, only the reply is lost. The UI recovers via
    // its `get_status` / `mint_running` polling and the `results/` export.
    match tokio::spawn(async move { dispatch::dispatch(state, &cmd, args).await }).await {
        Ok(Ok(data)) => Json(Envelope::ok(data)),
        Ok(Err(e)) => Json(Envelope::err(e)),
        Err(join) => Json(Envelope::err(format!("command failed: {join}"))),
    }
}

/// Matches the desktop CSP from `tauri.conf.json`, except that `connect-src`
/// becomes `'self'` — over HTTP there is no `ipc:` scheme, and this covers both
/// `fetch` and `EventSource`.
const CSP: &str = "default-src 'self'; connect-src 'self'; script-src 'self'; \
                   style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data: https://*.seadn.io https://i2c.seadn.io https://i2.seadn.io https://i.seadn.io https://*.openseauserdata.com https://openseauserdata.com https://static.opensea.io; \
                   font-src 'self' data:; object-src 'none'; base-uri 'self'; \
                   form-action 'self'; frame-ancestors 'none'";

pub fn router(ctx: Arc<Ctx>) -> Router {
    let api_routes = Router::new()
        .route("/api/{cmd}", post(api))
        .layer(DefaultBodyLimit::max(MAX_COMMAND_BODY));

    let upload_route = Router::new()
        .route("/api/upload", post(upload::upload))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BODY));

    Router::new()
        // Registered before the generic `/api/{cmd}` so the literal path wins.
        .merge(upload_route)
        .route("/api/events", get(events::stream))
        .merge(api_routes)
        // Everything else is a UI asset.
        .fallback(any(assets::serve))
        .layer(axum::middleware::from_fn_with_state(
            ctx.clone(),
            guard::guard,
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .with_state(ctx)
}
