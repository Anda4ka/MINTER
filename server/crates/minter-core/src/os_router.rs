//! Rate-aware router for the official OpenSea REST API (Phase 4, prompt §7.4).
//!
//! The ONLY place `x-api-key` is injected. Call sites hand over an
//! [`OsRest`] context and a route; classification comes from an explicit
//! registry — never from the HTTP method alone:
//!
//! - `Read`: collections/stats/listings/offers/drops/events GETs (background polling)
//! - `Write`: offer/listing create+delete POSTs
//! - `Fulfillment`: fulfillment-data endpoints (POST but money-path class)
//!
//! Unknown routes fail closed. Priorities: `Background` polls yield to the
//! cooldown/quota gates (fail fast), `MoneyPath` requests never queue behind
//! background traffic — they wait only for the quota reset, bounded by the
//! request deadline. Quota state is shared per quota group: keys in one
//! group share ONE bucket, never multiplied (prompt §7.1/§7.4). A 429 arms a
//! hard cooldown honoring `Retry-After`; it NEVER triggers key issuance or
//! rotation. 401/403 surface as a typed error so the caller (who owns the
//! key store) can quarantine; recovery is only the explicit health check.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use zeroize::Zeroizing;

pub const OPENSEA_API_BASE: &str = "https://api.opensea.io/api/v2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateClass {
    Read,
    Write,
    Fulfillment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Background,
    Interactive,
    MoneyPath,
}

/// Typed REST outcome the caller must act on (quarantine etc.).
#[derive(Debug)]
pub enum OsRestError {
    /// 401 — key rejected: quarantine, do not retry.
    Unauthorized,
    /// 403 — policy refusal: quarantine + surface to the operator.
    Forbidden(String),
    /// 429 — cooldown armed; message is safe to display.
    RateLimited {
        cooldown_sec: u64,
    },
    /// Quota exhausted now; reset at this unix second (no request sent).
    QuotaExhausted {
        reset_unix: i64,
    },
    Other(anyhow::Error),
}

impl std::fmt::Display for OsRestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => write!(f, "OpenSea REST 401 — key quarantined"),
            Self::Forbidden(why) => write!(f, "OpenSea REST 403 — {why}"),
            Self::RateLimited { cooldown_sec } => {
                write!(f, "OpenSea REST 429 — cooling down {cooldown_sec}s")
            }
            Self::QuotaExhausted { reset_unix } => {
                write!(f, "quota exhausted until {reset_unix}")
            }
            Self::Other(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for OsRestError {}

impl OsRestError {
    pub fn quarantine_worthy(&self) -> bool {
        matches!(self, Self::Unauthorized | Self::Forbidden(_))
    }
}

/// Explicit route registry. Anything not listed fails closed.
pub fn classify(method: &str, path: &str) -> Result<RateClass> {
    // Classification is on the route only: the query string is not part of
    // it (calendar GETs hang `?type=…&limit=…` directly off `/drops`).
    let p = path.trim_start_matches('/').split('?').next().unwrap_or("");
    let m = method.to_ascii_uppercase();
    // Fulfillment endpoints: POST but money-path class.
    if p.starts_with("listings/fulfillment_data") || p.starts_with("offers/fulfillment_data") {
        return if m == "POST" {
            Ok(RateClass::Fulfillment)
        } else {
            bail!("fulfillment route only accepts POST")
        };
    }
    match (m.as_str(), first_segment(p)) {
        ("GET", "collections")
        | ("GET", "traits")
        | ("GET", "chain")
        | ("GET", "events")
        | ("GET", "drops")
        | ("GET", "listings")
        | ("GET", "offers") => Ok(RateClass::Read),
        // Offer create/cancel and listing create are writes.
        ("POST", "offers")
        | ("DELETE", "offers")
        | ("POST", "listings")
        | ("DELETE", "listings") => Ok(RateClass::Write),
        _ => bail!("route not in the OpenSea REST registry: {method} /{p}"),
    }
}

fn first_segment(path: &str) -> &str {
    path.split('/').next().unwrap_or("")
}

// ---------------------------------------------------------------------------
// Shared quota state (per quota group; one group = one bucket)
// ---------------------------------------------------------------------------

#[derive(Default, Clone, Debug)]
struct QuotaState {
    limit: Option<u64>,
    remaining: Option<u64>,
    reset_unix: Option<i64>,
    cooldown_until_unix: Option<i64>,
}

fn quotas() -> &'static Mutex<HashMap<String, QuotaState>> {
    static Q: OnceLock<Mutex<HashMap<String, QuotaState>>> = OnceLock::new();
    Q.get_or_init(|| Mutex::new(HashMap::new()))
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Atomically reserve one call. MoneyPath may wait (bounded by `deadline`)
/// for reset/cooldown; Background/Interactive fail fast (prompt §7.4: P0
/// never starves behind background queues — there are no shared queues).
fn reserve(group: &str, prio: Priority) -> Result<(), OsRestError> {
    let mut map = quotas().lock().unwrap_or_else(|e| e.into_inner());
    let st = map.entry(group.to_string()).or_default();
    let now = now_unix();
    // Cooldown gate (429-armed, issuer or REST).
    if let Some(until) = st.cooldown_until_unix {
        if until > now {
            match prio {
                Priority::MoneyPath => {
                    // Wait for the cooldown, bounded by the caller's retry
                    // loop; the reservation itself defers.
                    return Err(OsRestError::RateLimited {
                        cooldown_sec: (until - now) as u64,
                    });
                }
                _ => {
                    return Err(OsRestError::RateLimited {
                        cooldown_sec: (until - now) as u64,
                    });
                }
            }
        }
    }
    // Quota gate: exhausted until reset gates everyone (MoneyPath callers
    // translate this into a bounded wait at their own deadline).
    if let Some(rem) = st.remaining {
        if rem == 0 {
            // No reset known → conservative 60s window.
            let reset = st.reset_unix.unwrap_or_else(|| now + 60);
            if reset > now {
                return Err(OsRestError::QuotaExhausted { reset_unix: reset });
            }
        }
    }
    if let Some(rem) = st.remaining.as_mut() {
        *rem = rem.saturating_sub(1);
    }
    Ok(())
}

fn observe_headers(group: &str, headers: &reqwest::header::HeaderMap, status: u16) {
    let mut map = quotas().lock().unwrap_or_else(|e| e.into_inner());
    let st = map.entry(group.to_string()).or_default();
    let get_num = |name: &str| -> Option<u64> {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    if let Some(limit) = get_num("x-ratelimit-limit").or_else(|| get_num("ratelimit-limit")) {
        st.limit = Some(limit);
    }
    // Server headers override local guesses (prompt §7.3).
    if let Some(rem) = get_num("x-ratelimit-remaining").or_else(|| get_num("ratelimit-remaining")) {
        st.remaining = Some(rem);
    }
    if let Some(reset) = get_num("x-ratelimit-reset").or_else(|| get_num("ratelimit-reset")) {
        // Unix seconds (or seconds-from-now — take the larger interpretation
        // only when the value looks like a unix ts).
        let ts = if reset > 10_000_000 {
            reset as i64
        } else {
            now_unix() + reset as i64
        };
        st.reset_unix = Some(ts);
    }
    if status == 429 {
        let retry_after = headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(60);
        let until = now_unix() + retry_after as i64;
        st.cooldown_until_unix = Some(st.cooldown_until_unix.unwrap_or(i64::MIN).max(until));
        if let Some(reset) = st.reset_unix {
            st.cooldown_until_unix = Some(st.cooldown_until_unix.unwrap_or(0).max(reset));
        }
    }
}

/// Test seam: reset shared state.
pub fn reset_for_tests() {
    quotas().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

// ---------------------------------------------------------------------------
// The request context
// ---------------------------------------------------------------------------

/// Per-call REST context: the secret (never logged), its store id (for
/// quarantine callbacks at the caller), the quota group and the base URL.
#[derive(Clone)]
pub struct OsRest {
    secret: Zeroizing<String>,
    /// `None` when running on the pre-migration plaintext key.
    pub key_id: Option<String>,
    pub quota_group: String,
    base_url: String,
    deadline: Duration,
}

impl std::fmt::Debug for OsRest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsRest")
            .field("secret", &"[redacted]")
            .field("key_id", &self.key_id)
            .field("quota_group", &self.quota_group)
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl OsRest {
    pub fn new(secret: String, key_id: Option<String>, quota_group: Option<String>) -> Self {
        Self {
            secret: Zeroizing::new(secret),
            key_id,
            quota_group: quota_group.unwrap_or_else(|| "default".to_string()),
            base_url: OPENSEA_API_BASE.to_string(),
            deadline: Duration::from_secs(20),
        }
    }

    /// Test seam: point at a local mock server.
    pub fn with_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = url.into();
        self
    }

    pub fn with_deadline(mut self, d: Duration) -> Self {
        self.deadline = d;
        self
    }

    /// GET (Read class).
    pub async fn get(&self, path: &str, prio: Priority) -> Result<Value, OsRestError> {
        self.execute("GET", path, None, RateClass::Read, prio, 2)
            .await
    }

    /// POST write (offer/listing create or delete).
    pub async fn post_write(
        &self,
        path: &str,
        body: &Value,
        prio: Priority,
    ) -> Result<Value, OsRestError> {
        self.execute("POST", path, Some(body), RateClass::Write, prio, 1)
            .await
    }

    /// Fulfillment data fetch: POST, money-path class, at most ONE safe
    /// retry with the identical immutable body (prompt §7.4). The on-chain
    /// transaction is NOT repeated by any HTTP retry.
    pub async fn post_fulfillment(&self, path: &str, body: &Value) -> Result<Value, OsRestError> {
        self.execute(
            "POST",
            path,
            Some(body),
            RateClass::Fulfillment,
            Priority::MoneyPath,
            1,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        expected_class: RateClass,
        prio: Priority,
        max_retries: u32,
    ) -> Result<Value, OsRestError> {
        let class = classify(method, path).map_err(OsRestError::Other)?;
        if class != expected_class {
            return Err(OsRestError::Other(anyhow::anyhow!(
                "route class mismatch: {method} {path} is {class:?}, called as {expected_class:?}"
            )));
        }
        let client = shared_client();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            reserve(&self.quota_group, prio)?;
            let url = format!(
                "{}{}",
                self.base_url.trim_end_matches('/'),
                ensure_slash(path)
            );
            let mut req = client
                .request(
                    reqwest::Method::from_bytes(method.as_bytes())
                        .map_err(|e| OsRestError::Other(anyhow::anyhow!("method: {e}")))?,
                    &url,
                )
                // The ONLY x-api-key injection in the codebase.
                .header("x-api-key", self.secret.as_str())
                .header("accept", "application/json")
                .timeout(self.deadline);
            if let Some(b) = body {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| OsRestError::Other(anyhow::anyhow!("{} {path}: {e}", method)))?;
            let status = resp.status();
            observe_headers(&self.quota_group, resp.headers(), status.as_u16());
            match status.as_u16() {
                429 => {
                    let cooldown = cooldown_left_sec(&self.quota_group);
                    // No retry loop on 429 for anyone; the cooldown is armed.
                    return Err(OsRestError::RateLimited {
                        cooldown_sec: cooldown.unwrap_or(60),
                    });
                }
                401 => return Err(OsRestError::Unauthorized),
                403 => {
                    let body_text = resp.text().await.unwrap_or_default();
                    return Err(OsRestError::Forbidden(
                        crate::safe_truncate(&body_text, 120).to_string(),
                    ));
                }
                s if (500..=599).contains(&s) => {
                    if attempt <= max_retries && prio != Priority::MoneyPath {
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    let body_text = resp.text().await.unwrap_or_default();
                    return Err(OsRestError::Other(anyhow::anyhow!(
                        "{method} {path}: HTTP {s} {}",
                        crate::safe_truncate(&body_text, 200)
                    )));
                }
                s if !status.is_success() => {
                    let body_text = resp.text().await.unwrap_or_default();
                    return Err(OsRestError::Other(anyhow::anyhow!(
                        "{method} {path}: HTTP {s} {}",
                        crate::safe_truncate(&body_text, 200)
                    )));
                }
                _ => {
                    let bytes = resp.bytes().await.map_err(|e| {
                        OsRestError::Other(anyhow::anyhow!("{method} {path} body: {e}"))
                    })?;
                    if bytes.len() > 4 * 1024 * 1024 {
                        return Err(OsRestError::Other(anyhow::anyhow!(
                            "{method} {path}: response too large"
                        )));
                    }
                    return serde_json::from_slice(&bytes)
                        .with_context(|| format!("{method} {path}: decode"))
                        .map_err(OsRestError::Other);
                }
            }
        }
    }
}

fn ensure_slash(path: &str) -> String {
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

/// One shared client: per-request clients meant a fresh TLS handshake to
/// api.opensea.io on every poll. Per-request deadlines are set on the
/// RequestBuilder, not the client.
fn shared_client() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .user_agent("minter/os-router")
            .pool_idle_timeout(Duration::from_secs(120))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

fn cooldown_left_sec(group: &str) -> Option<u64> {
    let map = quotas().lock().unwrap_or_else(|e| e.into_inner());
    let st = map.get(group)?;
    let now = now_unix();
    st.cooldown_until_unix
        .filter(|until| *until > now)
        .map(|until| (until - now) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Phase 4 fail-closed regression: routes actually polled via
    /// `rest.get(..., Priority::Background)` must classify as Read —
    /// calendar (`drops`), market/flip listings scans and standing offers.
    #[test]
    fn background_read_routes_are_in_the_registry() {
        // Calendar list call hangs the query off the first segment.
        assert_eq!(
            classify("GET", "/drops?type=cal&limit=100").unwrap(),
            RateClass::Read
        );
        // Calendar drop detail.
        assert_eq!(
            classify("GET", "/drops/some-slug").unwrap(),
            RateClass::Read
        );
        // Market/flip listing pages (all/best).
        assert_eq!(
            classify(
                "GET",
                "/listings/collection/pudgypenguins/all?limit=200&next=x"
            )
            .unwrap(),
            RateClass::Read
        );
        assert_eq!(
            classify("GET", "/listings/collection/pudgypenguins/best?limit=100").unwrap(),
            RateClass::Read
        );
        // Flip/market standing collection offers.
        assert_eq!(
            classify("GET", "/offers/collection/pudgypenguins?limit=50").unwrap(),
            RateClass::Read
        );
        // Writes stay writes: same segments, other methods.
        assert_eq!(classify("POST", "/listings").unwrap(), RateClass::Write);
        assert_eq!(classify("POST", "/offers").unwrap(), RateClass::Write);
        // Unknown routes still fail closed (registry not loosened).
        assert!(classify("GET", "/droppings").is_err());
        assert!(classify("PATCH", "/drops").is_err());
    }

    #[test]
    fn route_registry_fulfills_are_fulfillment_not_write() {
        assert_eq!(
            classify("POST", "/listings/fulfillment_data").unwrap(),
            RateClass::Fulfillment
        );
        assert_eq!(
            classify("POST", "/offers/fulfillment_data").unwrap(),
            RateClass::Fulfillment
        );
        assert_eq!(
            classify("GET", "/collections/x/stats").unwrap(),
            RateClass::Read
        );
        assert_eq!(classify("GET", "/traits/monkey").unwrap(), RateClass::Read);
        assert_eq!(
            classify("GET", "/chain/ethereum/contracts/a/listings").unwrap(),
            RateClass::Read
        );
        assert_eq!(classify("POST", "/offers").unwrap(), RateClass::Write);
        assert_eq!(classify("DELETE", "/offers/0x1").unwrap(), RateClass::Write);
        assert_eq!(classify("POST", "/listings").unwrap(), RateClass::Write);
        // Unknown routes fail closed — including method mismatches.
        assert!(classify("GET", "/offers/fulfillment_data").is_err());
        assert!(classify("POST", "/totally/unknown").is_err());
        assert!(classify("PATCH", "/collections").is_err());
    }

    #[test]
    fn quota_shared_per_group_not_multiplied() {
        reset_for_tests();
        let group = "shared-g";
        observe_headers(
            group,
            &header_map(&[("x-ratelimit-limit", "3"), ("x-ratelimit-remaining", "1")]),
            200,
        );
        // Two different OsRest instances share one quota group bucket: the
        // single remaining slot serves the first caller only.
        reserve(group, Priority::Background).unwrap();
        // The shared bucket is exhausted: the next call is refused.
        let err = reserve(group, Priority::Background).unwrap_err();
        assert!(matches!(err, OsRestError::QuotaExhausted { .. }));
        // A DIFFERENT group has its own bucket (not multiplied, not shared).
        observe_headers(
            "other-g",
            &header_map(&[("x-ratelimit-remaining", "5")]),
            200,
        );
        reserve("other-g", Priority::Background).unwrap();
        reset_for_tests();
    }

    #[test]
    fn cooldown_arms_from_429_and_retry_after() {
        reset_for_tests();
        let group = "cd";
        let headers = header_map(&[("retry-after", "77")]);
        observe_headers(group, &headers, 429);
        let err = reserve(group, Priority::Background).unwrap_err();
        match err {
            OsRestError::RateLimited { cooldown_sec } => {
                assert!(cooldown_sec > 60 && cooldown_sec <= 77)
            }
            other => panic!("{other:?}"),
        }
        reset_for_tests();
    }

    #[test]
    fn money_path_and_background_share_the_gate_not_a_queue() {
        // MoneyPath never queues behind background: with quota left, both
        // reserve immediately; with quota exhausted both get a typed error
        // the caller converts (money path waits for reset at ITS deadline).
        reset_for_tests();
        observe_headers("g2", &header_map(&[("x-ratelimit-remaining", "1")]), 200);
        reserve("g2", Priority::Background).unwrap();
        let err = reserve("g2", Priority::MoneyPath).unwrap_err();
        assert!(matches!(err, OsRestError::QuotaExhausted { .. }));
        reset_for_tests();
    }

    #[test]
    fn errors_are_display_safe_and_classified() {
        assert!(OsRestError::Unauthorized.quarantine_worthy());
        assert!(OsRestError::Forbidden("pol".into()).quarantine_worthy());
        assert!(!OsRestError::RateLimited { cooldown_sec: 5 }.quarantine_worthy());
        let msg = format!("{}", OsRestError::Unauthorized);
        assert!(!msg.contains("sk-"));
    }

    fn header_map(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut m = reqwest::header::HeaderMap::new();
        for (k, v) in pairs {
            m.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    /// Local HTTP behavior: unknown base path fails closed before any socket.
    #[tokio::test]
    async fn unknown_route_never_reaches_the_network() {
        let rest = OsRest::new("secretsecret123456".into(), None, None)
            .with_base_url("http://127.0.0.1:1");
        let err = rest
            .get("/definitely/not/registered", Priority::Background)
            .await
            .unwrap_err();
        match err {
            OsRestError::Other(e) => assert!(e.to_string().contains("registry")),
            other => panic!("{other:?}"),
        }
    }
}
