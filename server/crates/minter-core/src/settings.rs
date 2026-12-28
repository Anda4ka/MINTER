//! App settings: persisted as `config.json` (no manual .env required).
//!
//! Keys, RPC endpoints, gas and mint flags are edited in CLI/Desktop Settings UI.
//! Optional one-time migration still reads legacy `.env` if present.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::types::{
    beep_from_env, export_results_from_env, quiet_from_env, skip_preflight_from_env,
};

/// All operator-facing configuration (saved to config.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    // ── Network / providers ──────────────────────────────────────────
    /// Alchemy API key → auto eth/base/polygon mainnet RPCs.
    pub alchemy_api_key: String,
    /// OpenSea REST key (`x-api-key`). Listings + Seaport fulfill. Never log.
    #[serde(default)]
    pub opensea_api_key: String,
    /// Optional instant-key issuer endpoint (Phase 4). Config-driven: empty
    /// disables instant issuance with a typed blocker — no hardcoded URL.
    #[serde(default)]
    pub opensea_issuer_url: String,
    /// Comma-separated custom RPC URLs (any chain).
    pub rpc_urls: String,
    pub rpc_url_ethereum: String,
    pub rpc_url_base: String,
    pub rpc_url_polygon: String,
    /// Proxies: one per line (host:port:user:pass, socks5://…, http://…).
    /// Field name kept as `proxy_url` for backward-compatible config.json.
    pub proxy_url: String,
    /// Flashbots relay URL (Ethereum mainnet bundles). Empty → default relay.
    pub flashbots_relay_url: String,
    /// How many next blocks to target when sending a bundle.
    pub flashbots_max_blocks: u64,
    /// Delay between Flashbots resubmits (ms).
    pub flashbots_resubmit_ms: u64,

    // ── Gas / mint behaviour ─────────────────────────────────────────
    pub gas_limit: u64,
    pub use_gql: bool,
    pub priority_fee_gwei: String,
    pub base_fee_multiplier: String,
    pub gas_multiplier: String,
    pub max_retries: u32,
    pub quiet: bool,
    /// Legacy flag; LIVE OpenSea mint always uses fixed gas regardless.
    /// Kept for dry-run / advanced. Default ON so old mental model matches fast mint.
    #[serde(default = "default_true")]
    pub skip_preflight: bool,
    pub beep: bool,
    pub export_results: bool,

    // ── Safety ───────────────────────────────────────────────────────
    /// Default dry-run preference (UI may override per run).
    pub dry_run: bool,
    /// Typed-LIVE prompt before a live spend. Off — the operator asked it gone.
    #[serde(default)]
    pub require_live_confirm: bool,
    /// Auto-lock vault after N minutes idle (0 = off). Default 30.
    #[serde(default = "default_idle_lock_minutes")]
    pub idle_lock_minutes: u32,
    /// Raw sniper fee refresh at fire: mainnetOnly | always | never.
    #[serde(default)]
    pub fee_refresh_at_fire: String,

    // ── Mint Calendar ────────────────────────────────────────────────
    /// Calendar feature switch (feed + scheduled WL scans).
    #[serde(default = "default_true")]
    pub calendar_enabled: bool,
    /// Chains the drops feed subscribes to. Empty = all chains.
    #[serde(default = "default_calendar_chains")]
    pub calendar_chains: Vec<String>,
    /// How far ahead a gated stage may sit to enter a WL scan (hours).
    #[serde(default = "default_calendar_horizon_hours")]
    pub calendar_horizon_hours: u32,
    /// Scheduled WL scan interval (3–6h; phase-2 daemon reads this).
    #[serde(default = "default_calendar_scan_interval_hours")]
    pub calendar_scan_interval_hours: u32,
    /// Wallet selection for scans: "all" (only mode for now).
    #[serde(default)]
    pub calendar_wallet_mode: String,
    /// Extra out-of-order scan at T−6h before a gated start (phase 2).
    #[serde(default)]
    pub calendar_pre_mint_scan: bool,

    // ── Telegram alerts (member's own bot) ───────────────────────────
    /// BotFather token. Secret — masked in the UI, never logged.
    #[serde(default)]
    pub telegram_bot_token: String,
    /// Chat id the bot alerts into (from /start).
    #[serde(default)]
    pub telegram_chat_id: String,
    /// kind \u2192 enabled. Unknown kinds default on.
    #[serde(default)]
    pub telegram_alerts: std::collections::BTreeMap<String, bool>,

    // \u2500\u2500 Strategy execution (Phase 2.5 rollback switch) \u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500\u2500
    /// Versioned block: `engine = legacy | strategy` with absolute safety
    /// caps. Default `legacy` for every pre-existing config \u2014 flipping to
    /// `strategy` routes supported commands through the engine; flipping back
    /// needs no migration.
    #[serde(default)]
    pub strategy_execution: crate::strategy::wiring::StrategyExecutionSettings,
}

fn default_true() -> bool {
    true
}

fn default_idle_lock_minutes() -> u32 {
    30
}

fn default_calendar_chains() -> Vec<String> {
    ["ethereum", "base", "robinhood", "ink", "arc", "hyperevm"]
        .iter()
        .map(|s| s.to_string())
        .collect()
}

fn default_calendar_horizon_hours() -> u32 {
    168
}

fn default_calendar_scan_interval_hours() -> u32 {
    6
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            alchemy_api_key: String::new(),
            opensea_api_key: String::new(),
            opensea_issuer_url: String::new(),
            rpc_urls: String::new(),
            rpc_url_ethereum: String::new(),
            rpc_url_base: String::new(),
            rpc_url_polygon: String::new(),
            proxy_url: String::new(),
            flashbots_relay_url: String::new(),
            flashbots_max_blocks: 3,
            flashbots_resubmit_ms: 1200,
            gas_limit: 250_000,
            use_gql: false,
            priority_fee_gwei: "auto".to_string(),
            base_fee_multiplier: "2.0".to_string(),
            gas_multiplier: "1.15".to_string(),
            max_retries: 20,
            quiet: false,
            skip_preflight: true,
            beep: true,
            export_results: true,
            dry_run: true,
            require_live_confirm: false,
            idle_lock_minutes: 30,
            fee_refresh_at_fire: "mainnetOnly".to_string(),
            calendar_enabled: true,
            calendar_chains: default_calendar_chains(),
            calendar_horizon_hours: default_calendar_horizon_hours(),
            calendar_scan_interval_hours: default_calendar_scan_interval_hours(),
            calendar_wallet_mode: "all".to_string(),
            calendar_pre_mint_scan: false,
            telegram_bot_token: String::new(),
            telegram_chat_id: String::new(),
            telegram_alerts: Default::default(),
            strategy_execution: Default::default(),
        }
    }
}

/// Env keys owned by Settings Connection fields (config.json is source of truth).
/// Cleared from in-memory env / `.env` when the matching Settings field is empty.
pub const MANAGED_CONNECTION_ENV_KEYS: &[&str] = &[
    "ALCHEMY_API_KEY",
    "ALCHEMYAPIKEY",
    "alchemyapikey",
    "RPC_URL",
    "RPC_URLS",
    "RPC_URL_ETHEREUM",
    "ETHEREUM_RPC_URL",
    "RPC_URLS_ETHEREUM",
    "RPC_URL_BASE",
    "BASE_RPC_URL",
    "RPC_URLS_BASE",
    "RPC_URL_POLYGON",
    "POLYGON_RPC_URL",
];

impl Settings {
    pub fn config_path_default() -> PathBuf {
        PathBuf::from("config.json")
    }

    /// Load settings: `config.json` is authoritative when present.
    ///
    /// Legacy `.env` is only used to **seed** a first install (no config yet).
    /// Once config exists, empty RPC/Alchemy fields stay empty — they are **not**
    /// re-filled from stale `.env` lines (that made "clear Settings" a no-op).
    pub fn load(config_path: &Path, env_path: Option<&Path>) -> Self {
        let config_exists = config_path.exists();
        let mut s = if config_exists {
            match std::fs::read_to_string(config_path) {
                Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
                Err(_) => Self::default(),
            }
        } else {
            Self::default()
        };

        if let Some(env_path) = env_path {
            if env_path.exists() {
                let env = load_simple_env(env_path);
                if config_exists {
                    // Config wins for connection. Still allow non-connection flags
                    // only if missing from config defaults? Skip entirely — config
                    // already holds gas/flags from last Save.
                } else {
                    // First install: full migration from .env
                    s.merge_from_env_map(&env, /*only_if_empty*/ false);
                }
            }
        }
        s.load_proxies_file_if_empty(config_path);
        s
    }

    /// Clear Alchemy + all custom RPC URL fields (connection block).
    pub fn clear_connection(&mut self) {
        self.alchemy_api_key.clear();
        self.rpc_urls.clear();
        self.rpc_url_ethereum.clear();
        self.rpc_url_base.clear();
        self.rpc_url_polygon.clear();
    }

    /// Drop managed connection keys from an env map, then apply [`to_env_map`].
    pub fn apply_connection_to_env(&self, env: &mut HashMap<String, String>) {
        for k in MANAGED_CONNECTION_ENV_KEYS {
            env.remove(*k);
        }
        for (k, v) in self.to_env_map() {
            env.insert(k, v);
        }
    }

    /// Backward-compatible load purely from env map (CLI mint paths).
    pub fn load_from_env(env: &HashMap<String, String>) -> Self {
        let mut s = Self::default();
        s.merge_from_env_map(env, false);
        s
    }

    /// Merge env keys into self.
    /// If `only_if_empty`, only fill fields that are still default/empty (migration).
    fn merge_from_env_map(&mut self, env: &HashMap<String, String>, only_if_empty: bool) {
        let take = |cur: &str, key_vals: &[&str]| -> Option<String> {
            if only_if_empty && !cur.trim().is_empty() {
                return None;
            }
            for k in key_vals {
                if let Some(v) = env.get(*k) {
                    let t = v.trim();
                    if !t.is_empty() && t != "YOUR_ALCHEMY_KEY" {
                        return Some(t.to_string());
                    }
                }
            }
            None
        };

        if let Some(v) = take(
            &self.alchemy_api_key,
            &["ALCHEMY_API_KEY", "ALCHEMYAPIKEY", "alchemyapikey"],
        ) {
            self.alchemy_api_key = v;
        }
        if let Some(v) = take(&self.rpc_urls, &["RPC_URLS", "RPC_URL"]) {
            // Prefer multi if present
            if let Some(multi) = env.get("RPC_URLS").filter(|s| !s.trim().is_empty()) {
                self.rpc_urls = multi.trim().to_string();
            } else {
                self.rpc_urls = v;
            }
        }
        if let Some(v) = take(
            &self.rpc_url_ethereum,
            &["RPC_URL_ETHEREUM", "ETHEREUM_RPC_URL", "RPC_URLS_ETHEREUM"],
        ) {
            self.rpc_url_ethereum = v;
        }
        if let Some(v) = take(
            &self.rpc_url_base,
            &["RPC_URL_BASE", "BASE_RPC_URL", "RPC_URLS_BASE"],
        ) {
            self.rpc_url_base = v;
        }
        if let Some(v) = take(
            &self.rpc_url_polygon,
            &["RPC_URL_POLYGON", "POLYGON_RPC_URL"],
        ) {
            self.rpc_url_polygon = v;
        }
        if let Some(v) = take(&self.proxy_url, &["PROXY_URL", "HTTP_PROXY", "HTTPS_PROXY"]) {
            // Single-line env; append if multi-line already empty
            if self.proxy_lines().is_empty() {
                self.proxy_url = v;
            } else if !self.proxy_lines().iter().any(|l| l == &v) {
                if !self.proxy_url.ends_with('\n') && !self.proxy_url.is_empty() {
                    self.proxy_url.push('\n');
                }
                self.proxy_url.push_str(&v);
                self.proxy_url.push('\n');
            }
        }
        if let Some(v) = take(
            &self.flashbots_relay_url,
            &["FLASHBOTS_RELAY_URL", "FLASHBOTS_RELAY"],
        ) {
            self.flashbots_relay_url = v;
        }
        if !only_if_empty || self.flashbots_max_blocks == Self::default().flashbots_max_blocks {
            if let Some(n) = env
                .get("FLASHBOTS_MAX_BLOCKS")
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                if n > 0 {
                    self.flashbots_max_blocks = n.min(20);
                }
            }
        }
        // `to_env_map` writes FLASHBOTS_RESUBMIT_MS but nothing read it back, so
        // every env refresh overlaid the default 1200 on top of the operator's
        // value and legacy-.env migration silently dropped it.
        if !only_if_empty || self.flashbots_resubmit_ms == Self::default().flashbots_resubmit_ms {
            if let Some(ms) = env
                .get("FLASHBOTS_RESUBMIT_MS")
                .and_then(|v| v.trim().parse::<u64>().ok())
            {
                if ms >= 200 {
                    self.flashbots_resubmit_ms = ms;
                }
            }
        }

        if !only_if_empty || self.gas_limit == Self::default().gas_limit {
            if let Some(v) = env.get("GAS_LIMIT").and_then(|v| v.parse().ok()) {
                self.gas_limit = v;
            }
        }
        if let Some(v) = env.get("USE_GQL") {
            if !only_if_empty || !self.use_gql {
                self.use_gql = v == "1" || v.eq_ignore_ascii_case("true");
            }
        }
        if let Some(v) = take(&self.priority_fee_gwei, &["PRIORITY_FEE_GWEI"]) {
            if !only_if_empty || self.priority_fee_gwei == "auto" {
                self.priority_fee_gwei = v;
            }
        } else if let Some(v) = env.get("PRIORITY_FEE_GWEI") {
            if !only_if_empty {
                self.priority_fee_gwei = v.clone();
            }
        }
        if let Some(v) = env.get("BASE_FEE_MULTIPLIER") {
            if !only_if_empty || self.base_fee_multiplier == "2.0" {
                self.base_fee_multiplier = v.clone();
            }
        }
        if let Some(v) = env.get("GAS_MULTIPLIER") {
            if !only_if_empty || self.gas_multiplier == "1.15" {
                self.gas_multiplier = v.clone();
            }
        }
        if let Some(v) = env.get("MAX_RETRIES").and_then(|v| v.parse().ok()) {
            if !only_if_empty || self.max_retries == 20 {
                self.max_retries = v;
            }
        }

        if !only_if_empty {
            self.quiet = quiet_from_env(env);
            self.skip_preflight = skip_preflight_from_env(env);
            self.beep = beep_from_env(env);
            self.export_results = export_results_from_env(env);
            if env.contains_key("DRY_RUN") {
                // Fail-safe: only an explicit falsy value disables dry-run.
                self.dry_run = crate::types::dry_run_from_env(env);
            }
        } else {
            // Migration: only apply flags if env explicitly sets them
            if env.contains_key("QUIET") {
                self.quiet = quiet_from_env(env);
            }
            if env.contains_key("SKIP_PREFLIGHT") {
                self.skip_preflight = skip_preflight_from_env(env);
            }
            if env.contains_key("BEEP") {
                self.beep = beep_from_env(env);
            }
            if env.contains_key("EXPORT_RESULTS") {
                self.export_results = export_results_from_env(env);
            }
            if env.contains_key("DRY_RUN") {
                // Fail-safe: only an explicit falsy value disables dry-run.
                self.dry_run = crate::types::dry_run_from_env(env);
            }
        }
    }

    /// Fast mint defaults (legacy name: "sniper preset"). Same as product defaults —
    /// not a separate mode. Prefer leaving Settings alone.
    pub fn apply_sniper_preset(&mut self) {
        self.gas_limit = 250_000;
        self.use_gql = false;
        self.priority_fee_gwei = "auto".to_string();
        self.base_fee_multiplier = "2.0".to_string();
        self.gas_multiplier = "1.15".to_string();
        self.max_retries = 20;
        self.quiet = false;
        self.skip_preflight = true;
        self.beep = true;
        self.export_results = true;
        // Keep LIVE confirm — safety default; not a "sniper mode".
    }

    /// Non-empty proxy lines (comments `#…` stripped).
    pub fn proxy_lines(&self) -> Vec<String> {
        self.proxy_url
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect()
    }

    pub fn proxy_count(&self) -> usize {
        self.proxy_lines().len()
    }

    /// Normalize multi-line proxy text (trim empty trailing lines, unify newlines).
    pub fn set_proxies_text(&mut self, text: &str) {
        let lines: Vec<&str> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .collect();
        self.proxy_url = lines.join("\n");
        if !self.proxy_url.is_empty() {
            self.proxy_url.push('\n');
        }
    }

    /// Write `proxies.txt` next to config (for CLI mint ProxyManager).
    pub fn save_proxies_file(&self, next_to_config: &Path) -> anyhow::Result<()> {
        let path = next_to_config
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("proxies.txt"))
            .unwrap_or_else(|| PathBuf::from("proxies.txt"));
        let lines = self.proxy_lines();
        if lines.is_empty() {
            // Don't delete existing file if user cleared settings accidentally without intent;
            // write empty only if we own the file or it doesn't exist.
            if path.exists() {
                // Same atomic + owner-only path as the body write below: even
                // this stub lands where credentials are usually stored.
                Self::atomic_write_bytes(&path, "# empty — no proxies in Settings\n".as_bytes())?;
            }
            return Ok(());
        }
        let mut body = String::from("# managed by minter Settings (one proxy per line)\n");
        for l in lines {
            body.push_str(&l);
            body.push('\n');
        }
        // proxies.txt holds `user:pass@host` credentials: temp → fsync →
        // rename with mode 0600 (see atomic_write_bytes), never a direct write.
        Self::atomic_write_bytes(&path, body.as_bytes())?;
        Ok(())
    }

    fn load_proxies_file_if_empty(&mut self, next_to_config: &Path) {
        if !self.proxy_lines().is_empty() {
            return;
        }
        let path = next_to_config
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("proxies.txt"))
            .unwrap_or_else(|| PathBuf::from("proxies.txt"));
        if !path.exists() {
            return;
        }
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let lines: Vec<&str> = raw
                .lines()
                .map(|l| l.trim())
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .collect();
            if !lines.is_empty() {
                self.proxy_url = lines.join("\n") + "\n";
            }
        }
    }

    /// Persist as pretty JSON. Creates parent dirs if needed.
    /// Crash-safe: write temp + fsync + rename (same pattern as vault).
    pub fn save(&self, config_path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = config_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let raw = serde_json::to_string_pretty(self)? + "\n";
        Self::atomic_write_bytes(config_path, raw.as_bytes())?;
        let _ = self.save_proxies_file(config_path);
        Ok(())
    }

    /// Atomic write used by config save (public for tests).
    ///
    /// Unique temp file in the target dir → write with owner-only mode from
    /// creation → fsync → rename. Errors propagate (with the temp cleaned up);
    /// the destination is never written to directly, so a transient failure
    /// cannot truncate the live file.
    pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> anyhow::Result<()> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // Unique per process + call: two concurrent saves of the same file
        // (e.g. a UI save racing a background save) must not share a temp.
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(
            ".tmp.{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp_path = PathBuf::from(tmp);
        {
            // config.json holds secrets (e.g. Alchemy API key) in plaintext, so
            // restrict it to the owner on unix — same posture as the key vault.
            // The mode is set at creation: no window where the temp is 0644.
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts
                .open(&tmp_path)
                .with_context(|| format!("create temp {}", tmp_path.display()))?;
            file.write_all(data).context("write config temp")?;
            file.sync_all().context("fsync config temp")?;
        }
        // `rename` over an existing file is atomic on unix, which is the whole
        // point: a reader sees either the old file or the new one, never a
        // partial write. Windows keeps the .bak dance for the same effect.
        #[cfg(windows)]
        {
            let mut bak = path.as_os_str().to_owned();
            bak.push(".bak");
            let bak_path = PathBuf::from(bak);
            let _ = std::fs::remove_file(&bak_path);
            let _ = std::fs::rename(path, &bak_path);
            match std::fs::rename(&tmp_path, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&bak_path);
                }
                Err(e) => {
                    let _ = std::fs::rename(&bak_path, path);
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(e).context("rename config into place");
                }
            }
        }
        #[cfg(not(windows))]
        {
            if let Err(e) = std::fs::rename(&tmp_path, path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(e).context("rename config into place");
            }
        }
        Ok(())
    }

    /// Optional mirror into `.env` so older helpers that re-read the file stay in sync.
    /// Primary store is always `config.json` via [`Settings::save`].
    ///
    /// Managed connection keys that are **empty** in Settings are **removed** from
    /// `.env` (not left as stale lines). That way clearing Alchemy/RPC in the UI
    /// and Save actually sticks after restart.
    pub fn save_to_env_file(&self, env_path: &PathBuf) -> anyhow::Result<()> {
        // Ensure config.json exists beside .env (or cwd)
        let config = env_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("config.json"))
            .unwrap_or_else(|| PathBuf::from("config.json"));
        self.save(&config)?;

        let existing = if env_path.exists() {
            std::fs::read_to_string(env_path)?
        } else {
            String::new()
        };
        let managed: HashMap<String, String> = self.to_env_map();
        let mut lines: Vec<String> = Vec::new();
        for line in existing.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                lines.push(line.to_string());
                continue;
            }
            let key = trimmed.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
            if key.is_empty() {
                lines.push(line.to_string());
                continue;
            }
            // Drop stale managed connection keys; re-add from map below.
            if MANAGED_CONNECTION_ENV_KEYS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(key))
            {
                continue;
            }
            // Other keys written by to_env_map (gas flags etc.) — update if present
            if managed.contains_key(key) {
                continue; // rewritten below
            }
            lines.push(line.to_string());
        }
        for (key, value) in &managed {
            if let Some(line) = lines.iter_mut().find(|l| {
                let l = l.trim();
                l.starts_with(key.as_str()) && l[key.len()..].starts_with('=')
            }) {
                *line = format!("{}={}", key, value);
            } else {
                lines.push(format!("{}={}", key, value));
            }
        }
        let content = lines.join("\n") + "\n";
        std::fs::write(env_path, content)?;
        Ok(())
    }

    /// Flat env map so existing mint/RPC code keeps working.
    pub fn to_env_map(&self) -> HashMap<String, String> {
        let mut m = HashMap::new();
        if !self.alchemy_api_key.trim().is_empty() {
            m.insert(
                "ALCHEMY_API_KEY".to_string(),
                self.alchemy_api_key.trim().to_string(),
            );
        }
        if !self.rpc_urls.trim().is_empty() {
            let v = self.rpc_urls.trim().to_string();
            m.insert("RPC_URLS".to_string(), v.clone());
            // first URL also as RPC_URL
            if let Some(first) = v.split(',').map(str::trim).find(|s| !s.is_empty()) {
                m.insert("RPC_URL".to_string(), first.to_string());
            }
        }
        if !self.rpc_url_ethereum.trim().is_empty() {
            m.insert(
                "RPC_URL_ETHEREUM".to_string(),
                self.rpc_url_ethereum.trim().to_string(),
            );
            m.insert(
                "ETHEREUM_RPC_URL".to_string(),
                self.rpc_url_ethereum.trim().to_string(),
            );
        }
        if !self.rpc_url_base.trim().is_empty() {
            m.insert(
                "RPC_URL_BASE".to_string(),
                self.rpc_url_base.trim().to_string(),
            );
            m.insert(
                "BASE_RPC_URL".to_string(),
                self.rpc_url_base.trim().to_string(),
            );
        }
        if !self.rpc_url_polygon.trim().is_empty() {
            m.insert(
                "RPC_URL_POLYGON".to_string(),
                self.rpc_url_polygon.trim().to_string(),
            );
            m.insert(
                "POLYGON_RPC_URL".to_string(),
                self.rpc_url_polygon.trim().to_string(),
            );
        }
        // First proxy as PROXY_URL for single-proxy helpers; full list lives in proxies.txt
        if let Some(first) = self.proxy_lines().into_iter().next() {
            m.insert("PROXY_URL".to_string(), first);
        }
        if !self.flashbots_relay_url.trim().is_empty() {
            m.insert(
                "FLASHBOTS_RELAY_URL".to_string(),
                self.flashbots_relay_url.trim().to_string(),
            );
        }
        if self.flashbots_max_blocks > 0 {
            m.insert(
                "FLASHBOTS_MAX_BLOCKS".to_string(),
                self.flashbots_max_blocks.to_string(),
            );
        }
        if self.flashbots_resubmit_ms >= 200 {
            m.insert(
                "FLASHBOTS_RESUBMIT_MS".to_string(),
                self.flashbots_resubmit_ms.to_string(),
            );
        }

        m.insert("GAS_LIMIT".to_string(), self.gas_limit.to_string());
        m.insert(
            "USE_GQL".to_string(),
            if self.use_gql { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "PRIORITY_FEE_GWEI".to_string(),
            self.priority_fee_gwei.clone(),
        );
        m.insert(
            "BASE_FEE_MULTIPLIER".to_string(),
            self.base_fee_multiplier.clone(),
        );
        m.insert("GAS_MULTIPLIER".to_string(), self.gas_multiplier.clone());
        m.insert("MAX_RETRIES".to_string(), self.max_retries.to_string());
        m.insert(
            "QUIET".to_string(),
            if self.quiet { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "SKIP_PREFLIGHT".to_string(),
            if self.skip_preflight { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "BEEP".to_string(),
            if self.beep { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "EXPORT_RESULTS".to_string(),
            if self.export_results { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "DRY_RUN".to_string(),
            if self.dry_run { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "REQUIRE_LIVE_CONFIRM".to_string(),
            if self.require_live_confirm { "1" } else { "0" }.to_string(),
        );
        m.insert(
            "IDLE_LOCK_MINUTES".to_string(),
            self.idle_lock_minutes.to_string(),
        );
        m.insert(
            "FEE_REFRESH_AT_FIRE".to_string(),
            if self.fee_refresh_at_fire.trim().is_empty() {
                "mainnetOnly".to_string()
            } else {
                self.fee_refresh_at_fire.trim().to_string()
            },
        );
        m
    }

    pub fn fee_refresh_mode(&self) -> crate::safety_policy::FeeRefreshMode {
        crate::safety_policy::FeeRefreshMode::parse(&self.fee_refresh_at_fire)
    }

    /// True if any RPC source is configured.
    pub fn has_rpc(&self) -> bool {
        !self.alchemy_api_key.trim().is_empty()
            || !self.rpc_urls.trim().is_empty()
            || !self.rpc_url_ethereum.trim().is_empty()
            || !self.rpc_url_base.trim().is_empty()
            || !self.rpc_url_polygon.trim().is_empty()
    }

    /// Mask secrets for UI display (last 4 chars).
    pub fn alchemy_masked(&self) -> String {
        mask_secret(&self.alchemy_api_key)
    }

    pub fn opensea_masked(&self) -> String {
        mask_secret(&self.opensea_api_key)
    }

    pub fn telegram_masked(&self) -> String {
        mask_secret(&self.telegram_bot_token)
    }
}

fn mask_secret(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.len() <= 4 {
        return "****".to_string();
    }
    // Char-based tail (never byte-slice a &str: a non-ASCII trailing byte would
    // panic on a non-char-boundary index — the same class safe_truncate fixed) (audit L8).
    let tail: String = {
        let mut c: Vec<char> = t.chars().rev().take(4).collect();
        c.reverse();
        c.into_iter().collect()
    };
    format!("…{}", tail)
}

fn load_simple_env(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Ok(content) = std::fs::read_to_string(path) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line
                .strip_prefix("export ")
                .or_else(|| line.strip_prefix("export\t"))
                .unwrap_or(line)
                .trim();
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.is_empty() {
                continue;
            }
            let val = val.trim();
            let val = if val.len() >= 2
                && ((val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\'')))
            {
                val[1..val.len() - 1].to_string()
            } else {
                val.to_string()
            };
            map.insert(key.to_string(), val);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn roundtrip_config_json() {
        let dir = std::env::temp_dir().join(format!("minter-settings-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        let mut s = Settings::default();
        s.alchemy_api_key = "testkey123456".into();
        s.rpc_urls = "https://example.com/rpc".into();
        s.gas_limit = 300_000;
        s.save(&path).unwrap();
        let loaded = Settings::load(&path, None);
        assert_eq!(loaded.alchemy_api_key, "testkey123456");
        assert_eq!(loaded.rpc_urls, "https://example.com/rpc");
        assert_eq!(loaded.gas_limit, 300_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_from_env() {
        let dir = std::env::temp_dir().join(format!("minter-env-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let env_path = dir.join(".env");
        let mut f = std::fs::File::create(&env_path).unwrap();
        writeln!(f, "ALCHEMY_API_KEY=migrated_key").unwrap();
        writeln!(f, "GAS_LIMIT=222000").unwrap();
        let config = dir.join("config.json");
        // No config yet → full migration from .env
        let s = Settings::load(&config, Some(&env_path));
        assert_eq!(s.alchemy_api_key, "migrated_key");
        assert_eq!(s.gas_limit, 222_000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_wins_empty_connection_not_refilled_from_env() {
        let dir = std::env::temp_dir().join(format!(
            "minter-cfg-wins-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let config = dir.join("config.json");
        let env_path = dir.join(".env");
        // Stale .env still has Alchemy + eth RPC
        std::fs::write(
            &env_path,
            "ALCHEMY_API_KEY=stale_key\nRPC_URL_ETHEREUM=https://eth.example/v2/stale\n",
        )
        .unwrap();
        // Config has empty connection (user cleared Settings)
        let mut s = Settings::default();
        s.alchemy_api_key.clear();
        s.rpc_url_ethereum.clear();
        s.gas_limit = 250_000;
        s.save(&config).unwrap();
        let loaded = Settings::load(&config, Some(&env_path));
        assert!(
            loaded.alchemy_api_key.is_empty(),
            "must not re-import Alchemy from .env"
        );
        assert!(
            loaded.rpc_url_ethereum.is_empty(),
            "must not re-import RPC from .env"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_to_env_strips_cleared_connection_keys() {
        let dir = std::env::temp_dir().join(format!(
            "minter-env-strip-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let env_path = dir.join(".env");
        std::fs::write(
            &env_path,
            "ALCHEMY_API_KEY=old\nRPC_URL_ETHEREUM=https://x\nBEEP=1\n",
        )
        .unwrap();
        let mut s = Settings::default();
        s.clear_connection();
        s.beep = true;
        s.save_to_env_file(&env_path).unwrap();
        let raw = std::fs::read_to_string(&env_path).unwrap();
        assert!(
            !raw.contains("ALCHEMY_API_KEY"),
            "alchemy line must be removed: {raw}"
        );
        assert!(
            !raw.contains("RPC_URL_ETHEREUM"),
            "rpc line must be removed: {raw}"
        );
        assert!(raw.contains("BEEP=1") || raw.contains("BEEP="), "{raw}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_connection_to_env_drops_stale_keys() {
        let mut env = HashMap::new();
        env.insert("ALCHEMY_API_KEY".into(), "stale".into());
        env.insert("RPC_URL_ETHEREUM".into(), "https://stale".into());
        env.insert("CUSTOM_KEEP".into(), "yes".into());
        let s = Settings::default(); // empty connection
        s.apply_connection_to_env(&mut env);
        assert!(!env.contains_key("ALCHEMY_API_KEY"));
        assert!(!env.contains_key("RPC_URL_ETHEREUM"));
        assert_eq!(env.get("CUSTOM_KEEP").map(String::as_str), Some("yes"));
    }

    #[test]
    fn to_env_map_has_alchemy() {
        let mut s = Settings::default();
        s.alchemy_api_key = "abc".into();
        let m = s.to_env_map();
        assert_eq!(m.get("ALCHEMY_API_KEY").map(String::as_str), Some("abc"));
    }

    #[test]
    fn atomic_write_then_reload_equals_intended() {
        let dir = std::env::temp_dir().join(format!(
            "minter-atomic-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        // Pre-existing file would be replaced atomically
        std::fs::write(&path, b"{\"version\":0}\n").unwrap();
        let payload = br#"{"alchemyApiKey":"atomic_secret_xyz","gasLimit":424242}"#;
        Settings::atomic_write_bytes(&path, payload).unwrap();
        // Temp must not remain as the only good file
        assert!(path.exists());
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            raw.contains("atomic_secret_xyz")
                || raw.contains("gasLimit")
                || raw.contains("424242")
                || raw.contains("alchemy")
        );
        // Full Settings::save path
        let mut s = Settings::default();
        s.alchemy_api_key = "round_atomic_key".into();
        s.gas_limit = 111_000;
        s.save(&path).unwrap();
        let loaded = Settings::load(&path, None);
        assert_eq!(loaded.alchemy_api_key, "round_atomic_key");
        assert_eq!(loaded.gas_limit, 111_000);
        // leftover .tmp should not be the canonical path
        let tmp = path.with_extension("json.tmp");
        // after success, temp is renamed away
        assert!(
            !tmp.exists()
                || std::fs::read_to_string(&path)
                    .unwrap()
                    .contains("round_atomic_key")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flashbots_resubmit_ms_roundtrips_through_env() {
        // Regression: to_env_map exported FLASHBOTS_RESUBMIT_MS but nothing read
        // it back, so every env refresh reset the operator's value to 1200.
        let mut env = std::collections::HashMap::new();
        env.insert("FLASHBOTS_RESUBMIT_MS".to_string(), "2500".to_string());
        let mut s = Settings::default();
        s.merge_from_env_map(&env, false);
        assert_eq!(s.flashbots_resubmit_ms, 2500);

        // Full round-trip: export then re-import must preserve the value.
        let exported = s.to_env_map();
        assert_eq!(
            exported.get("FLASHBOTS_RESUBMIT_MS").map(|v| v.as_str()),
            Some("2500")
        );
        let mut s2 = Settings::default();
        s2.merge_from_env_map(&exported, false);
        assert_eq!(s2.flashbots_resubmit_ms, 2500);

        // Below the 200ms floor is ignored (keeps the default).
        let mut low = std::collections::HashMap::new();
        low.insert("FLASHBOTS_RESUBMIT_MS".to_string(), "50".to_string());
        let mut s3 = Settings::default();
        s3.merge_from_env_map(&low, false);
        assert_eq!(
            s3.flashbots_resubmit_ms,
            Settings::default().flashbots_resubmit_ms
        );
    }

    #[test]
    fn strategy_execution_block_rolls_back_without_migration() {
        // A config saved with engine=strategy loads back with it; dropping the
        // whole block (or loading it with an old binary that ignores unknown
        // fields) silently reverts to legacy — rollback needs no migration.
        let mut s = Settings::default();
        assert_eq!(
            s.strategy_execution.engine,
            crate::strategy::wiring::ExecutionEngine::Legacy
        );
        s.strategy_execution.engine = crate::strategy::wiring::ExecutionEngine::Strategy;
        let j = serde_json::to_string(&s).unwrap();
        assert!(j.contains("\"strategy_execution\""));
        assert!(j.contains("\"engine\":\"strategy\""));
        let back: Settings = serde_json::from_str(&j).unwrap();
        assert_eq!(
            back.strategy_execution.engine,
            crate::strategy::wiring::ExecutionEngine::Strategy
        );
        // Old config without the block: default legacy.
        let old = serde_json::json!({
            "alchemy_api_key": "",
            "gas_limit": 250000,
        });
        let old_settings: Settings = serde_json::from_value(old).unwrap();
        assert_eq!(
            old_settings.strategy_execution.engine,
            crate::strategy::wiring::ExecutionEngine::Legacy
        );
    }
}
