use anyhow::{Context, Result};
use std::collections::HashMap;

#[derive(Clone, Default)]
pub struct ProxyManager {
    proxies: Vec<String>,
}

/// Where the last probe's timings are kept between runs. The probe is far too
/// slow to run at phase open, so a mint that wants to rank its pool has to read
/// a measurement someone else took.
const LATENCY_CACHE_FILE: &str = "proxy_latency.json";
/// Older than this and the numbers describe a different network hour; a mint
/// then keeps the operator's file order rather than acting on stale data.
const LATENCY_MAX_AGE_SECS: i64 = 24 * 3600;

/// Sentinel a UI sends back in place of a masked proxy line to mean
/// "keep the stored line unchanged".
pub const PROXY_MASK: &str = "••••";

/// Mask the `user:pass@` userinfo of one proxy line, keeping `scheme://host:port`
/// intact so the operator can still recognise and reorder entries.
///
/// Blank/comment lines are returned unchanged.
pub fn mask_proxy_line(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return line.to_string();
    }
    // Split scheme off first so an '@' inside the scheme cannot confuse us.
    let (scheme, rest) = match trimmed.find("://") {
        Some(i) => (&trimmed[..i + 3], &trimmed[i + 3..]),
        None => ("", trimmed),
    };
    // Userinfo ends at the LAST '@' before the host: a password may contain '@'.
    match rest.rfind('@') {
        Some(at) => format!("{scheme}{PROXY_MASK}@{}", &rest[at + 1..]),
        None => trimmed.to_string(),
    }
}

/// Mask credentials in a multi-line proxy list for display in the UI.
///
/// Proxy credentials are paid, reusable and often shared across an operator's
/// tooling, so the full `user:pass@host` list must not be shipped to the
/// webview on every settings load. Line count and order are preserved so the
/// editor round-trips: see [`merge_masked_proxy_list`].
pub fn mask_proxy_list(list: &str) -> String {
    list.lines()
        .map(mask_proxy_line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Merge an edited, partly-masked proxy list back over the stored one.
///
/// Any line still carrying [`PROXY_MASK`] is restored from `stored` by matching
/// `host:port`, so an operator can reorder or delete entries without the UI
/// ever having seen the credentials. Lines the user typed in full are kept
/// verbatim, which is how new proxies get added.
pub fn merge_masked_proxy_list(edited: &str, stored: &str) -> String {
    fn host_key(line: &str) -> String {
        let t = line.trim();
        let rest = match t.find("://") {
            Some(i) => &t[i + 3..],
            None => t,
        };
        match rest.rfind('@') {
            Some(at) => rest[at + 1..].to_ascii_lowercase(),
            None => rest.to_ascii_lowercase(),
        }
    }

    let mut by_host: std::collections::HashMap<String, Vec<&str>> =
        std::collections::HashMap::new();
    for line in stored.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        by_host.entry(host_key(t)).or_default().push(t);
    }

    edited
        .lines()
        .map(|line| {
            if !line.contains(PROXY_MASK) {
                return line.to_string();
            }
            // Masked line: restore the original (with credentials) by host.
            let key = host_key(line);
            match by_host.get_mut(&key) {
                Some(v) if !v.is_empty() => v.remove(0).to_string(),
                // Unknown host with a mask means the UI invented it — drop the
                // unusable placeholder rather than saving a broken proxy.
                _ => String::new(),
            }
        })
        .filter(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Short label for logs/UI (hides credentials when possible).
pub fn short_proxy(url: &str) -> String {
    // Char-based shortening: byte slicing panics on non-ASCII input.
    fn shorten(s: &str) -> String {
        let chars: Vec<char> = s.chars().collect();
        if chars.len() > 30 {
            let head: String = chars[..14].iter().collect();
            let tail: String = chars[chars.len() - 8..].iter().collect();
            format!("{}...{}", head, tail)
        } else {
            s.to_string()
        }
    }
    if let Some(at) = url.find('@') {
        shorten(&url[at + 1..])
    } else {
        let stripped = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
            .or_else(|| url.strip_prefix("socks5://"))
            .or_else(|| url.strip_prefix("socks4://"))
            .unwrap_or(url);
        shorten(stripped)
    }
}

/// Percent-encode userinfo for proxy URLs (user/pass may contain `:`, `@`, etc.).
fn encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn parse_proxy(raw: &str) -> Result<String> {
    let raw = raw.trim();

    if raw.is_empty() {
        anyhow::bail!("empty proxy string");
    }

    if raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with("socks5://")
        || raw.starts_with("socks4://")
        || raw.starts_with("socks5h://")
    {
        return Ok(raw.to_string());
    }

    if raw.contains('@') && !raw.contains("://") {
        // user:pass@host:port — encode userinfo if present
        if let Some((userinfo, hostport)) = raw.rsplit_once('@') {
            if let Some((user, pass)) = userinfo.split_once(':') {
                return Ok(format!(
                    "http://{}:{}@{}",
                    encode_userinfo(user),
                    encode_userinfo(pass),
                    hostport
                ));
            }
        }
        return Ok(format!("http://{raw}"));
    }

    // host:port:user:pass — pass may contain ':' → splitn(4) then join rest as password
    let parts: Vec<&str> = raw.splitn(4, ':').collect();
    if parts.len() == 4 {
        let host = parts[0];
        let port = parts[1];
        let user = parts[2];
        let pass = parts[3];
        if host.is_empty() || port.is_empty() {
            anyhow::bail!("invalid proxy host:port:user:pass");
        }
        return Ok(format!(
            "http://{}:{}@{}:{}",
            encode_userinfo(user),
            encode_userinfo(pass),
            host,
            port
        ));
    }

    if parts.len() == 2 {
        return Ok(format!("http://{raw}"));
    }

    // Ambiguous — still accept as host-like URL for back-compat.
    Ok(format!("http://{raw}"))
}

impl ProxyManager {
    pub fn new() -> Self {
        Self {
            proxies: Vec::new(),
        }
    }

    pub fn from_file(path: &std::path::Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read proxy file: {}", path.display()))?;
        Ok(Self::from_text(&content))
    }

    /// Parse multi-line proxy list (same formats as proxies.txt).
    /// Invalid lines are logged and skipped (not silent).
    pub fn from_text(content: &str) -> Self {
        let mut proxies = Vec::new();
        for (lineno, line) in content.lines().enumerate() {
            let l = line.trim();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            match parse_proxy(l) {
                Ok(p) => proxies.push(p),
                Err(e) => {
                    crate::rlog!(
                        "proxy line {}: skipped invalid entry ({e}): {}",
                        lineno + 1,
                        crate::safe_truncate(l, 80)
                    );
                }
            }
        }
        Self { proxies }
    }

    pub fn from_lines(lines: &[String]) -> Self {
        Self::from_text(&lines.join("\n"))
    }

    pub fn load_default() -> Self {
        let candidates = {
            let mut v = Vec::new();
            if let Ok(cwd) = std::env::current_dir() {
                v.push(cwd.join("proxies.txt"));
            }
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let mut d = dir;
                    for _ in 0..10 {
                        v.push(d.join("proxies.txt"));
                        match d.parent() {
                            Some(p) => d = p,
                            None => break,
                        }
                    }
                }
            }
            v
        };
        for path in &candidates {
            if path.exists() {
                match Self::from_file(path) {
                    Ok(pm) if !pm.is_empty() => {
                        crate::rlog!("Loaded {} proxy(ies) from {}", pm.len(), path.display());
                        return pm;
                    }
                    Ok(_) => {
                        crate::rlog!("Proxy file {} is empty", path.display());
                    }
                    Err(e) => {
                        crate::rlog!("Failed to load proxies from {}: {}", path.display(), e);
                    }
                }
            }
        }
        Self::new()
    }

    pub fn get(&self, index: usize) -> Option<&str> {
        if self.proxies.is_empty() {
            return None;
        }
        Some(self.proxies[index % self.proxies.len()].as_str())
    }

    pub fn short(&self, index: usize) -> String {
        match self.get(index) {
            Some(p) => short_proxy(p),
            None => "direct".to_string(),
        }
    }

    pub fn len(&self) -> usize {
        self.proxies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.proxies.is_empty()
    }

    /// Remap so new index `j` uses the proxy that vault wallet `indices[j]` had.
    /// Preserves "wallet #i → proxy #i" when only a subset of wallets is selected.
    pub fn remap_for_indices(&self, indices: &[usize]) -> Self {
        self.remap_for_indices_with_overrides(indices, &std::collections::HashMap::new())
    }

    /// Like [`remap_for_indices`], but `overrides` maps vault index → proxy list index.
    pub fn remap_for_indices_with_overrides(
        &self,
        indices: &[usize],
        overrides: &std::collections::HashMap<usize, usize>,
    ) -> Self {
        if self.proxies.is_empty() || indices.is_empty() {
            return Self::new();
        }
        let proxies: Vec<String> = indices
            .iter()
            .filter_map(|&vault_i| {
                let pidx = overrides.get(&vault_i).copied().unwrap_or(vault_i);
                self.get(pidx).map(|s| s.to_string())
            })
            .collect();
        Self { proxies }
    }

    /// All proxy short labels for UI dropdown (index + short).
    pub fn list_short(&self) -> Vec<(usize, String)> {
        self.proxies
            .iter()
            .enumerate()
            .map(|(i, p)| (i, short_proxy(p)))
            .collect()
    }

    /// This pool ordered fastest-first, plus how many entries that order is
    /// actually based on. `None` when no entry has a fresh healthy measurement —
    /// there is then no ranking to speak of.
    ///
    /// Tier 0: measured and healthy, by latency. Tier 1: never probed — unknown
    /// beats known-bad. Tier 2: probed and failed, kept only because a short
    /// pool still has to cover every wallet.
    fn ranked_entries(
        &self,
        cache: &ProxyLatencyCache,
        now_ts: i64,
    ) -> Option<(Vec<(u8, u64, String)>, usize)> {
        if self.proxies.is_empty() || cache.is_empty() {
            return None;
        }
        let mut ranked: Vec<(u8, u64, String)> = self
            .proxies
            .iter()
            .map(|url| {
                let label = short_proxy(url);
                match cache.fresh_entry(&label, now_ts) {
                    Some(e) if e.ok => (0u8, e.latency_ms.unwrap_or(u64::MAX), url.clone()),
                    Some(_) => (2u8, 0, url.clone()),
                    None => (1u8, 0, url.clone()),
                }
            })
            .collect();
        let measured = ranked.iter().filter(|(tier, _, _)| *tier == 0).count();
        if measured == 0 {
            return None;
        }
        // Stable: entries in the same tier keep the operator's file order.
        ranked.sort_by_key(|(tier, ms, _)| (*tier, *ms));
        Some((ranked, measured))
    }

    /// Decide, once, which proxy each wallet will use — and keep that decision
    /// on disk.
    ///
    /// The assignment has to be made before authentication, not at mint time:
    /// a wallet's SIWE session is issued to the exit IP it authenticated from,
    /// and re-ranking between auth and mint would move it to a different one.
    /// `addresses` is in vault order, so the fastest proxy goes to the first
    /// wallet; past the end of the pool it wraps, which is how 206 wallets share
    /// 100 proxies at two per IP.
    pub fn build_assignment(
        &self,
        addresses: &[String],
        cache: &ProxyLatencyCache,
        now_ts: i64,
    ) -> Option<HashMap<String, String>> {
        let (ranked, _) = self.ranked_entries(cache, now_ts)?;
        if addresses.is_empty() {
            return None;
        }
        Some(
            addresses
                .iter()
                .enumerate()
                .map(|(i, addr)| {
                    let (_, _, url) = &ranked[i % ranked.len()];
                    (addr.to_lowercase(), short_proxy(url))
                })
                .collect(),
        )
    }

    /// One proxy per wallet, in the caller's wallet order, from the single
    /// assignment that auth and mint both read.
    ///
    /// Precedence: the operator's manual pin, then the saved ranking, then
    /// position in the file. A label in the assignment that no longer exists in
    /// the pool falls through to position — the operator edited `proxies.txt`
    /// and the old decision no longer applies.
    pub fn pool_for_wallets(
        &self,
        wallets: &[(usize, String)],
        overrides: &HashMap<usize, usize>,
        cache: &ProxyLatencyCache,
    ) -> Self {
        if self.proxies.is_empty() || wallets.is_empty() {
            return Self::new();
        }
        let by_label: HashMap<String, &String> =
            self.proxies.iter().map(|u| (short_proxy(u), u)).collect();
        let proxies = wallets
            .iter()
            .filter_map(|(vault_idx, addr)| {
                if let Some(&pidx) = overrides.get(vault_idx) {
                    return self.get(pidx).map(|s| s.to_string());
                }
                if let Some(url) = cache
                    .assigned_label(&addr.to_lowercase())
                    .and_then(|label| by_label.get(label))
                {
                    return Some((*url).clone());
                }
                self.get(*vault_idx).map(|s| s.to_string())
            })
            .collect();
        Self { proxies }
    }

    /// Probe unique proxies (or a synthetic "direct" entry if empty).
    /// `wallet_count` maps each wallet index → health of its assigned proxy.
    ///
    /// Timings are persisted on the way out: this is the only place they are
    /// measured, and a mint cannot afford to measure them itself.
    pub async fn probe_for_wallets(&self, wallet_count: usize) -> Vec<ProxyHealth> {
        if wallet_count == 0 {
            return vec![];
        }
        if self.proxies.is_empty() {
            let h = probe_direct().await;
            return (0..wallet_count)
                .map(|i| ProxyHealth {
                    wallet_index: i,
                    label: "direct".into(),
                    ok: h.ok,
                    latency_ms: h.latency_ms,
                    error: h.error.clone(),
                })
                .collect();
        }

        // Probe each unique proxy URL once, then map to wallets.
        let mut unique: Vec<(usize, String)> = Vec::new();
        for (i, p) in self.proxies.iter().enumerate() {
            if !unique.iter().any(|(_, u)| u == p) {
                unique.push((i, p.clone()));
            }
        }
        let mut handles = Vec::new();
        for (idx, url) in unique {
            handles.push(tokio::spawn(async move {
                let health = probe_proxy_url(&url).await;
                (idx, url, health)
            }));
        }
        let mut by_url: HashMap<String, ProbeResult> = HashMap::new();
        for h in handles {
            if let Ok((idx, url, res)) = h.await {
                let _ = idx;
                by_url.insert(url, res);
            }
        }

        // Persist: this is the only place latency is measured, and neither auth
        // nor mint has room to measure it themselves.
        let mut cache = ProxyLatencyCache::load();
        let now = chrono::Utc::now().timestamp();
        for (url, res) in &by_url {
            cache.record(&short_proxy(url), res.ok, res.latency_ms, now);
        }
        if let Err(e) = cache.save() {
            crate::rlog!("proxy latency cache not saved: {e}");
        }

        (0..wallet_count)
            .map(|i| {
                let url = self.get(i).unwrap_or("");
                let label = self.short(i);
                match by_url.get(url) {
                    Some(r) => ProxyHealth {
                        wallet_index: i,
                        label,
                        ok: r.ok,
                        latency_ms: r.latency_ms,
                        error: r.error.clone(),
                    },
                    None => ProxyHealth {
                        wallet_index: i,
                        label,
                        ok: false,
                        latency_ms: None,
                        error: Some("probe missing".into()),
                    },
                }
            })
            .collect()
    }
}

/// One proxy's last probe, keyed in [`ProxyLatencyCache`] by its short label.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LatencyEntry {
    pub ok: bool,
    pub latency_ms: Option<u64>,
    pub probed_at: i64,
}

/// Probe timings persisted across runs.
///
/// Keyed by the credential-free short label (`host:port`), never by the proxy
/// URL: this file sits next to the state files and must not hold passwords.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProxyLatencyCache {
    entries: HashMap<String, LatencyEntry>,
    /// Wallet address (lowercased) → proxy short label. Written when the
    /// operator probes, read by both authentication and mint, so one wallet
    /// keeps one exit IP from its SIWE signature through to its transaction.
    #[serde(default)]
    assignment: HashMap<String, String>,
}

fn latency_cache_path() -> std::path::PathBuf {
    match std::env::current_dir() {
        Ok(dir) => dir.join(LATENCY_CACHE_FILE),
        Err(_) => std::path::PathBuf::from(LATENCY_CACHE_FILE),
    }
}

impl ProxyLatencyCache {
    /// A missing or damaged file is not an error: ranking is an optimisation,
    /// and losing it must never stop a mint.
    pub fn load() -> Self {
        let path = latency_cache_path();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(e) => {
                crate::rlog!("proxy latency cache {} unreadable: {e}", path.display());
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = latency_cache_path();
        let json = serde_json::to_string_pretty(self).context("serialize proxy latency cache")?;
        std::fs::write(&path, json)
            .with_context(|| format!("write {}", path.display()))
    }

    pub fn record(&mut self, label: &str, ok: bool, latency_ms: Option<u64>, probed_at: i64) {
        self.entries.insert(
            label.to_string(),
            LatencyEntry {
                ok,
                latency_ms,
                probed_at,
            },
        );
    }

    /// The entry for `label`, or `None` if it was never probed or is too old.
    pub fn fresh_entry(&self, label: &str, now_ts: i64) -> Option<&LatencyEntry> {
        self.entries
            .get(label)
            .filter(|e| now_ts - e.probed_at <= LATENCY_MAX_AGE_SECS)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn set_assignment(&mut self, assignment: HashMap<String, String>) {
        self.assignment = assignment;
    }

    /// Replace the entries for these wallets only, leaving every other wallet's
    /// assignment alone.
    ///
    /// A run covers a handful of wallets out of hundreds; re-assigning its six
    /// must not throw away what the other two hundred authenticated through.
    pub fn merge_assignment(&mut self, assignment: HashMap<String, String>) {
        self.assignment.extend(assignment);
    }

    pub fn assigned_label(&self, address_lower: &str) -> Option<&str> {
        self.assignment.get(address_lower).map(|s| s.as_str())
    }

    pub fn assignment_len(&self) -> usize {
        self.assignment.len()
    }
}

#[derive(Debug, Clone)]
pub struct ProxyHealth {
    pub wallet_index: usize,
    pub label: String,
    pub ok: bool,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

impl ProxyHealth {
    pub fn short_status(&self) -> String {
        if self.ok {
            match self.latency_ms {
                Some(ms) => format!("OK {}ms", ms),
                None => "OK".into(),
            }
        } else {
            "DOWN".into()
        }
    }
}

#[derive(Debug, Clone)]
struct ProbeResult {
    ok: bool,
    latency_ms: Option<u64>,
    error: Option<String>,
}

async fn probe_direct() -> ProbeResult {
    let started = std::time::Instant::now();
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProbeResult {
                ok: false,
                latency_ms: None,
                error: Some(e.to_string()),
            };
        }
    };
    match client.get("https://opensea.io/").send().await {
        Ok(resp) => classify_probe(resp.status(), started.elapsed().as_millis() as u64),
        Err(e) => ProbeResult {
            ok: false,
            latency_ms: None,
            error: Some(e.to_string()),
        },
    }
}

/// A probe is healthy only when OpenSea actually served the page.
///
/// The old rule was "any status below 500", under which Cloudflare's 403 —
/// what a blocked route answers, in 34ms — was reported as the fastest healthy
/// entry in the pool. An operator running without proxies saw a green `direct`
/// and a mint that failed on every request. A 4xx here is a route that cannot
/// fetch calldata, whatever the number.
fn classify_probe(status: reqwest::StatusCode, elapsed_ms: u64) -> ProbeResult {
    if status.is_success() || status.is_redirection() {
        return ProbeResult {
            ok: true,
            latency_ms: Some(elapsed_ms),
            error: None,
        };
    }
    let hint = match status.as_u16() {
        403 => " (blocked — Cloudflare)",
        407 => " (proxy auth failed)",
        429 => " (rate limited)",
        _ => "",
    };
    ProbeResult {
        ok: false,
        latency_ms: Some(elapsed_ms),
        error: Some(format!("HTTP {status}{hint}")),
    }
}

async fn probe_proxy_url(proxy_url: &str) -> ProbeResult {
    let started = std::time::Instant::now();
    let proxy = match reqwest::Proxy::all(proxy_url) {
        Ok(p) => p,
        Err(e) => {
            return ProbeResult {
                ok: false,
                latency_ms: None,
                error: Some(format!("bad proxy: {}", e)),
            };
        }
    };
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .proxy(proxy)
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            return ProbeResult {
                ok: false,
                latency_ms: None,
                error: Some(e.to_string()),
            };
        }
    };
    match client.get("https://opensea.io/").send().await {
        Ok(resp) => classify_probe(resp.status(), started.elapsed().as_millis() as u64),
        Err(e) => ProbeResult {
            ok: false,
            latency_ms: None,
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod rank_tests {
    use super::*;

    fn pool(urls: &[&str]) -> ProxyManager {
        ProxyManager::from_lines(&urls.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn fewer_wallets_than_proxies_take_the_fastest_ones() {
        let (p, cache) = measured_pool();
        // Two wallets, three proxies: the 2.6s entry must not be one of them.
        let map = p
            .build_assignment(&[A.to_string(), B.to_string()], &cache, NOW)
            .expect("assignment");
        assert_eq!(map.get(A).map(String::as_str), Some("fast.example:2"));
        assert_eq!(map.get(B).map(String::as_str), Some("mid.example:3"));
        assert!(!map.values().any(|l| l == "slow.example:1"));
    }

    #[test]
    fn a_failed_probe_ranks_below_one_that_was_never_taken() {
        let p = pool(&[
            "http://blocked.example:1",
            "http://unknown.example:2",
            "http://good.example:3",
        ]);
        let mut cache = ProxyLatencyCache::default();
        // A 403 in 34ms is not a fast proxy, it is a blocked one.
        cache.record("blocked.example:1", false, Some(34), NOW);
        cache.record("good.example:3", true, Some(1200), NOW);

        let map = p
            .build_assignment(&[A.to_string(), B.to_string(), C.to_string()], &cache, NOW)
            .expect("assignment");
        assert_eq!(map.get(A).map(String::as_str), Some("good.example:3"));
        assert_eq!(map.get(B).map(String::as_str), Some("unknown.example:2"));
        assert_eq!(map.get(C).map(String::as_str), Some("blocked.example:1"));
    }

    #[test]
    fn nothing_to_rank_on_leaves_the_operators_order_alone() {
        let p = pool(&["http://a.example:1", "http://b.example:2"]);
        let wallets = [A.to_string(), B.to_string()];
        assert!(p
            .build_assignment(&wallets, &ProxyLatencyCache::default(), NOW)
            .is_none());

        // Yesterday's numbers describe a different network hour.
        let mut stale = ProxyLatencyCache::default();
        stale.record("a.example:1", true, Some(500), NOW - LATENCY_MAX_AGE_SECS - 1);
        assert!(p.build_assignment(&wallets, &stale, NOW).is_none());

        // Only failures measured — still nothing worth reordering for.
        let mut all_bad = ProxyLatencyCache::default();
        all_bad.record("a.example:1", false, Some(34), NOW);
        all_bad.record("b.example:2", false, Some(40), NOW);
        assert!(p.build_assignment(&wallets, &all_bad, NOW).is_none());
    }

    const A: &str = "0xaaa0000000000000000000000000000000000001";
    const B: &str = "0xbbb0000000000000000000000000000000000002";
    const C: &str = "0xccc0000000000000000000000000000000000003";

    fn measured_pool() -> (ProxyManager, ProxyLatencyCache) {
        let p = pool(&[
            "http://slow.example:1",
            "http://fast.example:2",
            "http://mid.example:3",
        ]);
        let mut cache = ProxyLatencyCache::default();
        cache.record("slow.example:1", true, Some(2600), NOW);
        cache.record("fast.example:2", true, Some(730), NOW);
        cache.record("mid.example:3", true, Some(985), NOW);
        (p, cache)
    }

    #[test]
    fn an_assigned_wallet_keeps_its_proxy_whatever_else_runs() {
        let (p, mut cache) = measured_pool();
        let all = vec![A.to_string(), B.to_string(), C.to_string()];
        cache.set_assignment(p.build_assignment(&all, &cache, NOW).expect("assignment"));

        // The wallet that authenticated must mint from the same exit IP whether
        // the run covers every wallet or only that one.
        let full = p.pool_for_wallets(
            &[
                (0, A.into()),
                (1, B.into()),
                (2, C.into()),
            ],
            &HashMap::new(),
            &cache,
        );
        let alone = p.pool_for_wallets(&[(2, C.into())], &HashMap::new(), &cache);
        assert_eq!(full.get(2), alone.get(0));
        // Vault order takes the ranking order: first wallet, fastest proxy.
        assert_eq!(full.get(0), Some("http://fast.example:2"));
        assert_eq!(full.get(1), Some("http://mid.example:3"));
        assert_eq!(full.get(2), Some("http://slow.example:1"));
    }

    #[test]
    fn a_run_of_six_takes_the_six_fastest_without_disturbing_the_rest() {
        let (p, mut cache) = measured_pool();
        // Everyone assigned in vault order first: A gets the fastest, C the slowest.
        let all = vec![A.to_string(), B.to_string(), C.to_string()];
        cache.set_assignment(p.build_assignment(&all, &cache, NOW).expect("assignment"));
        assert_eq!(cache.assigned_label(C), Some("slow.example:1"));

        // A run covering only C: it takes the fastest proxy in the pool, and the
        // wallets that are not in the run keep what they authenticated through.
        let run = p.build_assignment(&[C.to_string()], &cache, NOW).expect("run");
        cache.merge_assignment(run);
        assert_eq!(cache.assigned_label(C), Some("fast.example:2"));
        assert_eq!(cache.assigned_label(A), Some("fast.example:2"));
        assert_eq!(cache.assigned_label(B), Some("mid.example:3"));
        assert_eq!(cache.assignment_len(), 3);
    }

    #[test]
    fn a_manual_pin_outranks_the_measurement() {
        let (p, mut cache) = measured_pool();
        cache.set_assignment(
            p.build_assignment(&[A.to_string()], &cache, NOW)
                .expect("assignment"),
        );
        let pinned = HashMap::from([(0usize, 0usize)]);
        let assigned = p.pool_for_wallets(&[(0, A.into())], &pinned, &cache);
        assert_eq!(assigned.get(0), Some("http://slow.example:1"));
    }

    #[test]
    fn an_assignment_to_a_deleted_proxy_falls_back_to_position() {
        let (p, mut cache) = measured_pool();
        cache.set_assignment(HashMap::from([(A.to_string(), "gone.example:9".to_string())]));
        // Wallet at vault index 1 gets the file's entry 1, as it always did.
        let assigned = p.pool_for_wallets(&[(1, A.into())], &HashMap::new(), &cache);
        assert_eq!(assigned.get(0), p.get(1));
    }

    #[test]
    fn without_an_assignment_the_mapping_stays_positional() {
        let (p, cache) = measured_pool();
        let assigned = p.pool_for_wallets(
            &[(2, A.into()), (0, B.into())],
            &HashMap::new(),
            &cache,
        );
        assert_eq!(assigned.get(0), p.get(2));
        assert_eq!(assigned.get(1), p.get(0));
    }

    #[test]
    fn more_wallets_than_proxies_wrap_at_two_per_ip() {
        let (p, cache) = measured_pool();
        let six: Vec<String> = (0..6).map(|i| format!("0x{i:040x}")).collect();
        let map = p.build_assignment(&six, &cache, NOW).expect("assignment");
        assert_eq!(map.len(), 6);
        let mut used: Vec<&String> = map.values().collect();
        used.sort();
        used.dedup();
        assert_eq!(used.len(), 3, "each of the three proxies serves two wallets");
    }

    #[test]
    fn latency_cache_is_keyed_without_credentials() {
        let mut cache = ProxyLatencyCache::default();
        cache.record(&short_proxy("http://user:pa55@1.2.3.4:8080"), true, Some(700), NOW);
        let json = serde_json::to_string(&cache).expect("serialize");
        assert!(!json.contains("pa55"), "{json}");
        assert!(!json.contains("user"), "{json}");
        assert!(json.contains("1.2.3.4:8080"), "{json}");
    }

    #[test]
    fn only_a_served_page_counts_as_a_healthy_probe() {
        use reqwest::StatusCode;
        assert!(classify_probe(StatusCode::OK, 700).ok);
        assert!(classify_probe(StatusCode::FOUND, 700).ok);
        // The bug this replaces: `status < 500` called all of these healthy.
        for bad in [
            StatusCode::FORBIDDEN,
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
        ] {
            let r = classify_probe(bad, 34);
            assert!(!r.ok, "{bad} must not be OK");
            assert!(r.error.is_some(), "{bad} must explain itself");
        }
        let blocked = classify_probe(StatusCode::FORBIDDEN, 34);
        assert!(blocked.error.unwrap().contains("Cloudflare"));
    }
}

#[cfg(test)]
mod mask_tests {
    use super::*;

    #[test]
    fn mask_hides_credentials_keeps_host() {
        let masked = mask_proxy_line("http://user:pa55@1.2.3.4:8080");
        assert!(!masked.contains("user"), "{masked}");
        assert!(!masked.contains("pa55"), "{masked}");
        assert!(masked.contains("1.2.3.4:8080"), "{masked}");
        assert!(masked.starts_with("http://"), "{masked}");
    }

    #[test]
    fn mask_password_containing_at_sign() {
        // Userinfo must be split on the LAST '@', not the first.
        let masked = mask_proxy_line("http://u:p@ss@host:1080");
        assert!(!masked.contains("p@ss"), "{masked}");
        assert!(masked.ends_with("host:1080"), "{masked}");
    }

    #[test]
    fn mask_leaves_credential_free_and_comment_lines() {
        assert_eq!(mask_proxy_line("socks5://host:1080"), "socks5://host:1080");
        assert_eq!(mask_proxy_line("# note"), "# note");
        assert_eq!(mask_proxy_line(""), "");
    }

    #[test]
    fn masked_list_roundtrips_unchanged() {
        let stored = "http://u1:p1@a.example:1\nhttp://u2:p2@b.example:2";
        let masked = mask_proxy_list(stored);
        assert!(!masked.contains("p1") && !masked.contains("p2"), "{masked}");
        // Saving the untouched masked list must restore the real credentials.
        assert_eq!(merge_masked_proxy_list(&masked, stored), stored);
    }

    #[test]
    fn merge_preserves_reorder_and_delete() {
        let stored = "http://u1:p1@a.example:1\nhttp://u2:p2@b.example:2";
        let masked: Vec<&str> = ["http://••••@b.example:2", "http://••••@a.example:1"].to_vec();
        let out = merge_masked_proxy_list(&masked.join("\n"), stored);
        assert_eq!(
            out, "http://u2:p2@b.example:2\nhttp://u1:p1@a.example:1",
            "reorder must keep credentials with their host"
        );
        // Deleting a line drops only that entry.
        let out = merge_masked_proxy_list("http://••••@a.example:1", stored);
        assert_eq!(out, "http://u1:p1@a.example:1");
    }

    #[test]
    fn merge_keeps_newly_typed_line_verbatim() {
        let stored = "http://u1:p1@a.example:1";
        let out =
            merge_masked_proxy_list("http://••••@a.example:1\nhttp://new:pw@c.example:3", stored);
        assert_eq!(out, "http://u1:p1@a.example:1\nhttp://new:pw@c.example:3");
    }

    #[test]
    fn merge_drops_masked_line_for_unknown_host() {
        // A mask the UI invented has no credentials to restore — saving it would
        // persist a literally unusable proxy.
        let out = merge_masked_proxy_list("http://••••@ghost.example:9", "");
        assert_eq!(out, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_http_url() {
        assert_eq!(parse_proxy("http://host:8080").unwrap(), "http://host:8080");
    }

    #[test]
    fn parse_socks5() {
        assert_eq!(
            parse_proxy("socks5://host:1080").unwrap(),
            "socks5://host:1080"
        );
    }

    #[test]
    fn parse_user_pass_at_host_port() {
        assert_eq!(
            parse_proxy("user:pass@host:8080").unwrap(),
            "http://user:pass@host:8080"
        );
    }

    #[test]
    fn parse_host_port_user_pass() {
        assert_eq!(
            parse_proxy("host:8080:user:pass").unwrap(),
            "http://user:pass@host:8080"
        );
    }

    #[test]
    fn parse_host_port() {
        assert_eq!(parse_proxy("host:8080").unwrap(), "http://host:8080");
    }

    #[test]
    fn parse_empty_fails() {
        assert!(parse_proxy("").is_err());
    }

    #[test]
    fn parse_password_with_colon() {
        // host:port:user:p:ass → pass = "p:ass"
        let u = parse_proxy("1.2.3.4:8080:myuser:p:ass:word").unwrap();
        assert!(u.starts_with("http://myuser:"), "{u}");
        assert!(u.contains("@1.2.3.4:8080"), "{u}");
        // colon in password must be percent-encoded
        assert!(u.contains("%3A") || u.contains("p%3Aass"), "{u}");
    }

    #[test]
    fn parse_userinfo_encodes_at() {
        let u = parse_proxy("user:p@ss@host:8080").unwrap();
        // user:p@ss@host:8080 is ambiguous with rsplit @ — last @ is hostport
        assert!(u.contains("host:8080"), "{u}");
    }

    #[test]
    fn from_text_skips_empty_not_all() {
        let pm = ProxyManager::from_text("host:8080\n\n# comment\nbad::::too:many:colons:maybe\n");
        // "bad::::..." with splitn(4) still parses as 4 parts
        assert!(!pm.is_empty(), "at least host:8080");
    }
}
