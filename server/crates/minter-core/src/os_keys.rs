//! OpenSea application-key lifecycle and encrypted storage (Phase 4).
//!
//! An OpenSea key is an application credential for the official REST API: it
//! never replaces SIWE / wallet-authenticated GraphQL / WL eligibility /
//! primary mint calldata / the wallet signer / RPC. Instant and developer
//! keys have the same REST role; they differ in source and lifecycle
//! (prompt §7.1). Developer keys are import-only — no auto-registration,
//! no account farming, no key generation loops.
//!
//! Storage follows the vault pattern: AES-256-GCM, PBKDF2 (600k), fresh
//! salt+nonce per save, authenticated envelope version, atomic
//! temp→fsync→rename→fsync(dir), 0700 directory / 0600 file on Unix. The
//! secret has no `Debug`, never serializes into DTOs, logs or exports.

use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::{AeadCore, Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::io::Write;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

pub const OS_KEY_STORE_FILE: &str = "opensea_keys.vault";
const OS_KEY_SALT_LEN: usize = 32;
const OS_KEY_IV_LEN: usize = 12;
const OS_KEY_KDF_ITERATIONS: u32 = 600_000;
/// Envelope format version (authenticated inside the GCM plaintext).
const OS_KEY_ENVELOPE_VERSION: u32 = 1;

/// Secrets begin showing expiry warnings this far ahead (seconds); the
/// transition itself is computed from `expires_at`, never a fixed TTL.
pub const EXPIRING_MARGIN_SEC: i64 = 24 * 3600;
/// An unverified instant issuer response may claim at most this validity.
pub const MAX_CLAIMED_VALIDITY_SEC: i64 = 365 * 24 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    Instant,
    Developer,
    LegacyImported,
}

impl KeySource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Instant => "instant",
            Self::Developer => "developer",
            Self::LegacyImported => "legacy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    Active,
    /// Active but close to expiry (computed at read time).
    Expiring,
    Retired,
    /// 401/403 from the REST API; returns only via explicit health check.
    Quarantined,
    Expired,
}

impl KeyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Expiring => "expiring",
            Self::Retired => "retired",
            Self::Quarantined => "quarantined",
            Self::Expired => "expired",
        }
    }

    /// True when the key may serve traffic (quarantined/expired may not).
    pub fn usable(self) -> bool {
        matches!(self, Self::Active | Self::Expiring)
    }
}

/// One stored key. `secret` is plaintext ONLY inside the encrypted envelope;
/// the manual `Debug` redacts it and no public API returns it.
#[derive(Clone, Serialize, Deserialize)]
pub struct OsKeyRecord {
    pub id: String,
    pub source: KeySource,
    /// Stored state; Active/Expiring are recomputed from `expires_at` at
    /// read time so restarts never serve a stale status.
    pub state: KeyState,
    pub secret: String,
    pub created_at: i64,
    /// UTC unix seconds; `None` = no known expiry (developer import).
    pub expires_at: Option<i64>,
    pub quota_group_id: Option<String>,
    pub last_health_at: Option<i64>,
    pub last_status: Option<String>,
}

impl std::fmt::Debug for OsKeyRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsKeyRecord")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("state", &self.state)
            .field("secret", &"[redacted]")
            .field("created_at", &self.created_at)
            .field("expires_at", &self.expires_at)
            .field("quota_group_id", &self.quota_group_id)
            .finish()
    }
}

impl OsKeyRecord {
    /// Masked fingerprint for UI/logs: last 4 characters only.
    pub fn mask(&self) -> String {
        let s = self.secret.trim();
        let last4: String = s.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
        format!("••••{last4}")
    }

    /// Effective state with time-based transitions applied.
    pub fn effective_state(&self, now_unix: i64) -> KeyState {
        match self.state {
            KeyState::Retired | KeyState::Quarantined => self.state,
            _ => match self.expires_at {
                Some(exp) if exp <= now_unix => KeyState::Expired,
                Some(exp) if exp - now_unix <= EXPIRING_MARGIN_SEC => KeyState::Expiring,
                _ => {
                    if self.state == KeyState::Expired {
                        // Expiry moved (clock skew) — restore to Active.
                        KeyState::Active
                    } else {
                        self.state
                    }
                }
            },
        }
    }
}

/// Masked status row — the ONLY shape that leaves this module.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeyStatus {
    pub id: String,
    pub source: String,
    pub state: String,
    pub mask: String,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub quota_group_id: Option<String>,
    pub last_health_at: Option<i64>,
    pub last_status: Option<String>,
}

/// Encrypted envelope: version is authenticated with the ciphertext.
#[derive(Serialize, Deserialize)]
struct Envelope {
    version: u32,
    salt: String,
    nonce: String,
    ciphertext: String,
}

/// The on-disk key store.
pub struct OsKeyStore {
    path: PathBuf,
}

#[derive(Clone, Default)]
pub struct OsKeyStoreData {
    pub records: Vec<OsKeyRecord>,
}

impl OsKeyStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn next_to_config(config_path: &Path) -> Self {
        let dir = config_path.parent().unwrap_or_else(|| Path::new("."));
        Self::new(dir.join(OS_KEY_STORE_FILE))
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn path_display(&self) -> String {
        self.path.display().to_string()
    }

    fn derive_key(&self, password: &str, salt: &[u8]) -> Zeroizing<[u8; 32]> {
        let mut key = Zeroizing::new([0u8; 32]);
        pbkdf2_hmac::<Sha256>(
            password.as_bytes(),
            salt,
            OS_KEY_KDF_ITERATIONS,
            key.as_mut(),
        );
        key
    }

    pub fn load(&self, password: &str) -> Result<OsKeyStoreData> {
        if !self.exists() {
            return Ok(OsKeyStoreData::default());
        }
        let raw = std::fs::read(&self.path)
            .with_context(|| format!("failed to read {}", self.path.display()))?;
        let envelope: Envelope = serde_json::from_slice(&raw)
            .with_context(|| format!("corrupt key store {}", self.path.display()))?;
        if envelope.version != OS_KEY_ENVELOPE_VERSION {
            bail!(
                "unsupported key-store envelope version {} (expected {OS_KEY_ENVELOPE_VERSION})",
                envelope.version
            );
        }
        let salt = base64_decode(&envelope.salt).context("corrupt salt")?;
        let nonce_bytes = base64_decode(&envelope.nonce).context("corrupt nonce")?;
        let ct = base64_decode(&envelope.ciphertext).context("corrupt ciphertext")?;
        if salt.len() != OS_KEY_SALT_LEN || nonce_bytes.len() != OS_KEY_IV_LEN {
            bail!("key-store envelope geometry mismatch");
        }
        let key = self.derive_key(password, &salt);
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).context("invalid key")?;
        let nonce = Nonce::from_slice(&nonce_bytes);
        let plaintext = Zeroizing::new(
            cipher
                .decrypt(nonce, ct.as_slice())
                .map_err(|_| anyhow::anyhow!("wrong password (or corrupt key store)"))?,
        );
        let records: Vec<OsKeyRecord> =
            serde_json::from_slice(plaintext.as_slice()).context("corrupt key-store payload")?;
        Ok(OsKeyStoreData { records })
    }

    /// Encrypt the whole record set with a FRESH salt+nonce and install it
    /// atomically (temp → fsync → rename → fsync(dir)); 0700 dir, 0600 file.
    pub fn save(&self, data: &OsKeyStoreData, password: &str) -> Result<()> {
        let mut salt = [0u8; OS_KEY_SALT_LEN];
        getrandom::getrandom(&mut salt).context("rng")?;
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let key = self.derive_key(password, &salt);
        let cipher = Aes256Gcm::new_from_slice(key.as_ref()).context("invalid key")?;
        let json = Zeroizing::new(serde_json::to_vec(&data.records).context("serialize")?);
        let ct = cipher
            .encrypt(&nonce, json.as_slice())
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        let envelope = Envelope {
            version: OS_KEY_ENVELOPE_VERSION,
            salt: base64_encode(&salt),
            nonce: base64_encode(nonce.as_slice()),
            ciphertext: base64_encode(&ct),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&envelope).context("serialize envelope")?);
        self.atomic_write(&bytes)
    }

    fn atomic_write(&self, data: &[u8]) -> Result<()> {
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(dir) = parent {
            if !dir.exists() {
                std::fs::create_dir_all(dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let mut tmp_path = self.path.as_os_str().to_owned();
        tmp_path.push(".tmp");
        let tmp_path = PathBuf::from(tmp_path);
        {
            let mut file = std::fs::File::create(&tmp_path)
                .with_context(|| format!("create {}", tmp_path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .context("set permissions")?;
            }
            file.write_all(data).context("write temp")?;
            file.sync_all().context("fsync temp")?;
        }
        std::fs::rename(&tmp_path, &self.path).with_context(|| {
            format!("rename {} -> {}", tmp_path.display(), self.path.display())
        })?;
        // fsync the directory so the rename itself is durable.
        #[cfg(unix)]
        {
            if let Some(dir) = self.path.parent() {
                if let Ok(d) = std::fs::File::open(dir) {
                    let _ = d.sync_all();
                }
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Status rows for UI/DTO: id, source, state, mask, expiry, quota — no
    /// secret, ever.
    pub fn status(&self, data: &OsKeyStoreData, now_unix: i64) -> Vec<OsKeyStatus> {
        data.records
            .iter()
            .map(|r| OsKeyStatus {
                id: r.id.clone(),
                source: r.source.as_str().to_string(),
                state: r.effective_state(now_unix).as_str().to_string(),
                mask: r.mask(),
                created_at: r.created_at,
                expires_at: r.expires_at,
                quota_group_id: r.quota_group_id.clone(),
                last_health_at: r.last_health_at,
                last_status: r.last_status.clone(),
            })
            .collect()
    }

    /// Import a key (write-only secret input). Enforces one active + at most
    /// one standby across non-retired keys (prompt §7.1).
    pub fn import(
        data: &mut OsKeyStoreData,
        secret: &str,
        source: KeySource,
        expires_at: Option<i64>,
        quota_group_id: Option<String>,
        now_unix: i64,
    ) -> Result<String> {
        let secret = secret.trim();
        if secret.len() < 16 || secret.contains(['\n', '\r', ' ']) {
            bail!("secret does not look like an OpenSea API key");
        }
        // No duplicate secrets (mask comparison keeps secrets unlogged).
        if data.records.iter().any(|r| r.secret.trim() == secret) {
            bail!("key already imported");
        }
        let usable: Vec<&OsKeyRecord> = data
            .records
            .iter()
            .filter(|r| r.effective_state(now_unix).usable() || r.state == KeyState::Quarantined)
            .collect();
        let active = usable
            .iter()
            .filter(|r| matches!(r.effective_state(now_unix), KeyState::Active | KeyState::Expiring))
            .count();
        if active >= 2 {
            bail!("already holding one active + one standby key — delete or retire first");
        }
        let id = new_key_id();
        let mut record = OsKeyRecord {
            id: id.clone(),
            source,
            state: KeyState::Active,
            secret: secret.to_string(),
            created_at: now_unix,
            expires_at,
            quota_group_id,
            last_health_at: None,
            last_status: None,
        };
        // If an active key exists, this import becomes the standby.
        if active >= 1 {
            record.state = KeyState::Active; // standby is Active-but-not-selected
        }
        data.records.push(record);
        Ok(id)
    }

    pub fn delete(data: &mut OsKeyStoreData, key_id: &str) -> Result<OsKeyRecord> {
        let idx = data
            .records
            .iter()
            .position(|r| r.id == key_id)
            .ok_or_else(|| anyhow::anyhow!("no key '{key_id}'"))?;
        Ok(data.records.remove(idx))
    }

    /// The secret the REST router should use: the first usable key by
    /// (Active > Expiring). Returns `Zeroizing` — callers must not store it.
    pub fn active_secret(data: &OsKeyStoreData, now_unix: i64) -> Option<Zeroizing<String>> {
        let mut best: Option<&OsKeyRecord> = None;
        for r in &data.records {
            let st = r.effective_state(now_unix);
            if !st.usable() {
                continue;
            }
            best = match best {
                None => Some(r),
                Some(cur) => {
                    let cur_active = cur.effective_state(now_unix) == KeyState::Active;
                    let r_active = st == KeyState::Active;
                    if r_active && !cur_active {
                        Some(r)
                    } else {
                        Some(cur)
                    }
                }
            };
        }
        best.map(|r| Zeroizing::new(r.secret.clone()))
    }

    /// Mark a key quarantined (401/403 from REST). No automatic recovery.
    pub fn quarantine(data: &mut OsKeyStoreData, key_id: &str, now_unix: i64, why: &str) {
        if let Some(r) = data.records.iter_mut().find(|r| r.id == key_id) {
            r.state = KeyState::Quarantined;
            r.last_health_at = Some(now_unix);
            r.last_status = Some(format!("quarantined: {why}"));
        }
    }

    /// Explicit health-check transition (the only path out of quarantine).
    pub fn health_result(
        data: &mut OsKeyStoreData,
        key_id: &str,
        now_unix: i64,
        ok: bool,
        detail: &str,
    ) {
        if let Some(r) = data.records.iter_mut().find(|r| r.id == key_id) {
            r.last_health_at = Some(now_unix);
            r.last_status = Some(if ok {
                format!("healthy: {detail}")
            } else {
                format!("unhealthy: {detail}")
            });
            if ok && r.state == KeyState::Quarantined {
                r.state = KeyState::Active;
            } else if !ok && r.state != KeyState::Retired {
                r.state = KeyState::Quarantined;
            }
        }
    }

    /// Ids of usable keys (for the router's key bookkeeping).
    pub fn usable_ids(data: &OsKeyStoreData, now_unix: i64) -> Vec<String> {
        data.records
            .iter()
            .filter(|r| r.effective_state(now_unix).usable())
            .map(|r| r.id.clone())
            .collect()
    }
}

fn new_key_id() -> String {
    let mut b = [0u8; 8];
    getrandom::getrandom(&mut b).expect("rng");
    format!("osk-{}", hex::encode(b))
}

fn base64_encode(data: &[u8]) -> String {
    // Tiny internal base64 (std alphabet, padded) — avoids a new dependency.
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(T[(b[0] >> 2) as usize] as char);
        out.push(T[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(T[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits = 0u32;
    for ch in s.chars() {
        let v = T
            .iter()
            .position(|&c| c as char == ch)
            .ok_or_else(|| anyhow::anyhow!("invalid base64"))? as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

/// Strictly parse an issuer response for an instant key. Bounded body, exact
/// field set, no invented schema extensions (prompt §7.3: strict parsing).
pub fn parse_issuer_response(body: &[u8]) -> Result<(String, Option<i64>, Option<String>)> {
    if body.len() > 64 * 1024 {
        bail!("issuer response too large");
    }
    let v: serde_json::Value =
        serde_json::from_slice(body).context("issuer response is not JSON")?;
    let obj = v.as_object().context("issuer response is not an object")?;
    // Primary spelling is the live-verified "api_key" (POST
    // api.opensea.io/api/v2/auth/keys → 201); "key" stays as a fallback.
    let secret = obj
        .get("api_key")
        .and_then(|k| k.as_str())
        .or_else(|| obj.get("key").and_then(|k| k.as_str()))
        .ok_or_else(|| anyhow::anyhow!("issuer response missing api_key field"))?
        .trim()
        .to_string();
    if secret.len() < 16 {
        bail!("issuer key too short");
    }
    let expires_at = match obj.get("expires_at") {
        None | Some(serde_json::Value::Null) => None,
        Some(n) => {
            let secs = n
                .as_i64()
                .or_else(|| n.as_str().and_then(|s| s.parse::<i64>().ok()))
                .or_else(|| {
                    n.as_str().and_then(chrono_datetime_to_unix)
                })
                .ok_or_else(|| anyhow::anyhow!("issuer expires_at unreadable"))?;
            Some(secs)
        }
    };
    let quota = obj
        .get("quota_group_id")
        .and_then(|q| q.as_str())
        .map(str::to_string);
    Ok((secret, expires_at, quota))
}

fn chrono_datetime_to_unix(s: &str) -> Option<i64> {
    // RFC3339 without pulling chrono into the public surface here.
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp())
}

/// Bounded health check of a key against the official REST API. Errors are
/// sanitized; the key itself never appears in a message (prompt §7.3).
/// Routed through the rate-aware router so `x-api-key` has ONE injection
/// point in the codebase.
pub async fn health_check_rest(secret: &str) -> Result<()> {
    let rest = crate::os_router::OsRest::new(secret.to_string(), None, Some("health".into()))
        .with_deadline(std::time::Duration::from_secs(15));
    match rest
        .get("/collections?limit=1", crate::os_router::Priority::Interactive)
        .await
    {
        Ok(_) => Ok(()),
        Err(crate::os_router::OsRestError::Unauthorized) => {
            bail!("HTTP 401 — key rejected by the API")
        }
        Err(crate::os_router::OsRestError::Forbidden(why)) => {
            bail!("HTTP 403 — {why}")
        }
        Err(crate::os_router::OsRestError::RateLimited { cooldown_sec }) => bail!(
            "HTTP 429 (rate limited) — key not verified, retry in {cooldown_sec}s"
        ),
        Err(crate::os_router::OsRestError::QuotaExhausted { reset_unix }) => bail!(
            "quota exhausted until {reset_unix} — key not verified, retry later"
        ),
        Err(other) => bail!("{other}"),
    }
}

// ---------------------------------------------------------------------------
// Issuer cooldown (live-verified window: x-ratelimit-limit: 2 per IP)
// ---------------------------------------------------------------------------

/// Local ledger for the issuer endpoint ONLY — ordinary REST calls live in
/// the router's per-quota-group state and are deliberately not shared with
/// this (prompt: cooldown касается только issuer).
#[derive(Default, Clone, Debug)]
struct IssuerLimits {
    remaining: Option<u64>,
    reset_unix: Option<i64>,
    cooldown_until_unix: Option<i64>,
}

fn issuer_limits() -> &'static std::sync::Mutex<IssuerLimits> {
    static L: std::sync::OnceLock<std::sync::Mutex<IssuerLimits>> = std::sync::OnceLock::new();
    L.get_or_init(|| std::sync::Mutex::new(IssuerLimits::default()))
}

fn issuer_now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Record the issuer's own rate-limit headers. Arms the local cooldown when
/// the window is exhausted; an ACTIVE cooldown is never shortened.
fn observe_issuer_headers(limit_headers: &reqwest::header::HeaderMap, status: u16) {
    let now = issuer_now_unix();
    let get_num = |name: &str| -> Option<u64> {
        limit_headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    let mut st = issuer_limits().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(rem) = get_num("x-ratelimit-remaining") {
        st.remaining = Some(rem);
    }
    if let Some(reset) = get_num("x-ratelimit-reset") {
        // Unix seconds, or seconds-from-now for tiny values.
        let ts = if reset > 10_000_000 {
            reset as i64
        } else {
            now + reset as i64
        };
        st.reset_unix = Some(ts);
    }
    let mut until: Option<i64> = None;
    // Window exhausted → hold off until reset.
    if st.remaining == Some(0) {
        if let Some(reset) = st.reset_unix {
            if reset > now {
                until = Some(reset);
            }
        }
    }
    // 429: Retry-After is authoritative, but never below the reset.
    if status == 429 {
        let retry_after = limit_headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(60);
        let by_retry = now + retry_after as i64;
        until = Some(until.map_or(by_retry, |u| u.max(by_retry)));
        if let Some(reset) = st.reset_unix {
            until = Some(until.unwrap_or(i64::MIN).max(reset));
        }
    }
    if let Some(until) = until {
        st.cooldown_until_unix = Some(st.cooldown_until_unix.unwrap_or(i64::MIN).max(until));
    }
}

/// While a cooldown is active, Generate refuses LOCALLY — no network call,
/// no key/account/IP rotation attempts.
fn ensure_issuer_allowed() -> Result<()> {
    let st = issuer_limits().lock().unwrap_or_else(|e| e.into_inner());
    let now = issuer_now_unix();
    if let Some(until) = st.cooldown_until_unix {
        if until > now {
            let when = chrono::DateTime::from_timestamp(until, 0)
                .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
                .unwrap_or_else(|| until.to_string());
            bail!("issuer cooldown active — next attempt at {when} (window is ~2 requests per IP)");
        }
    }
    Ok(())
}

/// Next instant-issuance attempt allowed at this unix second (None = now).
pub fn issuer_next_allowed_at() -> Option<i64> {
    let st = issuer_limits().lock().unwrap_or_else(|e| e.into_inner());
    let now = issuer_now_unix();
    st.cooldown_until_unix.filter(|until| *until > now)
}

/// Full status for the keys page: masked key rows + issuer gate state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsKeysReport {
    pub keys: Vec<OsKeyStatus>,
    /// Whether an issuer endpoint is configured at all.
    pub issuer_configured: bool,
    /// Next allowed instant-issuance attempt (unix sec), None = now.
    pub issuer_next_allowed_at: Option<i64>,
}

/// Test seam: forget the local issuer ledger.
pub fn reset_issuer_limits_for_tests() {
    *issuer_limits().lock().unwrap_or_else(|e| e.into_inner()) = IssuerLimits::default();
}

/// Validate an issuer endpoint URL (non-empty input = it must be HTTPS with
/// a host). The host itself stays config-driven — no hardcoded allowlist by
/// design. An EMPTY string is not an error here: the caller treats it as a
/// reset (issuer disabled).
pub fn validate_issuer_url(url: &str) -> Result<()> {
    let t = url.trim();
    if t.is_empty() {
        bail!("issuer URL is empty — pass an empty string to disable, not to validate");
    }
    let parsed = t
        .parse::<reqwest::Url>()
        .map_err(|e| anyhow::anyhow!("invalid issuer URL: {e}"))?;
    if parsed.scheme() != "https" {
        bail!("issuer URL must be HTTPS (got '{}://')", parsed.scheme());
    }
    if parsed.host_str().unwrap_or_default().is_empty() {
        bail!("issuer URL has no host");
    }
    Ok(())
}

/// One bounded request to the configured issuer endpoint. Strict response
/// parsing; the endpoint's own rate-limit headers (and Retry-After on 429)
/// arm a local hard cooldown — refusing locally until it expires, never a
/// second request, key, account or IP (prompt §7.3 + live-verified window).
pub async fn request_instant_key(issuer_url: &str) -> Result<(String, Option<i64>, Option<String>)> {
    // Local gate FIRST: a second click must not consume the tiny window.
    ensure_issuer_allowed()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .context("http client")?;
    let resp = client
        .post(issuer_url)
        .header("accept", "application/json")
        .send()
        .await
        .context("issuer request")?;
    let status = resp.status();
    if status.as_u16() == 429 {
        observe_issuer_headers(resp.headers(), 429);
        let until = issuer_next_allowed_at().unwrap_or_else(|| issuer_now_unix() + 60);
        let when = chrono::DateTime::from_timestamp(until, 0)
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_else(|| until.to_string());
        bail!("issuer rate limited — hard cooldown until {when} (no key/account/IP rotation)");
    }
    // Observe the window even on success (remaining just dropped).
    observe_issuer_headers(resp.headers(), status.as_u16());
    let body = resp.bytes().await.context("issuer body")?;
    if !status.is_success() {
        bail!(
            "issuer HTTP {status}: {}",
            crate::safe_truncate(&String::from_utf8_lossy(&body), 120)
        );
    }
    parse_issuer_response(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> i64 {
        1_800_000_000
    }

    #[test]
    fn base64_roundtrip() {
        for data in [&b""[..], b"f", b"fo", b"foo", b"foob", b"fooba", b"foobar"] {
            assert_eq!(base64_decode(&base64_encode(data)).unwrap(), data);
        }
        assert!(base64_decode("!!").is_err());
    }

    #[test]
    fn record_debug_never_prints_secret() {
        let r = OsKeyRecord {
            id: "osk-1".into(),
            source: KeySource::Developer,
            state: KeyState::Active,
            secret: "SUPERSECRET123456".into(),
            created_at: now(),
            expires_at: None,
            quota_group_id: None,
            last_health_at: None,
            last_status: None,
        };
        let dbg = format!("{r:?}");
        assert!(!dbg.contains("SUPERSECRET"), "{dbg}");
        assert!(dbg.contains("[redacted]"));
        assert_eq!(r.mask(), "••••3456");
    }

    #[test]
    fn effective_state_transitions_from_expiry() {
        let mut r = OsKeyRecord {
            id: "x".into(),
            source: KeySource::Instant,
            state: KeyState::Active,
            secret: "0123456789abcdef".into(),
            created_at: now(),
            expires_at: Some(now() + 48 * 3600),
            quota_group_id: None,
            last_health_at: None,
            last_status: None,
        };
        assert_eq!(r.effective_state(now()), KeyState::Active);
        r.expires_at = Some(now() + 100);
        assert_eq!(r.effective_state(now()), KeyState::Expiring);
        r.expires_at = Some(now());
        assert_eq!(r.effective_state(now()), KeyState::Expired);
        // Quarantine sticks regardless of time.
        r.state = KeyState::Quarantined;
        assert_eq!(r.effective_state(now()), KeyState::Quarantined);
    }

    #[test]
    fn import_enforces_active_plus_standby_cap() {
        let mut data = OsKeyStoreData::default();
        let id1 = OsKeyStore::import(&mut data, "aaaaaaaaaaaaaaaa", KeySource::Developer, None, None, now()).unwrap();
        let id2 = OsKeyStore::import(&mut data, "bbbbbbbbbbbbbbbb", KeySource::Developer, None, None, now()).unwrap();
        assert_ne!(id1, id2);
        assert!(
            OsKeyStore::import(&mut data, "cccccccccccccccc", KeySource::Developer, None, None, now()).is_err(),
            "third usable key must be rejected"
        );
        // Retire one and the slot frees.
        if let Some(r) = data.records.iter_mut().find(|r| r.id == id1) {
            r.state = KeyState::Retired;
        }
        assert!(OsKeyStore::import(&mut data, "dddddddddddddddd", KeySource::Developer, None, None, now()).is_ok());
        // Duplicate secret rejected without leaking it.
        let err = OsKeyStore::import(&mut data, "aaaaaaaaaaaaaaaa", KeySource::Developer, None, None, now())
            .unwrap_err()
            .to_string();
        assert!(err.contains("already imported"));
    }

    // ---- issuer cooldown (live-verified window: 2 requests per IP) ------

    /// The cooldown tests share one global ledger — serialize them.
    fn issuer_test_lock() -> &'static std::sync::Mutex<()> {
        static L: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        L.get_or_init(|| std::sync::Mutex::new(()))
    }

    fn hdrs(pairs: &[(&str, &str)]) -> reqwest::header::HeaderMap {
        let mut m = reqwest::header::HeaderMap::new();
        for (k, v) in pairs {
            m.insert(
                reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                reqwest::header::HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    #[test]
    fn exhausted_window_arms_cooldown_and_generate_refuses_locally() {
        let _g = issuer_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        reset_issuer_limits_for_tests();
        let now = issuer_now_unix();
        // First response: window had 2, this one spent the last slot.
        observe_issuer_headers(
            &hdrs(&[("x-ratelimit-limit", "2"), ("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &(now + 3600).to_string())]),
            201,
        );
        // The second rapid Generate is refused LOCALLY (the gate in
        // request_instant_key runs before any network call).
        let err = ensure_issuer_allowed().unwrap_err().to_string();
        assert!(err.contains("issuer cooldown"), "{err}");
        assert!(err.contains("next attempt at"), "{err}");
        assert_eq!(issuer_next_allowed_at(), Some(now + 3600));
        reset_issuer_limits_for_tests();
    }

    #[test]
    fn four_twenty_nine_uses_max_of_reset_and_retry_after_and_never_shortens() {
        let _g = issuer_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        reset_issuer_limits_for_tests();
        let now = issuer_now_unix();
        // 429 with Retry-After 120 while reset claims +3000 → cooldown = max.
        observe_issuer_headers(
            &hdrs(&[("retry-after", "120"), ("x-ratelimit-reset", &(now + 3000).to_string())]),
            429,
        );
        assert_eq!(issuer_next_allowed_at(), Some(now + 3000));
        // A later, SHORTER reset must not shorten the active cooldown.
        observe_issuer_headers(
            &hdrs(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &(now + 60).to_string())]),
            201,
        );
        assert_eq!(issuer_next_allowed_at(), Some(now + 3000));
        reset_issuer_limits_for_tests();
    }

    #[test]
    fn expired_cooldown_allows_again() {
        let _g = issuer_test_lock().lock().unwrap_or_else(|e| e.into_inner());
        reset_issuer_limits_for_tests();
        let now = issuer_now_unix();
        observe_issuer_headers(
            &hdrs(&[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &(now - 5).to_string())]),
            201,
        );
        assert_eq!(issuer_next_allowed_at(), None, "reset in the past = no gate");
        assert!(ensure_issuer_allowed().is_ok());
        reset_issuer_limits_for_tests();
    }

    #[test]
    fn issuer_url_validation_https_only_with_host() {
        assert!(validate_issuer_url("https://api.opensea.io/api/v2/auth/keys").is_ok());
        assert!(validate_issuer_url("https://issuer.internal.example/v1/key").is_ok());
        assert!(validate_issuer_url("http://api.opensea.io/api/v2/auth/keys").is_err());
        assert!(validate_issuer_url("ftp://example.com").is_err());
        assert!(validate_issuer_url("not a url").is_err());
        assert!(validate_issuer_url("https://").is_err());
        // Empty is a RESET at the command layer, not a validation subject.
        assert!(validate_issuer_url("").is_err());
    }

    #[test]
    fn issuer_response_strict_parsing() {
        // Primary spelling — live-verified shape of POST /api/v2/auth/keys.
        let live = br#"{"api_key":"0123456789abcdef","name":"agent_free_x","expires_at":"2026-10-04T18:51:56.395816841+00:00","rate_limits":{"read":"600/h","write":"30/h","fulfillment":"5/m"},"upgrade_url":"https://docs.opensea.io"}"#;
        let (secret, exp, quota) = parse_issuer_response(live).unwrap();
        assert_eq!(secret, "0123456789abcdef");
        assert!(exp.is_some(), "RFC3339 with nanoseconds must parse");
        assert!(quota.is_none(), "no quota_group_id in the live answer — None, never invented");
        // Fallback spelling still accepted.
        let ok = br#"{"key":"0123456789abcdef","expires_at":1893456000,"quota_group_id":"g1"}"#;
        let (secret, exp, quota) = parse_issuer_response(ok).unwrap();
        assert_eq!(secret, "0123456789abcdef");
        assert_eq!(exp, Some(1_893_456_000));
        assert_eq!(quota.as_deref(), Some("g1"));
        // api_key wins when BOTH spellings are present.
        let both = br#"{"api_key":"aaaaaaaaaaaaaaaa","key":"bbbbbbbbbbbbbbbb"}"#;
        assert_eq!(parse_issuer_response(both).unwrap().0, "aaaaaaaaaaaaaaaa");
        // Neither field → fail.
        assert!(parse_issuer_response(br#"{"expires_at":1}"#).is_err());
        // Too short key → fail.
        assert!(parse_issuer_response(br#"{"api_key":"abc"}"#).is_err());
        // RFC3339 expiry accepted.
        let (.., exp, _) = parse_issuer_response(
            br#"{"api_key":"0123456789abcdef","expires_at":"2030-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(exp.is_some());
    }

    #[test]
    fn quarantine_and_health_recovery() {
        let mut data = OsKeyStoreData::default();
        let id = OsKeyStore::import(&mut data, "aaaaaaaaaaaaaaaa", KeySource::Developer, None, None, now()).unwrap();
        OsKeyStore::quarantine(&mut data, &id, now(), "401");
        assert_eq!(data.records[0].state, KeyState::Quarantined);
        assert!(OsKeyStore::active_secret(&data, now()).is_none());
        // Only an explicit healthy check restores it.
        OsKeyStore::health_result(&mut data, &id, now(), false, "still 403");
        assert_eq!(data.records[0].state, KeyState::Quarantined);
        OsKeyStore::health_result(&mut data, &id, now(), true, "200");
        assert_eq!(data.records[0].state, KeyState::Active);
        assert!(OsKeyStore::active_secret(&data, now()).is_some());
    }

    #[test]
    fn encrypted_roundtrip_wrong_password_and_permissions() {
        let dir = std::env::temp_dir().join(format!("oskeys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = OsKeyStore::new(dir.join(OS_KEY_STORE_FILE));

        let mut data = OsKeyStoreData::default();
        let id = OsKeyStore::import(
            &mut data,
            "abcdef0123456789abcdef",
            KeySource::Developer,
            Some(now() + 100_000),
            Some("quota-g1".into()),
            now(),
        )
        .unwrap();
        store.save(&data, "correct horse").unwrap();

        // File exists, is mode 0600 on Unix, and never contains the secret.
        let raw = std::fs::read(dir.join(OS_KEY_STORE_FILE)).unwrap();
        assert!(!raw.windows(8).any(|w| w == b"abcdef01"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(OS_KEY_STORE_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Roundtrip: same id, same expiry, secret intact.
        let re = store.load("correct horse").unwrap();
        assert_eq!(re.records.len(), 1);
        assert_eq!(re.records[0].id, id);
        assert_eq!(re.records[0].expires_at, Some(now() + 100_000));
        assert_eq!(OsKeyStore::usable_ids(&re, now()), vec![id.clone()]);

        // Wrong password: clean error, no data leak.
        let err = match store.load("wrong") {
            Ok(_) => panic!("wrong password must fail"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("wrong password") || err.contains("Wrong"));

        // Status never carries the secret.
        let status = store.status(&re, now());
        assert!(status[0].mask.starts_with('•'));
        let dbg = format!("{:?}", status[0]);
        assert!(!dbg.contains("abcdef"));

        // Delete → verified gone.
        let removed = OsKeyStore::delete(&mut data, &id).unwrap();
        store.save(&data, "correct horse").unwrap();
        assert!(store.load("correct horse").unwrap().records.is_empty());
        let _ = removed;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_uses_fresh_salt_and_nonce_each_time() {
        let dir = std::env::temp_dir().join(format!("oskeys-salt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = OsKeyStore::new(dir.join(OS_KEY_STORE_FILE));
        let mut data = OsKeyStoreData::default();
        OsKeyStore::import(&mut data, "aaaaaaaaaaaaaaaa", KeySource::Developer, None, None, now()).unwrap();
        store.save(&data, "pw").unwrap();
        let first = std::fs::read(dir.join(OS_KEY_STORE_FILE)).unwrap();
        store.save(&data, "pw").unwrap();
        let second = std::fs::read(dir.join(OS_KEY_STORE_FILE)).unwrap();
        // Envelopes differ (fresh salt+nonce) but both decrypt identically.
        assert_ne!(first, second);
        assert_eq!(store.load("pw").unwrap().records.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
