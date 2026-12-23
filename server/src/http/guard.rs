//! Access control for a loopback service reached through an SSH tunnel.
//!
//! Ordered by actual risk, not by ceremony:
//!
//! 1. **Bind to loopback** (enforced in `main`), so the socket is only
//!    reachable by someone who already has SSH to the box.
//! 2. **`Host` header check** — the one that matters for a loopback service in
//!    a browser. Without it, *any* page the operator visits can DNS-rebind and
//!    `fetch("http://evil.rebind:7777/api/sweep_eth")` straight down the
//!    tunnel; the browser attaches cookies and the request looks local.
//! 3. **`X-Minter: 1` on `/api/*`** — the shim always sends it; a cross-site
//!    `<form>`, `<img>` or navigation cannot. Cheap CSRF closure.
//! 4. **Optional shared secret**, for the case where the port is exposed
//!    deliberately.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::http::Ctx;

/// Compare without leaking the match position through timing.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Host` must name the address we are actually serving.
///
/// A rebinding attacker controls the DNS name but not this header's value.
fn host_allowed(ctx: &Ctx, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        // HTTP/1.1 requires it; HTTP/2 synthesises it from :authority. Absent
        // means a handcrafted client, which is not the browser we serve.
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    ctx.cfg.allowed_hosts.iter().any(|h| h == &host)
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| k.trim() == name)
        .map(|(_, v)| v.trim())
}

pub const SESSION_COOKIE: &str = "minter_sess";

/// The event stream, which cannot carry the custom header.
const EVENTS_PATH: &str = "/api/events";

/// Must this request carry `X-Minter`?
///
/// Everything under `/api` must — except the SSE endpoint. `EventSource` has no
/// API for request headers at all, so requiring it there simply 403s the event
/// stream and the UI silently falls back to "nothing until the run finishes".
///
/// Exempting it is safe: it is a side-effect-free GET, a cross-origin
/// `EventSource` cannot *read* the response without CORS headers (we send
/// none), and the `Host` check above still blocks DNS rebinding.
fn needs_app_header(path: &str) -> bool {
    path.starts_with("/api") && path != EVENTS_PATH
}

pub async fn guard(
    State(ctx): State<Arc<Ctx>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let headers = req.headers().clone();
    let path = req.uri().path().to_string();
    let is_api = path.starts_with("/api");

    if !host_allowed(&ctx, &headers) {
        // Deliberately terse: an attacker's page learns nothing, and the
        // operator sees the reason in the journal, not the browser.
        return (
            StatusCode::MISDIRECTED_REQUEST,
            "Host header does not match the configured bind address",
        )
            .into_response();
    }

    if needs_app_header(&path) && headers.get("x-minter").is_none() {
        return (
            StatusCode::FORBIDDEN,
            "missing X-Minter header — this endpoint is only callable from the app",
        )
            .into_response();
    }

    // Token without a session_id is a misconfiguration: main.rs always pairs
    // them (token => random session_id). Failing closed here keeps auth on
    // even if the invariant is ever broken, instead of silently skipping it.
    if ctx.cfg.token.is_some() && ctx.cfg.session_id.is_none() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "server misconfigured: MINTER_TOKEN set without session_id",
        )
            .into_response();
    }

    if let (Some(token), Some(session)) = (ctx.cfg.token.as_deref(), ctx.cfg.session_id.as_deref())
    {
        // `GET /?t=<token>` exchanges the shared secret for a session cookie.
        // Handled here rather than as its own route so it cannot be ordered
        // ahead of, or behind, the check it is meant to satisfy.
        if !is_api {
            if let Some(supplied) = query_param(req.uri().query(), "t") {
                if ct_eq(&supplied, token) {
                    return (
                        StatusCode::SEE_OTHER,
                        [
                            (header::LOCATION, "/".to_string()),
                            (
                                header::SET_COOKIE,
                                format!(
                                    "{SESSION_COOKIE}={session}; HttpOnly; SameSite=Strict; \
                                     Path=/; Max-Age=86400{}",
                                    if ctx.cfg.bind.ip().is_loopback() {
                                        ""
                                    } else {
                                        "; Secure"
                                    }
                                ),
                            ),
                        ],
                    )
                        .into_response();
                }
                return (StatusCode::UNAUTHORIZED, "bad token").into_response();
            }
        }

        let ok = cookie_value(&headers, SESSION_COOKIE)
            .map(|got| ct_eq(got, session))
            .unwrap_or(false);
        if !ok {
            if is_api {
                return (StatusCode::UNAUTHORIZED, "not authenticated").into_response();
            }
            return (
                StatusCode::UNAUTHORIZED,
                "Open this page once with ?t=<MINTER_TOKEN> to authenticate.",
            )
                .into_response();
        }
    }

    next.run(req).await
}

/// Pull one key out of a raw query string, percent-decoding nothing: the token
/// is generated by us and is URL-safe base64.
fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    query?
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_only_identical_strings() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("", "a"));
        assert!(ct_eq("", ""));
    }

    #[test]
    fn cookie_value_picks_the_right_pair() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, "a=1; minter_sess=deadbeef; b=2".parse().unwrap());
        assert_eq!(cookie_value(&h, SESSION_COOKIE), Some("deadbeef"));
        assert_eq!(cookie_value(&h, "nope"), None);
    }

    #[test]
    fn cookie_value_handles_a_single_pair_and_no_header() {
        let mut h = HeaderMap::new();
        assert_eq!(cookie_value(&h, SESSION_COOKIE), None);
        h.insert(header::COOKIE, "minter_sess=xyz".parse().unwrap());
        assert_eq!(cookie_value(&h, SESSION_COOKIE), Some("xyz"));
    }

    #[test]
    fn the_event_stream_is_exempt_from_the_app_header() {
        // Regression: requiring X-Minter on /api/events 403s the SSE connection,
        // because EventSource cannot set request headers. The UI then shows no
        // live progress at all — rows only appear when the run finishes.
        assert!(!needs_app_header("/api/events"));

        // Everything else under /api still must carry it.
        assert!(needs_app_header("/api/get_status"));
        assert!(needs_app_header("/api/run_mint"));
        assert!(needs_app_header("/api/upload"));
        // Not a prefix match on "/api/events" — only the exact path is exempt.
        assert!(needs_app_header("/api/events_evil"));
        // Static assets were never covered.
        assert!(!needs_app_header("/"));
        assert!(!needs_app_header("/app.js"));
    }

    #[test]
    fn query_param_finds_the_token_and_ignores_others() {
        assert_eq!(query_param(Some("t=abc"), "t"), Some("abc".into()));
        assert_eq!(query_param(Some("x=1&t=abc&y=2"), "t"), Some("abc".into()));
        assert_eq!(query_param(Some("x=1"), "t"), None);
        assert_eq!(query_param(None, "t"), None);
    }
}
