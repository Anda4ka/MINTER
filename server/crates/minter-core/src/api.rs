//! High-level API for CLI and desktop UIs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use alloy_primitives::Address;
use anyhow::{Context, Result, bail};
use zeroize::Zeroizing;

use crate::amount;
use crate::auth_cache::AuthCache;
use crate::disperse::{self, DisperseConfig};
use crate::flashbots::FlashbotsConfig;
use crate::gas;
use crate::opensea;
use crate::progress::MintReporter;
use crate::raw_mint::{self, RawMintConfig};
use crate::raw_sniper::{self, RawSniperConfig, SniperPreset, ValueMode};
use crate::rpc::RpcClient;
use crate::settings::Settings;
use crate::sweep::{self, SweepConfig, SweepEthConfig};
use crate::types::{GasMode, GasParams, MintResult, Signer, max_retries_from_env};
use crate::vault::{ImportOutcome, Vault};
use crate::{BURNER_WARNING, NO_TELEMETRY};
use alloy_primitives::U256;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Parallel `eth_getBalance` calls in [`Session::wallet_balances`]. Balance is
/// a cheap read, but a public node still rate-limits: 16 keeps a 1700-wallet
/// vault under half a minute without earning a 429.
const BALANCE_CONCURRENCY: usize = 16;

/// Shared session state for any UI.
///
/// **Security:** do not `#[derive(Debug)]` — password and private keys must never
/// appear in logs via `{:?}`. See manual [`Debug`] impl below.
#[derive(Clone)]
pub struct Session {
    vault_path: PathBuf,
    /// Primary settings store (`config.json`).
    config_path: PathBuf,
    /// Optional legacy `.env` (migration + CLI mint env map).
    env_path: PathBuf,
    password: Option<Zeroizing<String>>,
    pub signers: Vec<Signer>,
    pub settings: Settings,
    pub env: HashMap<String, String>,
    pub dry_run: bool,
    pub network_label: String,
    pub rpc_status: String,
    pub proxy_count: usize,
    pub burner_accepted: bool,
    pub last_drop: String,
    pub last_contract: String,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print password, private keys, Alchemy key, or env values.
        f.debug_struct("Session")
            .field("vault_path", &self.vault_path)
            .field("config_path", &self.config_path)
            .field("env_path", &self.env_path)
            .field(
                "password",
                &if self.password.is_some() {
                    "[set]"
                } else {
                    "[none]"
                },
            )
            .field("signers", &format_args!("[{}]", self.signers.len()))
            .field(
                "alchemy",
                &if self.settings.alchemy_api_key.trim().is_empty() {
                    "unset"
                } else {
                    "set"
                },
            )
            .field("has_rpc", &self.settings.has_rpc())
            .field("env_entries", &self.env.len())
            .field("dry_run", &self.dry_run)
            .field("network_label", &self.network_label)
            .field("rpc_status", &self.rpc_status)
            .field("proxy_count", &self.proxy_count)
            .field("burner_accepted", &self.burner_accepted)
            .field("last_drop", &self.last_drop)
            .field("last_contract", &self.last_contract)
            .finish()
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SecurityStatus {
    pub vault_exists: bool,
    pub unlocked: bool,
    pub wallet_count: usize,
    pub dry_run: bool,
    pub burner_accepted: bool,
    pub burner_warning: String,
    pub no_telemetry: String,
    pub ready: bool,
    pub ready_reason: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RpcProbeResult {
    pub url_short: String,
    pub ok: bool,
    pub chain_id: Option<u64>,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

/// Per-network RPC ping row (RPCs page multi-chain probe).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkProbeRow {
    pub chain: String,
    pub url_short: String,
    pub ok: bool,
    pub chain_id: Option<u64>,
    pub latency_ms: Option<u64>,
    pub via_proxy: bool,
    pub proxy_label: Option<String>,
    pub error: Option<String>,
    /// First URL in the mint client's list — the one a run tries first.
    pub preferred: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletInfo {
    /// 1-based display index.
    pub index: usize,
    pub address: String,
    /// Short proxy label (auto by vault index, unless overridden by caller UI).
    pub proxy: String,
    /// 0-based proxy list index used for auto mapping.
    pub proxy_index: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletBalanceRow {
    pub address: String,
    /// `None` when the balance could not be read — never a placeholder string.
    /// A dash here used to reach the UI, where `parseFloat("—")` is `NaN`, and
    /// an unreachable node made a funded wallet look empty.
    pub balance_eth: Option<String>,
    pub balance_wei: Option<String>,
    /// True only when the balance was read AND clears the dust threshold.
    /// False alone does not mean "empty" — check `error` to tell the two apart.
    pub ok: bool,
    pub error: Option<String>,
    /// Network used for this balance (e.g. base).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chain: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyListItem {
    pub index: u32,
    pub label: String,
}

/// Encrypted-at-rest notify secrets (Discord webhook URL).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct NotifySecrets {
    discord_webhook: Option<String>,
}

/// Result of a wallet-tool run: the read-only preview plus per-wallet rows.
/// `rows` is empty for preview-only calls (preview is NOT dry-run).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsRunResult {
    pub preview: crate::wallet_tools::MoneyPreview,
    pub rows: Vec<SweepResultRow>,
    pub notes: Vec<String>,
}

/// Parse an exact non-negative integer units string (token amounts, ids).
/// Rejects decimals, exponents and anything a U256 cannot hold verbatim.
pub fn parse_int_units(s: &str) -> Result<U256> {
    let t = s.trim();
    if t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()) {
        bail!("'{s}' is not an exact integer amount (raw units, no decimals)");
    }
    U256::from_str_radix(t, 10).map_err(|_| anyhow::anyhow!("'{s}' overflows uint256"))
}

impl Session {
    pub fn new(vault_path: impl Into<PathBuf>, env_path: impl Into<PathBuf>) -> Self {
        let env_path = env_path.into();
        let config_path = env_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join("config.json"))
            .unwrap_or_else(|| PathBuf::from("config.json"));
        Self::with_paths(vault_path, config_path, env_path)
    }

    pub fn with_paths(
        vault_path: impl Into<PathBuf>,
        config_path: impl Into<PathBuf>,
        env_path: impl Into<PathBuf>,
    ) -> Self {
        let vault_path = vault_path.into();
        let config_path = config_path.into();
        let env_path = env_path.into();

        let settings = Settings::load(&config_path, Some(&env_path));
        let mut env = load_env_file(&env_path);
        // config.json owns connection keys — drop stale .env RPC/Alchemy first
        settings.apply_connection_to_env(&mut env);

        let mut rpc_status = "—".into();
        let mut network_label = "Not selected".into();
        let urls = collect_rpc_urls(&env);
        if !urls.is_empty() {
            rpc_status = format!("{}", urls.len());
            network_label = network_label_from_settings(&settings);
        }

        let dry_run = settings.dry_run;
        let proxy_count = settings.proxy_count();
        Self {
            vault_path,
            config_path,
            env_path,
            password: None,
            signers: Vec::new(),
            settings,
            env,
            dry_run,
            network_label,
            rpc_status,
            proxy_count,
            burner_accepted: false,
            last_drop: "—".into(),
            last_contract: "—".into(),
        }
    }

    pub fn default_paths() -> Self {
        Self::with_paths("keys.vault", "config.json", ".env")
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn env_path(&self) -> &Path {
        &self.env_path
    }

    pub fn vault_exists(&self) -> bool {
        self.vault_path.exists()
    }

    pub fn is_unlocked(&self) -> bool {
        self.password.is_some()
    }

    pub fn has_wallets(&self) -> bool {
        !self.signers.is_empty()
    }

    /// Fail closed for live spends when Settings.require_live_confirm is on.
    fn gate_live(&self, dry_run: bool, confirm: &str) -> Result<()> {
        crate::safety_policy::ensure_live_confirm(
            self.settings.require_live_confirm,
            dry_run,
            confirm,
        )
        .map_err(|e| anyhow::anyhow!(e))
    }

    pub fn rpc_configured(&self) -> bool {
        // Check the real source of truth. This used to sniff `rpc_status` for
        // legacy sentinel strings ("not set" / "not configured" / "not checked")
        // that the code no longer produces — the current values are "—", a URL
        // count, "OK 42ms" or "failed", none of which match, so the gate was
        // always true and `setup_ready` ignored a completely unconfigured RPC.
        !collect_rpc_urls(&self.env).is_empty()
    }

    pub fn setup_ready(&self) -> bool {
        self.has_wallets() && self.rpc_configured()
    }

    pub fn not_ready_reason(&self) -> &'static str {
        if !self.has_wallets() {
            "no wallets"
        } else if !self.rpc_configured() {
            "no network/RPC"
        } else {
            "setup required"
        }
    }

    pub fn accept_burner_warning(&mut self) {
        self.burner_accepted = true;
    }

    pub fn unlock(&mut self, password: &str) -> Result<usize> {
        let vault = Vault::new(&self.vault_path);
        if !vault.exists() {
            // Create empty session password for new vault
            self.password = Some(Zeroizing::new(password.to_string()));
            self.signers.clear();
            return Ok(0);
        }
        let keys = vault.decrypt_keys(password)?;
        self.password = Some(Zeroizing::new(password.to_string()));
        self.rebuild_signers_from_keys(&keys);
        Ok(self.signers.len())
    }

    pub fn lock(&mut self) {
        self.password = None;
        self.signers.clear();
    }

    /// Move unlocked key material out of `src` into `self`.
    ///
    /// `unlock` is expensive (600k PBKDF2 rounds), so callers run it on a
    /// detached clone with no lock held, then install the result here. Only the
    /// password + signers are adopted — settings, env and connection state stay
    /// as they are, so a settings save that landed during the derivation is not
    /// clobbered by the stale snapshot.
    ///
    /// `src` is left locked, so the surrendered clone keeps no usable copy of
    /// the password or the private keys.
    pub fn adopt_unlocked(&mut self, src: &mut Session) {
        self.password = src.password.take();
        self.signers = std::mem::take(&mut src.signers);
    }

    fn rebuild_signers_from_keys(&mut self, keys: &[Zeroizing<String>]) {
        self.signers = keys
            .iter()
            .filter_map(|k| k.strip_prefix("0x").unwrap_or(k).parse().ok())
            .collect();
    }

    pub fn list_wallets(&self) -> Vec<WalletInfo> {
        let proxies = self.proxy_manager();
        self.signers
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let proxy = proxies.short(i);
                let proxy_index = if proxies.is_empty() {
                    None
                } else {
                    Some((i % proxies.len()) as u32)
                };
                WalletInfo {
                    index: i + 1,
                    address: format!("{:?}", s.address()),
                    proxy,
                    proxy_index,
                }
            })
            .collect()
    }

    pub fn list_proxies(&self) -> Vec<ProxyListItem> {
        self.proxy_manager()
            .list_short()
            .into_iter()
            .map(|(i, label)| ProxyListItem {
                index: i as u32,
                label,
            })
            .collect()
    }

    pub fn add_key(&mut self, private_key: &str) -> Result<String> {
        let pw = self
            .password
            .as_deref()
            .context("vault locked — unlock first")?;
        let vault = Vault::new(&self.vault_path);
        let addr = vault.add(private_key, pw)?;
        let keys = vault.decrypt_keys(pw)?;
        self.rebuild_signers_from_keys(&keys);
        Ok(format!("{:?}", addr))
    }

    pub fn import_file(&mut self, path: &Path) -> Result<usize> {
        Ok(self.import_file_detailed(path)?.added)
    }

    /// As [`Self::import_file`], but also naming every wallet in the file so a
    /// caller can file them into a card — including keys the vault already had.
    pub fn import_file_detailed(&mut self, path: &Path) -> Result<ImportOutcome> {
        let pw = self
            .password
            .as_deref()
            .context("vault locked — unlock first")?;
        let vault = Vault::new(&self.vault_path);
        let out = vault.import_from_file_detailed(path, pw)?;
        let keys = vault.decrypt_keys(pw)?;
        self.rebuild_signers_from_keys(&keys);
        Ok(out)
    }

    /// Import keys from free-form text (drag-drop / multi-file merge).
    pub fn import_keys_text(&mut self, text: &str) -> Result<usize> {
        Ok(self.import_keys_text_detailed(text)?.added)
    }

    pub fn import_keys_text_detailed(&mut self, text: &str) -> Result<ImportOutcome> {
        let pw = self
            .password
            .as_deref()
            .context("vault locked — unlock first")?;
        let vault = Vault::new(&self.vault_path);
        let out = vault.import_from_text_detailed(text, pw)?;
        let keys = vault.decrypt_keys(pw)?;
        self.rebuild_signers_from_keys(&keys);
        Ok(out)
    }

    /// Import multiple key files; returns total new keys.
    pub fn import_files(&mut self, paths: &[PathBuf]) -> Result<usize> {
        Ok(self.import_files_detailed(paths)?.added)
    }

    pub fn import_files_detailed(&mut self, paths: &[PathBuf]) -> Result<ImportOutcome> {
        let mut all = ImportOutcome::default();
        let mut seen = std::collections::HashSet::new();
        for p in paths {
            let out = self.import_file_detailed(p)?;
            all.added += out.added;
            for a in out.addresses {
                if seen.insert(a.to_lowercase()) {
                    all.addresses.push(a);
                }
            }
        }
        Ok(all)
    }

    /// Native balances for selected (or all) vault wallets.
    /// `chain`: optional network name (uses chain RPC; empty → default RPC list).
    pub async fn wallet_balances(
        &self,
        wallet_addresses: Option<Vec<String>>,
        chain: Option<&str>,
    ) -> Result<Vec<WalletBalanceRow>> {
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let rpc = match chain.map(str::trim).filter(|c| !c.is_empty()) {
            Some(c) => self.rpc_client_for_chain(c)?,
            None => self.rpc_client()?,
        };
        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });
        let chain_label = chain
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| c.to_string());
        let wanted: Vec<Address> = self
            .signers
            .iter()
            .map(|s| s.address())
            .filter(|a| match filter {
                Some(ref f) => f.contains(&normalize_address(&format!("{a:?}"))),
                None => true,
            })
            .collect();

        // One `eth_getBalance` per wallet, in a bounded fan-out. Serially this
        // was one round-trip at a time: on a 1700-wallet vault at ~150ms per
        // call the operator waited four minutes with the button stuck.
        let rpc = Arc::new(rpc);
        let sem = Arc::new(tokio::sync::Semaphore::new(BALANCE_CONCURRENCY));
        let mut set: tokio::task::JoinSet<(usize, WalletBalanceRow)> = tokio::task::JoinSet::new();
        for (ord, addr) in wanted.into_iter().enumerate() {
            let rpc = rpc.clone();
            let sem = sem.clone();
            let chain_label = chain_label.clone();
            set.spawn(async move {
                // The semaphore is never closed, so this only fails on shutdown.
                let _permit = sem.acquire().await;
                let addr_s = format!("{addr:?}");
                let row = match rpc.balance(&addr).await {
                    Ok(wei) => WalletBalanceRow {
                        address: addr_s,
                        balance_eth: Some(amount::wei_to_eth_string(wei)),
                        balance_wei: Some(wei.to_string()),
                        // "funded enough for gas+dust" — UI may raise threshold
                        ok: wei > U256::from(10_000_000_000_000u64), // > 0.00001 ETH
                        error: None,
                        chain: chain_label,
                    },
                    // Unknown, not zero. Reporting "—"/"0" here let callers
                    // treat an RPC failure as an empty wallet.
                    Err(e) => WalletBalanceRow {
                        address: addr_s,
                        balance_eth: None,
                        balance_wei: None,
                        ok: false,
                        error: Some(e.to_string()),
                        chain: chain_label,
                    },
                };
                (ord, row)
            });
        }

        // Completion order is arbitrary. The UI matches rows to its table by
        // address, but the message line and the export read top to bottom.
        let mut out: Vec<(usize, WalletBalanceRow)> = Vec::with_capacity(set.len());
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(pair) => out.push(pair),
                Err(e) if e.is_panic() => bail!("balance task panicked: {e}"),
                Err(_) => {}
            }
        }
        out.sort_by_key(|(ord, _)| *ord);
        Ok(out.into_iter().map(|(_, row)| row).collect())
    }

    pub fn remove_wallet(&mut self, address: &str) -> Result<()> {
        let pw = self
            .password
            .as_deref()
            .context("vault locked — unlock first")?;
        let vault = Vault::new(&self.vault_path);
        vault.remove(address, pw)?;
        let keys = vault.decrypt_keys(pw)?;
        self.rebuild_signers_from_keys(&keys);
        Ok(())
    }

    pub fn reload_env(&mut self) {
        self.settings = Settings::load(&self.config_path, Some(&self.env_path));
        self.env = load_env_file(&self.env_path);
        self.settings.apply_connection_to_env(&mut self.env);
        self.dry_run = self.settings.dry_run;
        self.proxy_count = self.settings.proxy_count();
        self.refresh_rpc_label();
    }

    fn refresh_rpc_label(&mut self) {
        let urls = collect_rpc_urls(&self.env);
        if urls.is_empty() {
            self.rpc_status = "—".into();
            self.network_label = "Not selected".into();
        } else {
            self.rpc_status = format!("{}", urls.len());
            self.network_label = network_label_from_settings(&self.settings);
        }
    }

    /// Persist settings to config.json and sync in-memory env map.
    pub fn save_settings(&mut self) -> Result<()> {
        self.settings.dry_run = self.dry_run;
        self.settings
            .save(&self.config_path)
            .context("write config.json")?;
        // Optional: keep .env mirror for CLI tools that still open .env
        // (also strips empty connection keys from .env)
        let _ = self.settings.save_to_env_file(&self.env_path);
        self.settings.apply_connection_to_env(&mut self.env);
        self.proxy_count = self.settings.proxy_count();
        self.refresh_rpc_label();
        Ok(())
    }

    /// Apply full settings snapshot from UI (keys, RPC, gas, flags).
    pub fn apply_settings(&mut self, settings: Settings) {
        self.settings = settings;
        self.dry_run = self.settings.dry_run;
        self.settings.apply_connection_to_env(&mut self.env);
        self.proxy_count = self.settings.proxy_count();
        self.refresh_rpc_label();
    }

    pub fn apply_sniper_preset(&mut self) {
        self.settings.apply_sniper_preset();
    }

    pub fn security_status(&self) -> SecurityStatus {
        SecurityStatus {
            vault_exists: self.vault_exists(),
            unlocked: self.password.is_some(),
            wallet_count: self.signers.len(),
            dry_run: self.dry_run,
            burner_accepted: self.burner_accepted,
            burner_warning: BURNER_WARNING.to_string(),
            no_telemetry: NO_TELEMETRY.to_string(),
            ready: self.setup_ready(),
            ready_reason: if self.setup_ready() {
                "ready".into()
            } else {
                self.not_ready_reason().into()
            },
        }
    }

    /// Ping RPC for multiple networks (Settings URLs / Alchemy / public fallback).
    /// `via_proxy`: if true, use first configured proxy for all RPC calls.
    pub async fn probe_networks(
        &self,
        chains: Option<Vec<String>>,
        via_proxy: bool,
    ) -> Result<Vec<NetworkProbeRow>> {
        let chain_list: Vec<String> = match chains {
            Some(c) if !c.is_empty() => c
                .into_iter()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => vec![
                "ethereum".into(),
                "base".into(),
                "polygon".into(),
                "arbitrum".into(),
                "optimism".into(),
                "robinhood".into(),
                "ink".into(),
                "arc".into(),
            ],
        };
        let proxy_url = if via_proxy {
            self.proxy_manager().get(0).map(|s| s.to_string())
        } else {
            None
        };
        if via_proxy && proxy_url.is_none() {
            bail!("No proxy configured — add proxies in Settings or uncheck “via proxy”");
        }
        let proxy_label = proxy_url.as_ref().map(|u| crate::proxy::short_proxy(u));

        // Settings may have been saved after this process started; fold them
        // into a local env so Alchemy / custom URLs show up without a restart.
        let mut env = self.env.clone();
        for (k, v) in self.settings.to_env_map() {
            env.insert(k, v);
        }

        let mut out = Vec::new();
        for chain in chain_list {
            let urls = collect_rpc_urls_for_chain(&env, Some(&chain), &[]);
            if urls.is_empty() {
                out.push(NetworkProbeRow {
                    chain: chain.clone(),
                    url_short: "—".into(),
                    ok: false,
                    chain_id: None,
                    latency_ms: None,
                    via_proxy,
                    proxy_label: proxy_label.clone(),
                    error: Some("no RPC URL for chain".into()),
                    preferred: false,
                });
                continue;
            }
            // Every collected URL — Alchemy and public fallbacks — so the
            // table is not just the ping winner. First URL is what mint tries
            // first. Cap so a huge custom list cannot hang the page.
            for (i, url) in urls.iter().take(8).enumerate() {
                let short = short_url(url);
                let preferred = i == 0;
                let client =
                    match RpcClient::new_with_proxy(vec![url.clone()], proxy_url.as_deref()) {
                        Ok(c) => c,
                        Err(e) => {
                            out.push(NetworkProbeRow {
                                chain: chain.clone(),
                                url_short: short,
                                ok: false,
                                chain_id: None,
                                latency_ms: None,
                                via_proxy,
                                proxy_label: proxy_label.clone(),
                                error: Some(e.to_string()),
                                preferred,
                            });
                            continue;
                        }
                    };
                let start = Instant::now();
                match client.chain_id().await {
                    Ok(id) => {
                        out.push(NetworkProbeRow {
                            chain: chain.clone(),
                            url_short: short,
                            ok: true,
                            chain_id: Some(id),
                            latency_ms: Some(start.elapsed().as_millis() as u64),
                            via_proxy,
                            proxy_label: proxy_label.clone(),
                            error: None,
                            preferred,
                        });
                    }
                    Err(e) => {
                        out.push(NetworkProbeRow {
                            chain: chain.clone(),
                            url_short: short,
                            ok: false,
                            chain_id: None,
                            latency_ms: Some(start.elapsed().as_millis() as u64),
                            via_proxy,
                            proxy_label: proxy_label.clone(),
                            error: Some(e.to_string()),
                            preferred,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Probe configured RPC URLs (up to 5).
    pub async fn probe_rpc(&mut self) -> Result<Vec<RpcProbeResult>> {
        // Always refresh env from settings before probe
        for (k, v) in self.settings.to_env_map() {
            self.env.insert(k, v);
        }
        let urls = collect_rpc_urls(&self.env);
        if urls.is_empty() {
            self.rpc_status = "—".into();
            self.network_label = "Not selected".into();
            bail!("No RPC configured — open Settings and set Alchemy API key or custom RPC URLs");
        }
        let mut out = Vec::new();
        for url in urls.iter().take(5) {
            let short = short_url(url);
            let client = RpcClient::new(vec![url.clone()]);
            let start = Instant::now();
            match client.chain_id().await {
                Ok(id) => {
                    let ms = start.elapsed().as_millis() as u64;
                    out.push(RpcProbeResult {
                        url_short: short,
                        ok: true,
                        chain_id: Some(id),
                        latency_ms: Some(ms),
                        error: None,
                    });
                }
                Err(e) => {
                    out.push(RpcProbeResult {
                        url_short: short,
                        ok: false,
                        chain_id: None,
                        latency_ms: None,
                        error: Some(e.to_string()),
                    });
                }
            }
        }
        let ok_count = out.iter().filter(|r| r.ok).count();
        if ok_count > 0 {
            let best = out
                .iter()
                .filter(|r| r.ok)
                .min_by_key(|r| r.latency_ms.unwrap_or(u64::MAX));
            if let Some(b) = best {
                let cid = b.chain_id.unwrap_or(0);
                self.rpc_status = format!("OK {}ms", b.latency_ms.unwrap_or(0));
                self.network_label = chain_id_label(cid);
            }
        } else {
            self.rpc_status = "failed".into();
        }
        Ok(out)
    }

    pub fn max_retries(&self) -> u32 {
        if self.settings.max_retries > 0 {
            self.settings.max_retries
        } else {
            max_retries_from_env(&self.env)
        }
    }

    pub fn primary_address(&self) -> Option<Address> {
        self.signers.first().map(|s| s.address())
    }

    fn gas_params(&self) -> GasParams {
        GasParams::from_env(&self.env)
    }

    /// Settings gas + optional per-run overrides (Raw Mint UI).
    /// - `priority_fee_gwei` / `max_fee_gwei`: empty or "auto" → keep settings
    /// - both set → Manual; only priority → Hybrid; only max → Auto with max_fee cap
    fn gas_params_override(
        &self,
        priority_fee_gwei: Option<&str>,
        max_fee_gwei: Option<&str>,
        gas_multiplier: Option<f64>,
    ) -> GasParams {
        let mut g = self.gas_params();
        if let Some(m) = gas_multiplier {
            if m > 0.0 {
                g.gas_multiplier = m;
            }
        }
        let parse_gwei_wei = |s: Option<&str>| -> Option<U256> {
            let t = s?.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("auto") {
                return None;
            }
            crate::gas::gwei_str_to_wei(t).ok().filter(|w| !w.is_zero())
        };
        let prio = parse_gwei_wei(priority_fee_gwei);
        let maxf = parse_gwei_wei(max_fee_gwei);
        if let Some(pg) = prio {
            g.priority_fee = Some(pg);
        }
        if let Some(mf) = maxf {
            g.max_fee = Some(mf);
        }
        match (prio.is_some(), maxf.is_some()) {
            (true, true) => g.mode = GasMode::Manual,
            (true, false) => g.mode = GasMode::Hybrid,
            (false, true) => g.mode = GasMode::Auto, // max_fee used if set
            (false, false) => {}
        }
        g
    }

    fn rpc_client(&self) -> Result<RpcClient> {
        let urls = collect_rpc_urls(&self.env);
        if urls.is_empty() {
            bail!("No RPC configured — set Alchemy or RPC in Settings");
        }
        Ok(RpcClient::new(urls))
    }

    /// RPC client pinned to a named chain (required for Raw Mint).
    fn rpc_client_for_chain(&self, chain: &str) -> Result<RpcClient> {
        let chain = chain.trim();
        if chain.is_empty() {
            bail!("Network required — select a chain for Raw Mint");
        }
        let urls = collect_rpc_urls_for_chain(&self.env, Some(chain), &[]);
        if urls.is_empty() {
            bail!("No RPC for network '{chain}' — set Alchemy or custom RPC in Settings");
        }
        Ok(RpcClient::new(urls))
    }

    async fn verified_raw_mint_rpc(&self, chain: &str) -> Result<(RpcClient, u64)> {
        let chain = chain.trim();
        let rpc = self.rpc_client_for_chain(chain)?;
        let expected = match chain.to_ascii_lowercase().as_str() {
            "eth" => Some(1),
            "arb" => Some(42161),
            "op" => Some(10),
            "hyperevm" | "hyper_evm" => Some(999),
            _ => Self::expected_chain_id(chain),
        }
        .with_context(|| format!("Unknown chainId for selected network '{chain}'"))?;
        Ok((rpc.for_verified_chain(expected).await?, expected))
    }

    /// Resolve expected chain id from name (if known).
    fn expected_chain_id(chain: &str) -> Option<u64> {
        let map = crate::types::chain_id_map();
        let key = chain.trim().to_lowercase();
        map.get(key.as_str()).copied().or_else(|| {
            // try without separators
            let compact = key.replace(['_', '-'], "");
            map.iter()
                .find(|(k, _)| k.replace(['_', '-'], "") == compact)
                .map(|(_, v)| *v)
        })
    }

    /// Sweep native ETH from all vault wallets to `destination` on a chosen chain.
    /// Live runs require typed `LIVE` when `require_live_confirm` is on.
    pub async fn sweep_eth(
        &self,
        chain: &str,
        destination: &str,
        dry_run: bool,
        confirm: &str,
    ) -> Result<Vec<SweepResultRow>> {
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for Sweep ETH");
        }
        let dest: Address = destination
            .trim()
            .parse()
            .context("invalid destination address")?;
        if dest == Address::ZERO {
            bail!("destination is the zero address (0x0) — refusing to burn funds (audit M2)");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        let config = SweepEthConfig {
            destination: dest,
            gas: self.gas_params(),
            dry_run,
        };
        let results = sweep::run_sweep_eth(&self.signers, &rpc, &config).await;
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Sweep ERC-721 NFTs from all vault wallets to `destination` on a chosen chain.
    /// Live runs require typed `LIVE` when `require_live_confirm` is on.
    pub async fn sweep_nfts(
        &self,
        chain: &str,
        contract: &str,
        destination: &str,
        dry_run: bool,
        confirm: &str,
    ) -> Result<Vec<SweepResultRow>> {
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for Sweep NFTs");
        }
        let contract: Address = contract
            .trim()
            .parse()
            .context("invalid NFT contract address")?;
        let dest: Address = destination
            .trim()
            .parse()
            .context("invalid destination address")?;
        if dest == Address::ZERO {
            bail!("destination is the zero address (0x0) — refusing to burn NFTs (audit M2)");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        let alchemy = {
            let k = self.settings.alchemy_api_key.trim();
            if k.is_empty() {
                None
            } else {
                Some(k.to_string())
            }
        };
        let config = SweepConfig {
            contract,
            destination: dest,
            gas: self.gas_params(),
            dry_run,
            alchemy_api_key: alchemy,
        };
        let results = sweep::run_sweep(&self.signers, &rpc, &config).await;
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Retry-forward: sweep this collection from a subset of vault wallets
    /// (the successful burners of a run). Not used on the mint hot path.
    pub async fn forward_minted(
        &self,
        chain: &str,
        contract: &str,
        destination: &str,
        wallet_addresses: Option<Vec<String>>,
        dry_run: bool,
        confirm: &str,
    ) -> Result<Vec<SweepResultRow>> {
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let dest = crate::forward::parse_destination(destination)?;
        let contract: Address = contract
            .trim()
            .parse()
            .context("invalid NFT contract address")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        let want: Option<std::collections::HashSet<String>> = wallet_addresses.map(|v| {
            v.into_iter()
                .filter(|s| !s.trim().is_empty())
                .map(|s| normalize_address(&s))
                .collect()
        });
        let signers: Vec<_> = self
            .signers
            .iter()
            .filter(|s| {
                want.as_ref()
                    .map(|set| set.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if signers.is_empty() {
            bail!("No matching wallets in unlocked vault");
        }
        let alchemy = {
            let k = self.settings.alchemy_api_key.trim();
            if k.is_empty() {
                None
            } else {
                Some(k.to_string())
            }
        };
        let config = SweepConfig {
            contract,
            destination: dest,
            gas: self.gas_params(),
            dry_run,
            alchemy_api_key: alchemy,
        };
        let results = sweep::run_sweep(&signers, &rpc, &config).await;
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Build proxy manager from Settings (multi-line proxy list) or proxies.txt.
    pub fn proxy_manager(&self) -> crate::proxy::ProxyManager {
        let text = self.settings.proxy_url.trim();
        if text.is_empty() {
            crate::proxy::ProxyManager::load_default()
        } else {
            crate::proxy::ProxyManager::from_text(text)
        }
    }

    /// Run OpenSea mint (sniper path).
    /// Live runs require typed `LIVE` when `require_live_confirm` is on.
    pub async fn run_opensea_mint(
        &self,
        opts: MintOptions,
        confirm: &str,
        reporter: std::sync::Arc<dyn crate::progress::MintReporter>,
    ) -> Result<crate::mint::MintRunSummary> {
        let notify = self.notify_hub();
        self.gate_live(opts.dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if opts.slug.trim().is_empty() {
            bail!("Collection slug required");
        }
        let mut opts = opts;
        if opts.execution_engine.is_none() {
            opts.execution_engine = Some(
                self.settings.strategy_execution.engine.as_str().to_string(),
            );
            opts.strategy_execution = Some(self.settings.strategy_execution.clone());
        }
        let proxies = self.proxy_manager();
        let pw = self.password.as_ref().map(|z| z.as_str());
        crate::mint::run_opensea_mint(
            &self.signers,
            &self.env,
            &proxies,
            &opts,
            pw,
            reporter,
            None,
            notify,
        )
        .await
    }

    /// OpenSea mint with optional cancel flag (desktop Stop button).
    /// Live runs require typed `LIVE` when `require_live_confirm` is on.
    pub async fn run_opensea_mint_cancellable(
        &self,
        opts: MintOptions,
        confirm: &str,
        reporter: std::sync::Arc<dyn crate::progress::MintReporter>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::mint::MintRunSummary> {
        self.gate_live(opts.dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if opts.slug.trim().is_empty() {
            bail!("Collection slug required");
        }
        let mut opts = opts;
        if opts.execution_engine.is_none() {
            opts.execution_engine = Some(
                self.settings.strategy_execution.engine.as_str().to_string(),
            );
            opts.strategy_execution = Some(self.settings.strategy_execution.clone());
        }
        cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        let notify = self.notify_hub();
        let proxies = self.proxy_manager();
        let pw = self.password.as_ref().map(|z| z.as_str());
        crate::mint::run_opensea_mint(
            &self.signers,
            &self.env,
            &proxies,
            &opts,
            pw,
            reporter,
            Some(cancel),
            notify,
        )
        .await
    }

    pub async fn list_scatter_lists(&self, slug: &str) -> Result<DropPhasesResult> {
        crate::scatter_mint::list_as_drop_phases(slug).await
    }

    pub async fn run_scatter_mint_cancellable(
        &self,
        opts: MintOptions,
        confirm: &str,
        reporter: std::sync::Arc<dyn crate::progress::MintReporter>,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::mint::MintRunSummary> {
        self.gate_live(opts.dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if opts.slug.trim().is_empty() {
            bail!("Collection slug required");
        }
        cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        let proxies = self.proxy_manager();
        crate::scatter_mint::run_scatter_mint(
            &self.signers,
            &self.env,
            &proxies,
            &opts,
            reporter,
            Some(cancel),
        )
        .await
    }

    /// Resolve chain id from RPC (preferred chain or ethereum / any).
    async fn resolve_chain_id(&self, preferred: Option<&str>) -> u64 {
        let mut urls = collect_rpc_urls_for_chain(&self.env, preferred, &[]);
        if urls.is_empty() && preferred.is_some() {
            urls = collect_rpc_urls_for_chain(&self.env, Some("ethereum"), &[]);
        }
        if urls.is_empty() {
            urls = collect_rpc_urls(&self.env);
        }
        if urls.is_empty() {
            return 1;
        }
        let rpc = RpcClient::new(urls);
        // Do not silently authenticate/sign with mainnet's chain id when the
        // configured RPC is unavailable. Callers will surface the invalid id
        // through the auth/RPC request instead of masking the outage.
        rpc.chain_id().await.unwrap_or(0)
    }

    /// Warm OpenSea SIWE auth into cache for selected (or all) wallets.
    /// Speeds up the next mint Start (CACHED OK path).
    /// `proxy_overrides` is the same manual address → proxy-index map the mint
    /// takes. Both must be given it: a wallet authenticated through one exit IP
    /// and minting through another is the mismatch this whole path exists to
    /// avoid.
    pub async fn warm_auth(
        &self,
        wallet_addresses: Option<Vec<String>>,
        proxy_overrides: Option<std::collections::HashMap<String, u32>>,
    ) -> Result<Vec<AuthTestRow>> {
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });
        let chain_id = self.resolve_chain_id(None).await;
        let proxies = self.proxy_manager();
        let pw = self.password.as_ref().map(|z| z.as_str());
        let mut cache = crate::auth_cache::AuthCache::load(pw);
        let mut rows = Vec::new();
        let selected: Vec<(usize, &Signer)> = self
            .signers
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .collect();
        if selected.is_empty() {
            bail!("No matching wallets for warm auth");
        }
        // Same wallet→proxy decision the mint will make. The SIWE token minted
        // here is cached and reused at phase open, so it has to be issued to the
        // exit IP the mint will send from.
        let overrides: std::collections::HashMap<usize, usize> = {
            let by_addr: std::collections::HashMap<String, usize> = proxy_overrides
                .unwrap_or_default()
                .into_iter()
                .map(|(a, idx)| (normalize_address(&a), idx as usize))
                .collect();
            selected
                .iter()
                .filter_map(|(vault_idx, s)| {
                    by_addr
                        .get(&normalize_address(&format!("{:?}", s.address())))
                        .map(|&pidx| (*vault_idx, pidx))
                })
                .collect()
        };
        let wallets: Vec<(usize, String)> = selected
            .iter()
            .map(|(i, s)| (*i, normalize_address(&format!("{:?}", s.address()))))
            .collect();
        // This is the moment the wallets of *this run* get their proxies, and it
        // has to be here: whatever they authenticate through is where they will
        // mint from. A run covering six wallets out of two hundred takes the six
        // fastest in the pool, rather than the ranks its vault indices happen to
        // fall on — the assignment is recorded so the mint follows it exactly.
        let mut proxy_cache = crate::proxy::ProxyLatencyCache::load();
        if overrides.is_empty() {
            let now = chrono::Utc::now().timestamp();
            let addrs: Vec<String> = wallets.iter().map(|(_, a)| a.clone()).collect();
            match proxies.build_assignment(&addrs, &proxy_cache, now) {
                Some(map) => {
                    // Merge, never replace: the other wallets keep theirs.
                    proxy_cache.merge_assignment(map);
                    match proxy_cache.save() {
                        Ok(()) => crate::rlog!(
                            "proxy assignment: {} wallet(s) put on the fastest proxies for this run",
                            addrs.len()
                        ),
                        Err(e) => crate::rlog!("proxy assignment not saved: {e}"),
                    }
                }
                None => crate::rlog!(
                    "proxy assignment skipped: no fresh probe — run the latency check first"
                ),
            }
        }
        // One entry per selected wallet, in this order. With no assignment on
        // record it reproduces the old positional mapping exactly.
        let pool = proxies.pool_for_wallets(&wallets, &overrides, &proxy_cache);
        // Bounded concurrency similar to mint auth
        let conc = if proxies.is_empty() {
            2usize
        } else {
            proxies.len().clamp(2, 6)
        };
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(conc));
        let mut handles = Vec::new();
        for (slot, (_, signer)) in selected.iter().enumerate() {
            let signer = *signer;
            let addr = signer.address();
            let proxy = pool.get(slot).map(|s| s.to_string());
            let proxy_short = pool.short(slot);
            let signer = signer.clone();
            let sem = sem.clone();
            handles.push(tokio::spawn(async move {
                let _p = sem.acquire().await.ok();
                let start = Instant::now();
                let result = opensea::siwe_auth(&addr, &signer, chain_id, proxy.as_deref()).await;
                (
                    addr,
                    proxy_short,
                    start.elapsed().as_millis() as u64,
                    result,
                )
            }));
        }
        for h in handles {
            match h.await {
                Ok((addr, proxy_short, latency_ms, result)) => match result {
                    Ok(session) => {
                        let addr_s = format!("{:?}", addr);
                        cache.save(&addr_s, chain_id, &session.access_token);
                        let masked = mask_token(&session.access_token);
                        rows.push(AuthTestRow {
                            address: addr_s,
                            ok: true,
                            chain_id,
                            latency_ms,
                            token_masked: Some(masked),
                            error: None,
                            proxy: proxy_short,
                        });
                    }
                    Err(e) => {
                        rows.push(AuthTestRow {
                            address: format!("{:?}", addr),
                            ok: false,
                            chain_id,
                            latency_ms,
                            token_masked: None,
                            error: Some(e.to_string()),
                            proxy: proxy_short,
                        });
                    }
                },
                Err(e) => {
                    rows.push(AuthTestRow {
                        address: "join".into(),
                        ok: false,
                        chain_id,
                        latency_ms: 0,
                        token_masked: None,
                        error: Some(e.to_string()),
                        proxy: "—".into(),
                    });
                }
            }
        }
        if let Err(e) = cache.flush() {
            crate::rlog!("auth cache flush after warm_auth: {e}");
        }
        Ok(rows)
    }

    /// Test OpenSea SIWE auth for each vault wallet (or primary only).
    pub async fn test_auth(&self, all_wallets: bool) -> Result<Vec<AuthTestRow>> {
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let chain_id = self.resolve_chain_id(Some("ethereum")).await;
        let proxies = self.proxy_manager();
        let signers: Vec<_> = if all_wallets {
            self.signers.iter().collect()
        } else {
            self.signers.iter().take(1).collect()
        };
        let mut rows = Vec::new();
        for (i, signer) in signers.into_iter().enumerate() {
            let addr = signer.address();
            let proxy = proxies.get(i).map(|s| s.to_string());
            let start = Instant::now();
            match opensea::siwe_auth(&addr, signer, chain_id, proxy.as_deref()).await {
                Ok(session) => {
                    let masked = mask_token(&session.access_token);
                    rows.push(AuthTestRow {
                        address: format!("{:?}", addr),
                        ok: true,
                        chain_id,
                        latency_ms: start.elapsed().as_millis() as u64,
                        token_masked: Some(masked),
                        error: None,
                        proxy: proxies.short(i),
                    });
                }
                Err(e) => {
                    rows.push(AuthTestRow {
                        address: format!("{:?}", addr),
                        ok: false,
                        chain_id,
                        latency_ms: start.elapsed().as_millis() as u64,
                        token_masked: None,
                        error: Some(e.to_string()),
                        proxy: proxies.short(i),
                    });
                }
            }
        }
        Ok(rows)
    }

    /// OpenSea eligibility stages for primary wallet + slug.
    pub async fn check_eligibility(&self, slug: &str) -> Result<EligibilityResult> {
        // Scope to the primary wallet. Passing `None` means "all unlocked
        // wallets", so a single-wallet check used to fire a full SIWE auth for
        // every wallet in the vault — burning OpenSea rate limit (the 429s this
        // codebase works hard to avoid) and writing a full WL export — then
        // discarded every row but the first.
        let primary = self
            .primary_address()
            .ok_or_else(|| anyhow::anyhow!("No wallets unlocked"))?;
        let report = self
            .check_eligibility_wallets(slug, Some(vec![format!("{:?}", primary)]))
            .await?;
        let row = report
            .wallets
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No wallets unlocked"))?;
        if let Some(err) = row.error {
            bail!("{}", err);
        }
        Ok(EligibilityResult {
            slug: report.slug,
            address: row.address,
            chain_id: report.chain_id,
            stages: row.stages,
        })
    }

    /// Multi-wallet OpenSea WL / eligibility check (uses proxies by vault index).
    ///
    /// Uses auth cache when available and runs with bounded concurrency (like mint/warm_auth).
    /// Previously this was fully sequential full-SIWE per wallet, which could hang the UI for
    /// many minutes under OpenSea rate limits (no progress until every wallet finished).
    ///
    /// `wallet_addresses`: if set and non-empty, only those vault wallets; else all unlocked.
    pub async fn check_eligibility_wallets(
        &self,
        slug: &str,
        wallet_addresses: Option<Vec<String>>,
    ) -> Result<WalletEligibilityReport> {
        self.check_eligibility_wallets_streaming(slug, wallet_addresses, None, None, None)
            .await
    }

    /// Streaming variant: publishes each wallet's row as soon as it finishes and
    /// honours a cancel token.
    ///
    /// The batched version returned nothing until all N wallets were done, so a
    /// 200-wallet run looked frozen for over a minute. Workers here are drained
    /// with a `JoinSet`, so a finished row reaches the UI immediately.
    ///
    /// - `concurrency`: worker count (see [`crate::batch::resolve_concurrency`];
    ///   forced to 1 when no proxies are configured).
    /// - `cancel`: stop between wallets; already-checked rows are still
    ///   returned and exported.
    pub async fn check_eligibility_wallets_streaming(
        &self,
        slug: &str,
        wallet_addresses: Option<Vec<String>>,
        concurrency: Option<usize>,
        reporter: Option<Arc<dyn crate::batch::BatchReporter>>,
        cancel: Option<crate::batch::BatchCancel>,
    ) -> Result<WalletEligibilityReport> {
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let slug = parse_collection_slug(slug);
        if slug.is_empty() {
            bail!("Collection slug required");
        }

        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });

        let selected: Vec<(usize, Signer)> = self
            .signers
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .map(|(i, s)| (i, s.clone()))
            .collect();

        if selected.is_empty() {
            bail!("No matching wallets in vault for the selection");
        }

        let chain_id = self.resolve_chain_id(None).await;
        let proxies = self.proxy_manager();
        // Operator-selected worker count, forced serial when there are no
        // proxies (one IP + parallel SIWE = 429 storm).
        let conc = crate::batch::resolve_concurrency(concurrency, proxies.len());
        let sem = Arc::new(tokio::sync::Semaphore::new(conc));
        let pw = self.password.as_ref().map(|z| z.as_str());
        let cache = Arc::new(tokio::sync::Mutex::new(AuthCache::load(pw)));
        let slug_owned = slug.clone();
        let n = selected.len();
        let cancel = cancel.unwrap_or_default();
        crate::batch::report(
            reporter.as_ref(),
            crate::batch::BatchEvent::message(
                BATCH_KIND_WL_CHECK,
                0,
                n,
                format!("checking {n} wallet(s) · {conc} worker(s)"),
            ),
        );

        // Selection order, used to re-sort the completion-ordered results below.
        let order_index: Vec<String> = selected
            .iter()
            .map(|(_, s)| normalize_address(&format!("{:?}", s.address())))
            .collect();

        // Kept for the retry pass: the proxy is chosen by vault index, so a
        // failed wallet needs its index again to land on a *different* one.
        let by_addr: std::collections::HashMap<String, (usize, Signer)> = selected
            .iter()
            .map(|(i, s)| {
                (
                    normalize_address(&format!("{:?}", s.address())),
                    (*i, s.clone()),
                )
            })
            .collect();

        let mut set: tokio::task::JoinSet<WalletEligibilityRow> = tokio::task::JoinSet::new();
        for (ord, (vault_idx, signer)) in selected.into_iter().enumerate() {
            let addr = signer.address();
            let proxy = proxies.get(vault_idx).map(|s| s.to_string());
            let proxy_short = proxies.short(vault_idx);
            let sem = sem.clone();
            let cache = cache.clone();
            let slug = slug_owned.clone();
            // Mild stagger so concurrent workers don't open SIWE in lockstep.
            let stagger_ms = (ord as u64 % conc as u64) * 250;
            let cancel_w = cancel.clone();
            set.spawn(async move {
                let _permit = match sem.acquire().await {
                    Ok(p) => p,
                    Err(_) => {
                        return WalletEligibilityRow {
                            address: format!("{:?}", addr),
                            ok: false,
                            proxy: proxy_short,
                            latency_ms: 0,
                            error: Some("semaphore closed".into()),
                            stages: vec![],
                            eligible_labels: vec![],
                            not_eligible_labels: vec![],
                        };
                    }
                };
                if stagger_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(stagger_ms)).await;
                }
                // Queued workers can wait a long time behind the semaphore;
                // don't start a fresh SIWE round for a run already stopped.
                if cancel_w.is_cancelled() {
                    return WalletEligibilityRow {
                        address: format!("{:?}", addr),
                        ok: false,
                        proxy: proxy_short,
                        latency_ms: 0,
                        error: Some("skipped (stopped by operator)".into()),
                        stages: vec![],
                        eligible_labels: vec![],
                        not_eligible_labels: vec![],
                    };
                }

                let start = Instant::now();
                let addr_str = format!("{:?}", addr);

                // Prefer cached SIWE token (same path as mint CACHED OK).
                let mut auth = {
                    let guard = cache.lock().await;
                    guard.get(&addr_str, chain_id).and_then(|token| {
                        let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
                        match opensea::build_client_with_cookie_jar_and_proxy(
                            cookie_jar.clone(),
                            proxy.as_deref(),
                        ) {
                            Ok(client) => Some(opensea::AuthSession {
                                access_token: token.to_string(),
                                address: addr_str.clone(),
                                client,
                                cookie_jar,
                            }),
                            Err(_) => None,
                        }
                    })
                };

                if auth.is_none() {
                    // Fewer rate-limit sleep rounds than mint: WL should fail fast rather than
                    // block the UI for minutes on a 429 storm.
                    match opensea::siwe_auth_with_retries(
                        &addr,
                        &signer,
                        chain_id,
                        proxy.as_deref(),
                        3,
                    )
                    .await
                    {
                        Ok(session) => {
                            {
                                let mut guard = cache.lock().await;
                                guard.save(&addr_str, chain_id, &session.access_token);
                            }
                            auth = Some(session);
                        }
                        Err(e) => {
                            return WalletEligibilityRow {
                                address: addr_str,
                                ok: false,
                                proxy: proxy_short,
                                latency_ms: start.elapsed().as_millis() as u64,
                                error: Some(format!("auth: {e}")),
                                stages: vec![],
                                eligible_labels: vec![],
                                not_eligible_labels: vec![],
                            };
                        }
                    }
                }

                let auth = auth.expect("auth set above");
                match opensea::check_eligibility(&auth, &slug, &addr).await {
                    Ok(stages) => {
                        let stage_rows = stage_rows_from(&stages, None);
                        // PUBLIC_SALE never counts as "WL eligible" (os.py + product rule).
                        let (eligible_labels, not_eligible_labels) =
                            split_eligibility_labels(&stage_rows);
                        WalletEligibilityRow {
                            address: addr_str,
                            ok: true,
                            proxy: proxy_short,
                            latency_ms: start.elapsed().as_millis() as u64,
                            error: None,
                            stages: stage_rows,
                            eligible_labels,
                            not_eligible_labels,
                        }
                    }
                    Err(e) => WalletEligibilityRow {
                        address: addr_str,
                        ok: false,
                        proxy: proxy_short,
                        latency_ms: start.elapsed().as_millis() as u64,
                        error: Some(e.to_string()),
                        stages: vec![],
                        eligible_labels: vec![],
                        not_eligible_labels: vec![],
                    },
                }
            });
        }

        // Drain as workers finish (not in spawn order) so each row reaches the
        // UI the moment it is ready.
        let mut wallets = Vec::with_capacity(n);
        let mut was_cancelled = false;
        while let Some(joined) = set.join_next().await {
            let row = match joined {
                Ok(row) => row,
                // After `abort_all()` every queued task drains as
                // `JoinError::Cancelled`. Those wallets were never checked, so
                // recording them as failed rows would flood the report (and the
                // export) with fake "task: cancelled" entries.
                Err(e) if e.is_cancelled() => continue,
                Err(e) => WalletEligibilityRow {
                    address: "join".into(),
                    ok: false,
                    proxy: "—".into(),
                    latency_ms: 0,
                    error: Some(format!("task: {e}")),
                    stages: vec![],
                    eligible_labels: vec![],
                    not_eligible_labels: vec![],
                },
            };
            wallets.push(row);
            let done = wallets.len();
            if let Some(last) = wallets.last() {
                crate::batch::report(
                    reporter.as_ref(),
                    crate::batch::BatchEvent::row(
                        BATCH_KIND_WL_CHECK,
                        done,
                        n,
                        serde_json::to_value(last).unwrap_or(serde_json::Value::Null),
                    ),
                );
            }
            if cancel.is_cancelled() && !was_cancelled {
                was_cancelled = true;
                // Abort the queue; in-flight workers still land above.
                set.abort_all();
                crate::batch::report(
                    reporter.as_ref(),
                    crate::batch::BatchEvent::cancelled(BATCH_KIND_WL_CHECK, done, n),
                );
            }
        }

        // Rows arrive in completion order, which is a race between workers.
        // Restore the selection order so the export and the final report are
        // stable across runs (the UI already showed rows as they landed).
        {
            let order: std::collections::HashMap<String, usize> = order_index
                .iter()
                .enumerate()
                .map(|(i, a)| (a.clone(), i))
                .collect();
            wallets.sort_by_key(|w| {
                order
                    .get(&normalize_address(&w.address))
                    .copied()
                    .unwrap_or(usize::MAX)
            });
        }

        // —— Retry pass ————————————————————————————————————————
        // A wallet's proxy is bound to its vault index, so a dead exit node
        // fails the same wallet on every run. Give each failure one more go on
        // a different proxy, with a fresh SIWE (the cached token may be the
        // thing that went stale). Sequential on purpose: failures are the
        // minority, and hammering a second proxy in parallel invites a 429.
        if proxies.len() > 1 && !cancel.is_cancelled() {
            let failed: Vec<usize> = wallets
                .iter()
                .enumerate()
                .filter(|(_, w)| !w.ok && w.error.is_some())
                .map(|(i, _)| i)
                .collect();
            if !failed.is_empty() {
                crate::batch::report(
                    reporter.as_ref(),
                    crate::batch::BatchEvent::message(
                        BATCH_KIND_WL_CHECK,
                        n,
                        n,
                        format!("retrying {} wallet(s) on a different proxy", failed.len()),
                    ),
                );
            }
            let mut fixed = 0usize;
            for i in failed {
                if cancel.is_cancelled() {
                    break;
                }
                let key = normalize_address(&wallets[i].address);
                let Some((vault_idx, signer)) = by_addr.get(&key).cloned() else {
                    continue;
                };
                // +1 lands on another entry because `get` wraps modulo.
                let proxy = proxies.get(vault_idx + 1).map(|s| s.to_string());
                let proxy_short = proxies.short(vault_idx + 1);
                let addr = signer.address();
                let start = Instant::now();
                let auth =
                    match opensea::siwe_auth(&addr, &signer, chain_id, proxy.as_deref()).await {
                        Ok(a) => a,
                        Err(e) => {
                            wallets[i].proxy = proxy_short;
                            wallets[i].error = Some(format!("retry auth: {e}"));
                            continue;
                        }
                    };
                match opensea::check_eligibility(&auth, &slug, &addr).await {
                    Ok(stages) => {
                        let stage_rows = stage_rows_from(&stages, None);
                        let (eligible_labels, not_eligible_labels) =
                            split_eligibility_labels(&stage_rows);
                        wallets[i] = WalletEligibilityRow {
                            address: wallets[i].address.clone(),
                            ok: true,
                            proxy: proxy_short,
                            latency_ms: start.elapsed().as_millis() as u64,
                            error: None,
                            stages: stage_rows,
                            eligible_labels,
                            not_eligible_labels,
                        };
                        fixed += 1;
                    }
                    Err(e) => {
                        wallets[i].proxy = proxy_short;
                        wallets[i].error = Some(format!("retry: {e}"));
                    }
                }
                crate::batch::report(
                    reporter.as_ref(),
                    crate::batch::BatchEvent::row(
                        BATCH_KIND_WL_CHECK,
                        n,
                        n,
                        serde_json::to_value(&wallets[i]).unwrap_or(serde_json::Value::Null),
                    ),
                );
            }
            if fixed > 0 {
                crate::rlog!("WL retry recovered {fixed} wallet(s) on a different proxy");
            }
        }

        // One disk encrypt for the whole eligibility auth batch.
        if let Ok(mut guard) = cache.try_lock() {
            if let Err(e) = guard.flush() {
                crate::rlog!("auth cache flush after eligibility: {e}");
            }
        } else {
            let mut guard = cache.lock().await;
            if let Err(e) = guard.flush() {
                crate::rlog!("auth cache flush after eligibility: {e}");
            }
        }

        // Export: CSV + one .txt per WL phase + not_eligible.txt (no PUBLIC_SALE as eligible).
        let (export_dir, export_csv, export_not_eligible) = match export_wl_report(&slug, &wallets)
        {
            Ok(p) => {
                crate::rlog!("WL export → {}", p.dir.display());
                (
                    Some(p.dir.display().to_string()),
                    Some(p.csv.display().to_string()),
                    Some(p.not_eligible.display().to_string()),
                )
            }
            Err(e) => {
                crate::rlog!("WL export failed: {e}");
                (None, None, None)
            }
        };

        Ok(WalletEligibilityReport {
            slug,
            chain_id,
            wallets,
            export_dir,
            export_csv,
            export_not_eligible,
        })
    }

    /// List drop stages for mint phase picker (collection_drop_info + recommended).
    ///
    /// Same OpenSea access path as WL Check: first-wallet proxy + auth cache.
    /// Previously used `siwe_auth(..., None)` (direct IP only) while WL/mint used
    /// proxies — so WL could succeed and Tasks → Load phases fail on the same machine.
    pub async fn list_drop_phases(&self, slug: &str) -> Result<DropPhasesResult> {
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let slug = parse_collection_slug(slug);
        if slug.is_empty() {
            bail!("Collection slug required");
        }
        let signer = &self.signers[0];
        let addr = signer.address();
        let addr_str = format!("{:?}", addr);
        let chain_id = self.resolve_chain_id(None).await;
        let proxies = self.proxy_manager();
        // Wallet 0 sticky proxy — same mapping as WL Check / mint for vault index 0.
        let proxy = proxies.get(0).map(|s| s.to_string());
        let pw = self.password.as_ref().map(|z| z.as_str());
        let mut cache = AuthCache::load(pw);

        let cached_token = cache.get(&addr_str, chain_id).map(|t| t.to_string());
        let auth = if let Some(token) = cached_token {
            let cookie_jar = Arc::new(reqwest::cookie::Jar::default());
            match opensea::build_client_with_cookie_jar_and_proxy(
                cookie_jar.clone(),
                proxy.as_deref(),
            ) {
                Ok(client) => opensea::AuthSession {
                    access_token: token,
                    address: addr_str.clone(),
                    client,
                    cookie_jar,
                },
                Err(_) => {
                    let session = opensea::siwe_auth(&addr, signer, chain_id, proxy.as_deref())
                        .await
                        .context("OpenSea SIWE auth failed")?;
                    cache.save(&addr_str, chain_id, &session.access_token);
                    if let Err(e) = cache.flush() {
                        crate::rlog!("auth cache flush after list_drop_phases: {e}");
                    }
                    session
                }
            }
        } else {
            let session = opensea::siwe_auth(&addr, signer, chain_id, proxy.as_deref())
                .await
                .context("OpenSea SIWE auth failed")?;
            cache.save(&addr_str, chain_id, &session.access_token);
            if let Err(e) = cache.flush() {
                crate::rlog!("auth cache flush after list_drop_phases: {e}");
            }
            session
        };

        let info = opensea::collection_drop_info(&auth, &slug, &addr)
            .await
            .context("collection drop info failed")?;
        if info.stages.is_empty() {
            bail!("No drop stages found for '{}'", slug);
        }
        let recommended = recommended_phase_index(&info);
        let stage_rows = stage_rows_from(&info.stages, Some(recommended));
        Ok(DropPhasesResult {
            slug: info.slug,
            name: info.name,
            chain: info.chain,
            address: addr_str,
            recommended_index: recommended,
            stages: stage_rows,
        })
    }

    /// Deep latency: RPC chainId + block + fees (+ nonce if wallets) and proxy health.
    pub async fn measure_latency(&self) -> Result<LatencyReport> {
        let urls = collect_rpc_urls(&self.env);
        if urls.is_empty() {
            bail!("No RPC configured — set Alchemy or RPC in Settings");
        }
        let mut rpc_rows = Vec::new();
        for url in urls.iter().take(8) {
            let short = short_url(url);
            let rpc = RpcClient::new(vec![url.clone()]);
            let mut row = LatencyRpcRow {
                url_short: short,
                ok: false,
                chain_id_ms: None,
                chain_id: None,
                block_ms: None,
                block_number: None,
                fees_ms: None,
                base_fee_gwei: None,
                priority_gwei: None,
                nonce_ms: None,
                nonce: None,
                error: None,
            };
            let start = Instant::now();
            match rpc.chain_id().await {
                Ok(id) => {
                    row.chain_id = Some(id);
                    row.chain_id_ms = Some(start.elapsed().as_millis() as u64);
                    row.ok = true;
                }
                Err(e) => {
                    row.error = Some(e.to_string());
                    rpc_rows.push(row);
                    continue;
                }
            }
            let start = Instant::now();
            if let Ok(b) = rpc.block_number().await {
                row.block_number = Some(b);
                row.block_ms = Some(start.elapsed().as_millis() as u64);
            }
            let start = Instant::now();
            if let Ok((base, prio)) = rpc.fee_history().await {
                row.fees_ms = Some(start.elapsed().as_millis() as u64);
                // `to::<u128>()` panics on overflow, and these values come
                // straight from an untrusted (often public) RPC endpoint.
                row.base_fee_gwei =
                    Some((base / U256::from(1_000_000_000u64)).saturating_to::<u64>());
                row.priority_gwei =
                    Some((prio / U256::from(1_000_000_000u64)).saturating_to::<u64>());
            }
            if let Some(signer) = self.signers.first() {
                let addr = signer.address();
                let start = Instant::now();
                if let Ok(n) = rpc.nonce(&addr).await {
                    row.nonce = Some(n);
                    row.nonce_ms = Some(start.elapsed().as_millis() as u64);
                }
            }
            rpc_rows.push(row);
        }

        let proxies = self.proxy_manager();
        let n = self.signers.len().max(1).min(proxies.len().max(1));
        let proxy_health = proxies.probe_for_wallets(n).await;

        // Timings are persisted by the probe itself. The wallet→proxy decision
        // is deliberately *not* made here: it belongs to the thing that
        // authenticates, because a wallet must mint from the exit IP its
        // OpenSea session was issued to. Warm auth assigns; re-probing later
        // must not silently move a wallet whose token is already out there.
        crate::rlog!(
            "proxy timings recorded — warm auth will put each run's wallets on the fastest of them"
        );

        let proxy_rows: Vec<ProxyHealthRow> = proxy_health
            .into_iter()
            .map(|h| {
                let status = h.short_status();
                ProxyHealthRow {
                    label: h.label,
                    ok: h.ok,
                    latency_ms: h.latency_ms,
                    status,
                }
            })
            .collect();

        Ok(LatencyReport {
            rpc: rpc_rows,
            proxies: proxy_rows,
        })
    }

    /// Discover mint-like functions on a contract (for Raw Mint UI).
    pub async fn discover_raw_functions(
        &self,
        contract: &str,
        chain: &str,
    ) -> Result<Vec<DiscoveredFunction>> {
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for Raw Mint");
        }
        let contract: Address = contract
            .trim()
            .parse()
            .context("invalid contract address")?;
        let (rpc, _) = self.verified_raw_mint_rpc(chain).await?;
        let found =
            raw_mint::discover_functions_on_chain(&rpc, &contract, Some(chain.trim())).await?;
        Ok(found
            .into_iter()
            .map(|(signature, source)| DiscoveredFunction { signature, source })
            .collect())
    }

    /// Raw Mint auto-detect (read-only): function, price and stages from a
    /// contract address or a mint site URL.
    pub async fn detect_raw_mint(
        &self,
        chain: &str,
        contract: &str,
        url: &str,
        quantity: u64,
    ) -> Result<crate::autodetect::DetectReport> {
        let chain = chain.trim();
        let (rpc, _) = self.verified_raw_mint_rpc(chain).await?;
        let opts = crate::autodetect::DetectOptions {
            quantity,
            now: chrono::Utc::now().timestamp().max(0) as u64,
            // Dry runs use a real wallet so per-wallet limits apply.
            from: self.signers.first().map(|s| s.address()),
        };
        crate::autodetect::detect_input(&rpc, chain, contract, url, opts).await
    }

    /// Raw contract mint for selected (or all) vault wallets.
    ///
    /// `wallet_addresses`: if set and non-empty, only those vault wallets; else all unlocked.
    pub fn flashbots_config(&self) -> FlashbotsConfig {
        let mut c = FlashbotsConfig::from_env(&self.env);
        if !self.settings.flashbots_relay_url.trim().is_empty() {
            c.relay_url = self.settings.flashbots_relay_url.trim().to_string();
        }
        if self.settings.flashbots_max_blocks > 0 {
            c.max_blocks = self.settings.flashbots_max_blocks.min(20);
        }
        if self.settings.flashbots_resubmit_ms >= 200 {
            c.resubmit_ms = self.settings.flashbots_resubmit_ms;
        }
        c
    }

    pub async fn raw_mint(
        &self,
        chain: &str,
        contract: &str,
        function: &str,
        params: Vec<String>,
        value_eth: &str,
        dry_run: bool,
        confirm: &str,
        wallet_addresses: Option<Vec<String>>,
        use_flashbots: bool,
        priority_fee_gwei: Option<&str>,
        max_fee_gwei: Option<&str>,
        gas_multiplier: Option<f64>,
        gas_limit: Option<u64>,
        wallet_params: std::collections::HashMap<String, Vec<String>>,
        reporter: &dyn MintReporter,
    ) -> Result<Vec<SweepResultRow>> {
        use crate::progress::MintEvent;
        use crate::types::WalletStatus;
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for Raw Mint");
        }
        if use_flashbots {
            let c = chain.trim().to_lowercase();
            if c != "ethereum" && c != "mainnet" && c != "eth" {
                bail!("Flashbots bundle is only supported on Ethereum mainnet");
            }
        }
        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });
        let selected: Vec<Signer> = self
            .signers
            .iter()
            .filter(|s| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            bail!("No matching wallets in vault for the selection");
        }
        for signer in &selected {
            reporter.report(MintEvent::wallet(signer.address(), Some(WalletStatus::Sim), None, None, None));
        }
        let contract: Address = contract
            .trim()
            .parse()
            .context("invalid contract address")?;
        if function.trim().is_empty() {
            bail!("Function signature required");
        }
        let value = if value_eth.trim().is_empty() || value_eth.trim() == "0" {
            U256::ZERO
        } else {
            amount::eth_to_wei(value_eth.trim()).context("invalid ETH value")?
        };
        let (rpc, chain_id) = self.verified_raw_mint_rpc(chain).await?;
        let config = RawMintConfig {
            contract,
            function: function.trim().to_string(),
            params,
            value,
            gas: self.gas_params_override(priority_fee_gwei, max_fee_gwei, gas_multiplier),
            dry_run,
            use_flashbots,
            flashbots: self.flashbots_config(),
            gas_limit: gas_limit.filter(|&g| g >= 21_000),
            wallet_params: raw_mint::normalize_wallet_params(wallet_params),
        };
        // Phase 2.5: strategy engine behind the rollback setting. The intents
        // are built by the SAME per-wallet calldata builder as the legacy
        // loop, so parity is structural. No automatic fallback to legacy.
        reporter.report(MintEvent::phase("fire", "Executing raw mint"));
        let results = if self.settings.strategy_execution.engine
            == crate::strategy::wiring::ExecutionEngine::Strategy
        {
            self.raw_mint_via_strategy(&selected, &rpc, chain_id, &config).await?
        } else {
            raw_mint::run_raw_mint(&selected, &rpc, chain_id, &config, reporter).await
        };
        for row in &results {
            reporter.report(MintEvent::wallet(row.address, Some(row.status), None, row.tx_hash, row.error.clone()));
        }
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Strategy-engine execution of a raw mint (Phase 2.5). Standard or
    /// Flashbots strategy; dry-run stops before any signature.
    async fn raw_mint_via_strategy(
        &self,
        selected: &[Signer],
        rpc: &RpcClient,
        chain_id: u64,
        config: &RawMintConfig,
    ) -> Result<Vec<MintResult>> {
        use crate::strategy::wiring::{RunCapsOverride, effective_caps, raw_intents};
        use crate::strategy::{ExecutionEngine, SimulationPolicy, TxStrategy};

        debug_assert_eq!(
            self.settings.strategy_execution.engine,
            ExecutionEngine::Strategy
        );
        let intents = raw_intents(selected, chain_id, config, "raw", 1)?;
        // Fee overrides lower the effective caps; settings stay the ceiling.
        let gwei_override = |v: Option<U256>| -> Option<String> {
            v.map(|wei| crate::amount::units_to_decimal(wei, 9))
        };
        let run_overrides = RunCapsOverride {
            max_fee_gwei: gwei_override(config.gas.max_fee),
            max_priority_fee_gwei: gwei_override(config.gas.priority_fee),
            max_value_eth: None,
            gas_limit: config.gas_limit,
        };
        let caps = effective_caps(&self.settings.strategy_execution, &run_overrides)?;
        let run_id = format!(
            "raw-strategy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        );
        if config.dry_run && !config.use_flashbots {
            let transport = crate::strategy::RpcTransport::new(rpc);
            return Ok(crate::strategy::wiring::dry_run_intents(&transport, &intents).await);
        }
        if config.use_flashbots {
            let fb_config = config.flashbots.clone();
            let fb = crate::flashbots::FlashbotsClient::new(fb_config, chain_id)?;
            let strategy = TxStrategy::Flashbots {
                max_blocks: self
                    .settings
                    .flashbots_max_blocks
                    .min(crate::strategy::types::HARD_MAX_FLASHBOTS_BLOCKS),
                resubmit_ms: self
                    .settings
                    .flashbots_resubmit_ms
                    .max(crate::strategy::types::MIN_FLASHBOTS_RESUBMIT_MS),
                simulate_first: true,
            };
            return crate::strategy::wiring::run_strategy_flashbots(
                rpc,
                &fb,
                &selected[0],
                selected,
                &run_id,
                "raw",
                strategy,
                caps,
                intents,
                None,
                self.notify_hub(),
            )
            .await;
        }
        crate::strategy::wiring::run_strategy_rpc(
            rpc,
            selected,
            &run_id,
            "raw",
            TxStrategy::Standard,
            caps,
            SimulationPolicy::Off,
            intents,
            None,
            self.notify_hub(),
        )
        .await
    }

    /// Strategy-engine execution of the raw sniper (Phase 2.5): custom
    /// calldata, fixed value, `Scheduled` strategy (pre-sign, fire at `at`)
    /// or `Standard` when no `at_time` is given.
    #[allow(clippy::too_many_arguments)]
    async fn raw_sniper_via_strategy(
        &self,
        selected: &[Signer],
        rpc: &RpcClient,
        contract: Address,
        function: String,
        params: Vec<String>,
        value: U256,
        dry_run: bool,
        at_time: Option<i64>,
        priority_fee_gwei: Option<&str>,
        max_fee_gwei: Option<&str>,
        gas_limit: Option<u64>,
        wallet_params: std::collections::HashMap<String, Vec<String>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<MintResult>> {
        use crate::strategy::wiring::RunCapsOverride;
        use crate::strategy::{SimulationPolicy, TxStrategy};

        let chain_id = rpc.chain_id().await.context("RPC chain id")?;
        if chain_id == 0 {
            bail!("RPC returned invalid chain id 0");
        }
        let config = RawMintConfig {
            contract,
            function,
            params,
            value,
            gas: self.gas_params_override(priority_fee_gwei, max_fee_gwei, None),
            dry_run,
            use_flashbots: false,
            flashbots: self.flashbots_config(),
            gas_limit: gas_limit.filter(|&g| g >= 21_000),
            wallet_params,
        };
        let intents =
            crate::strategy::wiring::raw_intents(selected, chain_id, &config, "raw-sniper", 1)?;
        let gwei_override = |s: Option<&str>| -> Option<String> {
            let t = s?.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("auto") {
                return None;
            }
            crate::gas::gwei_str_to_wei(t)
                .ok()
                .map(|w| crate::amount::units_to_decimal(w, 9))
        };
        let run_overrides = RunCapsOverride {
            max_fee_gwei: gwei_override(max_fee_gwei),
            max_priority_fee_gwei: gwei_override(priority_fee_gwei),
            max_value_eth: None,
            gas_limit: config.gas_limit,
        };
        let caps =
            crate::strategy::wiring::effective_caps(&self.settings.strategy_execution, &run_overrides)?;
        let run_id = format!(
            "raw-sniper-strategy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        );
        if dry_run {
            // Stop before sign: the clock wait is a LIVE-only concern, the
            // calldata is static for the custom preset.
            let transport = crate::strategy::RpcTransport::new(rpc);
            return Ok(crate::strategy::wiring::dry_run_intents(&transport, &intents).await);
        }
        // Same pre-sign lead as the legacy sniper (PREP_LEAD_SECS = 5s); the
        // engine signs at T−5s and broadcasts at T on the monotonic clock.
        let strategy = match at_time {
            Some(at) if at > 0 => TxStrategy::Scheduled {
                at,
                pre_sign_lead_sec: 5,
                early_broadcast_ms: 0,
            },
            _ => TxStrategy::Standard,
        };
        crate::strategy::wiring::run_strategy_rpc(
            rpc,
            selected,
            &run_id,
            "raw-sniper",
            strategy,
            caps,
            SimulationPolicy::Off,
            intents,
            Some(cancel),
            self.notify_hub(),
        )
        .await
    }

    /// Custom Contract decode (Phase 3A): read-only source decode + preview
    /// on an explicitly chosen chain. Never signs, never broadcasts.
    pub async fn custom_decode(
        &self,
        chain: &str,
        tx_hash: &str,
        value_override_eth: Option<&str>,
    ) -> Result<crate::custom_contract::AdaptPreview> {
        use crate::custom_contract::{build_preview, decode_source_transaction};
        if chain.trim().is_empty() {
            bail!("Network required — select the chain of the source transaction");
        }
        let hash: alloy_primitives::B256 = tx_hash
            .trim()
            .trim_start_matches("0x")
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid tx hash: {e}"))?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let expected = Self::expected_chain_id(chain);
        let decoded = decode_source_transaction(&rpc, expected, hash).await?;
        // Best-effort 4byte hint when the offline set did not resolve it.
        let hint = match (&decoded.signature, decoded.selector) {
            (Some(_), _) => None,
            (None, Some(sel)) => {
                let candidates = crate::abi::lookup_4byte(&sel).await;
                candidates.first().cloned()
            }
            (None, None) => None,
        };
        let chain_id = rpc.chain_id().await.unwrap_or(0);
        build_preview(
            &decoded,
            chain_id,
            decoded.source_from,
            hint.as_deref(),
            value_override_eth,
        )
    }

    /// Custom Contract adapt run (Phase 3A): rebuild the decoded call per
    /// selected wallet through the strategy engine (caps + budget + busy
    /// guard at the command layer). Fails closed on wallet-bound calldata.
    pub async fn custom_adapt_run(
        &self,
        chain: &str,
        tx_hash: &str,
        value_override_eth: Option<&str>,
        dry_run: bool,
        confirm: &str,
        wallet_addresses: Option<Vec<String>>,
    ) -> Result<Vec<SweepResultRow>> {
        use crate::custom_contract::{adapt_intents, decode_source_transaction};
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required — select the chain of the source transaction");
        }
        let hash: alloy_primitives::B256 = tx_hash
            .trim()
            .trim_start_matches("0x")
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid tx hash: {e}"))?;
        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });
        let selected: Vec<Signer> = self
            .signers
            .iter()
            .filter(|s| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            bail!("No matching wallets in vault for the selection");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        let expected = Self::expected_chain_id(chain);
        // Fresh decode at run time: the preview may be stale.
        let decoded = decode_source_transaction(&rpc, expected, hash).await?;
        let chain_id = rpc.chain_id().await?;
        if chain_id == 0 {
            bail!("RPC returned invalid chain id 0");
        }
        let preview = crate::custom_contract::build_preview(
            &decoded,
            chain_id,
            decoded.source_from,
            None,
            value_override_eth,
        )?;
        let value = crate::amount::eth_to_wei(&preview.reuse.value_wei)?;
        // Fail closed BEFORE any signature on wallet-bound calldata.
        let intents = adapt_intents(&decoded, &preview, &selected, value)?;
        let run_overrides = crate::strategy::wiring::RunCapsOverride {
            max_fee_gwei: None,
            max_priority_fee_gwei: None,
            max_value_eth: value_override_eth.map(str::to_string),
            gas_limit: None,
        };
        let caps = crate::strategy::wiring::effective_caps(
            &self.settings.strategy_execution,
            &run_overrides,
        )?;
        let run_id = format!(
            "custom-adapt-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        );
        let rows = if dry_run {
            let transport = crate::strategy::RpcTransport::new(&rpc);
            crate::strategy::wiring::dry_run_intents(&transport, &intents).await
        } else {
            crate::strategy::wiring::run_strategy_rpc(
                &rpc,
                &selected,
                &run_id,
                "custom",
                crate::strategy::TxStrategy::Standard,
                caps,
                crate::strategy::SimulationPolicy::BestEffort { max_age_ms: 0 },
                intents,
                None,
                self.notify_hub(),
            )
            .await?
        };
        Ok(rows.into_iter().map(SweepResultRow::from).collect())
    }

    /// Common money-tool runner: preview first (read-only), then dry-run or
    /// LIVE engine execution with caps + budget + receipts (Phase 3C).
    async fn run_tool_intents(
        &self,
        rpc: &RpcClient,
        chain_id: u64,
        adapter: &str,
        contract: Option<alloy_primitives::Address>,
        signers: &[Signer],
        intents: Vec<crate::strategy::TxIntent>,
        sim: crate::strategy::SimulationPolicy,
        dry_run: bool,
        preview_only: bool,
        notes: Vec<String>,
    ) -> Result<ToolsRunResult> {
        let caps = crate::strategy::wiring::effective_caps(
            &self.settings.strategy_execution,
            &crate::strategy::wiring::RunCapsOverride::default(),
        )?;
        if intents.len() as u32 > caps.max_total_txs {
            bail!(
                "{} transaction(s) exceed the total-tx cap {} — split the batch",
                intents.len(),
                caps.max_total_txs
            );
        }
        let preview =
            crate::wallet_tools::build_money_preview(rpc, chain_id, contract, &intents, &caps)
                .await?;
        if preview_only {
            return Ok(ToolsRunResult {
                preview,
                rows: vec![],
                notes,
            });
        }
        let run_id = format!(
            "{adapter}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        );
        let rows = if dry_run {
            let transport = crate::strategy::RpcTransport::new(rpc);
            crate::strategy::wiring::dry_run_intents(&transport, &intents).await
        } else {
            crate::strategy::wiring::run_strategy_rpc(
                rpc,
                signers,
                &run_id,
                adapter,
                crate::strategy::TxStrategy::Standard,
                caps,
                sim,
                intents,
                None,
                self.notify_hub(),
            )
            .await?
        };
        Ok(ToolsRunResult {
            preview,
            rows: rows.into_iter().map(SweepResultRow::from).collect(),
            notes,
        })
    }

    /// Read-only token balance checker (Phase 3C). `kind`: erc20 | erc721 |
    /// erc1155 (`token_id` mandatory for erc1155, in raw integer units).
    pub async fn wallet_check_tokens(
        &self,
        chain: &str,
        kind: &str,
        token: &str,
        token_id: Option<&str>,
    ) -> Result<Vec<crate::wallet_tools::TokenCheckRow>> {
        use crate::wallet_tools as wt;
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let token: alloy_primitives::Address = token
            .trim()
            .parse()
            .context("invalid token address")?;
        let holders: Vec<alloy_primitives::Address> =
            self.signers.iter().map(|s| s.address()).collect();
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        wt::ensure_contract_code(&rpc, token).await?;
        let kind_l = kind.trim().to_ascii_lowercase();
        match kind_l.as_str() {
            "erc20" => Ok(wt::check_erc20(&rpc, token, &holders).await),
            "erc721" => Ok(wt::check_erc721(&rpc, token, &holders).await),
            "erc1155" => {
                let id = token_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("ERC-1155 requires an explicit token id"))?;
                let id = parse_int_units(id).context("token id")?;
                Ok(wt::check_erc1155(&rpc, token, &holders, id).await)
            }
            other => bail!("unknown token kind '{other}' (erc20|erc721|erc1155)"),
        }
    }

    /// Self-send 0 ETH: from == to, value 0, empty calldata (Phase 3C).
    pub async fn self_send(
        &self,
        chain: &str,
        dry_run: bool,
        confirm: &str,
        wallet_addresses: Option<Vec<String>>,
        preview_only: bool,
    ) -> Result<ToolsRunResult> {
        self.gate_live(dry_run, confirm)?;
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for self-send");
        }
        let selected = self.select_signers(wallet_addresses)?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = self.verify_chain_id(&rpc, chain).await?;
        let intents = crate::wallet_tools::self_send_intents(&selected, chain_id);
        self.run_tool_intents(
            &rpc,
            chain_id,
            "self-send",
            None,
            &selected,
            intents,
            crate::strategy::SimulationPolicy::Off,
            dry_run,
            preview_only,
            vec![],
        )
        .await
    }

    /// ERC-20 distribute: source → recipients, EXACT integer token units.
    pub async fn erc20_distribute(
        &self,
        chain: &str,
        token: &str,
        from_address: &str,
        recipients: Vec<(String, String)>,
        dry_run: bool,
        confirm: &str,
        preview_only: bool,
    ) -> Result<ToolsRunResult> {
        use crate::wallet_tools as wt;
        self.gate_live(dry_run, confirm)?;
        if chain.trim().is_empty() {
            bail!("Network required — select a chain");
        }
        let token: alloy_primitives::Address =
            token.trim().parse().context("invalid token address")?;
        let source = self.find_signer(from_address)?;
        let mut pairs = Vec::with_capacity(recipients.len());
        for (addr, amount) in recipients {
            let to: alloy_primitives::Address =
                addr.trim().parse().context("invalid recipient address")?;
            if to == source.address() {
                bail!("recipient {} is the source wallet", addr.trim());
            }
            let amount = parse_int_units(amount.trim())
                .with_context(|| format!("amount for {addr:?} (raw integer units)"))?;
            if amount.is_zero() {
                bail!("amount for {addr:?} must be > 0 (raw units; decimals are display-only)");
            }
            pairs.push((to, amount));
        }
        if pairs.is_empty() {
            bail!("Select at least one recipient");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = self.verify_chain_id(&rpc, chain).await?;
        wt::ensure_contract_code(&rpc, token).await?;
        let intents = pairs
            .into_iter()
            .map(|(to, amount)| wt::erc20_transfer_intent(chain_id, source.address(), token, to, amount))
            .collect::<Result<Vec<_>>>()?;
        self.run_tool_intents(
            &rpc,
            chain_id,
            "erc20-distribute",
            Some(token),
            std::slice::from_ref(&source),
            intents,
            crate::strategy::SimulationPolicy::BestEffort { max_age_ms: 0 },
            dry_run,
            preview_only,
            vec![],
        )
        .await
    }

    /// ERC-20 consolidate: every selected wallet sends its full balance.
    pub async fn erc20_consolidate(
        &self,
        chain: &str,
        token: &str,
        destination: &str,
        dry_run: bool,
        confirm: &str,
        wallet_addresses: Option<Vec<String>>,
        preview_only: bool,
    ) -> Result<ToolsRunResult> {
        use crate::wallet_tools as wt;
        self.gate_live(dry_run, confirm)?;
        if chain.trim().is_empty() {
            bail!("Network required — select a chain");
        }
        let token: alloy_primitives::Address =
            token.trim().parse().context("invalid token address")?;
        let dest: alloy_primitives::Address = destination
            .trim()
            .parse()
            .context("invalid destination address")?;
        let selected = self.select_signers(wallet_addresses)?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = self.verify_chain_id(&rpc, chain).await?;
        let (intents, notes) =
            wt::erc20_consolidate_intents(&rpc, chain_id, &selected, token, dest).await?;
        if intents.is_empty() {
            bail!("Nothing to consolidate: no selected wallet holds the token");
        }
        self.run_tool_intents(
            &rpc,
            chain_id,
            "erc20-consolidate",
            Some(token),
            &selected,
            intents,
            crate::strategy::SimulationPolicy::BestEffort { max_age_ms: 0 },
            dry_run,
            preview_only,
            notes,
        )
        .await
    }

    /// ERC-721 distribute: (recipient, token id) pairs from one source.
    pub async fn erc721_distribute(
        &self,
        chain: &str,
        token: &str,
        from_address: &str,
        recipients: Vec<(String, String)>,
        dry_run: bool,
        confirm: &str,
        preview_only: bool,
    ) -> Result<ToolsRunResult> {
        use crate::wallet_tools as wt;
        self.gate_live(dry_run, confirm)?;
        if chain.trim().is_empty() {
            bail!("Network required — select a chain");
        }
        let token: alloy_primitives::Address =
            token.trim().parse().context("invalid token address")?;
        let source = self.find_signer(from_address)?;
        let mut pairs = Vec::with_capacity(recipients.len());
        for (addr, id) in recipients {
            let to: alloy_primitives::Address =
                addr.trim().parse().context("invalid recipient address")?;
            let id = parse_int_units(id.trim()).context("token id")?;
            pairs.push((to, id));
        }
        if pairs.is_empty() {
            bail!("Select at least one recipient");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = self.verify_chain_id(&rpc, chain).await?;
        wt::ensure_contract_code(&rpc, token).await?;
        let intents: Vec<_> = pairs
            .into_iter()
            .map(|(to, id)| wt::erc721_transfer_intent(chain_id, source.address(), token, to, id))
            .collect();
        self.run_tool_intents(
            &rpc,
            chain_id,
            "erc721-distribute",
            Some(token),
            std::slice::from_ref(&source),
            intents,
            crate::strategy::SimulationPolicy::BestEffort { max_age_ms: 0 },
            dry_run,
            preview_only,
            vec![],
        )
        .await
    }

    /// ERC-1155 distribute: (recipient, token id, amount) — amount mandatory.
    pub async fn erc1155_distribute(
        &self,
        chain: &str,
        token: &str,
        from_address: &str,
        recipients: Vec<(String, String, String)>,
        dry_run: bool,
        confirm: &str,
        preview_only: bool,
    ) -> Result<ToolsRunResult> {
        use crate::wallet_tools as wt;
        self.gate_live(dry_run, confirm)?;
        if chain.trim().is_empty() {
            bail!("Network required — select a chain");
        }
        let token: alloy_primitives::Address =
            token.trim().parse().context("invalid token address")?;
        let source = self.find_signer(from_address)?;
        let mut triples = Vec::with_capacity(recipients.len());
        for (addr, id, amount) in recipients {
            let to: alloy_primitives::Address =
                addr.trim().parse().context("invalid recipient address")?;
            let id = parse_int_units(id.trim()).context("token id")?;
            let amount = parse_int_units(amount.trim())
                .with_context(|| format!("amount for {addr:?} (raw integer units)"))?;
            triples.push((to, id, amount));
        }
        if triples.is_empty() {
            bail!("Select at least one recipient");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = self.verify_chain_id(&rpc, chain).await?;
        wt::ensure_contract_code(&rpc, token).await?;
        let intents = triples
            .into_iter()
            .map(|(to, id, amount)| {
                wt::erc1155_transfer_intent(chain_id, source.address(), token, to, id, amount)
            })
            .collect::<Result<Vec<_>>>()?;
        self.run_tool_intents(
            &rpc,
            chain_id,
            "erc1155-distribute",
            Some(token),
            std::slice::from_ref(&source),
            intents,
            crate::strategy::SimulationPolicy::BestEffort { max_age_ms: 0 },
            dry_run,
            preview_only,
            vec![],
        )
        .await
    }

    // ── Notifications (Phase 5) ─────────────────────────────────────────

    fn notify_store(&self) -> crate::secret_store::EncryptedJsonStore {
        let dir = self.config_path.parent().unwrap_or_else(|| std::path::Path::new("."));
        crate::secret_store::EncryptedJsonStore::new(dir.join("notify.vault"))
    }

    /// Build the notification hub from the current configuration: Discord
    /// sink when an encrypted webhook exists, Telegram per-tx sink when the
    /// operator opted in (`telegram_alerts["tx"] == true`).
    pub fn notify_hub(&self) -> Option<std::sync::Arc<crate::notify::NotifyHub>> {
        use crate::notify::{DiscordSink, NotificationSink, NotifyHub, TelegramSink};
        let mut sinks: Vec<std::sync::Arc<dyn NotificationSink>> = Vec::new();
        if let Some(pw) = &self.password {
            if let Ok(Some(secrets)) =
                self.notify_store().load::<NotifySecrets>(pw.as_str())
            {
                if let Some(url) = secrets.discord_webhook {
                    match DiscordSink::new(url) {
                        Ok(sink) => sinks.push(std::sync::Arc::new(sink)),
                        Err(e) => crate::rlog!("notify: {}", crate::safe_truncate(&e.to_string(), 120)),
                    }
                }
            }
        }
        let tx_opt_in = self.settings.telegram_alerts.get("tx").copied() == Some(true);
        let tok = self.settings.telegram_bot_token.trim().to_string();
        let chat = self.settings.telegram_chat_id.trim().to_string();
        if tx_opt_in && !tok.is_empty() && !chat.is_empty() {
            sinks.push(std::sync::Arc::new(TelegramSink::new(tok, chat)));
        }
        if sinks.is_empty() {
            None
        } else {
            Some(NotifyHub::new(sinks))
        }
    }

    /// Set/clear the Discord webhook (write-only; stored encrypted next to
    /// the config, never a plaintext setting).
    pub fn set_discord_webhook(&self, url: Option<String>) -> Result<bool> {
        let password = self.vault_password()?;
        let store = self.notify_store();
        let mut secrets: NotifySecrets = store.load(&password)?.unwrap_or_default();
        match url.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
            Some(url) => {
                // Validate BEFORE storing (https + discord origin + path).
                crate::notify::DiscordSink::new(url.to_string())?;
                secrets.discord_webhook = Some(url.to_string());
            }
            None => {
                secrets.discord_webhook = None;
            }
        }
        store.save(&secrets, &password)?;
        Ok(secrets.discord_webhook.is_some())
    }

    /// Masked notification status for the UI (no URLs, no tokens).
    pub fn notify_status(&self) -> serde_json::Value {
        let discord = (|| -> Option<bool> {
            let pw = self.password.as_ref()?;
            let secrets: NotifySecrets = self.notify_store().load(pw.as_str()).ok()??;
            Some(secrets.discord_webhook.is_some())
        })()
        .unwrap_or(false);
        let tg_tx = self.settings.telegram_alerts.get("tx").copied() == Some(true);
        serde_json::json!({
            "discord": { "enabled": discord, "status": if discord { "configured" } else { "off" } },
            "telegramTxEvents": tg_tx,
            "telegramConfigured": !self.settings.telegram_bot_token.trim().is_empty()
                && !self.settings.telegram_chat_id.trim().is_empty(),
        })
    }

    // ── OpenSea key lifecycle (Phase 4) ─────────────────────────────────

    /// Build the rate-aware REST context (Phase 4). Prefers the encrypted
    /// key store; falls back to the pre-migration plaintext setting; errors
    /// when neither exists. `x-api-key` is injected only by the router.
    pub fn os_rest(&self) -> Result<crate::os_router::OsRest> {
        if let Some(pw) = &self.password {
            let store = self.os_key_store();
            if let Ok(data) = store.load(pw.as_str()) {
                let now = chrono::Utc::now().timestamp();
                let usable: Vec<&crate::os_keys::OsKeyRecord> = data
                    .records
                    .iter()
                    .filter(|r| r.effective_state(now).usable())
                    .collect();
                if let Some(best) = usable.iter().find(|r| r.effective_state(now) == crate::os_keys::KeyState::Active).or_else(|| usable.first()) {
                    let secret = zeroize::Zeroizing::new(best.secret.clone());
                    return Ok(crate::os_router::OsRest::new(
                        secret.as_str().to_string(),
                        Some(best.id.clone()),
                        best.quota_group_id.clone(),
                    ));
                }
            }
        }
        let plain = self.settings.opensea_api_key.trim().to_string();
        if !plain.is_empty() {
            return Ok(crate::os_router::OsRest::new(plain, None, None));
        }
        bail!("OpenSea API key required — import a key (OpenSea keys page) or paste one in Settings");
    }

    /// Quarantine the store key a router error implicates (401/403).
    /// Recovery is only the explicit health check (prompt §7.3).
    pub fn os_rest_quarantine(
        &self,
        rest: &crate::os_router::OsRest,
        err: &crate::os_router::OsRestError,
    ) {
        if !err.quarantine_worthy() {
            return;
        }
        let Some(key_id) = &rest.key_id else {
            return; // plaintext fallback key: nothing to quarantine
        };
        let Some(pw) = &self.password else { return };
        let store = self.os_key_store();
        if let Ok(mut data) = store.load(pw.as_str()) {
            let now = chrono::Utc::now().timestamp();
            crate::os_keys::OsKeyStore::quarantine(&mut data, key_id, now, &err.to_string());
            let _ = store.save(&data, pw.as_str());
        }
    }

    fn os_key_store(&self) -> crate::os_keys::OsKeyStore {
        crate::os_keys::OsKeyStore::next_to_config(&self.config_path)
    }

    fn vault_password(&self) -> Result<String> {
        self.password
            .as_ref()
            .map(|z| z.as_str().to_string())
            .context("vault is locked — unlock first (keys live in the encrypted store)")
    }

    /// Masked status of every stored key (no secrets, prompt §7.6).
    pub fn opensea_keys_status(&self) -> Result<crate::os_keys::OsKeysReport> {
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let data = store.load(&password)?;
        let now = chrono::Utc::now().timestamp();
        Ok(crate::os_keys::OsKeysReport {
            keys: store.status(&data, now),
            issuer_configured: !self.settings.opensea_issuer_url.trim().is_empty(),
            issuer_next_allowed_at: crate::os_keys::issuer_next_allowed_at(),
        })
    }

    /// Import a key (developer import / legacy migration). Write-only input.
    pub fn opensea_key_import(
        &self,
        secret: &str,
        source: crate::os_keys::KeySource,
        expires_at: Option<i64>,
    ) -> Result<String> {
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let mut data = store.load(&password)?;
        let now = chrono::Utc::now().timestamp();
        let id =
            crate::os_keys::OsKeyStore::import(&mut data, secret, source, expires_at, None, now)?;
        store.save(&data, &password)?;
        // Re-read/decrypt verification before acknowledging (prompt §7.2).
        let re = store.load(&password)?;
        if !re.records.iter().any(|r| r.id == id) {
            bail!("verification failed: key missing after save");
        }
        Ok(id)
    }

    /// Delete a key by id. Requires typed confirm at the command layer.
    pub fn opensea_key_delete(&self, key_id: &str) -> Result<crate::os_keys::OsKeyStatus> {
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let mut data = store.load(&password)?;
        let removed = crate::os_keys::OsKeyStore::delete(&mut data, key_id)?;
        store.save(&data, &password)?;
        // Re-read verification: the id must be gone.
        let re = store.load(&password)?;
        if re.records.iter().any(|r| r.id == key_id) {
            bail!("verification failed: key still present after delete");
        }
        let mask = removed.mask();
        let source = removed.source.as_str().to_string();
        Ok(crate::os_keys::OsKeyStatus {
            id: removed.id,
            source,
            state: "deleted".to_string(),
            mask,
            created_at: removed.created_at,
            expires_at: removed.expires_at,
            quota_group_id: removed.quota_group_id,
            last_health_at: removed.last_health_at,
            last_status: removed.last_status,
        })
    }

    /// Bounded health check of one key against the official REST API
    /// (GET /api/v2/collections?limit=1). The ONLY path out of quarantine.
    pub async fn opensea_key_health(
        &self,
        key_id: &str,
    ) -> Result<crate::os_keys::OsKeyStatus> {
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let mut data = store.load(&password)?;
        let now = chrono::Utc::now().timestamp();
        let record = data
            .records
            .iter()
            .find(|r| r.id == key_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no key '{key_id}'"))?;
        // Bounded, single GET, redacted errors; no key in any message.
        let secret = zeroize::Zeroizing::new(record.secret.clone());
        let outcome = crate::os_keys::health_check_rest(&secret).await;
        let (ok, detail) = match outcome {
            Ok(()) => (true, "REST 200".to_string()),
            Err(e) => (false, crate::safe_truncate(&e.to_string(), 120).to_string()),
        };
        crate::os_keys::OsKeyStore::health_result(&mut data, key_id, now, ok, &detail);
        store.save(&data, &password)?;
        let status = store
            .status(&data, now)
            .into_iter()
            .find(|s| s.id == key_id)
            .context("status missing after health update")?;
        Ok(status)
    }

    /// Legacy migration of the plaintext `opensea_api_key` setting into the
    /// encrypted store (prompt §7.2). Import → encrypted save → re-read
    /// verification → ONLY THEN clear the plaintext field with an atomic
    /// config save. Idempotent; on any error the config stays untouched.
    /// Clears the LIVE session in place — a clone here would leave the
    /// plaintext readable by `os_rest()`'s fallback until restart.
    pub fn migrate_legacy_opensea_key(&mut self) -> Result<bool> {
        let plaintext = self.settings.opensea_api_key.trim().to_string();
        if plaintext.is_empty() {
            return Ok(false);
        }
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let mut data = store.load(&password)?;
        // Idempotent: already imported (same secret) → just clear plaintext.
        if !data
            .records
            .iter()
            .any(|r| r.secret.trim() == plaintext)
        {
            let now = chrono::Utc::now().timestamp();
            crate::os_keys::OsKeyStore::import(&mut data,
                &plaintext,
                crate::os_keys::KeySource::LegacyImported,
                None,
                None,
                now,
            )?;
            store.save(&data, &password)?;
            // Re-read/decrypt verification.
            let re = store.load(&password)?;
            if !re
                .records
                .iter()
                .any(|r| r.secret.trim() == plaintext)
            {
                bail!("verification failed — plaintext config left untouched");
            }
        }
        // Verified: clear plaintext on the NEXT atomic config save.
        self.settings.opensea_api_key.clear();
        self.save_settings()?;
        Ok(true)
    }

    /// Set/clear the instant-issuer endpoint (`opensea_issuer_url`).
    /// Non-empty → must be HTTPS with a host (host allowlist is deliberately
    /// NOT hardcoded — the field is config-driven by design); empty → reset
    /// (issuer disabled, Generate refuses with a hint). Mutates the LIVE
    /// session in place — a clone here would leave `opensea_keys_status`
    /// reporting the stale value until restart. Persisted via the atomic
    /// config save.
    pub fn set_opensea_issuer_url(&mut self, url: &str) -> Result<serde_json::Value> {
        let t = url.trim();
        let configured = if t.is_empty() {
            false
        } else {
            crate::os_keys::validate_issuer_url(t)?;
            true
        };
        let host = if configured {
            t.parse::<reqwest::Url>()
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
        } else {
            None
        };
        self.settings.opensea_issuer_url = t.to_string();
        self.save_settings()?;
        Ok(serde_json::json!({
            "configured": configured,
            // Host is not a secret; it identifies the endpoint in the UI.
            "host": host,
        }))
    }

    /// Issue an instant key from the configured issuer endpoint
    /// (config-driven; no hardcoded URL). Singleflight; 429 honors the
    /// Retry-After as a hard issuer cooldown — no rotation of any kind.
    pub async fn opensea_key_generate(&self) -> Result<crate::os_keys::OsKeyStatus> {
        static ISSUE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = ISSUE_LOCK.lock().await;
        let issuer = self.settings.opensea_issuer_url.trim().to_string();
        if issuer.is_empty() {
            bail!(
                "instant issuance disabled: no issuer endpoint configured (Settings → opensea_issuer_url) — import a developer key instead"
            );
        }
        let password = self.vault_password()?;
        let store = self.os_key_store();
        let mut data = store.load(&password)?;
        let now = chrono::Utc::now().timestamp();
        let (secret, expires_at, quota) =
            crate::os_keys::request_instant_key(&issuer).await?;
        if let Some(exp) = expires_at {
            let validity = exp - now;
            if validity <= 0 || validity > crate::os_keys::MAX_CLAIMED_VALIDITY_SEC {
                bail!("issuer claimed an implausible validity — refusing to store");
            }
        }
        let id = crate::os_keys::OsKeyStore::import(&mut data,
            &secret,
            crate::os_keys::KeySource::Instant,
            expires_at,
            quota,
            now,
        )?;
        store.save(&data, &password)?;
        let re = store.load(&password)?;
        if !re.records.iter().any(|r| r.id == id) {
            bail!("verification failed after instant issue");
        }
        let status = store
            .status(&re, chrono::Utc::now().timestamp())
            .into_iter()
            .find(|s| s.id == id)
            .context("status missing")?;
        Ok(status)
    }

    fn select_signers(&self, wallet_addresses: Option<Vec<String>>) -> Result<Vec<Signer>> {        let filter: Option<std::collections::HashSet<String>> = wallet_addresses.and_then(|v| {
            let set: std::collections::HashSet<String> = v
                .into_iter()
                .map(|a| normalize_address(&a))
                .filter(|a| a.len() > 2)
                .collect();
            if set.is_empty() { None } else { Some(set) }
        });
        let selected: Vec<Signer> = self
            .signers
            .iter()
            .filter(|s| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            bail!("No matching wallets in vault for the selection");
        }
        Ok(selected)
    }

    fn find_signer(&self, address: &str) -> Result<Signer> {
        let norm = normalize_address(address);
        self.signers
            .iter()
            .find(|s| normalize_address(&format!("{:?}", s.address())) == norm)
            .cloned()
            .context("Source wallet not found in vault")
    }

    async fn verify_chain_id(&self, rpc: &RpcClient, chain: &str) -> Result<u64> {
        let chain_id = rpc.chain_id().await.context("RPC chain id")?;
        if chain_id == 0 {
            bail!("RPC returned invalid chain id 0");
        }
        if let Some(expected) = Self::expected_chain_id(chain) {
            if chain_id != expected {
                bail!(
                    "RPC chainId {chain_id} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        Ok(chain_id)
    }

    /// Read-only Thirdweb inspection (Phase 3B): bytecode + fixture-table
    /// detection. LIVE claims always refuse with the typed blocker.
    pub async fn thirdweb_inspect(
        &self,
        chain: &str,
        contract: &str,
    ) -> Result<crate::custom_contract::ThirdwebInspection> {
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let contract: alloy_primitives::Address = contract
            .trim()
            .parse()
            .context("invalid contract address")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        crate::custom_contract::thirdweb_inspect(&rpc, contract).await
    }

    /// Probe contract for Raw UI (MintBay status / basic code check).
    pub async fn probe_raw(        &self,
        chain: &str,
        contract: &str,
        quantity: u32,
        preset: &str,
    ) -> Result<RawProbeRow> {
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let contract: Address = contract
            .trim()
            .parse()
            .context("invalid contract address")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        let qty = quantity.max(1) as u64;
        let preset_l = preset.trim().to_lowercase();
        // MintBay status probe only when explicitly requested (tab removed from UI).
        let is_mintbay = preset_l == "mintbaypublic" || preset_l == "mintbay";

        if is_mintbay {
            match raw_sniper::fetch_mintbay_status(&rpc, &contract).await {
                Ok(st) => {
                    let wall = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let open = st.is_public_open(wall);
                    let phase = match st.current_phase_type {
                        1 => "Allowlist",
                        2 => "Public",
                        _ => "Paused",
                    };
                    let value = st.mint_value(qty);
                    let per = if !st.resolved_phase_id.is_zero() {
                        st.phase_mint_price.saturating_add(st.collector_fee)
                    } else {
                        st.public_mint_price.saturating_add(st.collector_fee)
                    };
                    let phase_start = {
                        // Saturating: `to::<u128>()` panics on huge words from
                        // arbitrary contracts.
                        let s = u128::try_from(st.phase_start).unwrap_or(u128::MAX);
                        if s > 0 && s < (i64::MAX as u128) {
                            Some(s as i64)
                        } else {
                            None
                        }
                    };
                    let seconds_to_start =
                        phase_start.and_then(|s| if s > wall { Some(s - wall) } else { None });
                    let value_eth = amount::wei_to_eth_string(value);
                    let fee_eth = amount::wei_to_eth_string(st.collector_fee);
                    let per_eth = amount::wei_to_eth_string(per);
                    let minted = st.total_minted.to_string();
                    let max = st.max_supply.to_string();
                    let summary = {
                        let mut parts = vec![format!("MintBay · {phase}")];
                        if st.minting_paused {
                            parts.push("paused".into());
                        } else if open {
                            parts.push("OPEN".into());
                        } else if let Some(sec) = seconds_to_start {
                            let m = sec / 60;
                            if m >= 120 {
                                parts.push(format!("in ~{}h", m / 60));
                            } else if m >= 1 {
                                parts.push(format!("in ~{m}m"));
                            } else {
                                parts.push(format!("in {sec}s"));
                            }
                        } else {
                            parts.push("not open".into());
                        }
                        parts.push(format!("~{value_eth} ETH (×{qty})"));
                        if !st.max_supply.is_zero() {
                            parts.push(format!("{minted}/{max}"));
                        }
                        parts.join(" · ")
                    };
                    Ok(RawProbeRow {
                        ok: true,
                        summary,
                        phase_type: Some(phase.into()),
                        open,
                        value_eth: Some(value_eth),
                        value_wei: Some(value.to_string()),
                        per_nft_eth: Some(per_eth),
                        max_supply: Some(max),
                        total_minted: Some(minted),
                        collector_fee_eth: Some(fee_eth),
                        phase_start,
                        seconds_to_start,
                        minting_paused: st.minting_paused,
                        error: None,
                    })
                }
                Err(e) => {
                    // Full chain for UI (RPC timeouts, wrong network, etc.)
                    let full = format!("{e:#}");
                    Ok(RawProbeRow {
                        ok: false,
                        summary: format!("Probe failed (check Network=Robinhood + RPC). {full}"),
                        phase_type: None,
                        open: false,
                        value_eth: None,
                        value_wei: None,
                        per_nft_eth: None,
                        max_supply: None,
                        total_minted: None,
                        collector_fee_eth: None,
                        phase_start: None,
                        seconds_to_start: None,
                        minting_paused: false,
                        error: Some(full),
                    })
                }
            }
        } else {
            // Basic: has code?
            match rpc.get_code(&contract).await {
                Ok(code) if !code.is_empty() => Ok(RawProbeRow {
                    ok: true,
                    summary: format!(
                        "Contract OK · code {} bytes · set price manually",
                        code.len()
                    ),
                    phase_type: None,
                    open: false,
                    value_eth: None,
                    value_wei: None,
                    per_nft_eth: None,
                    max_supply: None,
                    total_minted: None,
                    collector_fee_eth: None,
                    phase_start: None,
                    seconds_to_start: None,
                    minting_paused: false,
                    error: None,
                }),
                Ok(_) => Ok(RawProbeRow {
                    ok: false,
                    summary: "No bytecode at address".into(),
                    phase_type: None,
                    open: false,
                    value_eth: None,
                    value_wei: None,
                    per_nft_eth: None,
                    max_supply: None,
                    total_minted: None,
                    collector_fee_eth: None,
                    phase_start: None,
                    seconds_to_start: None,
                    minting_paused: false,
                    error: Some("empty code".into()),
                }),
                Err(e) => Ok(RawProbeRow {
                    ok: false,
                    summary: format!("Probe error: {e}"),
                    phase_type: None,
                    open: false,
                    value_eth: None,
                    value_wei: None,
                    per_nft_eth: None,
                    max_supply: None,
                    total_minted: None,
                    collector_fee_eth: None,
                    phase_start: None,
                    seconds_to_start: None,
                    minting_paused: false,
                    error: Some(e.to_string()),
                }),
            }
        }
    }

    /// Raw sniper: pre-sign race — clock fire at `at_time`, blast send (no estimate at T0).
    /// Live runs require typed `LIVE` when `require_live_confirm` is on (`input.confirm`).
    pub async fn raw_sniper(
        &self,
        input: RawSniperInput,
        cancel: Arc<AtomicBool>,
        reporter: Option<Arc<dyn MintReporter>>,
    ) -> Result<Vec<SweepResultRow>> {
        let dry_run = input.dry_run.unwrap_or(false);
        self.gate_live(dry_run, input.confirm.as_deref().unwrap_or(""))?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        let chain = input.chain.trim();
        if chain.is_empty() {
            bail!("Network required — select a chain for Raw Sniper");
        }
        let filter: Option<std::collections::HashSet<String>> =
            input.wallet_addresses.and_then(|v| {
                let set: std::collections::HashSet<String> = v
                    .into_iter()
                    .map(|a| normalize_address(&a))
                    .filter(|a| a.len() > 2)
                    .collect();
                if set.is_empty() { None } else { Some(set) }
            });
        let selected: Vec<Signer> = self
            .signers
            .iter()
            .filter(|s| {
                filter
                    .as_ref()
                    .map(|f| f.contains(&normalize_address(&format!("{:?}", s.address()))))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if selected.is_empty() {
            bail!("No matching wallets in vault for the selection");
        }
        let contract: Address = input
            .contract
            .trim()
            .parse()
            .context("invalid contract address")?;

        let preset = match input.preset.as_deref().unwrap_or("simpleMintUint") {
            "mintBayPublic" | "mintbay" | "mintBay" => SniperPreset::MintBayPublic,
            "custom" => SniperPreset::Custom,
            _ => SniperPreset::SimpleMintUint,
        };
        // UI uses fixed value; MintBay auto only if explicitly requested.
        let value_mode = match input.value_mode.as_deref().unwrap_or("fixed") {
            "auto" => ValueMode::Auto,
            _ => ValueMode::Fixed,
        };
        let fixed_value = {
            let s = input.value_eth.as_deref().unwrap_or("0").trim();
            if s.is_empty() || s == "0" {
                U256::ZERO
            } else {
                amount::eth_to_wei(s).context("invalid value ETH")?
            }
        };
        let qty = input.quantity.unwrap_or(1).max(1);
        let function = match preset {
            SniperPreset::MintBayPublic | SniperPreset::SimpleMintUint => input
                .function
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mint(uint256)")
                .to_string(),
            SniperPreset::Custom => {
                let f = input.function.as_deref().unwrap_or("").trim();
                if f.is_empty() {
                    bail!("Function signature required for Custom preset");
                }
                f.to_string()
            }
        };
        let at_time = raw_sniper::parse_sniper_at_time(input.at_time.as_deref())?;
        // Timeout: with at_time default 5 min; without default 120 min unless specified
        let timeout_secs = input
            .timeout_secs
            .unwrap_or(if at_time.is_some() { 300 } else { 7200 });

        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }

        let gas_mult = input
            .gas_multiplier
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|m| *m > 0.0);
        // Hard gas limit required for race path; default 650k (typical mint winners).
        let gas_limit = Some(input.gas_limit.filter(|&g| g >= 21_000).unwrap_or(650_000));
        let fee_refresh = input
            .fee_refresh_at_fire
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(crate::safety_policy::FeeRefreshMode::parse)
            .unwrap_or_else(|| self.settings.fee_refresh_mode());
        // Phase 2.5: strategy-engine sniper. Declared support: custom preset
        // with explicit calldata, fixed value, clock fire. Everything else
        // fails closed with a pointer to the legacy switch — no fallback.
        if self.settings.strategy_execution.engine
            == crate::strategy::wiring::ExecutionEngine::Strategy
        {
            if preset != SniperPreset::Custom {
                bail!(
                    "strategy mode supports only the custom preset for raw sniper — switch execution engine to legacy for presets"
                );
            }
            if value_mode != ValueMode::Fixed {
                bail!(
                    "strategy mode supports only fixed value for raw sniper — switch execution engine to legacy for auto value"
                );
            }
            if input
                .open_check_fn
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
            {
                bail!(
                    "open-check polling is not wired to the strategy engine — switch execution engine to legacy for open-check sniping"
                );
            }
            return self
                .raw_sniper_via_strategy(
                    &selected,
                    &rpc,
                    contract,
                    function,
                    input.params.unwrap_or_default(),
                    fixed_value,
                    dry_run,
                    at_time,
                    input.priority_fee_gwei.as_deref(),
                    input.max_fee_gwei.as_deref(),
                    gas_limit,
                    raw_mint::normalize_wallet_params(input.wallet_params.unwrap_or_default()),
                    cancel,
                )
                .await
                .map(|rows| rows.into_iter().map(SweepResultRow::from).collect());
        }

        let config = RawSniperConfig {
            contract,
            preset,
            function,
            params: input.params.unwrap_or_default(),
            quantity: qty as u64,
            value_mode,
            fixed_value,
            gas: self.gas_params_override(
                input.priority_fee_gwei.as_deref(),
                input.max_fee_gwei.as_deref(),
                gas_mult,
            ),
            dry_run,
            at_time,
            timeout_secs,
            concurrency: input.concurrency.unwrap_or(64).max(1) as usize,
            gas_limit,
            fee_refresh,
            open_check_fn: input
                .open_check_fn
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            open_check_poll_ms: input.open_check_poll_ms.unwrap_or(0),
            wallet_params: raw_mint::normalize_wallet_params(
                input.wallet_params.unwrap_or_default(),
            ),
        };

        cancel.store(false, std::sync::atomic::Ordering::SeqCst);
        let results =
            raw_sniper::run_raw_sniper(&selected, &rpc, &config, Some(cancel), reporter).await;
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Disperse native coin from one vault wallet to many destinations (fixed amount each).
    /// Live runs require typed `LIVE` when `require_live_confirm` is on.
    pub async fn disperse(
        &self,
        chain: &str,
        from_address: &str,
        to_addresses: Vec<String>,
        amount_eth: &str,
        dry_run: bool,
        confirm: &str,
        // `one_tx`: pay everyone from the Disperse contract in a single
        // transaction instead of one transaction per wallet.
        one_tx: bool,
    ) -> Result<Vec<SweepResultRow>> {
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required — select a chain for Disperse");
        }
        let from_norm = normalize_address(from_address);
        let from = self
            .signers
            .iter()
            .find(|s| normalize_address(&format!("{:?}", s.address())) == from_norm)
            .cloned()
            .context("Source wallet not found in vault")?;
        let destinations = disperse::parse_destinations(&to_addresses)?;
        // Remove source from destinations if present
        let from_addr = from.address();
        let destinations: Vec<_> = destinations
            .into_iter()
            .filter(|d| *d != from_addr)
            .collect();
        if destinations.is_empty() {
            bail!("Select at least one destination wallet (not the source)");
        }
        let amount = amount::eth_to_wei(amount_eth.trim()).context("invalid amount ETH")?;
        if amount.is_zero() {
            bail!("Amount must be greater than 0");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        if let Some(expected) = Self::expected_chain_id(chain) {
            let actual = rpc.chain_id().await.unwrap_or(0);
            if actual != 0 && actual != expected {
                bail!(
                    "RPC chainId {actual} does not match selected network {} (expected {expected})",
                    chain.trim()
                );
            }
        }
        let config = DisperseConfig {
            amount,
            gas: self.gas_params(),
            dry_run,
        };
        let results = if one_tx {
            let chain_id = rpc.chain_id().await.unwrap_or(0);
            let (contract, _) = crate::disperse_contract::resolve_contract(&rpc, chain_id).await?;
            crate::disperse_contract::run_disperse_one_tx(
                &from,
                &destinations,
                &rpc,
                &config,
                contract,
            )
            .await
        } else {
            disperse::run_disperse(&from, &destinations, &rpc, &config).await
        };
        Ok(results.into_iter().map(SweepResultRow::from).collect())
    }

    /// Cost of the **whole batch** as one transaction through the contract.
    ///
    /// The per-transfer estimate multiplied by the recipient count is the wrong
    /// number here by a wide margin: it charges an intrinsic 21 000 plus this
    /// chain's gas floor for every wallet, when the batch pays that floor once
    /// and roughly 10 000 per recipient inside the loop. On a live 84-wallet
    /// send the card read 29x the fee actually paid.
    ///
    /// Read-only: nothing is signed and nothing is sent.
    pub async fn estimate_disperse_one_tx_fee(
        &self,
        chain: &str,
        from_address: &str,
        to_addresses: Vec<String>,
        amount_eth: &str,
    ) -> Result<DisperseFeeEstimate> {
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let from: Address = normalize_address(from_address)
            .parse()
            .context("invalid source address")?;
        let destinations: Vec<Address> = disperse::parse_destinations(&to_addresses)?
            .into_iter()
            .filter(|d| *d != from)
            .collect();
        if destinations.is_empty() {
            bail!("Select at least one destination wallet (not the source)");
        }
        let amount = amount::eth_to_wei(amount_eth.trim()).context("invalid amount ETH")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = rpc.chain_id().await.unwrap_or(0);
        let (contract, state) = crate::disperse_contract::resolve_contract(&rpc, chain_id).await?;
        if state != crate::disperse_contract::ContractState::Ready {
            bail!("no usable Disperse contract on this network");
        }
        let values = vec![amount; destinations.len()];
        let calldata = crate::disperse_contract::disperse_ether_calldata(&destinations, &values)?;
        let total_value = amount.saturating_mul(U256::from(destinations.len() as u64));
        let (base_fee, network_priority) = rpc
            .fee_history()
            .await
            .context("fee_history failed — cannot estimate the fee")?;
        let (max_fee, _priority) =
            crate::gas::calculate_fees(&self.gas_params(), base_fee, network_priority)?;
        let estimated = rpc
            .estimate_gas(&from, &contract, total_value, &calldata)
            .await
            .context("eth_estimateGas failed for the batch")?;
        let gas_limit = crate::gas::apply_gas_limit(
            estimated,
            self.gas_params().gas_multiplier,
            chain_id,
            21_000,
        );
        Ok(DisperseFeeEstimate {
            chain_id,
            gas_limit,
            max_fee_per_gas_wei: max_fee.to_string(),
            gas_cost_one_wei: max_fee.saturating_mul(U256::from(gas_limit)).to_string(),
        })
    }

    /// Can this chain pay everyone in one transaction?
    ///
    /// Read-only, and deliberately per chain: the contract exists on most
    /// networks at one address but not on all of them, and the answer decides
    /// whether the UI may offer the option at all.
    pub async fn disperse_contract_status(&self, chain: &str) -> Result<DisperseContractStatus> {
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = rpc.chain_id().await.unwrap_or(0);
        // Canonical first, then a copy we published on this chain ourselves.
        let (addr, resolved) = crate::disperse_contract::resolve_contract(&rpc, chain_id).await?;
        let (state, deployed_bytes) = match resolved {
            crate::disperse_contract::ContractState::Ready => ("ready", None),
            crate::disperse_contract::ContractState::Missing => ("missing", None),
            crate::disperse_contract::ContractState::Mismatch { deployed_bytes } => {
                ("mismatch", Some(deployed_bytes))
            }
        };
        Ok(DisperseContractStatus {
            chain_id,
            address: format!("{addr:?}"),
            state: state.to_string(),
            canonical: addr == crate::disperse_contract::CANONICAL_DISPERSE,
            deployed_bytes,
        })
    }

    /// Publish our own copy of the Disperse contract on a chain that has none.
    ///
    /// Spends real gas, so it goes through the same live-confirmation gate as a
    /// mint. The address it lands at is **not** the canonical one — it depends
    /// on the deployer and nonce — so the caller has to record it.
    ///
    /// `dry_run` prices the deployment and stops before signing; it returns an
    /// empty string, because there is no address yet.
    pub async fn deploy_disperse_contract(
        &self,
        chain: &str,
        from_address: &str,
        dry_run: bool,
        confirm: &str,
    ) -> Result<String> {
        self.gate_live(dry_run, confirm)?;
        if self.signers.is_empty() {
            bail!("No wallets unlocked");
        }
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let from_norm = normalize_address(from_address);
        let from = self
            .signers
            .iter()
            .find(|s| normalize_address(&format!("{:?}", s.address())) == from_norm)
            .cloned()
            .context("Deployer wallet not found in vault")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let addr = crate::disperse_contract::deploy_disperse(
            &from,
            &rpc,
            &self.gas_params(),
            dry_run,
        )
        .await?;
        if dry_run {
            return Ok(String::new());
        }
        Ok(format!("{addr:?}"))
    }

    /// Cost of one Disperse transfer, computed exactly the way `run_disperse`
    /// computes it: live `fee_history`, the configured gas mode, and
    /// `resolve_native_transfer_gas` (which applies the L2/Orbit gas floor).
    ///
    /// The desktop cost card used to hardcode `21_000 × 30 gwei` for every
    /// network. On an L2 that is wrong in both terms at once — the base fee is
    /// a fraction of a gwei while the gas limit floor is far above 21k — so the
    /// card showed a number the run would never spend.
    ///
    /// Read-only: nothing is signed and nothing is sent.
    pub async fn estimate_disperse_fee(
        &self,
        chain: &str,
        from_address: &str,
        to_address: &str,
        amount_eth: &str,
    ) -> Result<DisperseFeeEstimate> {
        if chain.trim().is_empty() {
            bail!("Network required");
        }
        let from = normalize_address(from_address)
            .parse::<Address>()
            .context("invalid source address")?;
        let to = normalize_address(to_address)
            .parse::<Address>()
            .context("invalid destination address")?;
        let amount = amount::eth_to_wei(amount_eth.trim()).context("invalid amount ETH")?;
        let rpc = self.rpc_client_for_chain(chain)?;
        let chain_id = rpc.chain_id().await.unwrap_or(0);
        let (base_fee, network_priority) = rpc
            .fee_history()
            .await
            .context("fee_history failed — cannot estimate the fee")?;
        let gas_params = self.gas_params();
        let (max_fee, _priority) = gas::calculate_fees(&gas_params, base_fee, network_priority)?;
        let gas_limit = gas::resolve_native_transfer_gas(
            &rpc,
            &from,
            &to,
            amount,
            chain_id,
            gas_params.gas_multiplier,
        )
        .await;
        let gas_cost_one = max_fee.saturating_mul(U256::from(gas_limit));
        Ok(DisperseFeeEstimate {
            chain_id,
            gas_limit,
            max_fee_per_gas_wei: max_fee.to_string(),
            gas_cost_one_wei: gas_cost_one.to_string(),
        })
    }

    /// Clear encrypted OpenSea auth cache on disk.
    pub fn clear_auth_cache(&self) -> Result<String> {
        let pw = self.password.as_ref().map(|z| z.as_str());
        let mut cache = AuthCache::load(pw);
        let n = cache.len();
        cache.clear()?;
        Ok(format!("Cleared auth cache ({n} token(s))"))
    }
}

/// Probe result for Raw Mint status bar.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RawProbeRow {
    pub ok: bool,
    pub summary: String,
    pub phase_type: Option<String>,
    pub open: bool,
    pub value_eth: Option<String>,
    pub value_wei: Option<String>,
    pub per_nft_eth: Option<String>,
    pub max_supply: Option<String>,
    pub total_minted: Option<String>,
    pub collector_fee_eth: Option<String>,
    pub phase_start: Option<i64>,
    pub seconds_to_start: Option<i64>,
    pub minting_paused: bool,
    pub error: Option<String>,
}

/// Input for raw contract sniper (desktop / API).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawSniperInput {
    pub chain: String,
    pub contract: String,
    pub preset: Option<String>,
    pub function: Option<String>,
    pub params: Option<Vec<String>>,
    pub quantity: Option<u32>,
    pub value_mode: Option<String>,
    pub value_eth: Option<String>,
    pub dry_run: Option<bool>,
    /// Typed LIVE confirmation for live runs (when require_live_confirm is on).
    #[serde(default)]
    pub confirm: Option<String>,
    pub at_time: Option<String>,
    pub timeout_secs: Option<u64>,
    pub wallet_addresses: Option<Vec<String>>,
    pub concurrency: Option<u32>,
    /// Priority fee in gwei (empty / "auto" → settings).
    pub priority_fee_gwei: Option<String>,
    /// Max fee in gwei (optional).
    pub max_fee_gwei: Option<String>,
    /// Gas limit multiplier string e.g. "1.3".
    pub gas_multiplier: Option<String>,
    /// Hard gas limit (optional).
    pub gas_limit: Option<u64>,
    /// Fee refresh at fire: mainnetOnly | always | never (default settings / mainnetOnly).
    pub fee_refresh_at_fire: Option<String>,
    /// Boolean view polled at T0 until true before blasting, e.g. `saleOpen()`.
    /// Empty / absent → fire on the clock alone.
    #[serde(default)]
    pub open_check_fn: Option<String>,
    /// Milliseconds between open-flag polls. Empty / 0 → 50ms default.
    #[serde(default)]
    pub open_check_poll_ms: Option<u64>,
    /// Lowercase `0x` address → full function params (e.g. merkle proof).
    #[serde(default)]
    pub wallet_params: Option<std::collections::HashMap<String, Vec<String>>>,
}

/// Per-transaction fee estimate for a Disperse run, for the desktop cost card.
///
/// Wei values are strings: they do not survive a JSON number.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisperseFeeEstimate {
    pub chain_id: u64,
    pub gas_limit: u64,
    pub max_fee_per_gas_wei: String,
    /// `max_fee_per_gas * gas_limit` — the cost of one transfer.
    pub gas_cost_one_wei: String,
}

/// Whether a chain can do a one-transaction disperse, and why not if it cannot.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisperseContractStatus {
    pub chain_id: u64,
    /// Where the contract is expected — the canonical disperse.app address.
    pub address: String,
    /// `ready` · `missing` · `mismatch`.
    pub state: String,
    /// True when this is disperse.app's own address rather than a copy we
    /// published ourselves — the UI says which one it is about to use.
    pub canonical: bool,
    /// Size of whatever code is actually there, when it is not ours.
    pub deployed_bytes: Option<usize>,
}

/// Serializable sweep/mint row for desktop UI.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SweepResultRow {
    pub address: String,
    pub status: String,
    pub tx_hash: Option<String>,
    pub gas_used: Option<u64>,
    pub block_number: Option<u64>,
    pub error: Option<String>,
}

impl From<crate::types::MintResult> for SweepResultRow {
    fn from(r: crate::types::MintResult) -> Self {
        Self {
            address: format!("{:?}", r.address),
            status: r.status.to_string(),
            tx_hash: r.tx_hash.map(|h| format!("{:?}", h)),
            gas_used: r.gas_used,
            block_number: r.block_number,
            error: r.error,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthTestRow {
    pub address: String,
    pub ok: bool,
    pub chain_id: u64,
    pub latency_ms: u64,
    pub token_masked: Option<String>,
    pub error: Option<String>,
    pub proxy: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StageRow {
    /// 0-based index in the stages list (for MintOptions.phase_index).
    pub index: usize,
    pub label: String,
    pub stage_type: String,
    pub eligible: String,
    pub price_eth: Option<String>,
    pub max_mintable: Option<i64>,
    pub stage_index: Option<i64>,
    pub recommended: bool,
    /// Unix seconds when phase opens. None / 0 = already open or unknown.
    pub start_time: Option<i64>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EligibilityResult {
    pub slug: String,
    pub address: String,
    pub chain_id: u64,
    pub stages: Vec<StageRow>,
}

/// Batch-event `kind` for the WL / eligibility screen.
pub const BATCH_KIND_WL_CHECK: &str = "wlCheck";

/// One wallet's OpenSea stage eligibility (WL check).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletEligibilityRow {
    pub address: String,
    pub ok: bool,
    pub proxy: String,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub stages: Vec<StageRow>,
    /// Non-public stages where wallet is eligible (PUBLIC_SALE never listed here).
    pub eligible_labels: Vec<String>,
    /// Not eligible / public-only / unknown labels for UI.
    pub not_eligible_labels: Vec<String>,
}

/// Multi-wallet eligibility report for the WL Check page.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WalletEligibilityReport {
    pub slug: String,
    pub chain_id: u64,
    pub wallets: Vec<WalletEligibilityRow>,
    /// `results/wl_{slug}_{ts}/` directory after export (if written).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_dir: Option<String>,
    /// Path to `eligibility.csv` (address,stage,max_mint).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_csv: Option<String>,
    /// Path to `not_eligible.txt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_not_eligible: Option<String>,
}

/// True if stage type is OpenSea public sale (never treated as WL eligible for export).
pub fn is_public_sale_stage_type(stage_type: &str) -> bool {
    stage_type.eq_ignore_ascii_case("PUBLIC_SALE")
}

/// WL-eligible for export/UI chips: OpenSea says eligible, and **not** PUBLIC_SALE.
pub fn is_wl_eligible_stage_row(s: &StageRow) -> bool {
    if is_public_sale_stage_type(&s.stage_type) {
        return false;
    }
    let e = s.eligible.to_lowercase();
    e.starts_with("eligible") && !e.contains("not") && !e.contains("public")
}

/// Build os.py-style export from multi-wallet report rows.
fn export_wl_report(
    slug: &str,
    wallets: &[WalletEligibilityRow],
) -> anyhow::Result<crate::export::WlExportPaths> {
    use crate::export::{WlCsvRow, wl_stage_file_key, write_wl_eligibility_export};
    use std::collections::BTreeMap;

    let mut csv_rows: Vec<WlCsvRow> = Vec::new();
    let mut by_stage: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut not_eligible: Vec<String> = Vec::new();

    for w in wallets {
        if !w.ok {
            not_eligible.push(w.address.clone());
            continue;
        }
        let mut has_wl = false;
        for s in &w.stages {
            if !is_wl_eligible_stage_row(s) {
                continue;
            }
            has_wl = true;
            let key = wl_stage_file_key(&s.stage_type, s.stage_index);
            let max = s
                .max_mintable
                .map(|m| m.to_string())
                .unwrap_or_else(|| "".into());
            csv_rows.push(WlCsvRow {
                address: w.address.clone(),
                stage: key.clone(),
                max_mint: max,
            });
            by_stage.entry(key).or_default().push(w.address.clone());
        }
        if !has_wl {
            // Public-only, no stages, or not eligible on any WL phase.
            not_eligible.push(w.address.clone());
        }
    }

    let stage_wallets: Vec<(String, Vec<String>)> = by_stage.into_iter().collect();
    write_wl_eligibility_export(slug, &csv_rows, &stage_wallets, &not_eligible)
}

#[cfg(test)]
mod session_debug_tests {
    use super::*;

    #[test]
    fn adopt_unlocked_moves_password_and_leaves_source_locked() {
        let mut target = Session::default_paths();
        let mut src = Session::default_paths();
        src.password = Some(Zeroizing::new("pw".into()));
        assert!(src.is_unlocked());
        assert!(!target.is_unlocked());

        target.adopt_unlocked(&mut src);

        assert!(target.is_unlocked(), "target must receive the password");
        // The surrendered clone must not keep a usable copy of the secret.
        assert!(
            !src.is_unlocked(),
            "source clone must be left locked, not holding a second copy"
        );
        assert!(src.signers.is_empty());
    }

    #[test]
    fn adopt_unlocked_does_not_clobber_target_settings() {
        // The snapshot used for the (slow) derivation is stale by the time it
        // returns, so adopting must touch only the key material.
        let mut target = Session::default_paths();
        target.settings.require_live_confirm = true;
        target.dry_run = true;

        let mut src = Session::default_paths();
        src.password = Some(Zeroizing::new("pw".into()));
        src.settings.require_live_confirm = false;
        src.dry_run = false;

        target.adopt_unlocked(&mut src);

        assert!(target.is_unlocked());
        assert!(
            target.settings.require_live_confirm,
            "a settings save during unlock must survive"
        );
        assert!(
            target.dry_run,
            "dry_run must not be reverted by the snapshot"
        );
    }

    #[test]
    fn debug_never_prints_password_or_env_secrets() {
        let mut s = Session::default_paths();
        s.password = Some(Zeroizing::new("super-secret-vault-pw".into()));
        s.settings.alchemy_api_key = "alchemy_secret_key_xyz".into();
        s.env
            .insert("ALCHEMY_API_KEY".into(), "alchemy_secret_key_xyz".into());
        s.env
            .insert("RPC_URL".into(), "https://evil.example/v2/secret".into());
        let dbg = format!("{s:?}");
        assert!(
            !dbg.contains("super-secret-vault-pw"),
            "password leaked in Debug: {dbg}"
        );
        assert!(
            !dbg.contains("alchemy_secret_key_xyz"),
            "alchemy key leaked: {dbg}"
        );
        assert!(!dbg.contains("evil.example"), "RPC URL leaked: {dbg}");
        assert!(dbg.contains("[set]") || dbg.contains("password"), "{dbg}");
        assert!(dbg.contains("signers"), "{dbg}");
    }
}

#[cfg(test)]
mod recommended_phase_tests {
    use super::*;

    fn stage(stage_type: &str, idx: i64, start_time: Option<f64>) -> opensea::StageInfo {
        opensea::StageInfo {
            stage_type: stage_type.to_string(),
            stage_index: Some(idx),
            label: None,
            start_time,
            end_time: None,
            is_eligible: Some(true),
            max_mintable: Some(2),
            price_eth: None,
            price_wei: None,
            payment_token_contract: None,
            payment_token_chain: None,
            raw: serde_json::json!({}),
        }
    }

    fn info(stages: Vec<opensea::StageInfo>) -> opensea::CollectionInfo {
        opensea::CollectionInfo {
            slug: "t".into(),
            name: "T".into(),
            chain: "ethereum".into(),
            contracts: vec![],
            drop_type: None,
            stages,
            minter_quantity_minted: None,
        }
    }

    #[test]
    fn started_presale_beats_future_presale() {
        let now = chrono::Utc::now().timestamp() as f64;
        // #0 opens in 1h, #1 opened 1h ago → recommend #1 (already started).
        let i = info(vec![
            stage("SIGNED_PRESALE", 0, Some(now + 3600.0)),
            stage("SIGNED_PRESALE", 1, Some(now - 3600.0)),
        ]);
        assert_eq!(recommended_phase_index(&i), 1);
    }

    #[test]
    fn presale_still_beats_public() {
        let now = chrono::Utc::now().timestamp() as f64;
        let i = info(vec![
            stage("PUBLIC_SALE", 0, Some(now - 3600.0)),
            stage("ALLOW_LIST", 1, Some(now - 3600.0)),
        ]);
        assert_eq!(recommended_phase_index(&i), 1);
    }

    #[test]
    fn missing_start_time_counts_as_started() {
        let now = chrono::Utc::now().timestamp() as f64;
        let i = info(vec![
            stage("SIGNED_PRESALE", 0, Some(now + 3600.0)),
            stage("SIGNED_PRESALE", 1, None),
        ]);
        assert_eq!(recommended_phase_index(&i), 1);
    }
}

#[cfg(test)]
mod wl_classify_tests {
    use super::*;

    fn row(stage_type: &str, eligible: &str, idx: Option<i64>) -> StageRow {
        StageRow {
            index: 0,
            label: format!("{stage_type}"),
            stage_type: stage_type.into(),
            eligible: eligible.into(),
            price_eth: None,
            max_mintable: Some(1),
            stage_index: idx,
            recommended: false,
            start_time: None,
        }
    }

    #[test]
    fn public_sale_never_wl_eligible() {
        assert!(!is_wl_eligible_stage_row(&row(
            "PUBLIC_SALE",
            "eligible",
            Some(0)
        )));
        assert!(!is_wl_eligible_stage_row(&row(
            "PUBLIC_SALE",
            "eligible (public)",
            Some(0)
        )));
    }

    #[test]
    fn signed_presale_eligible_is_wl() {
        assert!(is_wl_eligible_stage_row(&row(
            "SIGNED_PRESALE",
            "eligible",
            Some(0)
        )));
        assert!(!is_wl_eligible_stage_row(&row(
            "SIGNED_PRESALE",
            "not eligible",
            Some(0)
        )));
    }
}

#[cfg(test)]
mod rpc_collect_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn eth_alchemy_url_only_does_not_pollute_l2() {
        let mut env = HashMap::new();
        env.insert(
            "RPC_URL".into(),
            "https://eth-mainnet.g.alchemy.com/v2/testKey123".into(),
        );
        env.insert(
            "RPC_URLS".into(),
            "https://eth-mainnet.g.alchemy.com/v2/testKey123".into(),
        );

        let base = collect_rpc_urls_for_chain(&env, Some("base"), &[]);
        assert!(
            base.iter()
                .any(|u| u.contains("base-mainnet.g.alchemy.com")),
            "expected base alchemy from extracted key, got {base:?}"
        );
        assert!(
            !base.iter().any(|u| u.contains("eth-mainnet")),
            "base must not use eth-mainnet URL: {base:?}"
        );

        let arb = collect_rpc_urls_for_chain(&env, Some("arbitrum"), &[]);
        assert!(arb.iter().any(|u| u.contains("arb-mainnet.g.alchemy.com")));
        assert!(!arb.iter().any(|u| u.contains("eth-mainnet")));

        let poly = collect_rpc_urls_for_chain(&env, Some("polygon"), &[]);
        assert!(
            poly.iter()
                .any(|u| u.contains("polygon-mainnet.g.alchemy.com"))
        );

        let op = collect_rpc_urls_for_chain(&env, Some("optimism"), &[]);
        assert!(op.iter().any(|u| u.contains("opt-mainnet.g.alchemy.com")));

        let eth = collect_rpc_urls_for_chain(&env, Some("ethereum"), &[]);
        assert!(eth.iter().any(|u| u.contains("eth-mainnet.g.alchemy.com")));
    }

    #[test]
    fn public_fallback_when_no_keys() {
        let env = HashMap::new();
        let base = collect_rpc_urls_for_chain(&env, Some("base"), &[]);
        assert!(
            base.iter()
                .any(|u| u.contains("base.org") || u.contains("base.")),
            "expected public base RPC, got {base:?}"
        );
        let rh = collect_rpc_urls_for_chain(&env, Some("robinhood"), &[]);
        assert!(rh.iter().any(|u| u.contains("rpc.mainnet.chain.robinhood.com")));
        assert!(rh.iter().any(|u| u.contains("robinhood-rpc.publicnode.com")));
        for alias in ["ink", "ink_chain", "ink-chain"] {
            let ink = collect_rpc_urls_for_chain(&env, Some(alias), &[]);
            for host in [
                "ink-rpc.publicnode.com",
                "rpc-qnd.inkonchain.com",
                "rpc-ten.inkonchain.com",
                "rpc-gel.inkonchain.com",
                "ink.api.pocket.network",
                "ink.drpc.org",
                "57073.rpc.thirdweb.com",
            ] {
                assert!(ink.iter().any(|u| u.contains(host)), "{alias}: missing {host}");
            }
        }
    }

    #[test]
    fn extract_alchemy_key_from_url_ok() {
        assert_eq!(
            extract_alchemy_key_from_url("https://eth-mainnet.g.alchemy.com/v2/AbCdEf123?foo=1")
                .as_deref(),
            Some("AbCdEf123")
        );
        // Public Alchemy hosts have no key path — ignore
        assert!(
            extract_alchemy_key_from_url("https://base-mainnet.g.alchemy.com/public").is_none()
        );
    }

    #[test]
    fn short_url_never_keeps_alchemy_key_tail() {
        let s = short_url("https://eth-mainnet.g.alchemy.com/v2/AbCdEfGhIjKlMnOpQrStUvWx");
        assert_eq!(s, "https://eth-mainnet.g.alchemy.com/…");
        assert!(!s.contains("AbCd"));
        assert!(!s.contains("UvWx"));
    }

    #[test]
    fn alchemy_key_builds_private_slugs_not_public() {
        let mut env = HashMap::new();
        env.insert("ALCHEMY_API_KEY".into(), "myKey99".into());
        for (chain, host) in [
            ("base", "base-mainnet.g.alchemy.com/v2/myKey99"),
            ("robinhood", "robinhood-mainnet.g.alchemy.com/v2/myKey99"),
            ("zora", "zora-mainnet.g.alchemy.com/v2/myKey99"),
            ("apechain", "apechain-mainnet.g.alchemy.com/v2/myKey99"),
            ("shape", "shape-mainnet.g.alchemy.com/v2/myKey99"),
            ("monad", "monad-mainnet.g.alchemy.com/v2/myKey99"),
            ("blast", "blast-mainnet.g.alchemy.com/v2/myKey99"),
        ] {
            let urls = collect_rpc_urls_for_chain(&env, Some(chain), &[]);
            assert!(
                urls.iter().any(|u| u.contains(host)),
                "chain {chain}: expected private Alchemy {host}, got {urls:?}"
            );
            assert!(
                !urls.iter().any(|u| u.contains("alchemy.com/public")),
                "chain {chain}: must never use Alchemy public: {urls:?}"
            );
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DropPhasesResult {
    pub slug: String,
    pub name: String,
    pub chain: String,
    pub address: String,
    pub recommended_index: usize,
    pub stages: Vec<StageRow>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyRpcRow {
    pub url_short: String,
    pub ok: bool,
    pub chain_id_ms: Option<u64>,
    pub chain_id: Option<u64>,
    pub block_ms: Option<u64>,
    pub block_number: Option<u64>,
    pub fees_ms: Option<u64>,
    pub base_fee_gwei: Option<u64>,
    pub priority_gwei: Option<u64>,
    pub nonce_ms: Option<u64>,
    pub nonce: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyHealthRow {
    pub label: String,
    pub ok: bool,
    pub latency_ms: Option<u64>,
    pub status: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencyReport {
    pub rpc: Vec<LatencyRpcRow>,
    pub proxies: Vec<ProxyHealthRow>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredFunction {
    pub signature: String,
    pub source: String,
}

fn recommended_phase_index(info: &opensea::CollectionInfo) -> usize {
    let stages = &info.stages;
    stages
        .iter()
        .enumerate()
        .filter(|(_, s)| opensea::stage_effective_eligible(s))
        .filter(|(_, s)| opensea::available_mint_quantity(info, s).unwrap_or(1) > 0)
        .min_by_key(|(_, s)| {
            let is_public = s.stage_type == "PUBLIC_SALE";
            // Started = start_time <= wall clock now (missing start_time counts as started).
            // Comparing against 0 marked every real (past) timestamp as "not started".
            let now = chrono::Utc::now().timestamp();
            let has_started = s.start_time.map(|t| t as i64 <= now).unwrap_or(true);
            (
                is_public as usize,
                !has_started as usize,
                s.stage_index.unwrap_or(0),
            )
        })
        .map(|(i, _)| i)
        .unwrap_or_else(|| {
            stages
                .iter()
                .position(opensea::stage_effective_eligible)
                .unwrap_or(0)
        })
}

fn stage_rows_from(stages: &[opensea::StageInfo], recommended: Option<usize>) -> Vec<StageRow> {
    stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let start_time = s
                .start_time
                .and_then(|t| if t > 0.0 { Some(t as i64) } else { None });
            StageRow {
                index: i,
                label: opensea::stage_label(s),
                stage_type: s.stage_type.clone(),
                eligible: opensea::stage_eligibility_label(s).to_string(),
                // Prefer the exact wei value: `format!("{f64}")` can emit
                // scientific notation (1e-7) and loses precision on small
                // prices. Fall back to the f64 only when wei is absent.
                price_eth: s
                    .price_wei
                    .map(crate::amount::wei_to_eth_string)
                    .or_else(|| s.price_eth.map(|p| format!("{p}"))),
                max_mintable: s.max_mintable,
                stage_index: s.stage_index,
                recommended: recommended == Some(i),
                start_time,
            }
        })
        .collect()
}

/// Mint options independent of stdin / CLI prompts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MintOptions {
    pub slug: String,
    pub quantity: u32,
    pub dry_run: bool,
    /// Prefer recommended phase when `phase_index` is None.
    pub auto_phase: bool,
    /// 0-based stage index (overrides auto when set).
    pub phase_index: Option<usize>,
    /// Schedule: RFC3339 or unix timestamp string.
    pub at_time: Option<String>,
    /// Override env USE_GQL when Some.
    pub use_gql: Option<bool>,
    /// Override env SKIP_PREFLIGHT when Some.
    pub skip_preflight: Option<bool>,
    /// Override env QUIET when Some.
    pub quiet: Option<bool>,
    /// Optional priority fee override (gwei string).
    pub priority_fee_gwei: Option<String>,
    /// Gas limit override. `None` = settings/env; `Some(0)` = auto estimate; `Some(n)` = fixed.
    pub gas_limit: Option<u64>,
    /// If set (non-empty), only these vault addresses mint (case-insensitive).
    pub wallet_addresses: Option<Vec<String>>,
    /// RPC chain override (e.g. "ethereum", "base"). None = use collection chain.
    pub chain_override: Option<String>,
    /// Optional wallet address → proxy list index (overrides vault-index mapping).
    pub proxy_overrides: Option<std::collections::HashMap<String, u32>>,
    /// Optional per-wallet mint quantity (address → qty). Default = `quantity`.
    pub wallet_quantities: Option<std::collections::HashMap<String, u32>>,
    /// If true, skip eth_estimateGas on open (use fixed gas limit) — faster, slightly riskier.
    pub skip_estimate_on_open: Option<bool>,
    /// When true, fire via Flashbots bundle (Ethereum mainnet only).
    pub use_flashbots: Option<bool>,
    /// After each on-chain mint confirm, `safeTransferFrom` the new token(s)
    /// to this address. Empty / None = no forward.
    pub forward_to: Option<String>,
    /// Must be true together with a valid `forward_to` to arm the hook.
    pub auto_forward: Option<bool>,
    /// Phase 2.5 rollback switch: `legacy` (default) or `strategy`. Filled by
    /// the Session from settings when absent; `strategy` routes the standard
    /// OpenSea mint through the engine (no flashbots / forward paths).
    #[serde(default)]
    pub execution_engine: Option<String>,
    /// Strategy for the engine path. `None` → Standard. Unsupported combos
    /// are rejected before auth/sign.
    #[serde(default)]
    pub strategy: Option<crate::strategy::TxStrategy>,
    /// Snapshot of the strategy-execution settings block (caps). Filled by
    /// the Session; absent → conservative defaults, legacy mode ignores it.
    #[serde(default)]
    pub strategy_execution: Option<crate::strategy::wiring::StrategyExecutionSettings>,
}

impl Default for MintOptions {
    fn default() -> Self {
        Self {
            slug: String::new(),
            quantity: 1,
            dry_run: true,
            auto_phase: true,
            phase_index: None,
            at_time: None,
            use_gql: None,
            skip_preflight: None,
            quiet: None,
            priority_fee_gwei: None,
            gas_limit: None,
            wallet_addresses: None,
            chain_override: None,
            proxy_overrides: None,
            wallet_quantities: None,
            skip_estimate_on_open: Some(true),
            use_flashbots: None,
            forward_to: None,
            auto_forward: None,
            execution_engine: None,
            strategy: None,
            strategy_execution: None,
        }
    }
}

/// Human network label from configured RPCs (never "from Settings").
fn network_label_from_settings(settings: &Settings) -> String {
    if !settings.has_rpc() {
        return "Not selected".into();
    }
    let eth = !settings.rpc_url_ethereum.trim().is_empty();
    let base = !settings.rpc_url_base.trim().is_empty();
    let poly = !settings.rpc_url_polygon.trim().is_empty();
    let custom = !settings.rpc_urls.trim().is_empty();
    let alchemy = !settings.alchemy_api_key.trim().is_empty();
    let mut named: Vec<&str> = Vec::new();
    if eth {
        named.push("Ethereum");
    }
    if base {
        named.push("Base");
    }
    if poly {
        named.push("Polygon");
    }
    // Alchemy / multi / custom → operator picks chain per task
    if alchemy || custom || named.len() != 1 {
        return "Auto".into();
    }
    named[0].to_string()
}

fn chain_id_label(id: u64) -> String {
    match id {
        1 => "Ethereum".into(),
        8453 => "Base".into(),
        137 => "Polygon".into(),
        42161 => "Arbitrum".into(),
        10 => "Optimism".into(),
        56 => "BSC".into(),
        43114 => "Avalanche".into(),
        81457 => "Blast".into(),
        7777777 => "Zora".into(),
        33139 => "ApeChain".into(),
        360 => "Shape".into(),
        143 => "Monad".into(),
        4326 => "MegaETH".into(),
        4663 => "Robinhood Chain".into(),
        57073 => "Ink".into(),
        5042 => "Arc".into(),
        0 => "Not selected".into(),
        other => format!("chainId {other}"),
    }
}

/// Split checked stages into WL-eligible labels and everything else.
///
/// PUBLIC_SALE is never "WL eligible" — it is open to anyone — so it is
/// annotated rather than counted. Shared by the first pass and the proxy retry
/// so the two can't disagree about what counts as eligible.
fn split_eligibility_labels(stage_rows: &[StageRow]) -> (Vec<String>, Vec<String>) {
    let eligible = stage_rows
        .iter()
        .filter(|s| is_wl_eligible_stage_row(s))
        .map(|s| s.label.clone())
        .collect();
    let not_eligible = stage_rows
        .iter()
        .filter(|s| !is_wl_eligible_stage_row(s))
        .map(|s| {
            if is_public_sale_stage_type(&s.stage_type) {
                format!("{} (public — not WL)", s.label)
            } else {
                format!("{} ({})", s.label, s.eligible)
            }
        })
        .collect();
    (eligible, not_eligible)
}

/// Normalize address for comparison (`0x` + lowercase).
pub fn normalize_address(addr: &str) -> String {
    let a = addr.trim().to_lowercase();
    if a.starts_with("0x") {
        a
    } else {
        format!("0x{a}")
    }
}

/// Parse OpenSea collection URL or bare slug.
pub fn parse_collection_slug(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches('/');
    let marker = "opensea.io/collection/";
    if let Some(idx) = raw.find(marker) {
        let after = &raw[idx + marker.len()..];
        after
            .split('/')
            .next()
            .unwrap_or(after)
            .split('?')
            .next()
            .unwrap_or(after)
            .to_string()
    } else {
        raw.to_string()
    }
}

fn add_unique_url(urls: &mut Vec<String>, url: String) {
    let url = url.trim().to_string();
    if !url.is_empty() && !urls.contains(&url) {
        urls.push(url);
    }
}

fn env_first<'a>(env: &'a HashMap<String, String>, names: &[&str]) -> Option<&'a str> {
    // Filter *inside* find_map: a present-but-empty key (a blank `FOO=` line in
    // .env) must not shadow a later alias that does have a value.
    names.iter().find_map(|name| {
        env.get(*name)
            .map(|v| v.as_str())
            .filter(|v| !v.trim().is_empty())
    })
}

/// Mask a bearer token for display as `head…tail`, counting **chars**.
///
/// Byte-slicing an untrusted token panics when a multi-byte char straddles the
/// cut point, so all token masking goes through this.
fn mask_token(token: &str) -> String {
    if token.trim().is_empty() {
        return "(empty)".into();
    }
    let chars: Vec<char> = token.chars().collect();
    if chars.len() > 16 {
        let head: String = chars[..8].iter().collect();
        let tail: String = chars[chars.len() - 8..].iter().collect();
        format!("{head}…{tail}")
    } else {
        "••••".into()
    }
}

fn rpc_env_names(chain: Option<&str>) -> Vec<String> {
    let chain = match chain {
        Some(c) if !c.is_empty() => c,
        _ => return vec![],
    };
    let normalized = chain
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    let mut aliases = vec![normalized.clone()];
    if normalized == "ETHEREUM" {
        aliases.push("MAINNET".to_string());
    }
    if normalized == "MATIC" {
        aliases.push("POLYGON".to_string());
    }
    let mut names = Vec::new();
    for alias in &aliases {
        names.push(format!("RPC_URL_{}", alias));
        names.push(format!("{}_RPC_URL", alias));
        names.push(format!("RPC_URLS_{}", alias));
        names.push(format!("{}_RPC_URLS", alias));
    }
    names
}

fn provider_chain_slugs(
    chain: &str,
) -> (
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
) {
    match chain.to_lowercase().as_str() {
        "ethereum" | "mainnet" => (Some("eth-mainnet"), Some("eth-mainnet"), Some("mainnet")),
        "base" => (
            Some("base-mainnet"),
            Some("open-platform:base"),
            Some("base"),
        ),
        "matic" | "polygon" => (
            Some("polygon-mainnet"),
            Some("polygon-mainnet"),
            Some("polygon"),
        ),
        "arbitrum" => (
            Some("arb-mainnet"),
            Some("arbitrum-mainnet"),
            Some("arbitrum"),
        ),
        "arbitrum_nova" | "arbitrum-nova" | "nova" => (None, None, Some("nova")),
        "optimism" => (Some("opt-mainnet"), Some("opt-mainnet"), Some("optimism")),
        "avalanche" => (
            Some("avax-mainnet"),
            Some("avalanche-mainnet"),
            Some("avalanche"),
        ),
        "bsc" => (None, Some("bsc-mainnet"), None),
        "blast" => (Some("blast-mainnet"), None, Some("blast")),
        // Alchemy private only: https://{slug}.g.alchemy.com/v2/{API_KEY}
        // Never use Alchemy /public endpoints — operator key only.
        "ape_chain" | "apechain" => (Some("apechain-mainnet"), None, Some("apechain")),
        "zora" => (Some("zora-mainnet"), None, None),
        "monad" => (Some("monad-mainnet"), None, None),
        "megaeth" | "mega_eth" => (None, None, None),
        "robinhood" | "robinhood_chain" | "robinhood-chain" => {
            (Some("robinhood-mainnet"), None, None)
        }
        "shape" => (Some("shape-mainnet"), None, None),
        "ink" | "ink_chain" | "ink-chain" => (Some("ink-mainnet"), None, None),
        "arc" | "arc_chain" | "arc-chain" => (Some("arc-mainnet"), None, None),
        "unichain" | "unichain_chain" | "unichain-chain" => (Some("unichain-mainnet"), None, None),
        _ => (None, None, None),
    }
}

/// Well-known public RPC endpoints when no key/custom URL is configured.
pub fn public_rpc_fallback(chain: &str) -> Vec<&'static str> {
    match chain.to_lowercase().as_str() {
        "ethereum" | "mainnet" | "eth" => vec![
            "https://ethereum.publicnode.com",
            "https://cloudflare-eth.com",
        ],
        "base" => vec![
            "https://mainnet.base.org",
            "https://base.publicnode.com",
            "https://base.llamarpc.com",
        ],
        "matic" | "polygon" => vec![
            "https://polygon-bor.publicnode.com",
            "https://polygon-rpc.com",
            "https://rpc.ankr.com/polygon",
        ],
        "arbitrum" | "arb" => vec![
            "https://arb1.arbitrum.io/rpc",
            "https://arbitrum-one.publicnode.com",
            "https://rpc.ankr.com/arbitrum",
        ],
        "optimism" | "op" => vec![
            "https://mainnet.optimism.io",
            "https://optimism.publicnode.com",
            "https://rpc.ankr.com/optimism",
        ],
        "megaeth" | "mega_eth" => vec!["https://mainnet.megaeth.com/rpc"],
        "ink" | "ink_chain" | "ink-chain" => vec![
            "https://ink-rpc.publicnode.com",
            "https://rpc-qnd.inkonchain.com",
            "https://rpc-ten.inkonchain.com",
            "https://rpc-gel.inkonchain.com",
            "https://ink.api.pocket.network",
            "https://ink.drpc.org",
            "https://57073.rpc.thirdweb.com",
        ],
        "hyperevm" | "hyper_evm" => vec!["https://rpc.hyperliquid.xyz/evm"],
        "monad" => vec!["https://rpc.monad.xyz", "https://rpc1.monad.xyz"],
        "robinhood" | "robinhood_chain" | "robinhood-chain" => vec![
            "https://rpc.mainnet.chain.robinhood.com",
            "https://robinhood-rpc.publicnode.com",
        ],
        "arc" | "arc_chain" | "arc-chain" => vec![
            "https://rpc.mainnet.arc.io",
            "https://rpc.drpc.mainnet.arc.io",
            "https://rpc.quicknode.mainnet.arc.io",
            "https://rpc.blockdaemon.mainnet.arc.io",
        ],
        "unichain" | "unichain_chain" | "unichain-chain" => vec![
            "https://mainnet.unichain.org",
            "https://unichain-rpc.publicnode.com",
            "https://unichain.drpc.org",
        ],
        "shape" => vec!["https://mainnet.shape.network"],
        "zora" => vec!["https://rpc.zora.energy"],
        "apechain" | "ape_chain" => vec!["https://rpc.apechain.com/http"],
        "blast" => vec!["https://rpc.blast.io"],
        _ => vec![],
    }
}

/// Pull Alchemy API key from Settings field or from any `*.g.alchemy.com/v2/<key>` URL in env.
fn extract_alchemy_key_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let lower = url.to_ascii_lowercase();
    if !lower.contains("alchemy.com") {
        return None;
    }
    let marker = "/v2/";
    let idx = lower.find(marker)?;
    let rest = &url[idx + marker.len()..];
    let key = rest.split(['?', '#', '/']).next().unwrap_or("").trim();
    if key.is_empty() || key == "YOUR_ALCHEMY_KEY" {
        None
    } else {
        Some(key.to_string())
    }
}

fn alchemy_api_key_from_env(env: &HashMap<String, String>) -> Option<String> {
    if let Some(k) = env_first(env, &["ALCHEMY_API_KEY", "ALCHEMYAPIKEY", "alchemyapikey"]) {
        let k = k.trim();
        if !k.is_empty() && k != "YOUR_ALCHEMY_KEY" {
            return Some(k.to_string());
        }
    }
    // User often pastes only eth-mainnet Alchemy into RPC_URL / RPC_URLS — reuse key for L2s.
    for v in env.values() {
        for part in v.split(',') {
            if let Some(key) = extract_alchemy_key_from_url(part) {
                return Some(key);
            }
        }
    }
    None
}

/// Named chain may use generic RPC_URL only for Ethereum (generic is usually mainnet).
fn allow_generic_rpc_for_chain(chain: Option<&str>) -> bool {
    match chain.map(str::trim).filter(|c| !c.is_empty()) {
        None => true,
        Some(c) => matches!(
            c.to_ascii_lowercase().as_str(),
            "ethereum" | "mainnet" | "eth"
        ),
    }
}

fn provider_rpc_urls_for_chain(env: &HashMap<String, String>, chain: Option<&str>) -> Vec<String> {
    let Some(chain) = chain.filter(|c| !c.is_empty()) else {
        return vec![];
    };
    let (alchemy_slug, nodereal_slug, tenderly_slug) = provider_chain_slugs(chain);
    let mut urls = Vec::new();

    // Private Alchemy only (`/v2/{key}`). Never `*.g.alchemy.com/public`.
    if let (Some(key), Some(slug)) = (alchemy_api_key_from_env(env), alchemy_slug) {
        add_unique_url(
            &mut urls,
            format!("https://{}.g.alchemy.com/v2/{}", slug, key),
        );
    }

    if let (Some(key), Some(slug)) = (
        env_first(
            env,
            &["NODEREAL_API_KEY", "NODEREALAPIKEY", "noderealapikey"],
        ),
        nodereal_slug,
    ) {
        let url = if let Some(path) = slug.strip_prefix("open-platform:") {
            format!("https://open-platform.nodereal.io/{}/{}", key, path)
        } else {
            format!("https://{}.nodereal.io/v1/{}", slug, key)
        };
        add_unique_url(&mut urls, url);
    }

    if let (Some(key), Some(slug)) = (
        env_first(
            env,
            &[
                "TENDERLY_API_KEY",
                "TENDERLY_NODE_ACCESS_KEY",
                "TENDERLYAPIKEY",
                "tenderlyapikey",
            ],
        ),
        tenderly_slug,
    ) {
        add_unique_url(
            &mut urls,
            format!("https://{}.gateway.tenderly.co/{}", slug, key),
        );
    }

    urls
}

/// Collect RPC URLs for a collection chain (Settings / env / provider keys).
pub fn collect_rpc_urls_for_chain(
    env: &HashMap<String, String>,
    chain: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    for url in extra {
        add_unique_url(&mut urls, url.clone());
    }
    for name in rpc_env_names(chain) {
        if let Some(value) = env.get(&name) {
            if name.contains("URLS") {
                for url in value.split(',') {
                    add_unique_url(&mut urls, url.to_string());
                }
            } else {
                add_unique_url(&mut urls, value.clone());
            }
        }
    }
    for url in provider_rpc_urls_for_chain(env, chain) {
        add_unique_url(&mut urls, url);
    }
    if let Some(c) = chain.filter(|c| !c.is_empty()) {
        for url in public_rpc_fallback(c) {
            add_unique_url(&mut urls, url.to_string());
        }
    }
    // Generic RPC_URL / RPC_URLS are almost always Ethereum. Never attach them to
    // Base/Polygon/… — that made "Ping networks" report chainId=1 for every L2.
    if urls.is_empty() && allow_generic_rpc_for_chain(chain) {
        if let Some(url) = env.get("RPC_URL") {
            add_unique_url(&mut urls, url.clone());
        }
        if let Some(urls_str) = env.get("RPC_URLS") {
            for url in urls_str.split(',') {
                add_unique_url(&mut urls, url.to_string());
            }
        }
        for u in collect_rpc_urls(env) {
            add_unique_url(&mut urls, u);
        }
    }
    urls
}

pub fn load_env_file(path: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if !path.exists() {
        return map;
    }
    if let Ok(iter) = dotenvy::from_path_iter(path) {
        for item in iter.flatten() {
            map.insert(item.0, item.1);
        }
    }
    // Second pass is a *fallback only*, never an override. `dotenvy` handles
    // escapes (\n, \t, \\) and multi-line quoted values correctly; the simple
    // line parser below does not, so letting it overwrite corrupted any value
    // containing those sequences. It still runs so that lines dotenvy rejects
    // (e.g. unusual keys) are not silently lost.
    if let Ok(content) = std::fs::read_to_string(path) {
        for line in content.lines() {
            if let Some((k, v)) = parse_env_line(line) {
                map.entry(k).or_insert(v);
            }
        }
    }
    map
}

fn parse_env_line(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let line = line
        .strip_prefix("export ")
        .or_else(|| line.strip_prefix("export\t"))
        .unwrap_or(line)
        .trim();
    let (key, val) = line.split_once('=')?;
    let key = key.trim();
    if key.is_empty() {
        return None;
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
    Some((key.to_string(), val))
}

/// Collect common RPC URL env keys (simplified for desktop/core).
pub fn collect_rpc_urls(env: &HashMap<String, String>) -> Vec<String> {
    let mut urls = Vec::new();
    let push = |urls: &mut Vec<String>, u: &str| {
        let u = u.trim().to_string();
        if !u.is_empty() && !urls.contains(&u) {
            urls.push(u);
        }
    };
    for key in [
        "RPC_URL",
        "RPC_URLS",
        "RPC_URL_ETHEREUM",
        "RPC_URL_BASE",
        "RPC_URL_POLYGON",
        "ETHEREUM_RPC_URL",
        "BASE_RPC_URL",
        "POLYGON_RPC_URL",
        "RPC_URLS_ETHEREUM",
        "RPC_URLS_BASE",
    ] {
        if let Some(v) = env.get(key) {
            if key.contains("URLS") {
                for part in v.split(',') {
                    push(&mut urls, part);
                }
            } else {
                push(&mut urls, v);
            }
        }
    }
    // Provider auto-URLs (key field or scraped from pasted Alchemy URLs)
    if let Some(key) = alchemy_api_key_from_env(env) {
        push(
            &mut urls,
            &format!("https://eth-mainnet.g.alchemy.com/v2/{}", key),
        );
        push(
            &mut urls,
            &format!("https://base-mainnet.g.alchemy.com/v2/{}", key),
        );
        push(
            &mut urls,
            &format!("https://polygon-mainnet.g.alchemy.com/v2/{}", key),
        );
        push(
            &mut urls,
            &format!("https://arb-mainnet.g.alchemy.com/v2/{}", key),
        );
        push(
            &mut urls,
            &format!("https://opt-mainnet.g.alchemy.com/v2/{}", key),
        );
    }
    urls
}

fn short_url(url: &str) -> String {
    // Host only — never the path. Alchemy `/v2/<key>` must not reach the UI
    // (the old head+tail clip printed the last 8 chars of the key).
    if let Some(scheme_end) = url.find("://") {
        let after = &url[scheme_end + 3..];
        let host_end = after
            .find('/')
            .or_else(|| after.find('?'))
            .unwrap_or(after.len());
        let host = &after[..host_end];
        if host_end < after.len() {
            return format!("{}://{}/…", &url[..scheme_end], host);
        }
        return format!("{}://{}", &url[..scheme_end], host);
    }
    let chars: Vec<char> = url.chars().collect();
    if chars.len() > 42 {
        chars.iter().take(36).collect::<String>() + "…"
    } else {
        url.to_string()
    }
}

#[cfg(test)]
mod session_live_mutation_tests {
    use super::*;

    fn unique_dir(label: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "minter_api_test_{}_{}_{}",
            std::process::id(),
            n,
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn session_in(dir: &Path) -> Session {
        let mut s = Session::with_paths(
            dir.join("keys.vault"),
            dir.join("config.json"),
            dir.join(".env"),
        );
        // Test seam: skip the expensive unlock derivation; the key store
        // still exercises its own KDF on save/load below.
        s.password = Some(Zeroizing::new("test-pw".to_string()));
        s
    }

    /// Regression (clone bug): set_opensea_issuer_url must mutate the LIVE
    /// session — the same process, no restart/reload, sees issuerConfigured
    /// flip in the status report, and config.json on disk agrees.
    #[test]
    fn set_issuer_url_updates_live_session_status_immediately() {
        let dir = unique_dir("issuer_url");
        {
            let mut s = session_in(&dir);
            assert!(!s.opensea_keys_status().unwrap().issuer_configured);

            let r = s
                .set_opensea_issuer_url("https://api.opensea.io/api/v2/auth/keys")
                .unwrap();
            assert!(r["configured"].as_bool().unwrap());

            // Same Session, same process — the live gate must be open now.
            assert!(s.opensea_keys_status().unwrap().issuer_configured);
            assert_eq!(
                s.settings.opensea_issuer_url,
                "https://api.opensea.io/api/v2/auth/keys"
            );
            // Persistence: a fresh load from disk agrees.
            let reloaded = Settings::load(&dir.join("config.json"), None);
            assert_eq!(
                reloaded.opensea_issuer_url,
                "https://api.opensea.io/api/v2/auth/keys"
            );

            // Empty string = disable, also live.
            s.set_opensea_issuer_url("").unwrap();
            assert!(!s.opensea_keys_status().unwrap().issuer_configured);
            assert!(s.settings.opensea_issuer_url.is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression (plaintext leak): migrate_legacy_opensea_key must clear
    /// the plaintext on the LIVE session — os_rest()'s fallback reads this
    /// field at runtime, so a clone-only clear would keep serving it.
    #[test]
    fn migrate_legacy_opensea_key_clears_plaintext_on_live_session() {
        let dir = unique_dir("migrate_legacy");
        {
            let mut s = session_in(&dir);
            s.settings.opensea_api_key = "sk-legacy-plaintext".to_string();

            assert!(s.migrate_legacy_opensea_key().unwrap());
            assert!(
                s.settings.opensea_api_key.is_empty(),
                "live session must not keep the plaintext after migration"
            );
            // Disk agrees (atomic config save happened).
            let reloaded = Settings::load(&dir.join("config.json"), None);
            assert!(reloaded.opensea_api_key.is_empty());
            // The key landed in the encrypted store as legacy-imported.
            let report = s.opensea_keys_status().unwrap();
            assert_eq!(report.keys.len(), 1);
            assert_eq!(report.keys[0].source, "legacy");

            // Idempotent: second run is a no-op.
            assert!(!s.migrate_legacy_opensea_key().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
