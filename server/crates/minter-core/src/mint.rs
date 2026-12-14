//! OpenSea mint orchestration (auth, phase, calldata, send, RBF).
//! Shared by CLI and desktop via `MintReporter` + `MintOptions`.

use alloy_primitives::{Address, Bytes, B256, U256};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::api::{collect_rpc_urls_for_chain, parse_collection_slug, MintOptions};
use crate::auth_cache;
use crate::export;
use crate::flashbots::{self, BundleTx, FlashbotsClient, FlashbotsConfig, MAINNET_CHAIN_ID};
use crate::gas;
use crate::opensea;
use crate::progress::{FileTeeReporter, MintEvent, MintReporter, NullReporter};
use crate::proxy::ProxyManager;
use crate::rpc;
use crate::sign;
use crate::types::*;

fn report_msg(reporter: &dyn MintReporter, quiet: bool, msg: impl Into<String>) {
    if !quiet {
        reporter.report(MintEvent::message(msg));
    }
}

fn log_always(reporter: &dyn MintReporter, msg: impl Into<String>) {
    reporter.report(MintEvent::message(msg));
}

/// Per-wallet chatter — one line per wallet per stage.
///
/// The wallet table already shows all of it, so at 83 wallets these were ~250
/// log lines saying "everything is fine". Flagged `verbose`: the log file still
/// records them, the UI only draws them at the detailed level.
fn log_detail(reporter: &dyn MintReporter, msg: impl Into<String>) {
    let mut ev = MintEvent::message(msg);
    ev.verbose = true;
    reporter.report(ev);
}

/// Update the phase banner without also writing a log line.
///
/// `report_phase` mirrors into the log, which is right for milestones and wrong
/// for a once-a-second countdown.
fn report_phase_silent(reporter: &dyn MintReporter, phase: &str, label: impl Into<String>) {
    reporter.report(MintEvent::phase(phase, label));
}

/// How often the countdown reaches the *log* (the banner updates every tick).
///
/// A 55-hour wait wrote 199k identical lines. Nothing above a minute is worth
/// a line; the last minute gets one every 10s, the last 10 seconds every
/// second — that is when the operator actually watches it.
fn countdown_should_log(left: i64) -> bool {
    left <= 10 || (left <= 60 && left % 10 == 0)
}

fn report_phase(reporter: &dyn MintReporter, phase: &str, label: impl Into<String>) {
    let label = label.into();
    reporter.report(MintEvent::phase(phase, label.clone()));
    // Also mirror into log stream so file/UI log stays complete
    log_always(reporter, format!("[{}] {}", phase.to_uppercase(), label));
}

fn report_wallet(
    reporter: &dyn MintReporter,
    address: &Address,
    status: Option<WalletStatus>,
    detail: Option<String>,
    tx_hash: Option<B256>,
    error: Option<String>,
) {
    reporter.report(MintEvent::wallet(*address, status, detail, tx_hash, error));
}

fn mint_log(reporter: &dyn MintReporter, quiet: bool, msg: impl AsRef<str>) {
    report_msg(reporter, quiet, msg.as_ref().to_string());
}

/// Summary returned after a mint run (for UI / export).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MintRunSummary {
    pub slug: String,
    pub chain: String,
    pub phase: String,
    pub dry_run: bool,
    pub elapsed_ms: u64,
    #[serde(skip)]
    pub results: Vec<MintResult>,
    pub confirmed: usize,
    pub failed: usize,
    pub export_json: Option<String>,
    pub export_csv: Option<String>,
    /// Per-wallet rows for UI table (address, status, tx, error).
    pub wallets: Vec<crate::api::SweepResultRow>,
    /// Collection ERC-721 address (for Forward now after the run).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nft_contract: Option<String>,
}

fn maybe_beep(beep: bool, first_confirm: &AtomicBool) {
    if !beep {
        return;
    }
    if first_confirm
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        // CLI/terminal only. Desktop plays a real system chime in TauriMintReporter.
        print!("\x07");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
}

// Error classification lives in one place (`crate::errors`) so retry / RBF
// decisions stay consistent across providers and are unit-tested there.
pub(crate) use crate::errors::classify_mint_error;
use crate::errors::{classify, is_already_known, is_nonce_too_low, is_underpriced, TxErrorKind};

/// SeaDrop `NotActive(uint256 current, uint256 start, uint256 end)` — selector `0x13da22f2`.
pub(crate) const NOT_ACTIVE_SELECTOR: &str = "13da22f2";

/// Seconds after wall-clock phase open where chain `block.timestamp` often still
/// lags (~1 L1 block). Used for auto skip-estimate and NotActive → fixed gas.
pub(crate) const PHASE_OPEN_LAG_WINDOW_SECS: i64 = 25;

/// Max chain lag (seconds) decoded from NotActive still treated as "about to open".
pub(crate) const NOT_ACTIVE_CHAIN_WAIT_MAX_SECS: u64 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct NotActiveInfo {
    pub chain_ts: u64,
    pub start_ts: u64,
    pub end_ts: u64,
}

fn format_unix_hms(ts: u64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.format("%H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn parse_abi_u64_word(word64_hex: &str) -> Option<u64> {
    let w = word64_hex.trim();
    if w.len() != 64 {
        return None;
    }
    // Timestamps fit in u64 — take low 16 hex chars (8 bytes).
    u64::from_str_radix(&w[w.len() - 16..], 16).ok()
}

/// Parse SeaDrop `NotActive` from an RPC / estimate error string (hex `data` blob).
pub(crate) fn parse_not_active(err: &str) -> Option<NotActiveInfo> {
    let lower = err.to_ascii_lowercase();
    let idx = lower.find(NOT_ACTIVE_SELECTOR)?;
    // Collect hex digits after the selector (ABI: 3 × 32-byte words = 192 nibbles).
    // JSON may interleave quotes/spaces — strip non-hex.
    let hex: String = lower[idx + NOT_ACTIVE_SELECTOR.len()..]
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(192)
        .collect();
    if hex.len() < 192 {
        return None;
    }
    let chain_ts = parse_abi_u64_word(&hex[0..64])?;
    let start_ts = parse_abi_u64_word(&hex[64..128])?;
    let end_ts = parse_abi_u64_word(&hex[128..192])?;
    Some(NotActiveInfo {
        chain_ts,
        start_ts,
        end_ts,
    })
}

pub(crate) fn format_not_active(info: &NotActiveInfo) -> String {
    let wait = info.start_ts.saturating_sub(info.chain_ts);
    format!(
        "NotActive: chain_ts={} ({}) start={} ({}) end={} ({}) (wait ~{}s)",
        info.chain_ts,
        format_unix_hms(info.chain_ts),
        info.start_ts,
        format_unix_hms(info.start_ts),
        info.end_ts,
        format_unix_hms(info.end_ts),
        wait
    )
}

/// Prefer human-readable NotActive decode; keep a short raw tail for debugging.
pub(crate) fn enrich_mint_rpc_error(err: &str) -> String {
    if let Some(info) = parse_not_active(err) {
        let decoded = format_not_active(&info);
        // Keep message compact — full multi-RPC dump is huge.
        let raw = err.trim();
        let short = if raw.len() > 160 {
            format!("{}…", raw.chars().take(160).collect::<String>())
        } else {
            raw.to_string()
        };
        format!("{decoded} | {short}")
    } else {
        err.to_string()
    }
}

/// Wall clock is at/after phase start and still inside typical L1 timestamp lag.
pub(crate) fn in_phase_open_lag_window(stage_start_ts: Option<i64>, now_wall: i64) -> bool {
    let Some(start) = stage_start_ts.filter(|s| *s > 0) else {
        return false;
    };
    let elapsed = now_wall - start;
    // Allow 1s clock skew early; window covers ~2 eth blocks of lag.
    (-1..=PHASE_OPEN_LAG_WINDOW_SECS).contains(&elapsed)
}

/// How long a reverted mint may keep re-firing after the scheduled open.
///
/// Timestamp-gated drops (SeaDrop `mintPublic` etc.) revert while
/// `block.timestamp < startTime`, and Orbit-style chains (Robinhood ≈25s
/// during the 2026-10-15 computersrh incident) can lag wall clock by tens
/// of seconds — the eligible window opens that much later in wall time.
pub(crate) const REVERT_RETRY_WINDOW_SECS: i64 = 120;
/// Cap on resend attempts after an on-chain revert (each costs ~25k gas).
pub(crate) const MAX_REVERT_RETRIES: u32 = 12;
/// Longest single wait between revert retries while the chain clock catches up.
pub(crate) const REVERT_RETRY_MAX_SLEEP_SECS: u64 = 30;
/// Longest we may hold fire past the wall-clock open for chain-clock alignment.
pub(crate) const CHAIN_LAG_DELAY_CAP_SECS: i64 = 60;

/// Wall clock is inside the post-open window where a revert is worth retrying.
pub(crate) fn in_revert_retry_window(stage_start_ts: Option<i64>, now_wall: i64) -> bool {
    let Some(start) = stage_start_ts.filter(|s| *s > 0) else {
        return false;
    };
    let elapsed = now_wall - start;
    (0..=REVERT_RETRY_WINDOW_SECS).contains(&elapsed)
}

/// How long to wait before the next resend after a revert, so it does not
/// burn on another block that is still timestamp-early: aim ~1s before the
/// chain clock reaches the stage start, capped.
pub(crate) fn revert_retry_wait_secs(chain_ts: u64, stage_start_ts: Option<i64>) -> u64 {
    let Some(start) = stage_start_ts.filter(|s| *s > 0) else {
        return 0;
    };
    let start = start as u64;
    if chain_ts + 1 < start {
        (start - chain_ts - 1).min(REVERT_RETRY_MAX_SLEEP_SECS)
    } else {
        0
    }
}

/// Hold-fire delay so the first tx lands in (or just before) the first block
/// whose timestamp is past the stage start. Zero unless the target is a
/// locally-built, timestamp-gated calldata (`PUBLIC_SALE` local build).
pub(crate) fn chain_lag_fire_delay(
    chain_ts: u64,
    stage_start_ts: Option<i64>,
    timestamp_gated: bool,
) -> i64 {
    if !timestamp_gated {
        return 0;
    }
    let Some(start) = stage_start_ts.filter(|s| *s > 0) else {
        return 0;
    };
    let chain_left = start - chain_ts as i64;
    if chain_left > 1 {
        chain_left.saturating_sub(1).min(CHAIN_LAG_DELAY_CAP_SECS)
    } else {
        0
    }
}

/// Policy after eth_estimateGas failure: always restore calldata; maybe force fixed gas.
///
/// Returns `(enriched_error, force_fixed_gas, wait_ms_override)`.
/// `wait_ms_override = 0` → caller uses normal burst delays.
///
/// Force fixed-gas send only when the stage is **not yet open on chain**
/// (`chain_ts < start`) with a small wait, or wall clock is still inside the
/// post-open lag window — never when `chain_ts` is already past `end`.
pub(crate) fn estimate_fail_policy(
    err: &str,
    stage_start_ts: Option<i64>,
    now_wall: i64,
) -> (String, bool, u64) {
    let enriched = enrich_mint_rpc_error(err);
    let info = parse_not_active(err);
    let force = if let Some(info) = info {
        let not_yet_open = info.chain_ts < info.start_ts;
        let still_before_end = info.end_ts == 0 || info.chain_ts < info.end_ts;
        let wait_s = info.start_ts.saturating_sub(info.chain_ts);
        still_before_end
            && ((not_yet_open && wait_s <= NOT_ACTIVE_CHAIN_WAIT_MAX_SECS)
                || in_phase_open_lag_window(stage_start_ts, now_wall))
    } else {
        let lower = err.to_ascii_lowercase();
        lower.contains("notactive") && in_phase_open_lag_window(stage_start_ts, now_wall)
    };
    let wait_ms = if force {
        if let Some(info) = info {
            let wait_s = info.start_ts.saturating_sub(info.chain_ts);
            (wait_s.saturating_mul(250)).clamp(150, 2_000)
        } else {
            300
        }
    } else {
        0
    };
    (enriched, force, wait_ms)
}

fn parse_hex_u256(value: &str) -> Option<U256> {
    if let Some(hex) = value.strip_prefix("0x") {
        U256::from_str_radix(hex, 16).ok()
    } else {
        U256::from_str_radix(value, 10).ok()
    }
}

const DEFAULT_SEADROP_ADDRESS: &str = "0x00005EA00Ac477B1030CE78506496e8C2dE24bf5";

/// Absolute ceiling (0.05 ETH) on the tx value OpenSea may request when the
/// resolved phase price is zero — i.e. a free mint, or a priced phase whose
/// price we failed to parse.
///
/// The relative "4x phase price" guard degenerates to 0 in that case, leaving
/// the response free to specify any value. This keeps a bad/tampered response
/// from draining wallets while staying well above real gas-inclusive overhead.
const UNPRICED_VALUE_CAP_WEI: u64 = 50_000_000_000_000_000;

/// Decode OpenSea / local mint `data` hex. Fail-fast on empty or invalid.
pub(crate) fn parse_tx_calldata_hex(data_hex: &str) -> anyhow::Result<Bytes> {
    let raw = data_hex.trim();
    if raw.is_empty() || raw == "0x" || raw == "0X" {
        bail!("empty calldata");
    }
    let hex_body = raw
        .strip_prefix("0x")
        .or_else(|| raw.strip_prefix("0X"))
        .unwrap_or(raw);
    if hex_body.is_empty() {
        bail!("empty calldata");
    }
    let bytes = hex::decode(hex_body).context("invalid calldata hex")?;
    if bytes.is_empty() {
        bail!("empty calldata");
    }
    Ok(Bytes::from(bytes))
}

/// Wall-clock fire lag in ms: `now_ms − start_ts*1000`, floored at 0.
pub(crate) fn fire_lag_ms_from_clock(start_ts: i64, now_ms: i64) -> u64 {
    let open_ms = start_ts.saturating_mul(1000);
    now_ms.saturating_sub(open_ms).max(0) as u64
}

/// Resolve gas limit for OpenSea mint: estimate path uses L2 floors; fixed path
/// clamps up on elevated chains when operator fixed is below floor.
///
/// When `is_fixed` is true, `estimated_or_fixed` is a hard fixed limit (still L2-clamped).
pub(crate) fn resolve_mint_gas_limit(
    estimated_or_fixed: u64,
    gas_multiplier: f64,
    chain_id: u64,
    is_fixed: bool,
) -> u64 {
    if is_fixed {
        let mut limit = estimated_or_fixed.max(21_000);
        if gas::chain_needs_elevated_gas(chain_id) {
            const L2_FLOOR: u64 = 150_000;
            if limit < L2_FLOOR {
                limit = L2_FLOOR;
            }
        }
        limit.min(15_000_000)
    } else {
        gas::apply_gas_limit(estimated_or_fixed, gas_multiplier, chain_id, 21_000)
    }
}

/// Task gas field: `None` / `0` ("auto" in the UI) fall through to settings.
/// A settings/env value of `0` is the only way to stay in estimate mode.
pub(crate) fn resolve_opts_gas_limit(opt: Option<u64>, env_gas_limit: Option<u64>) -> u64 {
    opt.filter(|&g| g > 0).or(env_gas_limit).unwrap_or(250_000)
}

/// Return the first already-mined hash among `hashes`, if any.
///
/// A send is fanned out to several RPC endpoints, so a `nonce too low` or
/// `underpriced` rejection is ambiguous: it can equally mean "a previous
/// attempt was already mined by another node". Re-broadcasting in that case
/// mints (and pays) twice, so every retry path must check here first.
///
/// Best-effort: a receipt lookup that errors is treated as "not found" rather
/// than blocking the retry, since the tx genuinely may not exist.
async fn first_landed_hash(
    rpc: &crate::rpc::RpcClient,
    hashes: &[B256],
) -> Option<(B256, serde_json::Value)> {
    for h in hashes {
        if let Ok(Some(receipt)) = rpc.transaction_receipt(h).await {
            return Some((*h, receipt));
        }
    }
    None
}

/// Build the worker result for a tx that is already on chain.
fn receipt_to_result(
    addr: alloy_primitives::Address,
    hash: B256,
    info: &crate::rpc::ReceiptInfo,
) -> MintResult {
    MintResult {
        address: addr,
        tx_hash: Some(hash),
        status: if info.success {
            WalletStatus::Confirmed
        } else {
            WalletStatus::Failed
        },
        gas_used: Some(info.gas_used),
        block_number: Some(info.block_number),
        error: if info.success {
            None
        } else {
            Some("transaction reverted on chain".to_string())
        },
    }
}

async fn fetch_and_parse_gql(
    reporter: &dyn MintReporter,
    session: &opensea::AuthSession,
    slug: &str,
    addr: &alloy_primitives::Address,
    nft_contract: &str,
    chain: &str,
    stage_token_id: &str,
    quantity: u32,
    payment_asset: &serde_json::Value,
    calldata_value: &U256,
    mint_started_at: &std::time::Instant,
    attempt: u32,
    quiet: bool,
) -> anyhow::Result<(alloy_primitives::Address, U256, Bytes)> {
    let gql_start = std::time::Instant::now();
    let resp = opensea::fetch_mint_calldata(
        session,
        slug,
        addr,
        nft_contract,
        chain,
        stage_token_id,
        quantity,
        payment_asset,
    )
    .await?;

    let gql_ms = gql_start.elapsed().as_millis();
    if std::env::var("DEBUG").ok().as_deref() == Some("1") {
        let _ = std::fs::create_dir_all("logs");
        let debug_file = format!(
            "logs/debug_gql_{}_{}.json",
            sign::shorten_address(addr),
            attempt
        );
        let _ = std::fs::write(
            &debug_file,
            serde_json::to_string_pretty(&resp).unwrap_or_else(|_| resp.to_string()),
        );
        mint_log(
            reporter,
            quiet,
            format!(
                "[{}] GQL fetch OK {}ms (saved {})",
                sign::shorten_address(addr),
                gql_ms,
                debug_file
            ),
        );
    } else {
        mint_log(
            reporter,
            quiet,
            format!(
                "[{}] GQL fetch OK {}ms",
                sign::shorten_address(addr),
                gql_ms,
            ),
        );
    }

    let tx_data = opensea::extract_opensea_action_tx(&resp)?;
    let to_addr: alloy_primitives::Address = tx_data
        .get("to")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_SEADROP_ADDRESS)
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid tx to"))?;
    let tx_value = tx_data
        .get("value")
        .and_then(|v| v.as_str())
        .and_then(parse_hex_u256)
        .unwrap_or(*calldata_value);
    // Trust boundary (audit M3): OpenSea returns `to`/`value` for the mint tx.
    // Reject a zero `to`, warn if `to` isn't the collection contract or the known
    // SeaDrop, and hard-cap `value` so an anomalous response can't cause a gross
    // overpay. Normal fee overhead (value >= phase price) is still allowed.
    if to_addr == alloy_primitives::Address::ZERO {
        anyhow::bail!(
            "[{}] OpenSea returned a zero `to` address for the mint tx",
            sign::shorten_address(addr)
        );
    }
    let expected_seadrop = DEFAULT_SEADROP_ADDRESS
        .parse::<alloy_primitives::Address>()
        .ok();
    let expected_nft = nft_contract
        .trim()
        .parse::<alloy_primitives::Address>()
        .ok();
    if Some(to_addr) != expected_seadrop && expected_nft.is_some() && Some(to_addr) != expected_nft
    {
        mint_log(
            reporter,
            quiet,
            format!(
                "[{}] WARN OpenSea tx `to`={:?} is neither the collection contract nor the known SeaDrop",
                sign::shorten_address(addr),
                to_addr
            ),
        );
    }
    if calldata_value.is_zero() {
        // Free / unpriced phase: the relative 4x cap can't apply here, so bound
        // the absolute value instead. Otherwise a free mint — or any phase whose
        // price failed to parse — forwards whatever value the response asks for,
        // up to the wallet's entire balance, on every wallet.
        if tx_value > U256::from(UNPRICED_VALUE_CAP_WEI) {
            anyhow::bail!(
                "[{}] OpenSea tx value {} on a free/unpriced phase exceeds the {} wei safety cap — refusing (possible bad response)",
                sign::shorten_address(addr),
                tx_value,
                UNPRICED_VALUE_CAP_WEI
            );
        }
    } else if tx_value > calldata_value.saturating_mul(U256::from(4u64)) {
        anyhow::bail!(
            "[{}] OpenSea tx value {} exceeds 4x expected phase price {} — refusing (possible bad response)",
            sign::shorten_address(addr),
            tx_value,
            calldata_value
        );
    }
    if tx_value != *calldata_value {
        mint_log(
            reporter,
            quiet,
            format!(
                "[{}] WARN OpenSea tx value differs from selected phase price: gql_value={} parsed_phase_value={}",
                sign::shorten_address(addr),
                tx_value,
                calldata_value
            ),
        );
    }
    let data_hex = tx_data.get("data").and_then(|v| v.as_str()).unwrap_or("");
    let cd = parse_tx_calldata_hex(data_hex)
        .with_context(|| format!("[{}] OpenSea GQL tx data", sign::shorten_address(addr)))?;

    mint_log(
        reporter,
        quiet,
        format!(
            "[{}] PREPARED t+{}ms (gql={}ms) to={:?} value={} data={} bytes",
            sign::shorten_address(addr),
            mint_started_at.elapsed().as_millis(),
            gql_ms,
            to_addr,
            tx_value,
            cd.len()
        ),
    );
    Ok((to_addr, tx_value, cd))
}

/// GQL fetch with one SIWE re-auth retry on 401 / auth errors.
async fn fetch_calldata_reauth(
    reporter: &dyn MintReporter,
    session: &mut Option<opensea::AuthSession>,
    signer: &Signer,
    chain_id: u64,
    proxy_url: Option<&str>,
    slug: &str,
    addr: &alloy_primitives::Address,
    nft_contract: &str,
    chain: &str,
    stage_token_id: &str,
    quantity: u32,
    payment_asset: &serde_json::Value,
    calldata_value: &U256,
    mint_started_at: &std::time::Instant,
    attempt: u32,
    quiet: bool,
) -> anyhow::Result<(alloy_primitives::Address, U256, Bytes)> {
    let sess = session
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("no auth session"))?;
    match fetch_and_parse_gql(
        reporter,
        sess,
        slug,
        addr,
        nft_contract,
        chain,
        stage_token_id,
        quantity,
        payment_asset,
        calldata_value,
        mint_started_at,
        attempt,
        quiet,
    )
    .await
    {
        Ok(r) => Ok(r),
        Err(e) => {
            let err_str = format!("{}", e);
            if !is_auth_error(&err_str) {
                return Err(e);
            }
            mint_log(
                reporter,
                quiet,
                format!(
                    "[{}] {}: {}",
                    sign::shorten_address(addr),
                    crate::mint_ops::reauth_required_message(),
                    err_str
                ),
            );
            report_wallet(
                reporter,
                addr,
                Some(WalletStatus::Auth),
                Some(crate::mint_ops::reauth_required_message().into()),
                None,
                None,
            );
            let new_sess = opensea::siwe_auth(addr, signer, chain_id, proxy_url)
                .await
                .map_err(|ae| anyhow::anyhow!("re-auth failed: {}", ae))?;
            *session = Some(new_sess);
            let sess = session
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("internal: session missing after re-auth"))?;
            fetch_and_parse_gql(
                reporter,
                sess,
                slug,
                addr,
                nft_contract,
                chain,
                stage_token_id,
                quantity,
                payment_asset,
                calldata_value,
                mint_started_at,
                attempt,
                quiet,
            )
            .await
        }
    }
}

fn cancelled(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .map(|c| c.load(Ordering::SeqCst))
        .unwrap_or(false)
}

/// One-way wall-clock gate for prepared wallets. It deliberately has no
/// party count: a wallet ready after phase opening passes immediately.
#[derive(Clone)]
struct PhaseBarrier {
    opened: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl PhaseBarrier {
    fn closed() -> Self {
        Self {
            opened: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    fn is_open(&self) -> bool {
        self.opened.load(Ordering::SeqCst)
    }

    fn open(&self) {
        if !self.opened.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    /// Returns false on cancellation. It does not abort an in-flight request.
    ///
    /// The dispatcher polls `is_open()` instead of parking on this, but the
    /// wait-or-cancel contract is what the barrier promises, so it is kept
    /// (and covered by tests) as the barrier's public shape.
    #[allow(dead_code)]
    async fn wait(&self, cancel: &Option<Arc<AtomicBool>>) -> bool {
        loop {
            if cancelled(cancel) {
                return false;
            }
            if self.is_open() {
                return true;
            }
            tokio::select! {
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
    }
}

/// Prepared wallets waiting on the phase barrier.
///
/// Generic over the payload so the dispatch rule ("hold while closed, release
/// on open, pass through afterwards") is testable without real signers.
struct ReadyQueue<T> {
    barrier: PhaseBarrier,
    held: Vec<T>,
}

impl<T> ReadyQueue<T> {
    fn new(barrier: PhaseBarrier) -> Self {
        Self {
            barrier,
            held: Vec::new(),
        }
    }

    fn is_open(&self) -> bool {
        self.barrier.is_open()
    }

    /// `Some(item)` — dispatch it now; `None` — it is held until `open()`.
    fn admit(&mut self, item: T) -> Option<T> {
        if self.barrier.is_open() {
            return Some(item);
        }
        self.held.push(item);
        None
    }

    fn held(&self) -> &[T] {
        &self.held
    }

    fn held_mut(&mut self) -> &mut Vec<T> {
        &mut self.held
    }

    /// Opens the barrier once and hands back everything that was waiting.
    fn open(&mut self) -> Vec<T> {
        self.barrier.open();
        std::mem::take(&mut self.held)
    }

    /// Stop path: nothing may be dispatched, but every held wallet still owes
    /// the caller a result.
    fn take_held(&mut self) -> Vec<T> {
        std::mem::take(&mut self.held)
    }
}

/// Seconds before phase open at which calldata is pre-fetched / nonces refreshed.
const PREFETCH_LEAD_SECS: i64 = 5;
const NONCE_REFRESH_LEAD_SECS: i64 = 2;
/// A session must still be valid this long *past* the open, or it gets
/// re-issued. The margin covers the race itself: a token that dies while the
/// calldata request is in flight fails the mint just as surely as one that
/// was already dead.
const AUTH_REFRESH_MARGIN_SECS: i64 = 300;
/// Seconds after phase open at which a pre-fetch that is still erroring hands
/// the wallet back to its worker instead of retrying on its own. OpenSea only
/// starts issuing calldata at `startTime`. 17 Aug omrevo signed in 14–25s
/// under load; 5s handed the in-flight request back and the worker started over.
const PREFETCH_HANDOFF_SECS: i64 = 20;
/// Fallback deadline for a pre-fetch launched without a known `startTime`.
const PREFETCH_UNTIMED_DEADLINE_SECS: u64 = 30;
/// Ceiling on how long a worker waits for the request the pre-fetch already has
/// in flight before abandoning it and fetching calldata itself. A live open
/// measured 8s (14 Aug) and 14–25s (17 Aug omrevo); cutting the wait short
/// throws away a request that has already paid TCP+TLS and the queue.
const PREFETCH_WAIT_MS: u64 = 25_000;
/// The 17 Aug 2026 omrevo winner's worker GQL was 14025ms; a wait below that
/// would have thrown the winning request away.
const _: () = assert!(PREFETCH_WAIT_MS > 14_025);

/// First N wallets are labelled `scout` in the log. Everyone fetches at T0 —
/// pre-open polls are the 429, not a same-second blast through per-wallet
/// proxies. The label is leftover from when only scouts hit OpenSea first.
const PREFETCH_SCOUTS: usize = 3;
/// Ceiling on an honoured `retry-after`. Their values ran to 3.3s; sleeping much
/// past that spends the whole handoff window in one wait.
const PREFETCH_RETRY_AFTER_MAX_MS: u64 = 4_000;
/// Worker-side ceiling. Prefetch caps at 4s so it can still hand off; the
/// worker is already past that window and should sit the ~3s OpenSea asks for.
/// A 60s header must not freeze the wallet through a FCFS window.
const WORKER_RETRY_AFTER_MAX_MS: u64 = 8_000;
/// When the body is clearly a rate-limit but has no parseable `retry-after`.
/// Matches the ~3s OpenSea actually sends on GraphQL `Too Many Requests`.
const DEFAULT_THROTTLE_WAIT_MS: u64 = 3_000;

/// Shared "OpenSea is signing now" signal between the scouts and everyone else.
#[derive(Debug)]
struct PrefetchGate {
    open: AtomicBool,
    scouts_left: std::sync::atomic::AtomicUsize,
}

impl PrefetchGate {
    fn new(scouts: usize) -> Self {
        Self {
            open: AtomicBool::new(false),
            scouts_left: std::sync::atomic::AtomicUsize::new(scouts),
        }
    }

    /// True for the first `PREFETCH_SCOUTS` callers, false for the rest.
    fn claim_scout(&self) -> bool {
        self.scouts_left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n > 0).then(|| n - 1)
            })
            .is_ok()
    }

    /// Idempotent: first successful fetch marks the gate open (log only).
    fn open_now(&self) -> bool {
        !self.open.swap(true, Ordering::SeqCst)
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }
}

/// Milliseconds OpenSea asked us to wait, from the `retry-after` of a throttled
/// GraphQL error. Retrying at our own 250ms while they ask for 3.3s is not just
/// wasted — it is what keeps the throttle closed.
fn retry_after_ms(err: &str) -> Option<u64> {
    const KEY: &str = "\"retry-after\":";
    let rest = err[err.find(KEY)? + KEY.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let secs: f64 = rest[..end].parse().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some((secs * 1000.0).round() as u64)
}

/// How long to sit on a throttled mint-action before asking again, same proxy
/// and session. Honours `retry-after` when present; otherwise 3s for a clear
/// rate-limit. `None` = not a throttle, caller uses its own backoff.
fn throttle_backoff_ms(err: &str, cap_ms: u64) -> Option<u64> {
    if cap_ms == 0 {
        return None;
    }
    if let Some(ms) = retry_after_ms(err) {
        return Some(ms.clamp(1, cap_ms));
    }
    if crate::safety_policy::is_rate_limit_error(err) {
        return Some(DEFAULT_THROTTLE_WAIT_MS.min(cap_ms));
    }
    None
}

/// Worker mint-action failure: sleep and retry, or give up now.
///
/// Rate-limits keep going until `max_attempts` and wait OpenSea's `retry-after`
/// (20 Aug ntrpygenesis FCFS died at attempt 4/20 with a 100ms sleep while they
/// asked for 3s). Other errors still fail after three tries —
/// `no transactionSubmissionData` is usually "not eligible", not a blip.
fn gql_calldata_retry(err: &str, attempt: u32, max_attempts: u32) -> Option<u64> {
    if let Some(wait_ms) = throttle_backoff_ms(err, WORKER_RETRY_AFTER_MAX_MS) {
        if attempt >= max_attempts {
            return None;
        }
        return Some(wait_ms);
    }
    if attempt > 3 || attempt >= max_attempts {
        None
    } else {
        Some(100)
    }
}

/// The human half of a GraphQL error. OpenSea puts a large `debugInfo` blob
/// first, so blindly truncating the body shows response headers and no message.
fn gql_message(err: &str) -> Option<&str> {
    const KEY: &str = "\"message\":\"";
    let rest = &err[err.find(KEY)? + KEY.len()..];
    let end = rest.find('"')?;
    Some(&rest[..end]).filter(|s| !s.is_empty())
}

/// `(to, value, calldata)` — everything the signer needs beyond gas and nonce.
type CalldataTx = (Address, U256, Bytes);

fn within_lead_window(start_ts: Option<i64>, now_ts: i64, lead_secs: i64) -> bool {
    match start_ts {
        Some(ts) => {
            let left = ts - now_ts;
            left > 0 && left <= lead_secs
        }
        None => false,
    }
}

/// Where a wallet stopped during preparation. Drives both the UI status and
/// the "why is nothing ready" summary when every wallet drops out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrepareStage {
    Auth,
    Phase,
    Nonce,
    Balance,
}

impl PrepareStage {
    fn idx(self) -> usize {
        match self {
            Self::Auth => 0,
            Self::Phase => 1,
            Self::Nonce => 2,
            Self::Balance => 3,
        }
    }
}

/// `[auth, phase, nonce, balance]` drop-out counts → operator-facing reason.
fn prep_failure_summary(counts: [usize; 4]) -> String {
    let parts: Vec<String> = [
        ("auth failed", counts[0]),
        ("no availability in phase", counts[1]),
        ("nonce read failed", counts[2]),
        ("insufficient balance", counts[3]),
    ]
    .iter()
    .filter(|(_, n)| *n > 0)
    .map(|(label, n)| format!("{label}: {n}"))
    .collect();
    if parts.is_empty() {
        "no wallets survived preparation".to_string()
    } else {
        parts.join(", ")
    }
}

/// Quantity a wallet may mint once its own phase availability is known.
/// `None` means "skip this wallet" — no worker, no spend.
///
/// `available == None` covers both "OpenSea reports no wallet limit" and "the
/// availability call failed". Mint-remaining has nothing to clamp against in
/// that case, so it must skip rather than fall back to the 1_000_000 sentinel.
fn resolve_wallet_quantity(
    requested: u32,
    available: Option<u32>,
    mint_all_remaining: bool,
) -> Option<u32> {
    match available {
        Some(a) => {
            let q = requested.min(a);
            if q == 0 {
                None
            } else {
                Some(q)
            }
        }
        None if mint_all_remaining => None,
        None => Some(requested.max(1)),
    }
}

/// `Some(deficit)` when the wallet cannot pay for value + gas.
fn balance_deficit(balance: U256, mint_value: U256, gas_cost: U256) -> Option<U256> {
    let needed = mint_value.saturating_add(gas_cost);
    if balance < needed {
        Some(needed - balance)
    } else {
        None
    }
}

fn wei_to_eth_str(v: U256) -> String {
    format!(
        "{:.6}",
        (v / U256::from(1e12 as u64)).to::<u128>() as f64 / 1e6
    )
}

/// Wait for a permit without blocking a Stop. An already-running request is
/// never aborted; only queued work exits early.
async fn acquire_permit<'a>(
    sem: &'a tokio::sync::Semaphore,
    cancel: &Option<Arc<AtomicBool>>,
) -> Option<tokio::sync::SemaphorePermit<'a>> {
    loop {
        if cancelled(cancel) {
            return None;
        }
        tokio::select! {
            permit = sem.acquire() => return permit.ok(),
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
        }
    }
}

/// After a successful mint receipt: parse Transfer logs and send those tokens
/// to `dest`. Failures are logged; they must not flip the mint to Failed.
async fn maybe_forward_after_confirm(
    rpc: &rpc::RpcClient,
    signer: &Signer,
    nft_contract: &str,
    dest: Address,
    receipt: &serde_json::Value,
    chain_id: u64,
    max_fee: U256,
    max_priority_fee: U256,
    dry_run: bool,
    reporter: &dyn MintReporter,
) -> String {
    let contract: Address = match nft_contract.parse() {
        Ok(a) if a != Address::ZERO => a,
        _ => {
            return "fwd skip: no collection contract".into();
        }
    };
    match crate::forward::forward_minted_from_receipt(
        rpc,
        signer,
        &contract,
        dest,
        receipt,
        chain_id,
        max_fee,
        max_priority_fee,
        dry_run,
        Some(reporter),
    )
    .await
    {
        Ok(rep) => rep.summary(),
        Err(e) => format!("fwd fail: {e} (NFT still on burner)"),
    }
}

fn mint_result_msg(address: Address, status: WalletStatus, error: String) -> MintResult {
    MintResult {
        address,
        tx_hash: None,
        status,
        gas_used: None,
        block_number: None,
        error: Some(error),
    }
}

/// Resolve the execution-engine mode for the OpenSea mint path (Phase 2.5).
/// Declared engine support: Standard strategy only, no flashbots, no
/// auto-forward. Unsupported combos fail closed before auth/sign.
fn engine_mode_from_opts(
    execution_engine: Option<&str>,
    strategy: Option<&crate::strategy::TxStrategy>,
    use_flashbots: bool,
    has_forward: bool,
) -> Result<bool> {
    match execution_engine {
        None | Some("legacy") => Ok(false),
        Some("strategy") => {
            if use_flashbots {
                bail!(
                    "strategy mode does not support Flashbots for OpenSea mint yet — switch execution engine to legacy"
                );
            }
            if has_forward {
                bail!(
                    "strategy mode does not support auto-forward for OpenSea mint yet — switch execution engine to legacy"
                );
            }
            if let Some(s) = strategy {
                if !matches!(s, crate::strategy::TxStrategy::Standard) {
                    bail!(
                        "strategy mode supports only the standard strategy for OpenSea mint — switch execution engine to legacy for advanced strategies"
                    );
                }
            }
            Ok(true)
        }
        Some(other) => bail!("unknown execution engine '{other}' (expected legacy|strategy)"),
    }
}

/// Everything a wallet's preparation and its worker share. Built once per run.
struct MintSharedContext {
    // Selected collection / phase — the calldata inputs.
    slug: String,
    chain: String,
    nft_contract: String,
    stage_type: String,
    stage_index: Option<i64>,
    stage_token_id: String,
    payment_asset: serde_json::Value,
    price_wei: U256,
    seadrop_address: Option<String>,
    fee_recipient: Option<String>,

    // Chain / RPC
    rpc: rpc::RpcClient,
    chain_id: u64,
    /// gas_limit × (base + priority) at prep time — the balance gate's headroom.
    estimated_gas_cost: U256,

    // Run knobs
    gas_multiplier: f64,
    fixed_gas_limit: Option<u64>,
    max_attempts: u32,
    mint_all_remaining: bool,
    dry_run: bool,
    quiet: bool,
    skip_preflight: bool,
    skip_estimate_on_open: bool,
    use_gql: bool,
    use_flashbots: bool,
    beep: bool,
    stage_start_ts: Option<i64>,
    /// Armed only when the task asked for post-confirm forward.
    forward_to: Option<Address>,

    // Shared services
    reporter: Arc<dyn MintReporter>,
    cancel: Option<Arc<AtomicBool>>,
    first_confirm: Arc<AtomicBool>,
    auth_sem: Arc<tokio::sync::Semaphore>,
    avail_sem: Arc<tokio::sync::Semaphore>,
    rpc_prep_sem: Arc<tokio::sync::Semaphore>,
    auth_concurrency: usize,
    force_serial: Arc<AtomicBool>,
    serial_mutex: Arc<tokio::sync::Mutex<()>>,
    prefetch_gate: Arc<PrefetchGate>,
}

struct WalletInput {
    index: usize,
    signer: Signer,
    address: Address,
    proxy_url: Option<String>,
    proxy_short: String,
    /// Reused SIWE token from the on-disk cache — skips the auth stage.
    cached_session: Option<opensea::AuthSession>,
    requested_quantity: u32,
}

struct PreparedWallet {
    signer: Signer,
    address: Address,
    session: opensea::AuthSession,
    proxy_url: Option<String>,
    nonce: u64,
    quantity: u32,
    /// When this wallet's session was obtained (unix seconds).
    ///
    /// The only handle on staleness when the token carries no readable `exp` —
    /// OpenSea sometimes answers with a cookie session and an empty token.
    prepared_at: i64,
    /// The calldata request launched before the barrier. It is a channel and
    /// not a value on purpose: OpenSea issues nothing before `startTime`, so at
    /// open the request is still in flight. The receiver rides into the worker
    /// with the wallet, which lets that one request survive the barrier instead
    /// of being aborted and started over.
    prefetch: Option<tokio::sync::oneshot::Receiver<Option<CalldataTx>>>,
}

enum PrepareResult {
    Ready(Box<PreparedWallet>),
    Failed {
        stage: PrepareStage,
        result: MintResult,
    },
    Cancelled {
        result: MintResult,
    },
}

struct PrepareOutcome {
    address: Address,
    /// A token minted by this run — the dispatcher owns the auth cache, so one
    /// PBKDF2 encrypt covers the whole run instead of one per wallet.
    fresh_token: Option<String>,
    result: PrepareResult,
}

fn cancelled_outcome(
    reporter: &dyn MintReporter,
    address: Address,
    fresh_token: Option<String>,
) -> PrepareOutcome {
    report_wallet(
        reporter,
        &address,
        Some(WalletStatus::Cancelled),
        Some("stopped by user".into()),
        None,
        None,
    );
    PrepareOutcome {
        address,
        fresh_token,
        result: PrepareResult::Cancelled {
            result: mint_result_msg(address, WalletStatus::Cancelled, "stopped by user".into()),
        },
    }
}

fn failed_outcome(
    reporter: &dyn MintReporter,
    address: Address,
    stage: PrepareStage,
    msg: String,
    fresh_token: Option<String>,
) -> PrepareOutcome {
    report_wallet(
        reporter,
        &address,
        Some(WalletStatus::Failed),
        None,
        None,
        Some(msg.clone()),
    );
    PrepareOutcome {
        address,
        fresh_token,
        result: PrepareResult::Failed {
            stage,
            result: mint_result_msg(address, WalletStatus::Failed, msg),
        },
    }
}

/// One wallet, start to ready: AUTH → CHECK_PHASE → CHECK_NONCE →
/// CHECK_BALANCE → READY. Each stage checks Stop before and after taking its
/// permit; an in-flight HTTP/RPC request is allowed to finish, but its result
/// never starts the next stage.
async fn prepare_wallet(shared: Arc<MintSharedContext>, input: WalletInput) -> PrepareOutcome {
    let addr = input.address;
    let rep = shared.reporter.clone();
    let rep = rep.as_ref();
    let cancel = shared.cancel.clone();
    let short = sign::shorten_address(&addr);

    // ---- AUTH ----------------------------------------------------------
    let mut fresh_token: Option<String> = None;
    let session = match input.cached_session {
        Some(session) => {
            report_wallet(
                rep,
                &addr,
                Some(WalletStatus::Auth),
                Some("cached OpenSea session".into()),
                None,
                None,
            );
            session
        }
        None => {
            let Some(_permit) = acquire_permit(&shared.auth_sem, &cancel).await else {
                return cancelled_outcome(rep, addr, None);
            };
            if cancelled(&cancel) {
                return cancelled_outcome(rep, addr, None);
            }
            report_wallet(
                rep,
                &addr,
                Some(WalletStatus::Auth),
                Some("signing OpenSea login".into()),
                None,
                None,
            );
            // After any 429, remaining auths go one-at-a-time.
            let _serial_guard = if shared.force_serial.load(Ordering::SeqCst) {
                Some(shared.serial_mutex.lock().await)
            } else {
                None
            };
            if cancelled(&cancel) {
                return cancelled_outcome(rep, addr, None);
            }
            // Stagger start within the concurrency window.
            let stagger_ms = (input.index as u64 % shared.auth_concurrency.max(1) as u64) * 200;
            if stagger_ms > 0 && !shared.force_serial.load(Ordering::SeqCst) {
                tokio::time::sleep(std::time::Duration::from_millis(stagger_ms)).await;
            }
            if cancelled(&cancel) {
                return cancelled_outcome(rep, addr, None);
            }
            let start = std::time::Instant::now();
            let result = opensea::siwe_auth(
                &addr,
                &input.signer,
                shared.chain_id,
                input.proxy_url.as_deref(),
            )
            .await;
            let elapsed = start.elapsed().as_millis();
            match result {
                Ok(session) => {
                    report_wallet(
                        rep,
                        &addr,
                        Some(WalletStatus::Auth),
                        Some("OpenSea authenticated".into()),
                        None,
                        None,
                    );
                    log_detail(
                        rep,
                        format!(
                            "[{}] {:?} OK ({}ms) via {}",
                            input.index + 1,
                            addr,
                            elapsed,
                            input.proxy_short
                        ),
                    );
                    fresh_token = Some(session.access_token.clone());
                    session
                }
                Err(e) => {
                    let err_s = format!("{e}");
                    if crate::safety_policy::is_rate_limit_error(&err_s) {
                        shared.force_serial.store(true, Ordering::SeqCst);
                        log_always(
                            rep,
                            format!(
                                "[{}] rate limit — {}",
                                short,
                                crate::safety_policy::rate_limit_actionable_message()
                            ),
                        );
                    }
                    let msg = format!(
                        "[{}] {:?} FAILED ({}ms) via {}: {}",
                        input.index + 1,
                        addr,
                        elapsed,
                        input.proxy_short,
                        e
                    );
                    log_always(rep, msg.clone());
                    return failed_outcome(rep, addr, PrepareStage::Auth, msg, None);
                }
            }
        }
    };

    // ---- CHECK_PHASE ---------------------------------------------------
    let available: Option<u32> = {
        let Some(_permit) = acquire_permit(&shared.avail_sem, &cancel).await else {
            return cancelled_outcome(rep, addr, fresh_token);
        };
        if cancelled(&cancel) {
            return cancelled_outcome(rep, addr, fresh_token);
        }
        report_wallet(
            rep,
            &addr,
            Some(WalletStatus::CheckPhase),
            Some("checking selected phase availability".into()),
            None,
            None,
        );
        match opensea::collection_drop_info(&session, &shared.slug, &addr).await {
            Ok(wallet_info) => wallet_info
                .stages
                .iter()
                .find(|s| s.stage_type == shared.stage_type && s.stage_index == shared.stage_index)
                .and_then(|s| opensea::available_mint_quantity(&wallet_info, s)),
            Err(e) => {
                log_always(
                    rep,
                    format!("[{short}] failed to check wallet availability: {e}"),
                );
                None
            }
        }
    };
    if cancelled(&cancel) {
        return cancelled_outcome(rep, addr, fresh_token);
    }
    let requested = input.requested_quantity;
    let Some(quantity) = resolve_wallet_quantity(requested, available, shared.mint_all_remaining)
    else {
        let msg = match available {
            Some(_) => "selected phase available=0 — nothing to mint".to_string(),
            None => {
                "phase availability unknown — 'mint remaining' has no quantity to use".to_string()
            }
        };
        log_always(rep, format!("[{short}] {msg}; skipping wallet"));
        return failed_outcome(rep, addr, PrepareStage::Phase, msg, fresh_token);
    };
    match available {
        Some(a) if quantity < requested => log_always(
            rep,
            format!("[{short}] requested {requested} but available {a}; using {quantity}"),
        ),
        Some(a) => log_detail(rep, format!("[{short}] available={a} quantity={quantity}")),
        None => log_always(
            rep,
            format!("[{short}] availability unknown; using requested {quantity}"),
        ),
    }
    report_wallet(
        rep,
        &addr,
        Some(WalletStatus::CheckPhase),
        Some(format!("quantity={quantity}")),
        None,
        None,
    );

    // ---- CHECK_NONCE ---------------------------------------------------
    let nonce = {
        let Some(_permit) = acquire_permit(&shared.rpc_prep_sem, &cancel).await else {
            return cancelled_outcome(rep, addr, fresh_token);
        };
        if cancelled(&cancel) {
            return cancelled_outcome(rep, addr, fresh_token);
        }
        report_wallet(
            rep,
            &addr,
            Some(WalletStatus::CheckNonce),
            Some("reading nonce".into()),
            None,
            None,
        );
        match shared.rpc.nonce(&addr).await {
            Ok(n) => n,
            Err(e) => {
                return failed_outcome(
                    rep,
                    addr,
                    PrepareStage::Nonce,
                    format!("nonce: {e}"),
                    fresh_token,
                );
            }
        }
    };
    if cancelled(&cancel) {
        return cancelled_outcome(rep, addr, fresh_token);
    }
    report_wallet(
        rep,
        &addr,
        Some(WalletStatus::CheckNonce),
        Some(format!("nonce={nonce}")),
        None,
        None,
    );

    // ---- CHECK_BALANCE -------------------------------------------------
    {
        let Some(_permit) = acquire_permit(&shared.rpc_prep_sem, &cancel).await else {
            return cancelled_outcome(rep, addr, fresh_token);
        };
        if cancelled(&cancel) {
            return cancelled_outcome(rep, addr, fresh_token);
        }
        report_wallet(
            rep,
            &addr,
            Some(WalletStatus::CheckBalance),
            Some("reading balance".into()),
            None,
            None,
        );
        let mint_value = shared.price_wei * U256::from(quantity);
        match shared.rpc.balance(&addr).await {
            Ok(bal) => {
                let needed = mint_value.saturating_add(shared.estimated_gas_cost);
                let bal_eth = wei_to_eth_str(bal);
                let need_eth = wei_to_eth_str(needed);
                if let Some(deficit) = balance_deficit(bal, mint_value, shared.estimated_gas_cost) {
                    let def_eth = wei_to_eth_str(deficit);
                    log_always(
                        rep,
                        format!(
                            "  [{short}] LOW BALANCE: {bal_eth} ETH (need {need_eth} ETH, deficit {def_eth} ETH)"
                        ),
                    );
                    // Live and dry-run alike: without funds the tx cannot
                    // succeed (estimateGas fails with OutOfFunds).
                    return failed_outcome(
                        rep,
                        addr,
                        PrepareStage::Balance,
                        format!("insufficient balance: have {bal_eth} ETH, need {need_eth} ETH"),
                        fresh_token,
                    );
                }
                log_detail(
                    rep,
                    format!("  [{short}] balance={bal_eth} ETH (need {need_eth} ETH) OK"),
                );
                report_wallet(
                    rep,
                    &addr,
                    Some(WalletStatus::CheckBalance),
                    Some(format!("balance={bal_eth} ETH")),
                    None,
                    None,
                );
            }
            Err(e) => {
                // An unreadable balance is an RPC problem, not proof the wallet
                // is broke — let the wallet through, the worker still gates it.
                log_always(rep, format!("  [{short}] balance check failed: {e}"));
            }
        }
    }
    if cancelled(&cancel) {
        return cancelled_outcome(rep, addr, fresh_token);
    }

    // ---- READY ---------------------------------------------------------
    report_wallet(
        rep,
        &addr,
        Some(WalletStatus::Wait),
        Some("ready — waiting for phase".into()),
        None,
        None,
    );
    PrepareOutcome {
        address: addr,
        fresh_token,
        result: PrepareResult::Ready(Box::new(PreparedWallet {
            signer: input.signer,
            address: addr,
            session,
            proxy_url: input.proxy_url,
            nonce,
            quantity,
            prepared_at: chrono::Utc::now().timestamp(),
            prefetch: None,
        })),
    }
}

/// Network fees resolved once, at the moment the phase barrier opens.
struct FeeContext {
    max_fee: U256,
    max_priority_fee: U256,
    mint_started_at: std::time::Instant,
}

/// The single path from a prepared wallet to a running worker — used both for
/// wallets released by the barrier and for wallets that finish after it opened.
fn spawn_worker(
    workers: &mut tokio::task::JoinSet<(Address, MintResult)>,
    shared: &Arc<MintSharedContext>,
    prepared: PreparedWallet,
    fees: &Arc<FeeContext>,
    fb_pieces: &Arc<std::sync::Mutex<Vec<BundleTx>>>,
) {
    let quantity = prepared.quantity;
    workers.spawn(mint_wallet_worker(MintWalletWorkerContext {
        rpc: shared.rpc.clone(),
        signer: prepared.signer,
        session: Some(prepared.session),
        addr: prepared.address,
        auth_chain_id: shared.chain_id,
        chain_id: shared.chain_id,
        nonce: prepared.nonce,
        gas_multiplier: shared.gas_multiplier,
        nft_contract_owned: shared.nft_contract.clone(),
        chain_owned: shared.chain.clone(),
        slug_owned: shared.slug.clone(),
        payment_asset_owned: shared.payment_asset.clone(),
        quantity_owned: quantity,
        calldata_value: shared.price_wei * U256::from(quantity),
        stage_type_owned: shared.stage_type.clone(),
        stage_token_id_owned: shared.stage_token_id.clone(),
        seadrop_address_owned: shared.seadrop_address.clone(),
        fee_recipient_owned: shared.fee_recipient.clone(),
        mint_started_at: fees.mint_started_at,
        fixed_gas_limit_owned: shared.fixed_gas_limit,
        max_fee: fees.max_fee,
        max_priority_fee: fees.max_priority_fee,
        use_gql_owned: shared.use_gql,
        prefetch_rx: prepared.prefetch,
        max_attempts: shared.max_attempts,
        reporter: shared.reporter.clone(),
        quiet_w: shared.quiet,
        skip_preflight_w: shared.skip_preflight,
        skip_estimate_on_open: shared.skip_estimate_on_open,
        stage_start_ts_w: shared.stage_start_ts,
        beep_w: shared.beep,
        first_confirm_w: shared.first_confirm.clone(),
        cancel_w: shared.cancel.clone(),
        use_flashbots_w: shared.use_flashbots,
        fb_pieces_w: fb_pieces.clone(),
        dry_run_w: shared.dry_run,
        proxy_url_w: prepared.proxy_url,
        forward_to_w: shared.forward_to,
    }));
}

/// Late refinements applied to already-prepared wallets while they wait on the
/// barrier. Never gates the open — whatever has not landed is simply skipped.
///
/// Calldata is deliberately *not* one of these: a late update can only be
/// applied while the wallet is still held, and `queue.open()` takes the held
/// wallets away at the very moment OpenSea starts answering.
enum LateUpdate {
    Nonce(Address, u64),
    /// A re-issued OpenSea session, with the token to write back to the cache.
    Session(Address, Box<opensea::AuthSession>, String),
    Nothing,
}

fn apply_late_update(queue: &mut ReadyQueue<PreparedWallet>, update: LateUpdate) {
    match update {
        LateUpdate::Nonce(addr, n) => {
            if let Some(w) = queue.held_mut().iter_mut().find(|w| w.address == addr) {
                w.nonce = n;
            }
        }
        LateUpdate::Session(addr, session, _) => {
            if let Some(w) = queue.held_mut().iter_mut().find(|w| w.address == addr) {
                w.session = *session;
            }
        }
        LateUpdate::Nothing => {}
    }
}

/// Classify an OpenSea GraphQL pre-fetch failure. HTTP status wins over
/// substrings so `"HTTP 429 … errors"` is rate-limit, not `gql_errors`.
///
/// This is the HTTP/GraphQL path. Do not confuse it with [`parse_not_active`],
/// which decodes an on-chain SeaDrop `NotActive` revert from an RPC body.
fn prefetch_err_class(err: &str) -> &'static str {
    if let Some(code) = http_status_code(err) {
        return match code {
            401 => "http_401",
            403 => "http_403",
            429 => "http_429",
            400..=499 => "http_4xx",
            500..=599 => "http_5xx",
            _ => classify_prefetch_non_http(err),
        };
    }
    classify_prefetch_non_http(err)
}

fn classify_prefetch_non_http(err: &str) -> &'static str {
    // GraphQL `Too Many Requests` is HTTP 200 + FAILED_PRECONDITION, so the
    // status-code branch never sees 429. Treat it as the same throttle.
    if contains_ignore_ascii_case(err, "too many requests")
        || contains_ignore_ascii_case(err, "rate limit")
        || contains_ignore_ascii_case(err, "rate-limit")
    {
        "http_429"
    } else if contains_ignore_ascii_case(err, "graphql errors") {
        "gql_errors"
    } else if contains_ignore_ascii_case(err, "request failed")
        || contains_ignore_ascii_case(err, "timed out")
        || contains_ignore_ascii_case(err, "timeout")
        || contains_ignore_ascii_case(err, "connect")
    {
        "network"
    } else {
        "other"
    }
}

fn http_status_code(err: &str) -> Option<u16> {
    let b = err.as_bytes();
    let mut i = 0;
    while i + 5 <= b.len() {
        if b[i..i + 5].eq_ignore_ascii_case(b"HTTP ") {
            let mut j = i + 5;
            let mut code: u16 = 0;
            let mut digits = 0u8;
            while j < b.len() && b[j].is_ascii_digit() && digits < 3 {
                code = code
                    .saturating_mul(10)
                    .saturating_add(u16::from(b[j] - b'0'));
                digits += 1;
                j += 1;
            }
            if digits > 0 {
                return Some(code);
            }
        }
        i += 1;
    }
    None
}

fn contains_ignore_ascii_case(hay: &str, needle: &str) -> bool {
    let n = needle.len();
    if n == 0 || n > hay.len() {
        return false;
    }
    hay.as_bytes()
        .windows(n)
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// Per-class counters for one wallet's pre-fetch. Bump in the loop, format once.
#[derive(Default)]
struct PrefetchClassCounts {
    http_401: u32,
    http_403: u32,
    http_429: u32,
    http_4xx: u32,
    http_5xx: u32,
    gql_errors: u32,
    network: u32,
    other: u32,
}

impl PrefetchClassCounts {
    fn bump(&mut self, class: &str) {
        match class {
            "http_401" => self.http_401 += 1,
            "http_403" => self.http_403 += 1,
            "http_429" => self.http_429 += 1,
            "http_4xx" => self.http_4xx += 1,
            "http_5xx" => self.http_5xx += 1,
            "gql_errors" => self.gql_errors += 1,
            "network" => self.network += 1,
            _ => self.other += 1,
        }
    }

    fn format(&self) -> String {
        let parts = [
            ("http_401", self.http_401),
            ("http_403", self.http_403),
            ("http_429", self.http_429),
            ("http_4xx", self.http_4xx),
            ("http_5xx", self.http_5xx),
            ("gql_errors", self.gql_errors),
            ("network", self.network),
            ("other", self.other),
        ];
        let mut out = String::new();
        for (name, n) in parts {
            if n == 0 {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(name);
            out.push('×');
            out.push_str(&n.to_string());
        }
        out
    }
}

fn prefetch_gate_label(start_ts: Option<i64>) -> String {
    match start_ts {
        Some(ts) => {
            let offset = chrono::Utc::now().timestamp_millis() - ts.saturating_mul(1000);
            format!("gate={offset:+}ms")
        }
        None => "gate=unknown".into(),
    }
}

fn log_prefetch_stats(
    reporter: &dyn MintReporter,
    addr: &Address,
    start_ts: Option<i64>,
    attempts: u32,
    is_scout: bool,
    counts: &PrefetchClassCounts,
) {
    let gate = prefetch_gate_label(start_ts);
    let role = if is_scout { "scout" } else { "follower" };
    let classes = counts.format();
    let line = if classes.is_empty() {
        format!(
            "[{}] pre-fetch stats {gate} attempts={attempts} role={role}",
            sign::shorten_address(addr)
        )
    } else {
        format!(
            "[{}] pre-fetch stats {gate} attempts={attempts} role={role} {classes}",
            sign::shorten_address(addr)
        )
    };
    log_always(reporter, line);
}

/// Starts the calldata request for one wallet and hands back the channel its
/// worker will read.
///
/// Every wallet sits until `startTime`, then fetches at once. Pre-open polls
/// are empty and 429; after T0 a per-wallet proxy is enough to go together.
///
/// The task is detached rather than joined: it has to outlive the phase barrier
/// (see `PreparedWallet::prefetch`). It ends in exactly one of four ways — it
/// sends the calldata, it sends `None` after the handoff deadline, it sees the
/// run cancelled, or the receiver goes away and it stops on its own.
fn launch_prefetch(
    shared: &Arc<MintSharedContext>,
    w: &PreparedWallet,
) -> tokio::sync::oneshot::Receiver<Option<CalldataTx>> {
    let (tx_ch, rx_ch) = tokio::sync::oneshot::channel();
    let shared = shared.clone();
    let session = w.session.clone();
    let addr = w.address;
    let quantity = w.quantity;
    // Claimed here rather than inside the task so the roles follow launch order
    // instead of whatever order the scheduler happens to poll them in.
    let is_scout = shared.prefetch_gate.claim_scout();
    tokio::spawn(async move {
        let value = shared.price_wei * U256::from(quantity);
        // Pre-open mint-action polls are empty by design and on 17 Aug they
        // also 429'd the scouts, so the first real request landed after T0
        // with a burned session. Sit at the gate and fire at startTime.
        if !sleep_until_phase_open(shared.stage_start_ts, &shared.cancel).await {
            let _ = tx_ch.send(None);
            return;
        }
        // Started after the wait, so a follower's elapsed time is what fetching
        // cost it and not how long it sat idle. `gate=` in the stats line is the
        // wall-clock number and is comparable across both roles.
        let started = std::time::Instant::now();
        let mut attempt = 0u32;
        let mut last_class: Option<&'static str> = None;
        let mut class_counts = PrefetchClassCounts::default();
        loop {
            // Nobody is listening any more: the run was stopped, or the worker
            // gave up on us and fetched its own calldata.
            if tx_ch.is_closed() {
                return;
            }
            if cancelled(&shared.cancel) {
                let _ = tx_ch.send(None);
                return;
            }
            attempt += 1;
            match fetch_and_parse_gql(
                &NullReporter,
                &session,
                &shared.slug,
                &addr,
                &shared.nft_contract,
                &shared.chain,
                &shared.stage_token_id,
                quantity,
                &shared.payment_asset,
                &value,
                &std::time::Instant::now(),
                0,
                false,
            )
            .await
            {
                Ok(result) => {
                    // Whoever gets here first proves OpenSea is signing; release
                    // the followers before doing anything else with the answer.
                    if shared.prefetch_gate.open_now() {
                        log_always(
                            shared.reporter.as_ref(),
                            format!(
                                "[{}] gate open {} — releasing the other wallets",
                                sign::shorten_address(&addr),
                                prefetch_gate_label(shared.stage_start_ts)
                            ),
                        );
                    }
                    log_always(
                        shared.reporter.as_ref(),
                        format!(
                            "[{}] pre-fetch OK {}ms (attempt {attempt})",
                            sign::shorten_address(&addr),
                            started.elapsed().as_millis()
                        ),
                    );
                    log_prefetch_stats(
                        shared.reporter.as_ref(),
                        &addr,
                        shared.stage_start_ts,
                        attempt,
                        is_scout,
                        &class_counts,
                    );
                    let _ = tx_ch.send(Some(result));
                    return;
                }
                Err(e) => {
                    let err_s = e.to_string();
                    let class = prefetch_err_class(&err_s);
                    class_counts.bump(class);
                    if last_class != Some(class) {
                        // Prefer their message: `debugInfo` leads the body, so a
                        // blind truncation shows response headers and nothing of
                        // what actually went wrong.
                        let detail = gql_message(&err_s).unwrap_or(&err_s);
                        log_always(
                            shared.reporter.as_ref(),
                            format!(
                                "[{}] pre-fetch attempt {attempt} {class}: {}",
                                sign::shorten_address(&addr),
                                crate::safe_truncate(detail, 200)
                            ),
                        );
                        last_class = Some(class);
                    }
                    let now_ts = chrono::Utc::now().timestamp();
                    if prefetch_expired(shared.stage_start_ts, now_ts)
                        || started.elapsed().as_secs() >= PREFETCH_UNTIMED_DEADLINE_SECS
                    {
                        log_always(
                            shared.reporter.as_ref(),
                            format!(
                                "[{}] pre-fetch gave up after {attempt} attempt(s) — worker fetches",
                                sign::shorten_address(&addr)
                            ),
                        );
                        log_prefetch_stats(
                            shared.reporter.as_ref(),
                            &addr,
                            shared.stage_start_ts,
                            attempt,
                            is_scout,
                            &class_counts,
                        );
                        let _ = tx_ch.send(None);
                        return;
                    }
                    // When OpenSea names a wait, take it. Coming back at our own
                    // 250ms is what kept the throttle closed on 15 Aug. GraphQL
                    // TMR without a parseable `retry-after` still waits 3s —
                    // spraying at 250ms after open is how 20 Aug FCFS burned
                    // `x-ratelimit-remaining: 0`.
                    let backoff = match throttle_backoff_ms(&err_s, PREFETCH_RETRY_AFTER_MAX_MS) {
                        Some(ms) => ms,
                        // Before open every answer is a refusal by design; poll
                        // gently. After open, errors are real and worth a fast
                        // retry.
                        None if phase_is_open(shared.stage_start_ts, now_ts) => 250,
                        None => 500,
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(backoff)).await;
                }
            }
        }
    });
    rx_ch
}

fn phase_is_open(start_ts: Option<i64>, now_ts: i64) -> bool {
    start_ts.map(|ts| now_ts >= ts).unwrap_or(false)
}

/// Milliseconds until `startTime`. `0` if unknown or already open.
fn millis_until_phase_open(start_ts: Option<i64>, now_ms: i64) -> u64 {
    let Some(ts) = start_ts else {
        return 0;
    };
    let target = ts.saturating_mul(1000);
    if now_ms >= target {
        0
    } else {
        (target - now_ms) as u64
    }
}

/// Sleep until `startTime` (or return immediately). `false` if cancelled.
async fn sleep_until_phase_open(start_ts: Option<i64>, cancel: &Option<Arc<AtomicBool>>) -> bool {
    loop {
        if cancelled(cancel) {
            return false;
        }
        let rem = millis_until_phase_open(start_ts, chrono::Utc::now().timestamp_millis());
        if rem == 0 {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(rem.min(50))).await;
    }
}

/// True once a still-failing pre-fetch should stop retrying and let the worker
/// take over. Only meaningful with a known `startTime`.
fn prefetch_expired(start_ts: Option<i64>, now_ts: i64) -> bool {
    start_ts
        .map(|ts| now_ts > ts + PREFETCH_HANDOFF_SECS)
        .unwrap_or(false)
}

/// True when this token will not survive to the phase with room to spare.
///
/// A token that dies mid-race is worse than one that is already dead: the
/// pre-fetch cannot re-authenticate, so it spins on 401s until it gives up, and
/// the worker then pays a full SIWE handshake — measured at 2.1–2.9s — before it
/// can even ask for calldata. `None` means the token carries no readable `exp`,
/// which is treated as "refresh it": guessing that it is still good is the
/// expensive way to be wrong.
fn needs_session_refresh(
    expires_at: Option<i64>,
    prepared_at: i64,
    start_ts: i64,
    margin_secs: i64,
) -> bool {
    match expires_at {
        Some(exp) => exp < start_ts + margin_secs,
        // No readable `exp` — a cookie session, or an opaque token. Refreshing
        // every such wallet on every run would put ninety seconds of SIWE right
        // before the drop and risk the 429 that drops auth to serial. Instead
        // lean on the same assumption the cache makes: a session older than
        // `TOKEN_TTL_SECS` is not to be trusted.
        None => start_ts.saturating_sub(prepared_at) > crate::auth_cache::TOKEN_TTL_SECS,
    }
}

/// How early to start re-authenticating, in seconds before the phase.
///
/// One SIWE handshake takes roughly three seconds and they run in batches of
/// `concurrency`, so 206 wallets at 6 at a time is about a minute and a half —
/// not the "a second or two" a fixed lead would assume. Clamped at both ends:
/// never so short that the pre-fetch (5s out) would still use a stale session,
/// never so long that a re-issued token could itself expire before the open.
fn session_refresh_lead_secs(wallets: usize, concurrency: usize) -> i64 {
    const PER_AUTH_SECS: i64 = 3;
    const MIN_LEAD: i64 = 60;
    const MAX_LEAD: i64 = 300;
    let concurrency = concurrency.max(1) as i64;
    let batches = (wallets as i64 + concurrency - 1) / concurrency;
    (batches * PER_AUTH_SECS + MIN_LEAD).clamp(MIN_LEAD, MAX_LEAD)
}

/// Re-issue one wallet's OpenSea session **through the proxy it was assigned**.
///
/// The proxy is not a detail here: a token minted from a different exit IP than
/// the one the mint sends from is the mismatch the whole assignment mechanism
/// exists to prevent.
fn launch_session_refresh(
    late: &mut tokio::task::JoinSet<LateUpdate>,
    shared: &Arc<MintSharedContext>,
    w: &PreparedWallet,
) {
    let addr = w.address;
    let signer = w.signer.clone();
    let proxy = w.proxy_url.clone();
    let chain_id = shared.chain_id;
    let reporter = shared.reporter.clone();
    late.spawn(async move {
        let started = std::time::Instant::now();
        match opensea::siwe_auth(&addr, &signer, chain_id, proxy.as_deref()).await {
            Ok(session) => {
                let token = session.access_token.clone();
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] session refreshed {}ms",
                        sign::shorten_address(&addr),
                        started.elapsed().as_millis()
                    ),
                );
                LateUpdate::Session(addr, Box::new(session), token)
            }
            Err(e) => {
                // Never gates the open: the wallet keeps the session it has, and
                // the worker's one-shot re-auth on 401 remains the backstop.
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] session refresh failed ({e}) — keeping the current one",
                        sign::shorten_address(&addr)
                    ),
                );
                LateUpdate::Nothing
            }
        }
    });
}

fn launch_nonce_refresh(
    late: &mut tokio::task::JoinSet<LateUpdate>,
    shared: &Arc<MintSharedContext>,
    addr: Address,
) {
    let rpc = shared.rpc.clone();
    late.spawn(async move {
        match rpc.nonce(&addr).await {
            Ok(n) => LateUpdate::Nonce(addr, n),
            Err(_) => LateUpdate::Nothing,
        }
    });
}

struct MintWalletWorkerContext {
    rpc: rpc::RpcClient,
    signer: Signer,
    session: Option<opensea::AuthSession>,
    addr: Address,
    auth_chain_id: u64,
    chain_id: u64,
    nonce: u64,
    gas_multiplier: f64,
    nft_contract_owned: String,
    chain_owned: String,
    slug_owned: String,
    payment_asset_owned: serde_json::Value,
    quantity_owned: u32,
    calldata_value: U256,
    stage_type_owned: String,
    stage_token_id_owned: String,
    seadrop_address_owned: Option<String>,
    fee_recipient_owned: Option<String>,
    mint_started_at: std::time::Instant,
    fixed_gas_limit_owned: Option<u64>,
    max_fee: U256,
    max_priority_fee: U256,
    use_gql_owned: bool,
    prefetch_rx: Option<tokio::sync::oneshot::Receiver<Option<CalldataTx>>>,
    max_attempts: u32,
    reporter: Arc<dyn MintReporter>,
    quiet_w: bool,
    skip_preflight_w: bool,
    skip_estimate_on_open: bool,
    stage_start_ts_w: Option<i64>,
    beep_w: bool,
    first_confirm_w: Arc<AtomicBool>,
    cancel_w: Option<Arc<AtomicBool>>,
    use_flashbots_w: bool,
    fb_pieces_w: Arc<std::sync::Mutex<Vec<BundleTx>>>,
    dry_run_w: bool,
    proxy_url_w: Option<String>,
    forward_to_w: Option<Address>,
}

async fn mint_wallet_worker(ctx: MintWalletWorkerContext) -> (Address, MintResult) {
    let MintWalletWorkerContext {
        rpc,
        signer,
        mut session,
        addr,
        auth_chain_id,
        chain_id,
        mut nonce,
        gas_multiplier,
        nft_contract_owned,
        chain_owned,
        slug_owned,
        payment_asset_owned,
        quantity_owned,
        calldata_value,
        stage_type_owned,
        stage_token_id_owned,
        seadrop_address_owned,
        fee_recipient_owned,
        mint_started_at,
        fixed_gas_limit_owned,
        max_fee,
        max_priority_fee,
        use_gql_owned,
        mut prefetch_rx,
        max_attempts,
        reporter,
        quiet_w,
        skip_preflight_w,
        skip_estimate_on_open,
        stage_start_ts_w,
        beep_w,
        first_confirm_w,
        cancel_w,
        use_flashbots_w,
        fb_pieces_w,
        dry_run_w,
        proxy_url_w,
        forward_to_w,
    } = ctx;
    let mut attempt = 0u32;
    let burst_delays = [0u64, 50, 100, 200, 500, 1000, 2000, 3000];
    let mut burst_idx = 0usize;
    // On-chain reverts inside the open window (chain clock behind the stage
    // start) re-fire instead of failing the wallet outright.
    let mut revert_retries: u32 = 0;
    // Retry calldata. Use take()+restore so every write is later read. The
    // pre-fetch, if there was one, lands here through `prefetch_rx` below.
    let mut cached_tx: Option<CalldataTx> = None;
    // Every tx hash this worker has signed and broadcast. A send is fanned
    // out to several RPCs, so a `nonce too low` / `underpriced` rejection
    // can mean "another node already mined the previous attempt", not
    // "nothing landed". Re-sending without checking these first is a
    // double mint / double spend.
    let mut sent_hashes: Vec<B256> = Vec::new();
    // Last failure message for exhaust path only (updated in place via helper).
    let mut last_error = String::new();
    let mut max_fee = max_fee;
    let mut max_priority_fee = max_priority_fee;
    // Cap underpriced/RBF fee escalation: never exceed 4× fee at worker start.
    let fee_ceiling = max_fee.saturating_mul(U256::from(4u64)).max(max_fee);
    // Product rule: LIVE OpenSea mint is always fixed-gas / fast.
    // No separate "sniper mode". Dry-run still estimates unless skip flags.
    let wall_at_spawn = chrono::Utc::now().timestamp();
    let auto_skip_estimate = dry_run_w
        && !skip_preflight_w
        && !skip_estimate_on_open
        && in_phase_open_lag_window(stage_start_ts_w, wall_at_spawn);
    let mut force_fixed_gas = if dry_run_w {
        skip_preflight_w || skip_estimate_on_open || auto_skip_estimate
    } else {
        true
    };
    let mut logged_auto_skip = false;
    let mut logged_reuse = false;

    loop {
        if cancelled(&cancel_w) {
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::Cancelled),
                Some("cancelled".into()),
                None,
                Some("cancelled by user".into()),
            );
            break (
                addr,
                MintResult {
                    address: addr,
                    tx_hash: None,
                    status: WalletStatus::Cancelled,
                    gas_used: None,
                    block_number: None,
                    error: Some("cancelled by user".into()),
                },
            );
        }
        attempt += 1;
        if attempt > max_attempts {
            let err = if last_error.is_empty() {
                "mint retries exhausted".to_string()
            } else {
                std::mem::take(&mut last_error)
            };
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::Failed),
                Some(format!("attempt {}/{}", attempt - 1, max_attempts)),
                None,
                Some(err.clone()),
            );
            break (
                addr,
                MintResult {
                    address: addr,
                    tx_hash: None,
                    status: WalletStatus::Failed,
                    gas_used: None,
                    block_number: None,
                    error: Some(err),
                },
            );
        }

        report_wallet(
            reporter.as_ref(),
            &addr,
            Some(WalletStatus::Calldata),
            Some(format!("attempt {}/{}", attempt, max_attempts)),
            None,
            None,
        );

        // Collect the request the pre-fetch already has in flight. Waiting on it
        // is the whole point: it was launched before the barrier, so it is
        // strictly ahead of anything we could start now. Every way it can end —
        // gave up, task gone, too slow — falls through to our own fetch below.
        if cached_tx.is_none() {
            if let Some(rx) = prefetch_rx.take() {
                let waited = std::time::Instant::now();
                match tokio::time::timeout(std::time::Duration::from_millis(PREFETCH_WAIT_MS), rx)
                    .await
                {
                    Ok(Ok(Some(tx))) => {
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] pre-fetch handoff after {}ms — no worker GQL needed",
                                sign::shorten_address(&addr),
                                waited.elapsed().as_millis()
                            ),
                        );
                        cached_tx = Some(tx);
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(_)) => log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] pre-fetch task ended without a result — fetching here",
                            sign::shorten_address(&addr)
                        ),
                    ),
                    Err(_) => log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] pre-fetch still not back after {}ms — fetching here",
                            sign::shorten_address(&addr),
                            PREFETCH_WAIT_MS
                        ),
                    ),
                }
            }
        }

        // `.take()`: consume cache for this attempt; restore on estimate / fee / nonce retry.
        let (to_addr, tx_value, calldata): (alloy_primitives::Address, U256, Bytes) = if let Some(
            (to, val, cd),
        ) =
            cached_tx.take()
        {
            if !logged_reuse && attempt > 1 {
                logged_reuse = true;
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] reusing PREPARED calldata (no GQL re-fetch)",
                        sign::shorten_address(&addr)
                    ),
                );
            }
            (to, val, cd)
        } else if stage_type_owned == "PUBLIC_SALE" && !use_gql_owned {
            let local_start = std::time::Instant::now();
            let addr_str = format!("{:?}", addr);
            let local_built: Result<(alloy_primitives::Address, U256, Bytes), String> =
                match opensea::build_public_mint_tx(
                    &nft_contract_owned,
                    quantity_owned,
                    calldata_value / U256::from(quantity_owned.max(1)),
                    seadrop_address_owned.as_deref(),
                    fee_recipient_owned.as_deref(),
                    Some(&addr_str),
                ) {
                    Ok(tx_data) => {
                        let local_ms = local_start.elapsed().as_millis();
                        let to_a: alloy_primitives::Address = tx_data
                            .get("to")
                            .and_then(|v| v.as_str())
                            .unwrap_or(DEFAULT_SEADROP_ADDRESS)
                            .parse()
                            .unwrap_or_else(|_| {
                                DEFAULT_SEADROP_ADDRESS.parse().unwrap_or_default()
                            });
                        let val = tx_data
                            .get("value")
                            .and_then(|v| v.as_str())
                            .and_then(parse_hex_u256)
                            .unwrap_or(calldata_value);
                        let data_hex = tx_data.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        match parse_tx_calldata_hex(data_hex) {
                            Ok(cd) => {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] LOCAL BUILD OK {}ms to={:?} value={} data={} bytes",
                                        sign::shorten_address(&addr),
                                        local_ms,
                                        to_a,
                                        val,
                                        cd.len()
                                    ),
                                );
                                Ok((to_a, val, cd))
                            }
                            Err(e) => Err(format!("invalid calldata: {e}")),
                        }
                    }
                    Err(e) => Err(e.to_string()),
                };
            match local_built {
                Ok(triple) => triple,
                Err(e) => {
                    mint_log(
                        reporter.as_ref(),
                        quiet_w,
                        format!(
                            "[{}] LOCAL BUILD FAILED: {}, falling back to GQL",
                            sign::shorten_address(&addr),
                            e
                        ),
                    );
                    if session.is_none() {
                        break (
                            addr,
                            MintResult {
                                address: addr,
                                tx_hash: None,
                                status: WalletStatus::Failed,
                                gas_used: None,
                                block_number: None,
                                error: Some("no auth session".to_string()),
                            },
                        );
                    }
                    match fetch_calldata_reauth(
                        reporter.as_ref(),
                        &mut session,
                        &signer,
                        auth_chain_id,
                        proxy_url_w.as_deref(),
                        &slug_owned,
                        &addr,
                        &nft_contract_owned,
                        &chain_owned,
                        &stage_token_id_owned,
                        quantity_owned,
                        &payment_asset_owned,
                        &calldata_value,
                        &mint_started_at,
                        attempt,
                        quiet_w,
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(e) => {
                            let err_str = format!("{}", e);
                            match gql_calldata_retry(&err_str, attempt, max_attempts) {
                                None => {
                                    break (
                                        addr,
                                        mint_result_msg(addr, WalletStatus::Failed, err_str),
                                    );
                                }
                                Some(wait_ms) => {
                                    last_error = err_str;
                                    if wait_ms >= 1_000 {
                                        log_always(
                                            reporter.as_ref(),
                                            format!(
                                                "[{}] OpenSea throttled — waiting {wait_ms}ms retry-after (attempt {attempt}/{max_attempts}, same proxy)",
                                                sign::shorten_address(&addr)
                                            ),
                                        );
                                        report_wallet(
                                            reporter.as_ref(),
                                            &addr,
                                            Some(WalletStatus::Calldata),
                                            Some(format!("throttled — waiting {wait_ms}ms")),
                                            None,
                                            None,
                                        );
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(wait_ms))
                                        .await;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
        } else {
            if session.is_none() {
                break (
                    addr,
                    MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some("no auth session".to_string()),
                    },
                );
            }
            // UI surfaces re-auth on 401 via message (see mint_ops::reauth_required_message)
            match fetch_calldata_reauth(
                reporter.as_ref(),
                &mut session,
                &signer,
                auth_chain_id,
                proxy_url_w.as_deref(),
                &slug_owned,
                &addr,
                &nft_contract_owned,
                &chain_owned,
                &stage_token_id_owned,
                quantity_owned,
                &payment_asset_owned,
                &calldata_value,
                &mint_started_at,
                attempt,
                quiet_w,
            )
            .await
            {
                Ok(result) => result,
                Err(e) => {
                    let err_str = format!("{}", e);
                    match gql_calldata_retry(&err_str, attempt, max_attempts) {
                        None => {
                            break (addr, mint_result_msg(addr, WalletStatus::Failed, err_str));
                        }
                        Some(wait_ms) => {
                            last_error = err_str;
                            if wait_ms >= 1_000 {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] OpenSea throttled — waiting {wait_ms}ms retry-after (attempt {attempt}/{max_attempts}, same proxy)",
                                        sign::shorten_address(&addr)
                                    ),
                                );
                                report_wallet(
                                    reporter.as_ref(),
                                    &addr,
                                    Some(WalletStatus::Calldata),
                                    Some(format!("throttled — waiting {wait_ms}ms")),
                                    None,
                                    None,
                                );
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
                            continue;
                        }
                    }
                }
            }
        };

        // TEMPORARY DIAGNOSTIC — remove before release; see resync-check.sh.
        // Dumps the full signed calldata so the WL signature's parameters (and
        // any time bounds in them) can be decoded off-line. Placed on the common
        // path so it covers a prefetched blob as well as a fresh GQL fetch, in
        // both dry-run and live. Read-only: logs what is already in memory and
        // changes nothing about what gets signed or sent.
        log_always(
            reporter.as_ref(),
            format!(
                "[{}] CALLDATA_HEX to={:?} value={} data=0x{}",
                sign::shorten_address(&addr),
                to_addr,
                tx_value,
                hex::encode(calldata.as_ref())
            ),
        );

        let gas_limit = if force_fixed_gas {
            let fixed_raw = fixed_gas_limit_owned.unwrap_or(250_000);
            let fixed = resolve_mint_gas_limit(fixed_raw, gas_multiplier, chain_id, true);
            let label = if !dry_run_w {
                "LIVE_FIXED"
            } else if skip_preflight_w {
                "SKIP_PREFLIGHT"
            } else if skip_estimate_on_open {
                "SKIP_ESTIMATE_ON_OPEN"
            } else if auto_skip_estimate {
                "AUTO_SKIP_ESTIMATE_ON_OPEN"
            } else {
                "FIXED_GAS_AFTER_NOT_ACTIVE"
            };
            if !logged_auto_skip {
                logged_auto_skip = true;
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] {label} gas_limit={fixed} (no eth_estimateGas)",
                        sign::shorten_address(&addr)
                    ),
                );
            }
            if fixed != fixed_raw {
                mint_log(
                    reporter.as_ref(),
                    quiet_w,
                    format!(
                        "[{}] {} gas_limit {} → {} (L2 floor)",
                        sign::shorten_address(&addr),
                        label,
                        fixed_raw,
                        fixed
                    ),
                );
            }
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::Sim),
                Some(format!("{label} gas={fixed}")),
                None,
                None,
            );
            mint_log(
                reporter.as_ref(),
                quiet_w,
                format!(
                    "[{}] {} gas_limit={}",
                    sign::shorten_address(&addr),
                    label,
                    fixed
                ),
            );
            fixed
        } else if let Some(fixed_raw) = fixed_gas_limit_owned {
            // Manual gas: still prefer preflight OK before send, but NotActive near
            // open → short wait + fixed-gas send (do not re-GQL).
            let fixed = resolve_mint_gas_limit(fixed_raw, gas_multiplier, chain_id, true);
            if fixed != fixed_raw {
                mint_log(
                    reporter.as_ref(),
                    quiet_w,
                    format!(
                        "[{}] fixed gas {} → {} (L2 floor)",
                        sign::shorten_address(&addr),
                        fixed_raw,
                        fixed
                    ),
                );
            }
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::Sim),
                Some(format!("sim attempt {}", attempt)),
                None,
                None,
            );
            let sim_start = std::time::Instant::now();
            match rpc.estimate_gas(&addr, &to_addr, tx_value, &calldata).await {
                Ok(g) => {
                    mint_log(
                        reporter.as_ref(),
                        quiet_w,
                        format!(
                            "[{}] pre-flight OK {}ms est={} limit={}",
                            sign::shorten_address(&addr),
                            sim_start.elapsed().as_millis(),
                            g,
                            fixed
                        ),
                    );
                    report_wallet(
                        reporter.as_ref(),
                        &addr,
                        Some(WalletStatus::Sim),
                        Some(format!("preflight ok est={} limit={}", g, fixed)),
                        None,
                        None,
                    );
                }
                Err(e) => {
                    let raw = format!("{}", e);
                    let now_wall = chrono::Utc::now().timestamp();
                    let (enriched, force_fixed, wait_override) =
                        estimate_fail_policy(&raw, stage_start_ts_w, now_wall);
                    mint_log(
                        reporter.as_ref(),
                        quiet_w,
                        format!(
                            "[{}] PRE-FLIGHT FAIL {}ms: {}",
                            sign::shorten_address(&addr),
                            sim_start.elapsed().as_millis(),
                            enriched
                        ),
                    );
                    // Always keep PREPARED calldata for the next attempt.
                    cached_tx = Some((to_addr, tx_value, calldata.clone()));
                    match classify_mint_error(&raw) {
                        "fatal" => {
                            report_wallet(
                                reporter.as_ref(),
                                &addr,
                                Some(WalletStatus::Failed),
                                None,
                                None,
                                Some(enriched.clone()),
                            );
                            break (
                                addr,
                                MintResult {
                                    address: addr,
                                    tx_hash: None,
                                    status: WalletStatus::Failed,
                                    gas_used: None,
                                    block_number: None,
                                    error: Some(enriched),
                                },
                            );
                        }
                        _ => {
                            if force_fixed {
                                force_fixed_gas = true;
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] NotActive near open — next attempt FIXED gas send (no re-estimate / no GQL)",
                                        sign::shorten_address(&addr)
                                    ),
                                );
                            }
                            if attempt == 1 || attempt % 5 == 0 || force_fixed {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] pre-flight retry {}/{}: {}",
                                        sign::shorten_address(&addr),
                                        attempt,
                                        max_attempts,
                                        enriched
                                    ),
                                );
                            }
                            last_error = enriched;
                            let delay_ms = if wait_override > 0 {
                                wait_override
                            } else if burst_idx < burst_delays.len() {
                                burst_delays[burst_idx]
                            } else {
                                100
                            };
                            burst_idx += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            continue;
                        }
                    }
                }
            }
            fixed
        } else {
            let est_gas_start = std::time::Instant::now();
            let gas_estimate = match rpc.estimate_gas(&addr, &to_addr, tx_value, &calldata).await {
                Ok(g) => {
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] estimate_gas OK {}ms gas={}",
                            sign::shorten_address(&addr),
                            est_gas_start.elapsed().as_millis(),
                            g
                        ),
                    );
                    report_wallet(
                        reporter.as_ref(),
                        &addr,
                        Some(WalletStatus::Sim),
                        Some(format!("est gas={}", g)),
                        None,
                        None,
                    );
                    g
                }
                Err(e) => {
                    let raw = format!("{}", e);
                    let now_wall = chrono::Utc::now().timestamp();
                    let (enriched, force_fixed, wait_override) =
                        estimate_fail_policy(&raw, stage_start_ts_w, now_wall);
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] estimate_gas FAIL {}ms: {}",
                            sign::shorten_address(&addr),
                            est_gas_start.elapsed().as_millis(),
                            enriched
                        ),
                    );
                    // Keep PREPARED calldata — do not re-fetch GQL on estimate retries.
                    cached_tx = Some((to_addr, tx_value, calldata.clone()));
                    match classify_mint_error(&raw) {
                        "fatal" => {
                            report_wallet(
                                reporter.as_ref(),
                                &addr,
                                Some(WalletStatus::Failed),
                                None,
                                None,
                                Some(enriched.clone()),
                            );
                            break (
                                addr,
                                MintResult {
                                    address: addr,
                                    tx_hash: None,
                                    status: WalletStatus::Failed,
                                    gas_used: None,
                                    block_number: None,
                                    error: Some(enriched),
                                },
                            );
                        }
                        _ => {
                            if force_fixed {
                                force_fixed_gas = true;
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] NotActive near open — next attempt FIXED gas send (no re-estimate / no GQL)",
                                        sign::shorten_address(&addr)
                                    ),
                                );
                            }
                            if attempt == 1 || attempt % 5 == 0 || force_fixed {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "[{}] estimate_gas retry {}/{}: {}",
                                        sign::shorten_address(&addr),
                                        attempt,
                                        max_attempts,
                                        enriched
                                    ),
                                );
                            }
                            last_error = enriched;
                            let delay_ms = if wait_override > 0 {
                                wait_override
                            } else if burst_idx < burst_delays.len() {
                                burst_delays[burst_idx]
                            } else {
                                100
                            };
                            burst_idx += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            continue;
                        }
                    }
                }
            };
            let limit = resolve_mint_gas_limit(gas_estimate, gas_multiplier, chain_id, false);
            mint_log(
                reporter.as_ref(),
                quiet_w,
                format!(
                    "[{}] gas_limit={} (est={} mult={})",
                    sign::shorten_address(&addr),
                    limit,
                    gas_estimate,
                    gas_multiplier
                ),
            );
            limit
        };

        // Public dry-run stops before sign. Flashbots dry-run signs for eth_callBundle.
        if dry_run_w && !use_flashbots_w {
            // Display-only costs via saturating wei math (no to::<u128>() panic).
            let gas_cost_wei = max_fee.saturating_mul(U256::from(gas_limit));
            // Report the value the live tx would actually carry
            // (`tx_value`), not the phase price — they can legitimately
            // differ, and mixing them made "Value:" print an ETH amount
            // and a wei amount that disagreed.
            let total_cost_wei = gas_cost_wei.saturating_add(tx_value);
            let gas_cost_s = crate::amount::wei_to_eth_string(gas_cost_wei);
            let price_s = crate::amount::wei_to_eth_string(tx_value);
            let total_s = crate::amount::wei_to_eth_string(total_cost_wei);
            log_always(
                reporter.as_ref(),
                format!(
                    "\n[{}] DRY RUN REPORT t+{}ms",
                    sign::shorten_address(&addr),
                    mint_started_at.elapsed().as_millis(),
                ),
            );
            log_always(reporter.as_ref(), format!("  Contract:    {:?}", to_addr));
            log_always(
                reporter.as_ref(),
                format!("  Value:       {} ETH ({} wei)", price_s, tx_value),
            );
            log_always(reporter.as_ref(), format!("  Gas limit:   {}", gas_limit));
            log_always(
                reporter.as_ref(),
                format!(
                    "  Max fee:     {} gwei",
                    max_fee / U256::from(1_000_000_000u64)
                ),
            );
            log_always(
                reporter.as_ref(),
                format!(
                    "  Priority:    {} gwei",
                    max_priority_fee / U256::from(1_000_000_000u64)
                ),
            );
            log_always(
                reporter.as_ref(),
                format!("  Gas cost:    ~{} ETH", gas_cost_s),
            );
            log_always(
                reporter.as_ref(),
                format!("  Total cost:  ~{} ETH", total_s),
            );
            log_always(
                reporter.as_ref(),
                format!("  Calldata:    {} bytes", calldata.len()),
            );
            log_always(reporter.as_ref(), format!("  Nonce:       {}", nonce));
            log_always(
                reporter.as_ref(),
                format!("  Chain:       {} (id={})", chain_owned, chain_id),
            );
            // Dry-run OK only if simulation path did not leave a preflight error.
            // (Funds/sim failures already break Failed above when fixed gas + estimate.)
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::DryRunOk),
                Some(format!("~{} ETH total (sim OK, no broadcast)", total_s)),
                None,
                None,
            );
            break (
                addr,
                MintResult {
                    address: addr,
                    tx_hash: None,
                    status: WalletStatus::DryRunOk,
                    gas_used: Some(gas_limit),
                    block_number: None,
                    error: None,
                },
            );
        }

        let sign_start = std::time::Instant::now();
        let tx = sign::BuiltTx {
            chain_id,
            nonce,
            to: to_addr,
            value: tx_value,
            data: calldata,
            gas_limit,
            max_fee,
            max_priority_fee,
        };
        let (raw, signed_hash) = match sign::sign_transaction(&signer, &tx) {
            Ok((r, h)) => {
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] sign OK {}ms raw={} bytes",
                        sign::shorten_address(&addr),
                        sign_start.elapsed().as_millis(),
                        r.len()
                    ),
                );
                // Remember every hash we are about to put on the wire, so a
                // later ambiguous rejection can be checked against it before
                // we broadcast a replacement.
                if !sent_hashes.contains(&h) {
                    sent_hashes.push(h);
                }
                (r, h)
            }
            Err(e) => {
                break (
                    addr,
                    MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("sign: {}", e)),
                    },
                );
            }
        };

        // Flashbots: collect signed txs; coordinator submits one bundle.
        if use_flashbots_w {
            if let Ok(mut g) = fb_pieces_w.lock() {
                g.push(BundleTx {
                    from: addr,
                    raw: raw.clone(),
                    tx_hash: signed_hash,
                });
            }
            if dry_run_w {
                report_wallet(
                    reporter.as_ref(),
                    &addr,
                    Some(WalletStatus::DryRunOk),
                    Some("signed for callBundle".into()),
                    Some(signed_hash),
                    None,
                );
                break (
                    addr,
                    MintResult {
                        address: addr,
                        tx_hash: Some(signed_hash),
                        status: WalletStatus::DryRunOk,
                        gas_used: Some(gas_limit),
                        block_number: None,
                        error: Some("__flashbots_dry__".into()),
                    },
                );
            }
            report_wallet(
                reporter.as_ref(),
                &addr,
                Some(WalletStatus::Sent),
                Some("queued for Flashbots bundle".into()),
                Some(signed_hash),
                None,
            );
            break (
                addr,
                MintResult {
                    address: addr,
                    tx_hash: Some(signed_hash),
                    status: WalletStatus::Sent,
                    gas_used: Some(gas_limit),
                    block_number: None,
                    error: Some("__flashbots_pending__".into()),
                },
            );
        }

        let send_start = std::time::Instant::now();
        report_wallet(
            reporter.as_ref(),
            &addr,
            Some(WalletStatus::Sent),
            Some("broadcasting...".into()),
            None,
            None,
        );
        let tx_hash = match rpc
            .send_raw_transaction_until(&raw, crate::rpc::SEND_RETRY_BUDGET)
            .await
        {
            Ok(report) => {
                let h = report.hash;
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] SEND OK {}ms tx={} via {}",
                        sign::shorten_address(&addr),
                        send_start.elapsed().as_millis(),
                        sign::shorten_hash(&h),
                        report.winner
                    ),
                );
                // Always wait for on-chain receipt — SENT alone is not success.
                report_wallet(
                    reporter.as_ref(),
                    &addr,
                    Some(WalletStatus::Sent),
                    Some("pending receipt".into()),
                    Some(h),
                    None,
                );
                h
            }
            Err(e) => {
                log_always(
                    reporter.as_ref(),
                    format!(
                        "[{}] SEND FAIL {}ms: {}",
                        sign::shorten_address(&addr),
                        send_start.elapsed().as_millis(),
                        e
                    ),
                );
                let err_str = format!("{}", e);
                if is_already_known(&err_str) {
                    report_wallet(
                        reporter.as_ref(),
                        &addr,
                        Some(WalletStatus::Sent),
                        Some("already known".into()),
                        Some(signed_hash),
                        None,
                    );
                    signed_hash
                } else if is_nonce_too_low(&err_str) {
                    // `nonce too low` is ambiguous: it also means a prior
                    // attempt was already mined (we fan out to several
                    // nodes). Re-sending in that case is a double mint.
                    if let Some((landed, receipt)) = first_landed_hash(&rpc, &sent_hashes).await {
                        let info = crate::rpc::parse_receipt(&receipt);
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] nonce too low, but {} already landed — not resending",
                                sign::shorten_address(&addr),
                                sign::shorten_hash(&landed)
                            ),
                        );
                        break (addr, receipt_to_result(addr, landed, &info));
                    }
                    // Same calldata next attempt; only nonce changes.
                    cached_tx = Some((tx.to, tx.value, tx.data.clone()));
                    // A stale nonce would make every retry re-send the same
                    // dead tx and report a misleading error, so a failed
                    // refresh must stop the worker instead.
                    match rpc.nonce(&addr).await {
                        Ok(n) => nonce = n,
                        Err(e) => {
                            let msg = format!("nonce refresh failed after nonce-too-low: {e}");
                            report_wallet(
                                reporter.as_ref(),
                                &addr,
                                Some(WalletStatus::Failed),
                                None,
                                None,
                                Some(msg.clone()),
                            );
                            break (
                                addr,
                                MintResult {
                                    address: addr,
                                    tx_hash: None,
                                    status: WalletStatus::Failed,
                                    gas_used: None,
                                    block_number: None,
                                    error: Some(msg),
                                },
                            );
                        }
                    }
                    let delay_ms = if burst_idx < burst_delays.len() {
                        burst_delays[burst_idx]
                    } else {
                        100
                    };
                    burst_idx += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    continue;
                } else if is_underpriced(&err_str) {
                    // Same ambiguity as nonce-too-low: the pool may be
                    // rejecting a replacement because the original already
                    // landed. Check before broadcasting a bumped copy.
                    if let Some((landed, receipt)) = first_landed_hash(&rpc, &sent_hashes).await {
                        let info = crate::rpc::parse_receipt(&receipt);
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] underpriced, but {} already landed — not resending",
                                sign::shorten_address(&addr),
                                sign::shorten_hash(&landed)
                            ),
                        );
                        break (addr, receipt_to_result(addr, landed, &info));
                    }
                    // Same calldata next attempt; only gas bumps (×1.15).
                    // Sleep like nonce-too-low so we do not hammer RPC; cap fee at 4× start.
                    cached_tx = Some((tx.to, tx.value, tx.data.clone()));
                    let next_fee = gas::bump_fee_bps(max_fee, 11_500);
                    let next_prio = gas::bump_fee_bps(max_priority_fee, 11_500);
                    if next_fee > fee_ceiling {
                        let msg = format!(
                            "underpriced fee bump would exceed 4× start ceiling ({} gwei)",
                            fee_ceiling / U256::from(1_000_000_000u64)
                        );
                        report_wallet(
                            reporter.as_ref(),
                            &addr,
                            Some(WalletStatus::Failed),
                            None,
                            None,
                            Some(msg.clone()),
                        );
                        break (
                            addr,
                            MintResult {
                                address: addr,
                                tx_hash: None,
                                status: WalletStatus::Failed,
                                gas_used: None,
                                block_number: None,
                                error: Some(msg),
                            },
                        );
                    }
                    max_fee = next_fee;
                    max_priority_fee = next_prio;
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] underpriced — bump gas ×1.15 → {} gwei (prio {} gwei), retry",
                            sign::shorten_address(&addr),
                            max_fee / U256::from(1_000_000_000u64),
                            max_priority_fee / U256::from(1_000_000_000u64)
                        ),
                    );
                    let delay_ms = if burst_idx < burst_delays.len() {
                        burst_delays[burst_idx]
                    } else {
                        100
                    };
                    burst_idx += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    continue;
                } else {
                    // Sequencer / RPC drop (BUNKER: "cannot assign requested
                    // address"). send_until already hammered this payload for
                    // SEND_RETRY_BUDGET; keep the worker alive so a later
                    // attempt can still mint instead of forcing a new Start.
                    match classify(&err_str) {
                        TxErrorKind::InsufficientFunds | TxErrorKind::FatalContract => {
                            report_wallet(
                                reporter.as_ref(),
                                &addr,
                                Some(WalletStatus::Failed),
                                None,
                                None,
                                Some(err_str.clone()),
                            );
                            break (
                                addr,
                                MintResult {
                                    address: addr,
                                    tx_hash: None,
                                    status: WalletStatus::Failed,
                                    gas_used: None,
                                    block_number: None,
                                    error: Some(err_str),
                                },
                            );
                        }
                        _ => {
                            cached_tx = Some((tx.to, tx.value, tx.data.clone()));
                            last_error = err_str;
                            let delay_ms = if burst_idx < burst_delays.len() {
                                burst_delays[burst_idx]
                            } else {
                                100
                            };
                            burst_idx += 1;
                            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                            continue;
                        }
                    }
                }
            }
        };

        log_always(
            reporter.as_ref(),
            format!(
                "[{}] SENT t+{}ms tx={}",
                sign::shorten_address(&addr),
                mint_started_at.elapsed().as_millis(),
                sign::shorten_hash(&tx_hash)
            ),
        );

        // Track original + every RBF hash; receipt on any candidate is success.
        // Seed with every hash this worker broadcast, not just the last
        // one: an earlier retry attempt may still be the copy that mines.
        let mut candidate_hashes: Vec<B256> = sent_hashes.clone();
        if !candidate_hashes.contains(&tx_hash) {
            candidate_hashes.push(tx_hash);
        }
        let mut mined_hash = tx_hash;
        let mut rbf_count = 0u32;
        const MAX_RBF: u32 = 3;
        const RBF_WAIT_SECS: u64 = 15;
        // RBF bump ×1.30 in basis points.
        const RBF_BUMP_BPS: u64 = 13_000;

        let receipt_result = loop {
            let wait = if rbf_count < MAX_RBF {
                RBF_WAIT_SECS
            } else {
                75
            };
            match rpc.wait_for_any_receipt(&candidate_hashes, wait).await {
                Ok((h, r)) => {
                    mined_hash = h;
                    break Ok(r);
                }
                Err(_) if rbf_count < MAX_RBF => {
                    let next_fee = gas::bump_fee_bps(max_fee, RBF_BUMP_BPS);
                    let next_prio = gas::bump_fee_bps(max_priority_fee, RBF_BUMP_BPS);
                    if next_fee > fee_ceiling {
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] RBF stopped — fee would exceed 4× start ceiling; waiting on existing candidates",
                                sign::shorten_address(&addr)
                            ),
                        );
                        // Final wait without more fee bumps (do not burn RBF slots).
                        match rpc.wait_for_any_receipt(&candidate_hashes, 75).await {
                            Ok((h, r)) => {
                                mined_hash = h;
                                break Ok(r);
                            }
                            Err(e) => break Err(e),
                        }
                    }
                    rbf_count += 1;
                    max_fee = next_fee;
                    max_priority_fee = next_prio;
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] RBF #{} ({}s pending) gas->{} gwei candidates={}",
                            sign::shorten_address(&addr),
                            rbf_count,
                            rbf_count * RBF_WAIT_SECS as u32,
                            max_fee / U256::from(1_000_000_000u64),
                            candidate_hashes.len()
                        ),
                    );
                    let rbf_tx = sign::BuiltTx {
                        chain_id,
                        nonce,
                        to: to_addr,
                        value: tx_value,
                        data: tx.data.clone(),
                        gas_limit,
                        max_fee,
                        max_priority_fee,
                    };
                    if let Ok((rbf_raw, rbf_hash)) = sign::sign_transaction(&signer, &rbf_tx) {
                        if rpc
                            .send_raw_transaction_until(&rbf_raw, std::time::Duration::from_secs(3))
                            .await
                            .is_ok()
                        {
                            if !candidate_hashes.contains(&rbf_hash) {
                                candidate_hashes.push(rbf_hash);
                            }
                        }
                    }
                    continue;
                }
                Err(e) => break Err(e),
            }
        };

        match receipt_result {
            Ok(receipt) => {
                let info = rpc::parse_receipt(&receipt);
                if info.success {
                    mint_log(
                        reporter.as_ref(),
                        quiet_w,
                        format!(
                            "[{}] CONFIRMED t+{}ms gas={} block={} tx={}",
                            sign::shorten_address(&addr),
                            mint_started_at.elapsed().as_millis(),
                            info.gas_used,
                            info.block_number,
                            sign::shorten_hash(&mined_hash)
                        ),
                    );
                    maybe_beep(beep_w, &first_confirm_w);
                    let detail = format!("gas={} blk={}", info.gas_used, info.block_number);
                    // Confirmed is published before the forward runs. The
                    // forward waits on its own receipt (up to
                    // FORWARD_RECEIPT_SECS per token); holding the mint result
                    // behind it would lose a confirmed mint from the table and
                    // the export if the operator stops the run meanwhile.
                    report_wallet(
                        reporter.as_ref(),
                        &addr,
                        Some(WalletStatus::Confirmed),
                        Some(detail.clone()),
                        Some(mined_hash),
                        None,
                    );
                    if let Some(dest) = forward_to_w {
                        let fwd = maybe_forward_after_confirm(
                            &rpc,
                            &signer,
                            &nft_contract_owned,
                            dest,
                            &receipt,
                            chain_id,
                            max_fee,
                            max_priority_fee,
                            dry_run_w,
                            reporter.as_ref(),
                        )
                        .await;
                        // Same address and status: the row updates in place,
                        // now carrying where the token went.
                        report_wallet(
                            reporter.as_ref(),
                            &addr,
                            Some(WalletStatus::Confirmed),
                            Some(format!("{detail} · {fwd}")),
                            Some(mined_hash),
                            None,
                        );
                    }
                    break (
                        addr,
                        MintResult {
                            address: addr,
                            // Mined hash may be original or any RBF replacement.
                            tx_hash: Some(mined_hash),
                            status: WalletStatus::Confirmed,
                            gas_used: Some(info.gas_used),
                            block_number: Some(info.block_number),
                            error: None,
                        },
                    );
                } else {
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "[{}] REVERTED t+{}ms gas={} block={} tx={}",
                            sign::shorten_address(&addr),
                            mint_started_at.elapsed().as_millis(),
                            info.gas_used,
                            info.block_number,
                            sign::shorten_hash(&mined_hash)
                        ),
                    );
                    // computersrh 2026-10-15: a revert right at open on a
                    // timestamp-gated drop means the tx landed in a block
                    // whose timestamp is still before the stage start —
                    // the chain clock lags wall clock (Robinhood ≈25s that
                    // day). Re-fire (nonce+1, same calldata) instead of
                    // failing the wallet 361ms into the run.
                    let now_wall = chrono::Utc::now().timestamp();
                    if revert_retries < MAX_REVERT_RETRIES
                        && in_revert_retry_window(stage_start_ts_w, now_wall)
                        && !cancelled(&cancel_w)
                    {
                        revert_retries += 1;
                        // Pace off the chain clock so the resend does not
                        // burn on another still-early block: wait to ~1s
                        // before the chain clock reaches the stage start.
                        let wait_secs = rpc
                            .block_timestamp()
                            .await
                            .map(|chain_ts| revert_retry_wait_secs(chain_ts, stage_start_ts_w))
                            .unwrap_or(0);
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] revert looks time-gated (chain clock behind start) — \
                                 resend {}/{} in {wait_secs}s (nonce {}→{})",
                                sign::shorten_address(&addr),
                                revert_retries,
                                MAX_REVERT_RETRIES,
                                nonce,
                                nonce + 1
                            ),
                        );
                        if wait_secs > 0 {
                            tokio::time::sleep(std::time::Duration::from_secs(wait_secs)).await;
                        }
                        report_wallet(
                            reporter.as_ref(),
                            &addr,
                            Some(WalletStatus::Sent),
                            Some(format!(
                                "revert retry {}/{} (blk {})",
                                revert_retries, MAX_REVERT_RETRIES, info.block_number
                            )),
                            None,
                            None,
                        );
                        // The reverted tx consumed its nonce. Same calldata,
                        // same fees — the underpriced path bumps if needed.
                        nonce += 1;
                        cached_tx = Some((to_addr, tx_value, tx.data.clone()));
                        continue;
                    }
                    report_wallet(
                        reporter.as_ref(),
                        &addr,
                        Some(WalletStatus::Failed),
                        Some(format!("reverted blk={}", info.block_number)),
                        Some(mined_hash),
                        Some("reverted".into()),
                    );
                    break (
                        addr,
                        MintResult {
                            address: addr,
                            tx_hash: Some(mined_hash),
                            status: WalletStatus::Failed,
                            gas_used: Some(info.gas_used),
                            block_number: Some(info.block_number),
                            error: Some("reverted".to_string()),
                        },
                    );
                }
            }
            Err(e) => {
                let err = format!("receipt: {}", e);
                report_wallet(
                    reporter.as_ref(),
                    &addr,
                    Some(WalletStatus::Sent),
                    Some("receipt timeout".into()),
                    Some(mined_hash),
                    Some(err.clone()),
                );
                break (
                    addr,
                    MintResult {
                        address: addr,
                        tx_hash: Some(mined_hash),
                        status: WalletStatus::Sent,
                        gas_used: None,
                        block_number: None,
                        error: Some(err),
                    },
                );
            }
        }
    }
}

/// OpenSea mint orchestration.
///
/// `cancel`: when set to true (best-effort), countdown aborts and workers stop
/// between attempts (in-flight RPC may still finish).
///
pub async fn run_opensea_mint(
    signers: &[Signer],
    env: &HashMap<String, String>,
    proxies: &ProxyManager,
    opts: &MintOptions,
    vault_password: Option<&str>,
    reporter: Arc<dyn MintReporter>,
    cancel: Option<Arc<AtomicBool>>,
    notify: Option<Arc<crate::notify::NotifyHub>>,
) -> Result<MintRunSummary> {
    if signers.is_empty() {
        bail!("No wallets loaded. Add keys first.");
    }

    let slug = parse_collection_slug(&opts.slug);
    if slug.is_empty() {
        bail!("No collection specified");
    }

    // Full verbose trail on disk + UI reporter
    let (reporter, mint_log_path): (Arc<dyn MintReporter>, Option<String>) =
        match FileTeeReporter::create(reporter.clone(), &slug) {
            Ok(tee) => {
                let p = tee.path.display().to_string();
                log_always(&tee, format!("Full log file: {p}"));
                (Arc::new(tee) as Arc<dyn MintReporter>, Some(p))
            }
            Err(e) => {
                log_always(
                    reporter.as_ref(),
                    format!("WARN: could not open mint log file: {e}"),
                );
                (reporter, None)
            }
        };
    let _mint_log_path = mint_log_path;

    // Optional wallet subset: keep original vault indices for proxy mapping.
    // proxy_overrides: address → proxy list index (manual wallet→proxy map).
    let override_by_vault: std::collections::HashMap<usize, usize> = {
        let mut m = std::collections::HashMap::new();
        if let Some(ref ov) = opts.proxy_overrides {
            let by_addr: std::collections::HashMap<String, usize> = ov
                .iter()
                .map(|(a, idx)| (crate::api::normalize_address(a), *idx as usize))
                .collect();
            for (i, s) in signers.iter().enumerate() {
                let a = crate::api::normalize_address(&format!("{:?}", s.address()));
                if let Some(&pidx) = by_addr.get(&a) {
                    m.insert(i, pidx);
                }
            }
        }
        m
    };
    let (signers_owned, proxies_owned): (Vec<Signer>, ProxyManager) =
        if let Some(ref addrs) = opts.wallet_addresses {
            if addrs.is_empty() {
                bail!("No wallets selected for this task");
            }
            let want: std::collections::HashSet<String> = addrs
                .iter()
                .map(|a| crate::api::normalize_address(a))
                .collect();
            let mut selected = Vec::new();
            let mut orig_idx = Vec::new();
            for (i, s) in signers.iter().enumerate() {
                let a = crate::api::normalize_address(&format!("{:?}", s.address()));
                if want.contains(&a) {
                    selected.push(s.clone());
                    orig_idx.push(i);
                }
            }
            if selected.is_empty() {
                bail!("Selected wallets not found in unlocked vault");
            }
            log_always(
                reporter.as_ref(),
                format!(
                    "Task wallets: {}/{} selected",
                    selected.len(),
                    signers.len()
                ),
            );
            (
                selected,
                proxies.remap_for_indices_with_overrides(&orig_idx, &override_by_vault),
            )
        } else if override_by_vault.is_empty() {
            (signers.to_vec(), proxies.clone())
        } else {
            let all_idx: Vec<usize> = (0..signers.len()).collect();
            (
                signers.to_vec(),
                proxies.remap_for_indices_with_overrides(&all_idx, &override_by_vault),
            )
        };
    // Take the wallet→proxy decision that was made before authentication rather
    // than making a new one here. Ranking at mint time would move a wallet to a
    // faster exit IP than the one its cached SIWE session was issued to; the
    // decision therefore lives in the latency cache, written when the operator
    // probes, and both auth and mint read it.
    let assigned = {
        let cache = crate::proxy::ProxyLatencyCache::load();
        // (vault index, address) in dispatch order — the vault index is what
        // positional fallback and manual pins are keyed on.
        let wallets: Vec<(usize, String)> = signers_owned
            .iter()
            .map(|s| {
                let addr = s.address();
                let vault_idx = signers
                    .iter()
                    .position(|v| v.address() == addr)
                    .unwrap_or(0);
                (
                    vault_idx,
                    crate::api::normalize_address(&format!("{addr:?}")),
                )
            })
            .collect();
        let pool = proxies.pool_for_wallets(&wallets, &override_by_vault, &cache);
        let named = wallets
            .iter()
            .filter(|(_, a)| cache.assigned_label(&a.to_lowercase()).is_some())
            .count();
        if named > 0 {
            log_always(
                reporter.as_ref(),
                format!(
                    "Proxies: {named}/{} wallet(s) on their assigned proxy (ranked by the last probe)",
                    wallets.len()
                ),
            );
        } else if proxies.len() > signers_owned.len() {
            log_always(
                reporter.as_ref(),
                "Proxies: no assignment on record — using file order (run the latency check, then warm auth)"
                    .to_string(),
            );
        }
        pool
    };
    let proxies_owned = if assigned.is_empty() {
        proxies_owned
    } else {
        assigned
    };
    let signers: &[Signer] = &signers_owned;
    let proxies: &ProxyManager = &proxies_owned;

    let requested_quantity = opts.quantity.max(1);
    // UI uses this sentinel for "Mint remaining". Every wallet is then
    // clamped by its own OpenSea phase availability before any signing occurs.
    let mint_all_remaining = requested_quantity >= 1_000_000;
    let mut quantity = requested_quantity;
    let dry_run = opts.dry_run;
    let forward_to = if opts.auto_forward.unwrap_or(false) {
        Some(crate::forward::parse_destination(
            opts.forward_to.as_deref().unwrap_or(""),
        )?)
    } else {
        None
    };
    let at_time = opts.at_time.clone();
    let auto_mode = true; // GUI/core always non-interactive phase pick

    // Phase 2.5: strategy-engine mode. Declared support for the OpenSea path:
    // Standard strategy only, no flashbots, no auto-forward. Everything else
    // fails closed BEFORE auth — no silent legacy fallback (prompt §3.1).
    let engine_mode = engine_mode_from_opts(
        opts.execution_engine.as_deref(),
        opts.strategy.as_ref(),
        opts.use_flashbots.unwrap_or(false),
        forward_to.is_some(),
    )?;
    let strategy_settings = opts.strategy_execution.clone().unwrap_or_default();

    let primary_addr = signers[0].address();
    let primary_proxy = proxies.get(0).map(|s| s.to_string());
    let dummy_session = opensea::unauthenticated_session(&primary_addr, primary_proxy.as_deref());

    report_phase(
        reporter.as_ref(),
        "prep",
        format!("Preparing mint for «{slug}»…"),
    );
    log_always(
        reporter.as_ref(),
        format!("Fetching collection info for '{}'...", slug),
    );
    let info = match opensea::collection_drop_info(&dummy_session, &slug, &primary_addr).await {
        Ok(i) => i,
        Err(_) => {
            log_always(
                reporter.as_ref(),
                "Collection info requires auth. Authenticating primary wallet...",
            );
            let mut any_urls = collect_rpc_urls_for_chain(env, Some("ethereum"), &[]);
            if any_urls.is_empty() {
                any_urls = collect_rpc_urls_for_chain(env, None, &[]);
            }
            if any_urls.is_empty() {
                bail!("No RPC URLs for auth. Configure Alchemy or RPC in Settings.");
            }
            let mut any_rpc = rpc::RpcClient::new(any_urls);
            if let Err(e) = any_rpc.sort_by_fastest_provider().await {
                log_always(reporter.as_ref(), format!("RPC probe failed: {}", e));
            }
            let any_chain_id = any_rpc.chain_id().await.unwrap_or(1);
            match opensea::siwe_auth(
                &primary_addr,
                &signers[0],
                any_chain_id,
                primary_proxy.as_deref(),
            )
            .await
            {
                Ok(session) => {
                    match opensea::collection_drop_info(&session, &slug, &primary_addr).await {
                        Ok(i) => i,
                        Err(e) => bail!("Failed collection info: {}", e),
                    }
                }
                Err(e) => bail!("Auth failed: {}", e),
            }
        }
    };

    let chain_for_rpc = opts
        .chain_override
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .unwrap_or(info.chain.as_str());
    if chain_for_rpc != info.chain {
        log_always(
            reporter.as_ref(),
            format!(
                "Chain override: RPC uses '{}' (collection reports '{}')",
                chain_for_rpc, info.chain
            ),
        );
    }

    let urls = collect_rpc_urls_for_chain(env, Some(chain_for_rpc), &[]);
    if urls.is_empty() {
        bail!(
            "No RPC URLs for chain '{}'. Set RPC in Settings.",
            chain_for_rpc
        );
    }
    log_always(
        reporter.as_ref(),
        format!("Using {} RPC URL(s) for {}", urls.len(), chain_for_rpc),
    );
    let mut rpc = rpc::RpcClient::new(urls.clone());
    if let Err(e) = rpc.sort_by_fastest_provider().await {
        log_always(reporter.as_ref(), format!("RPC probe failed: {}", e));
    }

    let actual_chain_id = rpc
        .chain_id()
        .await
        .context("Failed to get chain ID from RPC")?;

    let use_flashbots = opts.use_flashbots.unwrap_or(false);
    if use_flashbots && actual_chain_id != MAINNET_CHAIN_ID {
        bail!(
            "Flashbots bundle only on Ethereum mainnet (chainId 1); RPC chainId is {}",
            actual_chain_id
        );
    }
    if use_flashbots {
        log_always(
            reporter.as_ref(),
            "Broadcast mode: Flashbots bundle (private, multi-wallet)".to_string(),
        );
    }

    let chain_map = chain_id_map();
    let expected_chain_id = chain_map
        .get(chain_for_rpc.to_lowercase().as_str())
        .copied()
        .or_else(|| chain_map.get(info.chain.to_lowercase().as_str()).copied());
    if let Some(expected) = expected_chain_id {
        if actual_chain_id != expected {
            bail!(
                "Chain mismatch: expected {} (chainId {}), but RPC returned chainId {}. Fix RPC or chain override.",
                chain_for_rpc,
                expected,
                actual_chain_id
            );
        }
    }

    // ---- Run knobs: settings / .env → gas + retries + flags -------------
    let mut gas_params = GasParams::from_env(env);
    let max_attempts = max_retries_from_env(env);
    let quiet = opts.quiet.unwrap_or_else(|| quiet_from_env(env));
    let skip_preflight_flag = opts
        .skip_preflight
        .unwrap_or_else(|| skip_preflight_from_env(env));
    let beep = beep_from_env(env);
    let do_export = export_results_from_env(env);
    let first_confirm = Arc::new(AtomicBool::new(false));
    let use_gql = opts.use_gql.unwrap_or_else(|| {
        env.get("USE_GQL")
            .map(|v| v == "1" || v == "true")
            .unwrap_or(false)
    });
    // Default true: OS mint should not require a per-task "skip estimate" checkbox.
    let skip_estimate_on_open = opts.skip_estimate_on_open.unwrap_or(true);
    let priority_input = opts
        .priority_fee_gwei
        .clone()
        .unwrap_or_default()
        .trim()
        .to_string();
    if !priority_input.is_empty() {
        match priority_input.parse::<f64>() {
            Ok(pg) if pg > 0.0 => {
                gas_params = gas_params.with_priority_gwei(pg);
            }
            _ => {
                log_always(
                    reporter.as_ref(),
                    format!(
                        "Invalid priority fee '{}', keeping env/settings gas params",
                        priority_input
                    ),
                );
            }
        }
    }
    // Gas limit: MintOptions override → env/settings GAS_LIMIT.
    // UI "auto" sends 0 — that must not wipe settings (250k). Only an explicit
    // 0 from env after that fallback means estimate mode.
    let fixed_gas_limit: Option<u64> = {
        let gl = resolve_opts_gas_limit(
            opts.gas_limit,
            env.get("GAS_LIMIT").and_then(|v| v.parse::<u64>().ok()),
        );
        if gl == 0 {
            None
        } else {
            Some(gl)
        }
    };
    let skip_preflight = skip_preflight_flag && fixed_gas_limit.is_some();
    if skip_preflight_flag && fixed_gas_limit.is_none() {
        log_always(
            reporter.as_ref(),
            "WARN: SKIP_PREFLIGHT ignored because GAS_LIMIT=0 (estimate mode)".to_string(),
        );
    }
    log_always(
        reporter.as_ref(),
        format!(
            "Gas: mode={:?} base_mult={} gas_mult={} priority={} max_retries={} quiet={} skip_preflight={}",
            gas_params.mode,
            gas_params.base_fee_multiplier,
            gas_params.gas_multiplier,
            gas_params
                .priority_fee
                .map(|p| format!("{} gwei", p / U256::from(1_000_000_000u64)))
                .unwrap_or_else(|| "network".to_string()),
            max_attempts,
            quiet,
            skip_preflight
        ),
    );

    // ---- Phase selection ------------------------------------------------
    // Done from the collection info fetched above, before any wallet
    // authenticates. Per-wallet eligibility is *not* taken from here — each
    // wallet re-reads its own availability in CHECK_PHASE, which is strictly
    // more accurate than one primary wallet's view applied to all of them.
    log_always(
        reporter.as_ref(),
        format!("\nCollection: {} ({})", info.name, info.slug),
    );
    log_always(
        reporter.as_ref(),
        format!("Chain: {} (chainId {})", info.chain, actual_chain_id),
    );
    if let Some(ref dt) = info.drop_type {
        log_always(reporter.as_ref(), format!("Drop type: {}", dt));
    }
    if !info.contracts.is_empty() {
        log_always(
            reporter.as_ref(),
            format!("NFT contract: {}", info.contracts[0]),
        );
    }

    let stages = &info.stages;
    if stages.is_empty() {
        bail!("No drop stages found");
    }

    log_always(reporter.as_ref(), "\nPhases:".to_string());
    let mut phase_labels = Vec::new();
    for (i, stage) in stages.iter().enumerate() {
        let price = stage
            .price_eth
            .map(|p| format!("{} ETH", p))
            .unwrap_or_else(|| "-".to_string());
        let eligible = opensea::stage_eligibility_label(stage);
        let label = opensea::stage_label(stage);
        let available = opensea::available_mint_quantity(&info, stage)
            .map(|q| format!("available={}", q))
            .unwrap_or_else(|| "available=?".to_string());
        let start = stage
            .start_time
            .map(|t| format!("start={:.0}", t))
            .unwrap_or_default();
        phase_labels.push(format!(
            "#{} {:30} {:12} {:10} {:12} {} {}",
            i + 1,
            label,
            stage.stage_type,
            eligible,
            available,
            price,
            start
        ));
        log_always(
            reporter.as_ref(),
            format!(
                "  {} | {} | {} | {} | {} | {} | {}",
                i + 1,
                label,
                stage.stage_type,
                eligible,
                available,
                price,
                start
            ),
        );
    }
    if stages
        .iter()
        .any(|stage| stage.stage_type == "SIGNED_PRESALE" && stage.is_eligible.is_none())
    {
        log_always(
            reporter.as_ref(),
            "  Note: signed phase eligibility is unknown from OpenSea phase list; selected wallet availability is checked per wallet after phase selection.".to_string(),
        );
    }

    let default_pick = stages
        .iter()
        .enumerate()
        .filter(|(_, s)| opensea::stage_effective_eligible(s))
        .filter(|(_, s)| opensea::available_mint_quantity(&info, s).unwrap_or(0) > 0)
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
        });
    if default_pick > 0 || stages.len() > 1 {
        let rec_stage = &stages[default_pick];
        let rec_available = opensea::available_mint_quantity(&info, rec_stage).unwrap_or(0);
        log_always(
            reporter.as_ref(),
            format!(
                "  Recommended: #{} {} (available={}, fastest={})",
                default_pick + 1,
                opensea::stage_label(rec_stage),
                rec_available,
                if rec_stage.stage_type == "PUBLIC_SALE" {
                    "local build"
                } else {
                    "GQL"
                }
            ),
        );
    }
    let pick = if let Some(idx) = opts.phase_index {
        if idx >= stages.len() {
            bail!("phase_index {} out of range (0..{})", idx, stages.len());
        }
        idx
    } else {
        log_always(
            reporter.as_ref(),
            format!("Auto mode: using recommended phase #{}", default_pick + 1),
        );
        default_pick
    };
    let _ = (auto_mode, &phase_labels);
    let stage = &stages[pick];
    log_always(
        reporter.as_ref(),
        format!("Selected: {}", opensea::stage_label(stage)),
    );
    // Phase-level clamp only seeds the default. The authoritative per-wallet
    // clamp happens in CHECK_PHASE, so a 0 here is not fatal for the run.
    match opensea::available_mint_quantity(&info, stage) {
        Some(available) if available > 0 => {
            if quantity > available {
                log_always(
                    reporter.as_ref(),
                    format!(
                        "Requested quantity {} exceeds phase availability {}; using {}",
                        quantity, available, available
                    ),
                );
            }
            quantity = quantity.min(available).max(1);
        }
        Some(_) => {
            log_always(
                reporter.as_ref(),
                "Phase reports available=0 collection-wide; each wallet is re-checked individually"
                    .to_string(),
            );
            quantity = quantity.max(1);
        }
        None => {
            log_always(
                reporter.as_ref(),
                format!(
                    "Available quantity for selected phase is unknown; using requested {}",
                    quantity
                ),
            );
            quantity = quantity.max(1);
        }
    }
    log_always(
        reporter.as_ref(),
        format!("Mint quantity (default per wallet): {}", quantity),
    );

    let stage_type_owned = stage.stage_type.clone();
    let selected_stage_index = stage.stage_index;
    let nft_contract = info
        .contracts
        .first()
        .map(|c| c.as_str())
        .unwrap_or("0x0000000000000000000000000000000000000000")
        .to_string();
    let payment_asset = opensea::stage_payment_asset(&info, stage);
    let price_wei = stage.price_wei.unwrap_or(U256::ZERO);
    let stage_token_id = opensea::stage_token_id(stage);
    let seadrop_address = env.get("SEADROP_ADDRESS").cloned();
    let fee_recipient = env.get("FEE_RECIPIENT").cloned();

    // Explicit schedule must parse cleanly — never silently fall back to phase start.
    let stage_start_ts: Option<i64> = if let Some(ref at_str) = at_time {
        match crate::mint_ops::parse_at_time_unix(at_str) {
            Ok(Some(ts)) => {
                log_always(
                    reporter.as_ref(),
                    format!("Scheduled mint at unix {ts} (from at_time={at_str})"),
                );
                Some(ts)
            }
            // Empty string after trim — treat as unset.
            Ok(None) => stage.start_time.map(|t| t as i64),
            Err(e) => {
                bail!("{e}. Use unix seconds/ms or ISO 8601 / RFC3339.");
            }
        }
    } else {
        stage.start_time.map(|t| t as i64)
    };
    let stage_label_owned = opensea::stage_label(stage).to_string();

    // ---- Per-wallet requested quantities --------------------------------
    // Resolved before auth so an explicitly excluded wallet (qty 0) never
    // signs an OpenSea login, let alone a transaction.
    let base_quantity = if mint_all_remaining {
        requested_quantity
    } else {
        quantity
    };
    let all_addrs: Vec<String> = signers
        .iter()
        .map(|s| format!("{:?}", s.address()))
        .collect();
    let expanded_quantities = crate::mint_ops::expand_wallet_quantities(
        base_quantity,
        &all_addrs,
        opts.wallet_quantities.as_ref(),
    );

    // ---- Balance-gate headroom (one fee read for the whole run) ---------
    let (base_fee_check, priority_check) = rpc
        .fee_history()
        .await
        .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
    let estimated_gas_cost =
        U256::from(fixed_gas_limit.unwrap_or(250_000)) * (base_fee_check + priority_check);

    // ---- Concurrency limits ---------------------------------------------
    // Limit parallel SIWE calls — OpenSea returns 429 when all wallets auth at once.
    // Direct IP: default 2. With proxies: up to unique proxy count (capped).
    let auth_concurrency: usize = env
        .get("AUTH_CONCURRENCY")
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| crate::safety_policy::default_auth_concurrency(proxies.len()));
    let avail_concurrency: usize = env
        .get("AVAIL_CONCURRENCY")
        .and_then(|v| v.trim().parse().ok())
        .filter(|&n: &usize| n > 0)
        .unwrap_or_else(|| {
            // Safer defaults: fewer parallel OS drop calls (less 429).
            if proxies.is_empty() {
                2
            } else {
                proxies.len().clamp(2, 4)
            }
        });
    let rpc_prep_concurrency: usize = env
        .get("RPC_PREP_CONCURRENCY")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| {
            if proxies.is_empty() {
                2
            } else {
                proxies.len().clamp(2, 6)
            }
        });

    if crate::safety_policy::should_warn_no_proxy(signers.len(), proxies.len()) {
        log_always(
            reporter.as_ref(),
            crate::safety_policy::no_proxy_multi_wallet_message(signers.len()),
        );
    } else if proxies.is_empty() && signers.len() > 1 {
        log_always(
            reporter.as_ref(),
            "Tip: without proxies OpenSea rate-limits direct IP. Add proxies or AUTH_CONCURRENCY=1",
        );
    }

    let gas_info = {
        let prio = gas_params
            .priority_fee
            .map(|p| format!("{}gwei", p / U256::from(1_000_000_000u64)))
            .unwrap_or_else(|| "auto".to_string());
        let gl = fixed_gas_limit
            .map(|g| format!("fixed={}", g))
            .unwrap_or_else(|| "est".into());
        let mut s = format!(
            "{} prio={} base*{} gas*{} retries={}",
            gl, prio, gas_params.base_fee_multiplier, gas_params.gas_multiplier, max_attempts
        );
        if dry_run {
            s = format!("[DRY-RUN] {}", s);
        }
        s
    };

    let shared = Arc::new(MintSharedContext {
        slug: slug.clone(),
        chain: info.chain.clone(),
        nft_contract,
        stage_type: stage_type_owned.clone(),
        stage_index: selected_stage_index,
        stage_token_id,
        payment_asset,
        price_wei,
        seadrop_address,
        fee_recipient,
        rpc: rpc.clone(),
        chain_id: actual_chain_id,
        estimated_gas_cost,
        gas_multiplier: gas_params.gas_multiplier,
        fixed_gas_limit,
        max_attempts,
        mint_all_remaining,
        dry_run,
        quiet,
        skip_preflight,
        skip_estimate_on_open,
        use_gql,
        use_flashbots,
        beep,
        stage_start_ts,
        forward_to,
        reporter: reporter.clone(),
        cancel: cancel.clone(),
        first_confirm: first_confirm.clone(),
        auth_sem: Arc::new(tokio::sync::Semaphore::new(auth_concurrency)),
        avail_sem: Arc::new(tokio::sync::Semaphore::new(avail_concurrency)),
        rpc_prep_sem: Arc::new(tokio::sync::Semaphore::new(rpc_prep_concurrency)),
        auth_concurrency,
        force_serial: Arc::new(AtomicBool::new(false)),
        serial_mutex: Arc::new(tokio::sync::Mutex::new(())),
        prefetch_gate: Arc::new(PrefetchGate::new(PREFETCH_SCOUTS)),
    });

    // ---- Checklist -------------------------------------------------------
    let mut checklist = vec![
        format!("✓ Collection   {}", info.slug),
        format!("✓ Phase        {}", stage_label_owned),
        format!("✓ Chain        {} (id={})", info.chain, actual_chain_id),
        format!(
            "✓ Wallets      {} to prepare (default qty={})",
            signers.len(),
            quantity
        ),
        format!(
            "✓ Proxies      {} in use (probe skipped on mint)",
            proxies.len()
        ),
        format!(
            "✓ Concurrency  auth={} avail={} rpc={}",
            auth_concurrency, avail_concurrency, rpc_prep_concurrency
        ),
        format!(
            "✓ Gas          {} · skip_preflight={} · quiet={}",
            gas_info, skip_preflight, quiet
        ),
        format!("✓ Price        {} wei × qty", price_wei),
    ];
    if let Some(dest) = forward_to {
        checklist.push(format!("✓ Forward      after confirm → {dest:?}"));
    }
    if let Some(ts) = stage_start_ts {
        checklist.push(format!("✓ Start        unix {}", ts));
    }
    log_always(reporter.as_ref(), "--- Checklist ---");
    for l in &checklist {
        log_always(reporter.as_ref(), l.clone());
    }
    log_always(
        reporter.as_ref(),
        format!(
            "\nProxies: {} configured — probe skipped on mint path (use Proxies page to health-check)",
            proxies.len()
        ),
    );

    if cancelled(&cancel) {
        bail!("Mint cancelled before wallet preparation");
    }

    // ---- Launch per-wallet preparation ----------------------------------
    // Every wallet runs AUTH → CHECK_PHASE → CHECK_NONCE → CHECK_BALANCE on
    // its own; the semaphores in `shared` bound each stage. No wallet waits
    // for the slowest member of a batch any more.
    report_phase(
        reporter.as_ref(),
        "auth",
        format!(
            "Preparing {} wallet(s) (auth concurrency={})…",
            signers.len(),
            auth_concurrency
        ),
    );
    let mut auth_cache = auth_cache::AuthCache::load(vault_password);
    let mut prepare_set: tokio::task::JoinSet<PrepareOutcome> = tokio::task::JoinSet::new();
    let mut excluded = 0usize;
    for (i, signer) in signers.iter().enumerate() {
        let addr = signer.address();
        let addr_str = format!("{:?}", addr);
        let key = crate::mint_ops::normalize_addr_key(&addr_str);
        // `expand_wallet_quantities` drops zero entries, so a missing key means
        // an explicit qty of 0 — the caller deliberately excluded this wallet.
        let Some(requested_quantity) = expanded_quantities.get(&key).copied() else {
            excluded += 1;
            continue;
        };
        let proxy_url = proxies.get(i).map(|s| s.to_string());
        let proxy_short = proxies.short(i);

        let cached_session = auth_cache
            .get(&addr_str, actual_chain_id)
            .and_then(|token| {
                let cookie_jar = std::sync::Arc::new(reqwest::cookie::Jar::default());
                match opensea::build_client_with_cookie_jar_and_proxy(
                    cookie_jar.clone(),
                    proxy_url.as_deref(),
                ) {
                    Ok(client) => {
                        log_always(
                            reporter.as_ref(),
                            format!("[{}] {:?} ... CACHED OK", i + 1, addr),
                        );
                        Some(opensea::AuthSession {
                            access_token: token.to_string(),
                            address: addr_str.clone(),
                            client,
                            cookie_jar,
                        })
                    }
                    Err(e) => {
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "[{}] {:?} ... CACHED token but client build failed: {} — re-auth",
                                i + 1,
                                addr,
                                e
                            ),
                        );
                        None
                    }
                }
            });

        report_wallet(
            reporter.as_ref(),
            &addr,
            Some(WalletStatus::Wait),
            Some(format!(
                "queued · proxy={}",
                proxy_url
                    .as_deref()
                    .map(crate::proxy::short_proxy)
                    .unwrap_or_else(|| "direct".to_string())
            )),
            None,
            None,
        );
        prepare_set.spawn(prepare_wallet(
            shared.clone(),
            WalletInput {
                index: i,
                signer: signer.clone(),
                address: addr,
                proxy_url,
                proxy_short,
                cached_session,
                requested_quantity: requested_quantity.max(1),
            },
        ));
    }
    if excluded > 0 {
        log_always(
            reporter.as_ref(),
            format!("{excluded} wallet(s) excluded by per-wallet quantity 0"),
        );
    }
    if prepare_set.is_empty() {
        bail!("No wallets selected for this task (all excluded by per-wallet quantity)");
    }

    // ---- Dispatcher ------------------------------------------------------
    // A single loop owns preparation results, the phase barrier and the
    // workers. There is exactly one path from prepared wallet to worker
    // (`spawn_worker`), whether the wallet was ready before the phase opened
    // or after.
    let fb_pieces: Arc<std::sync::Mutex<Vec<BundleTx>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut queue: ReadyQueue<PreparedWallet> = ReadyQueue::new(PhaseBarrier::closed());
    let mut worker_set: tokio::task::JoinSet<(Address, MintResult)> = tokio::task::JoinSet::new();
    // Phase 2.5: in engine mode the dispatcher collects prepared wallets
    // instead of spawning legacy workers; the engine runs one pass below.
    let mut engine_wallets: Vec<PreparedWallet> = Vec::new();
    let mut late_set: tokio::task::JoinSet<LateUpdate> = tokio::task::JoinSet::new();
    let mut results: Vec<MintResult> = Vec::new();
    let mut fees: Option<Arc<FeeContext>> = None;
    let mut mint_started_at = std::time::Instant::now();
    let mut spawned_workers = 0usize;
    let mut prep_failures = [0usize; 4];
    let mut prefetch_launched: std::collections::HashSet<Address> =
        std::collections::HashSet::new();
    let mut nonce_refreshed = false;
    let mut sessions_refreshed = false;
    // Scaled to the wallet count: re-authenticating 206 wallets six at a
    // time takes about ninety seconds, and it has to be finished before the
    // pre-fetch starts using those sessions.
    let session_refresh_lead = session_refresh_lead_secs(signers.len(), auth_concurrency);
    let mut logged_chain_lag = false;
    // >0 while we deliberately hold fire past the wall-clock open so the
    // first tx lands in the first block whose timestamp is past startTime.
    let mut chain_lag_delay: i64 = 0;
    let mut last_printed = -1i64;
    let mut auth_cache_dirty = false;
    let mut auth_cache_flushed = false;
    let mut stop_handled = false;
    let should_prefetch = stage_type_owned != "PUBLIC_SALE" || use_gql;
    // The PUBLIC_SALE local build (SeaDrop mintPublic) gates execution on
    // block.timestamp, so its fire moment must follow the chain clock.
    let timestamp_gated_local_build = !should_prefetch;
    // Absolute deadline, not a per-iteration `sleep`: a steady stream of
    // preparation results must never postpone the phase-open check.
    let mut next_tick = tokio::time::Instant::now();

    if let Some(start_ts) = stage_start_ts {
        if start_ts > chrono::Utc::now().timestamp() {
            let open_at = chrono::DateTime::from_timestamp(start_ts, 0)
                .map(|d| d.format("%H:%M:%S UTC").to_string())
                .unwrap_or_else(|| start_ts.to_string());
            report_phase(
                reporter.as_ref(),
                "wait",
                format!("Waiting for phase open at {open_at}…"),
            );
            log_always(
                reporter.as_ref(),
                format!("\nWaiting for phase open (wall clock) at {open_at} (unix={start_ts})"),
            );
        }
    }

    loop {
        let stop = cancelled(&cancel);
        if stop && !stop_handled {
            stop_handled = true;
            // Queued preparation exits on its own; nothing new may be sent.
            late_set.abort_all();
            for w in queue.take_held() {
                report_wallet(
                    reporter.as_ref(),
                    &w.address,
                    Some(WalletStatus::Cancelled),
                    Some("stopped before phase open".into()),
                    None,
                    None,
                );
                results.push(mint_result_msg(
                    w.address,
                    WalletStatus::Cancelled,
                    "stopped before phase open".into(),
                ));
            }
            report_phase(
                reporter.as_ref(),
                "wait",
                "Stopping — finishing active work…",
            );
            log_always(
                reporter.as_ref(),
                "Stop requested — no new work will start; waiting for in-flight requests",
            );
        }
        if prepare_set.is_empty() && !auth_cache_flushed {
            auth_cache_flushed = true;
            if auth_cache_dirty {
                if let Err(e) = auth_cache.flush() {
                    log_always(
                        reporter.as_ref(),
                        format!("WARN: auth cache flush failed: {e}"),
                    );
                }
            }
        }
        if prepare_set.is_empty() && worker_set.is_empty() && (stop || queue.is_open()) {
            break;
        }
        // Preparation is over and nothing survived it. Waiting out a schedule
        // that no wallet can act on would hold the mint lock for nothing.
        if prepare_set.is_empty()
            && worker_set.is_empty()
            && !queue.is_open()
            && queue.held().is_empty()
        {
            break;
        }

        // Poll fast near open so the barrier does not overshoot by hundreds of ms.
        // The countdown target includes `chain_lag_delay` on timestamp-gated
        // local builds — without it the loop would busy-spin (tick 0ms) through
        // the whole hold after the raw wall-clock open passed.
        let tick_ms: u64 = if stop || queue.is_open() {
            500
        } else {
            match stage_start_ts {
                None => 0,
                Some(ts) => {
                    let left = ts + chain_lag_delay - chrono::Utc::now().timestamp();
                    if left <= 0 {
                        0
                    } else if left <= 2 {
                        25
                    } else if left <= 10 {
                        50
                    } else {
                        200
                    }
                }
            }
        };

        tokio::select! {
            biased;

            Some(joined) = prepare_set.join_next(), if !prepare_set.is_empty() => {
                match joined {
                    Ok(outcome) => {
                        if let Some(token) = outcome.fresh_token {
                            auth_cache.save(&format!("{:?}", outcome.address), actual_chain_id, &token);
                            auth_cache_dirty = true;
                        }
                        match outcome.result {
                            PrepareResult::Ready(w) => {
                                let w = *w;
                                // Re-read: Stop may have arrived while this
                                // select was awaiting. The worker also checks
                                // it, but a wallet must not be dispatched at all.
                                if cancelled(&cancel) {
                                    report_wallet(
                                        reporter.as_ref(),
                                        &w.address,
                                        Some(WalletStatus::Cancelled),
                                        Some("stopped before phase open".into()),
                                        None,
                                        None,
                                    );
                                    results.push(mint_result_msg(
                                        w.address,
                                        WalletStatus::Cancelled,
                                        "stopped before phase open".into(),
                                    ));
                                } else if queue.is_open() {
                                    // Ready after the phase opened — fire at once.
                                    let fc = fees
                                        .clone()
                                        .expect("phase barrier open implies fees resolved");
                                    if engine_mode {
                                        // Phase 2.5: hold for the single
                                        // engine pass after the dispatcher.
                                        engine_wallets.push(w);
                                        spawned_workers += 1;
                                    } else {
                                        spawn_worker(&mut worker_set, &shared, w, &fc, &fb_pieces);
                                        spawned_workers += 1;
                                    }
                                } else {
                                    // Ready inside the pre-fetch window: this wallet
                                    // missed the batch launch, give it its own.
                                    let mut w = w;
                                    if should_prefetch
                                        && within_lead_window(
                                            stage_start_ts,
                                            chrono::Utc::now().timestamp(),
                                            PREFETCH_LEAD_SECS,
                                        )
                                        && prefetch_launched.insert(w.address)
                                    {
                                        w.prefetch = Some(launch_prefetch(&shared, &w));
                                    }
                                    queue.admit(w);
                                }
                            }
                            PrepareResult::Failed { stage, result } => {
                                prep_failures[stage.idx()] += 1;
                                results.push(result);
                            }
                            PrepareResult::Cancelled { result } => {
                                results.push(result);
                            }
                        }
                    }
                    Err(e) => log_always(reporter.as_ref(), format!("Prepare task failed: {}", e)),
                }
            }

            Some(joined) = worker_set.join_next(), if !worker_set.is_empty() => {
                match joined {
                    Ok((_addr, result)) => {
                        report_wallet(
                            reporter.as_ref(),
                            &result.address,
                            Some(result.status),
                            Some(format!("gas={:?}", result.gas_used)),
                            result.tx_hash,
                            result.error.clone(),
                        );
                        results.push(result);
                    }
                    Err(e) => log_always(reporter.as_ref(), format!("Task panicked: {}", e)),
                }
            }

            Some(joined) = late_set.join_next(), if !late_set.is_empty() => {
                if let Ok(update) = joined {
                    // A re-issued token belongs in the cache too, so the next run
                    // starts from a live one instead of repeating this refresh.
                    if let LateUpdate::Session(addr, _, token) = &update {
                        auth_cache.save(&format!("{addr:?}"), actual_chain_id, token);
                        auth_cache_dirty = true;
                    }
                    apply_late_update(&mut queue, update);
                }
            }

            _ = tokio::time::sleep_until(next_tick) => {
                next_tick =
                    tokio::time::Instant::now() + std::time::Duration::from_millis(tick_ms);
                // Re-read Stop: it may have arrived while this select awaited,
                // and the phase must not open after a cancel.
                if cancelled(&cancel) || queue.is_open() {
                    continue;
                }
                let now_ts = chrono::Utc::now().timestamp();
                // Countdown until the *fire* moment: the scheduled start plus
                // the chain-clock hold on timestamp-gated local builds.
                let left = stage_start_ts
                    .map(|ts| ts + chain_lag_delay - now_ts)
                    .unwrap_or(0);
                if left > 0 {
                    if left != last_printed {
                        // Banner every tick — it replaces its text, so it costs
                        // nothing and keeps the countdown live on screen.
                        let h = left / 3600;
                        let m = (left % 3600) / 60;
                        let s = left % 60;
                        let pretty = if h > 0 {
                            format!("Phase opens in {h}h {m:02}m {s:02}s")
                        } else if m > 0 {
                            format!("Phase opens in {m}m {s:02}s")
                        } else {
                            format!("Phase opens in {s}s")
                        };
                        report_phase_silent(reporter.as_ref(), "wait", pretty.clone());
                        // The log only gets it when it matters — see
                        // `countdown_should_log`.
                        if countdown_should_log(left) {
                            log_always(reporter.as_ref(), pretty);
                        }
                        last_printed = left;
                    }

                    // One-shot chain-clock probe at T-5s. On timestamp-gated
                    // local builds (SeaDrop mintPublic) the contract gates on
                    // block.timestamp, not wall clock: hold fire until the
                    // chain clock is ~1s from the stage start so the first tx
                    // does not land in a block that is still early (computersrh
                    // 2026-10-15: chain clock lagged wall by ~25s, the early
                    // tx reverted and the whole run died in 361ms).
                    if !logged_chain_lag && left <= 5 {
                        logged_chain_lag = true;
                        let start_ts = stage_start_ts.unwrap_or(0);
                        if let Ok(chain_ts) = shared.rpc.block_timestamp().await {
                            let now_wall = chrono::Utc::now().timestamp();
                            let lag = now_wall.saturating_sub(chain_ts as i64);
                            let chain_left = start_ts - chain_ts as i64;
                            if timestamp_gated_local_build {
                                chain_lag_delay =
                                    chain_lag_fire_delay(chain_ts, stage_start_ts, true);
                                if chain_lag_delay > 0 {
                                    log_always(
                                        reporter.as_ref(),
                                        format!(
                                            "Note: chain block.timestamp is {chain_left}s behind open \
                                             (wall-vs-chain lag {lag}s) — holding fire {chain_lag_delay}s \
                                             so the tx lands in the first block past startTime"
                                        ),
                                    );
                                }
                            } else if chain_left > 0 {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "Note: chain block.timestamp still {chain_left}s behind open — \
                                         not a timestamp-gated local build, firing on wall clock"
                                    ),
                                );
                            }
                        }
                    }

                    // Before the pre-fetch, not after: the pre-fetch uses these
                    // sessions, and a 401 there is unrecoverable — it cannot
                    // re-authenticate, it can only spin until it gives up.
                    if !sessions_refreshed && left <= session_refresh_lead {
                        sessions_refreshed = true;
                        let start_ts = stage_start_ts.unwrap_or(0);
                        let stale: Vec<Address> = queue
                            .held()
                            .iter()
                            .filter(|w| {
                                needs_session_refresh(
                                    crate::auth_cache::token_expires_at(&w.session.access_token),
                                    w.prepared_at,
                                    start_ts,
                                    AUTH_REFRESH_MARGIN_SECS,
                                )
                            })
                            .map(|w| w.address)
                            .collect();
                        if stale.is_empty() {
                            log_always(
                                reporter.as_ref(),
                                format!(
                                    "\n  Sessions still valid past the open — no refresh needed ({left}s before open)"
                                ),
                            );
                        } else {
                            log_always(
                                reporter.as_ref(),
                                format!(
                                    "\n  Refreshing {} OpenSea session(s) that expire before the open ({left}s before open)...",
                                    stale.len()
                                ),
                            );
                            for i in 0..queue.held().len() {
                                let w = &queue.held()[i];
                                if stale.contains(&w.address) {
                                    launch_session_refresh(&mut late_set, &shared, w);
                                }
                            }
                        }
                    }

                    if should_prefetch && left <= PREFETCH_LEAD_SECS {
                        let pending = queue
                            .held()
                            .iter()
                            .filter(|w| !prefetch_launched.contains(&w.address))
                            .count();
                        if pending > 0 {
                            log_always(
                                reporter.as_ref(),
                                format!(
                                    "\n  Pre-fetching calldata for {pending} wallet(s) ({left}s before open)...",
                                ),
                            );
                            for w in queue.held_mut().iter_mut() {
                                if !prefetch_launched.insert(w.address) {
                                    continue;
                                }
                                w.prefetch = Some(launch_prefetch(&shared, w));
                            }
                        }
                    }

                    if !nonce_refreshed && left <= NONCE_REFRESH_LEAD_SECS {
                        nonce_refreshed = true;
                        log_always(
                            reporter.as_ref(),
                            format!("\n  Refreshing nonces ({left}s before open)..."),
                        );
                        let addrs: Vec<Address> =
                            queue.held().iter().map(|w| w.address).collect();
                        for addr in addrs {
                            launch_nonce_refresh(&mut late_set, &shared, addr);
                        }
                    }
                    continue;
                }

                // ---- Phase open ------------------------------------------
                if let Some(ts) = stage_start_ts {
                    let fire_lag_ms =
                        fire_lag_ms_from_clock(ts, chrono::Utc::now().timestamp_millis());
                    let aligned = if chain_lag_delay > 0 {
                        format!(" (chain-clock aligned: +{chain_lag_delay}s)")
                    } else {
                        String::new()
                    };
                    log_always(
                        reporter.as_ref(),
                        format!(
                            "Phase is open! (wall clock, fire lag ~{fire_lag_ms}ms after start_ts){aligned}"
                        ),
                    );
                }
                // LIVE always fixed-gas (see worker). Dry-run may still estimate.
                if !dry_run {
                    log_always(
                        reporter.as_ref(),
                        "Live mint: fixed gas on open (no eth_estimateGas) — fast path",
                    );
                }

                // Collect the nonce refreshes launched 2s ago; they are a single
                // RPC round-trip and are normally long done. Calldata is not
                // waited on here — it rides into the worker on its own channel,
                // so this is a floor of a few milliseconds, not the 800ms the
                // pre-fetch used to (pointlessly) cost every run.
                let join_deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(250);
                while !late_set.is_empty() {
                    let left_ms = join_deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .as_millis() as u64;
                    if left_ms == 0 {
                        late_set.abort_all();
                        break;
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_millis(left_ms),
                        late_set.join_next(),
                    )
                    .await
                    {
                        Ok(Some(Ok(update))) => apply_late_update(&mut queue, update),
                        Ok(Some(Err(_))) => {}
                        Ok(None) => break,
                        Err(_) => {
                            late_set.abort_all();
                            break;
                        }
                    }
                }

                let (base_fee, network_priority) = shared
                    .rpc
                    .fee_history()
                    .await
                    .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
                let (max_fee, max_priority_fee) =
                    gas::calculate_fees(&gas_params, base_fee, network_priority).unwrap_or((
                        base_fee * U256::from(2u64) + network_priority,
                        network_priority,
                    ));
                mint_started_at = std::time::Instant::now();
                let fc = Arc::new(FeeContext {
                    max_fee,
                    max_priority_fee,
                    mint_started_at,
                });
                fees = Some(fc.clone());

                report_phase(reporter.as_ref(), "fire", "Phase open — sending mints now…");
                let released = queue.open();
                let n_released = released.len();
                for w in released {
                    if engine_mode {
                        engine_wallets.push(w);
                        spawned_workers += 1;
                    } else {
                        spawn_worker(&mut worker_set, &shared, w, &fc, &fb_pieces);
                        spawned_workers += 1;
                    }
                }
                let still_preparing = prepare_set.len();
                log_always(
                    reporter.as_ref(),
                    format!(
                        "Phase open — started {n_released} worker(s); {still_preparing} wallet(s) still preparing"
                    ),
                );
                report_phase(
                    reporter.as_ref(),
                    "confirm",
                    format!("Waiting for confirmations ({n_released} wallet(s))…"),
                );
            }
        }
    }

    if spawned_workers == 0 {
        if cancelled(&cancel) {
            bail!("Mint cancelled during wallet preparation");
        }
        bail!(
            "No wallets ready to mint ({})",
            prep_failure_summary(prep_failures)
        );
    }
    log_always(
        reporter.as_ref(),
        format!("Mint dispatch complete: {spawned_workers} worker(s) ran"),
    );

    // ── Phase 2.5: strategy-engine pass over the collected wallets ─────────
    //
    // Calldata comes from the exact same sources as the legacy worker
    // (prefetch receiver → PUBLIC_SALE local build → GQL fetch), so intent
    // parity is structural. The engine then owns validation/sim/nonce/sign/
    // fanout/receipt within the effective caps.
    if engine_mode {
        use crate::strategy::TxStrategy;
        use crate::strategy::wiring::RunCapsOverride;

        let mut intents: Vec<crate::strategy::TxIntent> = Vec::new();
        let mut signers_for_engine: Vec<Signer> = Vec::new();
        for w in engine_wallets {
            if cancelled(&cancel) {
                results.push(mint_result_msg(
                    w.address,
                    WalletStatus::Cancelled,
                    "cancelled before engine pass".into(),
                ));
                continue;
            }
            // 1) pre-fetch handoff (same wait as the worker).
            let mut cached: Option<CalldataTx> = None;
            if let Some(rx) = w.prefetch {
                if let Ok(Ok(Some(tx))) = tokio::time::timeout(
                    std::time::Duration::from_millis(PREFETCH_WAIT_MS),
                    rx,
                )
                .await
                {
                    cached = Some(tx);
                }
            }
            // 2/3) same builders as the worker: local build for public sale
            // without GQL, otherwise GQL with re-auth.
            let calldata_tx = match cached {
                Some(tx) => Ok(tx),
                None if shared.stage_type == "PUBLIC_SALE" && !shared.use_gql => {
                    let addr_str = format!("{:?}", w.address);
                    let tx_data = opensea::build_public_mint_tx(
                        &shared.nft_contract,
                        w.quantity,
                        shared.price_wei,
                        shared.seadrop_address.as_deref(),
                        shared.fee_recipient.as_deref(),
                        Some(&addr_str),
                    );
                    let local_built: anyhow::Result<CalldataTx> = match tx_data {
                        Ok(tx_data) => {
                            let to_a: alloy_primitives::Address = tx_data
                                .get("to")
                                .and_then(|v| v.as_str())
                                .unwrap_or(DEFAULT_SEADROP_ADDRESS)
                                .parse()
                                .unwrap_or_else(|_| {
                                    DEFAULT_SEADROP_ADDRESS.parse().unwrap_or_default()
                                });
                            let val = tx_data
                                .get("value")
                                .and_then(|v| v.as_str())
                                .and_then(parse_hex_u256)
                                .unwrap_or(shared.price_wei * U256::from(w.quantity.max(1)));
                            let data_hex =
                                tx_data.get("data").and_then(|v| v.as_str()).unwrap_or("");
                            parse_tx_calldata_hex(data_hex)
                                .map_err(|e| anyhow::anyhow!("invalid calldata: {e}"))
                                .map(|cd| (to_a, val, cd))
                        }
                        Err(e) => Err(e),
                    };
                    // Local build failure falls back to GQL, same as the
                    // legacy worker.
                    match local_built {
                        Ok(triple) => Ok(triple),
                        Err(e) => {
                            log_always(
                                reporter.as_ref(),
                                format!(
                                    "[{}] LOCAL BUILD FAILED: {e}, falling back to GQL",
                                    sign::shorten_address(&w.address)
                                ),
                            );
                            let mut session = Some(w.session.clone());
                            let proxy_url = w.proxy_url.clone();
                            fetch_calldata_reauth(
                                reporter.as_ref(),
                                &mut session,
                                &w.signer,
                                shared.chain_id,
                                proxy_url.as_deref(),
                                &shared.slug,
                                &w.address,
                                &shared.nft_contract,
                                &shared.chain,
                                &shared.stage_token_id,
                                w.quantity,
                                &shared.payment_asset,
                                &(shared.price_wei * U256::from(w.quantity.max(1))),
                                &std::time::Instant::now(),
                                1,
                                shared.quiet,
                            )
                            .await
                        }
                    }
                }
                None => {
                    let mut session = Some(w.session.clone());
                    let proxy_url = w.proxy_url.clone();
                    fetch_calldata_reauth(
                        reporter.as_ref(),
                        &mut session,
                        &w.signer,
                        shared.chain_id,
                        proxy_url.as_deref(),
                        &shared.slug,
                        &w.address,
                        &shared.nft_contract,
                        &shared.chain,
                        &shared.stage_token_id,
                        w.quantity,
                        &shared.payment_asset,
                        &(shared.price_wei * U256::from(w.quantity.max(1))),
                        &std::time::Instant::now(),
                        1,
                        shared.quiet,
                    )
                    .await
                }
            };
            let (to, value, data) = match calldata_tx {
                Ok(triple) => triple,
                Err(e) => {
                    let msg = crate::safe_truncate(&e.to_string(), 200).to_string();
                    report_wallet(
                        reporter.as_ref(),
                        &w.address,
                        Some(WalletStatus::Failed),
                        None,
                        None,
                        Some(msg.clone()),
                    );
                    results.push(mint_result_msg(w.address, WalletStatus::Failed, msg));
                    continue;
                }
            };
            signers_for_engine.push(w.signer);
            intents.push(crate::strategy::wiring::opensea_intent(
                w.address,
                shared.chain_id,
                to,
                value,
                data,
                w.quantity,
            ));
        }

        if !intents.is_empty() {
            let run_overrides = RunCapsOverride {
                max_fee_gwei: None,
                max_priority_fee_gwei: opts.priority_fee_gwei.clone(),
                max_value_eth: None,
                gas_limit: shared.fixed_gas_limit,
            };
            let caps = match crate::strategy::wiring::effective_caps(&strategy_settings, &run_overrides) {
                Ok(c) => c,
                Err(e) => bail!("strategy caps: {e:#}"),
            };
            let run_id = format!(
                "opensea-strategy-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0)
            );
            let engine_results = if dry_run {
                let transport = crate::strategy::RpcTransport::new(&shared.rpc);
                crate::strategy::wiring::dry_run_intents(&transport, &intents).await
            } else {
                match crate::strategy::wiring::run_strategy_rpc(
                    &shared.rpc,
                    &signers_for_engine,
                    &run_id,
                    "opensea",
                    TxStrategy::Standard,
                    caps,
                    crate::strategy::SimulationPolicy::Off,
                    intents,
                    cancel.clone(),
                    notify.clone(),
                )
                .await
                {
                    Ok(rows) => rows,
                    Err(e) => bail!("strategy engine: {e:#}"),
                }
            };
            for r in engine_results {
                report_wallet(
                    reporter.as_ref(),
                    &r.address,
                    Some(r.status),
                    r.tx_hash.map(|h| format!("{h:?}")),
                    r.tx_hash,
                    r.error.clone(),
                );
                results.push(r);
            }
        }
    }

    // Flashbots coordinator: sim or send bundle, then receipt poll for pending pieces.
    if use_flashbots {
        let pieces = fb_pieces.lock().map(|g| g.clone()).unwrap_or_default();
        if pieces.is_empty() {
            log_always(
                reporter.as_ref(),
                "Flashbots: no signed pieces (all prep/sim failed)".to_string(),
            );
        } else {
            let fb_cfg = FlashbotsConfig::from_env(env);
            match FlashbotsClient::new(fb_cfg, actual_chain_id) {
                Ok(client) => {
                    let auth = &signers[0];
                    let current = rpc.block_number().await.unwrap_or(0);
                    if dry_run {
                        let target = current.saturating_add(1);
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "Flashbots eth_callBundle: {} tx(s) @ block {}",
                                pieces.len(),
                                target
                            ),
                        );
                        match client.call_bundle(auth, &pieces, target).await {
                            Ok(res) => {
                                let errs = flashbots::call_bundle_errors(&res);
                                log_always(reporter.as_ref(), format!("callBundle result: {res}"));
                                for (i, p) in pieces.iter().enumerate() {
                                    if let Some(Some(err)) = errs.get(i) {
                                        if let Some(r) =
                                            results.iter_mut().find(|r| r.address == p.from)
                                        {
                                            r.status = WalletStatus::Failed;
                                            r.error = Some(format!("callBundle: {err}"));
                                        }
                                    } else if let Some(r) =
                                        results.iter_mut().find(|r| r.address == p.from)
                                    {
                                        r.status = WalletStatus::DryRunOk;
                                        r.error =
                                            Some("sim OK (callBundle) — not submitted".into());
                                    }
                                }
                            }
                            Err(e) => {
                                log_always(reporter.as_ref(), format!("callBundle failed: {e}"));
                                for r in results.iter_mut() {
                                    if r.error.as_deref() == Some("__flashbots_dry__") {
                                        r.status = WalletStatus::Failed;
                                        r.error = Some(format!("sim FAIL (callBundle): {e}"));
                                    }
                                }
                            }
                        }
                    } else {
                        log_always(
                            reporter.as_ref(),
                            format!(
                                "Flashbots eth_sendBundle: {} tx(s) from block {}",
                                pieces.len(),
                                current
                            ),
                        );
                        match client
                            .send_bundle_window(auth, &pieces, current, cancel.clone())
                            .await
                        {
                            Ok(sub) => {
                                log_always(
                                    reporter.as_ref(),
                                    format!(
                                        "submitted targets={:?} hash={:?}",
                                        sub.target_blocks, sub.bundle_hash
                                    ),
                                );
                                for r in results.iter_mut() {
                                    if r.error.as_deref() == Some("__flashbots_pending__") {
                                        r.error = Some("submitted — waiting inclusion".into());
                                    }
                                }
                            }
                            Err(e) => {
                                log_always(reporter.as_ref(), format!("sendBundle failed: {e}"));
                                for r in results.iter_mut() {
                                    if r.error.as_deref() == Some("__flashbots_pending__") {
                                        r.status = WalletStatus::Failed;
                                        r.error = Some(format!("submit FAIL: {e}"));
                                    }
                                }
                            }
                        }
                        // Receipt poll for pending bundle wallets
                        for p in &pieces {
                            if cancelled(&cancel) {
                                break;
                            }
                            let Some(r) = results.iter_mut().find(|r| r.address == p.from) else {
                                continue;
                            };
                            if r.status == WalletStatus::Failed
                                && r.error
                                    .as_ref()
                                    .map(|e| e.starts_with("submit FAIL"))
                                    .unwrap_or(false)
                            {
                                continue;
                            }
                            if r.error.as_deref() != Some("__flashbots_pending__")
                                && r.error.as_deref() != Some("submitted — waiting inclusion")
                                && r.status != WalletStatus::Sent
                            {
                                continue;
                            }
                            match rpc.wait_for_receipt(&p.tx_hash, 90).await {
                                Ok(receipt) => {
                                    let info = rpc::parse_receipt(&receipt);
                                    if info.success {
                                        r.status = WalletStatus::Confirmed;
                                        r.gas_used = Some(info.gas_used);
                                        r.block_number = Some(info.block_number);
                                        r.tx_hash = Some(p.tx_hash);
                                        r.error = Some("confirmed".into());
                                        maybe_beep(beep, &first_confirm);
                                        let detail =
                                            format!("confirmed block={}", info.block_number);
                                        // Publish the confirm before forwarding:
                                        // this loop is serial, so one slow
                                        // transfer would otherwise hold back the
                                        // receipt polling of every other piece.
                                        report_wallet(
                                            reporter.as_ref(),
                                            &p.from,
                                            Some(WalletStatus::Confirmed),
                                            Some(detail.clone()),
                                            Some(p.tx_hash),
                                            None,
                                        );
                                        if let (Some(dest), Some(fc)) =
                                            (shared.forward_to, fees.as_ref())
                                        {
                                            if let Some(signer) =
                                                signers.iter().find(|s| s.address() == p.from)
                                            {
                                                let fwd = maybe_forward_after_confirm(
                                                    &rpc,
                                                    signer,
                                                    &shared.nft_contract,
                                                    dest,
                                                    &receipt,
                                                    actual_chain_id,
                                                    fc.max_fee,
                                                    fc.max_priority_fee,
                                                    dry_run,
                                                    reporter.as_ref(),
                                                )
                                                .await;
                                                report_wallet(
                                                    reporter.as_ref(),
                                                    &p.from,
                                                    Some(WalletStatus::Confirmed),
                                                    Some(format!("{detail} · {fwd}")),
                                                    Some(p.tx_hash),
                                                    None,
                                                );
                                            }
                                        }
                                    } else {
                                        r.status = WalletStatus::Failed;
                                        r.error = Some("included but reverted".into());
                                        r.tx_hash = Some(p.tx_hash);
                                    }
                                }
                                Err(e) => {
                                    r.status = WalletStatus::Sent;
                                    r.error = Some(format!("submitted — not included ({e})"));
                                    r.tx_hash = Some(p.tx_hash);
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    log_always(reporter.as_ref(), format!("Flashbots client error: {e}"));
                    for r in results.iter_mut() {
                        if matches!(
                            r.error.as_deref(),
                            Some("__flashbots_pending__") | Some("__flashbots_dry__")
                        ) {
                            r.status = WalletStatus::Failed;
                            r.error = Some(format!("flashbots: {e}"));
                        }
                    }
                }
            }
        }
        // Strip internal markers
        for r in results.iter_mut() {
            if matches!(
                r.error.as_deref(),
                Some("__flashbots_pending__") | Some("__flashbots_dry__")
            ) {
                r.error = None;
            }
        }
    }

    let elapsed = mint_started_at.elapsed().as_millis() as u64;
    // Success only after on-chain confirm (or dry-run OK). SENT is not enough.
    let confirmed = results
        .iter()
        .filter(|r| matches!(r.status, WalletStatus::Confirmed | WalletStatus::DryRunOk))
        .count();
    let failed = results
        .iter()
        .filter(|r| matches!(r.status, WalletStatus::Failed))
        .count();
    report_phase(
        reporter.as_ref(),
        "done",
        format!("Done: {confirmed} ok · {failed} fail · {elapsed}ms"),
    );
    let total = results.len();
    log_always(
        reporter.as_ref(),
        format!(
            "Done: {}/{} ok, {} failed, total={}ms",
            confirmed, total, failed, elapsed
        ),
    );
    if let Some(ref p) = _mint_log_path {
        log_always(reporter.as_ref(), format!("Log file: {p}"));
    }

    let mut export_json = None;
    let mut export_csv = None;
    if do_export {
        let run = export::MintRunExport {
            slug: info.slug.clone(),
            chain: info.chain.clone(),
            phase: stage_type_owned.clone(),
            started_at: chrono::Utc::now().to_rfc3339(),
            elapsed_ms: elapsed,
            quiet,
            skip_preflight,
            dry_run,
            wallets: results
                .iter()
                .map(|w| {
                    export::wallet_row(
                        w.address,
                        w.status,
                        w.tx_hash,
                        w.gas_used,
                        w.block_number,
                        w.error.clone(),
                        None,
                    )
                })
                .collect(),
            confirmed,
            failed,
            total,
        };
        match export::write_mint_results(&run) {
            Ok((json_p, csv_p)) => {
                export_json = Some(export::path_display(&json_p));
                export_csv = Some(export::path_display(&csv_p));
                log_always(
                    reporter.as_ref(),
                    format!(
                        "Results exported: {} | {}",
                        export_json.as_deref().unwrap_or("-"),
                        export_csv.as_deref().unwrap_or("-")
                    ),
                );
            }
            Err(e) => log_always(reporter.as_ref(), format!("Export failed: {}", e)),
        }

        // Structured run metrics (plan #9): wallet outcomes + failure histogram
        // + total elapsed, assembled from the finished run. Per-phase spans and
        // precise t0 are a follow-up (they require threading the collector
        // through the mint loop); this keeps the hot path untouched.
        let collector = crate::metrics::MetricsCollector::new(
            "opensea",
            info.slug.clone(),
            info.chain.clone(),
            dry_run,
            Some(stage_type_owned.clone()),
        );
        for w in &results {
            let mut wm = crate::metrics::WalletMetrics::new(format!("{:?}", w.address));
            wm.status = w.status.to_string();
            wm.tx_hash = w
                .tx_hash
                .map(|h| format!("0x{}", hex::encode(h.as_slice())));
            wm.gas_used = w.gas_used;
            // MintResult does not carry the broadcast count, but a tx hash
            // proves at least one send happened — the old `0` for a SENT /
            // REVERTED wallet was actively misleading (computersrh run JSON).
            wm.send_attempts = u32::from(w.tx_hash.is_some());
            if let Some(err) = w.error.clone() {
                wm = wm.with_error(err);
            }
            collector.upsert_wallet(wm);
        }
        let mut metrics = collector.finish();
        metrics.summary.elapsed_ms = elapsed; // authoritative run duration
        metrics.spans.done_ms = Some(elapsed);
        match export::write_run_metrics(&metrics) {
            Ok(p) => log_always(
                reporter.as_ref(),
                format!("Metrics: {}", export::path_display(&p)),
            ),
            Err(e) => log_always(reporter.as_ref(), format!("Metrics write failed: {}", e)),
        }
    }

    let wallets: Vec<crate::api::SweepResultRow> = results
        .iter()
        .map(|r| crate::api::SweepResultRow {
            address: format!("{:?}", r.address),
            status: r.status.to_string(),
            tx_hash: r
                .tx_hash
                .map(|h| format!("0x{}", hex::encode(h.as_slice()))),
            gas_used: r.gas_used,
            block_number: r.block_number,
            error: r.error.clone(),
        })
        .collect();

    Ok(MintRunSummary {
        slug: info.slug,
        chain: info.chain,
        phase: stage_type_owned,
        dry_run,
        elapsed_ms: elapsed,
        results,
        confirmed,
        failed,
        export_json,
        export_csv,
        wallets,
        nft_contract: {
            let c = shared.nft_contract.trim();
            if c.is_empty() || c.chars().all(|ch| ch == '0' || ch == 'x' || ch == 'X') {
                None
            } else {
                Some(shared.nft_contract.clone())
            }
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{
        acquire_permit, balance_deficit, chain_lag_fire_delay, classify_mint_error,
        countdown_should_log, enrich_mint_rpc_error, estimate_fail_policy, fire_lag_ms_from_clock,
        format_not_active, gql_calldata_retry, gql_message, in_phase_open_lag_window,
        in_revert_retry_window, millis_until_phase_open, needs_session_refresh, parse_not_active,
        parse_tx_calldata_hex, phase_is_open, prefetch_err_class, prefetch_expired,
        prep_failure_summary, resolve_mint_gas_limit, resolve_opts_gas_limit,
        resolve_wallet_quantity, retry_after_ms, revert_retry_wait_secs,
        session_refresh_lead_secs, throttle_backoff_ms, within_lead_window, NotActiveInfo,
        PhaseBarrier, PrefetchGate, PrepareStage, ReadyQueue, CHAIN_LAG_DELAY_CAP_SECS,
        MAX_REVERT_RETRIES, NONCE_REFRESH_LEAD_SECS, NOT_ACTIVE_CHAIN_WAIT_MAX_SECS,
        PHASE_OPEN_LAG_WINDOW_SECS, PREFETCH_HANDOFF_SECS, PREFETCH_LEAD_SECS,
        REVERT_RETRY_MAX_SLEEP_SECS, REVERT_RETRY_WINDOW_SECS, WORKER_RETRY_AFTER_MAX_MS,
    };
    use alloy_primitives::U256;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn phase_barrier_releases_all_ready_wallets_and_late_arrivals() {
        let barrier = PhaseBarrier::closed();
        let mut ready = tokio::task::JoinSet::new();
        for _ in 0..200 {
            let barrier = barrier.clone();
            ready.spawn(async move { barrier.wait(&None).await });
        }
        tokio::task::yield_now().await;
        assert!(!barrier.is_open());
        barrier.open();
        while let Some(result) = ready.join_next().await {
            assert!(result.unwrap());
        }
        assert!(barrier.wait(&None).await, "late wallet must not wait");
    }

    #[tokio::test]
    async fn phase_barrier_honors_stop_while_waiting() {
        let barrier = PhaseBarrier::closed();
        let cancel = Some(Arc::new(AtomicBool::new(true)));
        assert!(!barrier.wait(&cancel).await);
    }

    #[test]
    fn engine_mode_defaults_to_legacy_and_rejects_unsupported_before_auth() {
        use super::engine_mode_from_opts;
        use crate::strategy::TxStrategy;

        // Absent / legacy → legacy path, whatever the other options say.
        assert!(!engine_mode_from_opts(None, None, true, true).unwrap());
        assert!(!engine_mode_from_opts(Some("legacy"), None, true, true).unwrap());
        // Unknown spelling is a validation error, never a silent legacy.
        assert!(engine_mode_from_opts(Some("turbo"), None, false, false).is_err());
        // Supported: strategy + standard, nothing exotic.
        assert!(engine_mode_from_opts(Some("strategy"), None, false, false).unwrap());
        assert!(
            engine_mode_from_opts(Some("strategy"), Some(&TxStrategy::Standard), false, false)
                .unwrap()
        );
        // Unsupported combos fail closed with a legacy pointer.
        let err = engine_mode_from_opts(Some("strategy"), None, true, false).unwrap_err();
        assert!(err.to_string().contains("legacy"));
        let err = engine_mode_from_opts(Some("strategy"), None, false, true).unwrap_err();
        assert!(err.to_string().contains("legacy"));
        let err = engine_mode_from_opts(
            Some("strategy"),
            Some(&TxStrategy::Spam {
                pre_start_sec: 0,
                delay_ms: 100,
                max_attempts_per_wallet: 2,
                max_total_txs: 4,
                mainnet_override: None,
            }),
            false,
            false,
        )
        .unwrap_err();
        assert!(err.to_string().contains("legacy"));
    }

    // ---- dispatcher: hold until open, then one path to the worker --------

    /// 200 wallets finish preparing at their own pace. None may be dispatched
    /// while the phase is closed; all of them go at open; a wallet that
    /// becomes ready afterwards is not held for anyone.
    #[tokio::test]
    async fn dispatcher_holds_workers_until_open_then_releases_all() {
        let mut queue: ReadyQueue<u32> = ReadyQueue::new(PhaseBarrier::closed());
        let mut prepare = tokio::task::JoinSet::new();
        for i in 0..200u32 {
            prepare.spawn(async move {
                // Uneven completion: wallet 0 is ready long before wallet 199.
                for _ in 0..(i % 7) {
                    tokio::task::yield_now().await;
                }
                i
            });
        }

        let mut started: Vec<u32> = Vec::new();
        while let Some(joined) = prepare.join_next().await {
            if let Some(w) = queue.admit(joined.unwrap()) {
                started.push(w);
            }
        }
        assert!(
            started.is_empty(),
            "no worker may start before the phase opens"
        );
        assert_eq!(queue.held().len(), 200);

        started.extend(queue.open());
        started.sort_unstable();
        assert_eq!(started.len(), 200, "every ready wallet starts at open");
        assert_eq!(started[0], 0);
        assert_eq!(started[199], 199);

        let late = queue
            .admit(999)
            .expect("a wallet ready after open must dispatch immediately");
        assert_eq!(late, 999);
        assert!(queue.held().is_empty());
    }

    /// Phase already open (no start_ts): the first wallet to finish preparing
    /// fires while the rest are still in AUTH.
    #[tokio::test]
    async fn first_ready_wallet_fires_while_others_still_prepare() {
        let mut queue: ReadyQueue<u32> = ReadyQueue::new(PhaseBarrier::closed());
        assert!(queue.open().is_empty(), "opened with nobody ready yet");

        let mut prepare = tokio::task::JoinSet::new();
        for i in 0..200u32 {
            prepare.spawn(async move {
                for _ in 0..(199 - i) {
                    tokio::task::yield_now().await;
                }
                i
            });
        }
        let mut dispatched = 0usize;
        let mut still_preparing_at_first_dispatch = None;
        while let Some(joined) = prepare.join_next().await {
            if queue.admit(joined.unwrap()).is_some() {
                dispatched += 1;
                if still_preparing_at_first_dispatch.is_none() {
                    still_preparing_at_first_dispatch = Some(prepare.len());
                }
            }
            assert!(queue.held().is_empty(), "open barrier must never hold");
        }
        assert_eq!(dispatched, 200);
        assert_eq!(
            still_preparing_at_first_dispatch,
            Some(199),
            "first worker must not wait for the other 199 preparations"
        );
    }

    /// Stop before the phase opens: held wallets are handed back once, for a
    /// CANCELLED result each — never dispatched.
    #[test]
    fn stop_hands_back_held_wallets_exactly_once() {
        let mut queue: ReadyQueue<u32> = ReadyQueue::new(PhaseBarrier::closed());
        for i in 0..5u32 {
            assert!(queue.admit(i).is_none());
        }
        assert_eq!(queue.take_held(), vec![0, 1, 2, 3, 4]);
        assert!(
            queue.take_held().is_empty(),
            "no wallet may be handed twice"
        );
        assert!(!queue.is_open(), "Stop must not open the phase barrier");
    }

    /// A restart builds its own barrier and queue: the stopped run cannot open
    /// it, and none of its wallets leak into it.
    #[test]
    fn restart_after_stop_starts_from_clean_state() {
        let stopped_barrier = PhaseBarrier::closed();
        let mut stopped: ReadyQueue<u32> = ReadyQueue::new(stopped_barrier.clone());
        assert!(stopped.admit(1).is_none());
        assert_eq!(stopped.take_held(), vec![1]);

        let mut fresh: ReadyQueue<u32> = ReadyQueue::new(PhaseBarrier::closed());
        stopped_barrier.open(); // the old run's barrier, opened late
        assert!(!fresh.is_open(), "old barrier must not open the new run");
        assert!(fresh.held().is_empty());
        assert!(fresh.admit(2).is_none());
        assert_eq!(fresh.open(), vec![2]);
    }

    // ---- Stop semantics inside a preparation stage -----------------------

    #[tokio::test]
    async fn stop_before_a_stage_never_takes_a_permit() {
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let cancel = Some(Arc::new(AtomicBool::new(true)));
        assert!(acquire_permit(&sem, &cancel).await.is_none());
        assert_eq!(sem.available_permits(), 4, "no permit may be consumed");
    }

    /// A wallet queued behind a saturated stage (auth / availability / RPC)
    /// must exit on Stop instead of holding the mint lock until the queue
    /// drains.
    #[tokio::test]
    async fn queued_stage_exits_on_stop_without_running() {
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let _busy = sem.clone().acquire_owned().await.unwrap();
        let cancel = Arc::new(AtomicBool::new(false));

        let sem_q = sem.clone();
        let cancel_q = Some(cancel.clone());
        let queued = tokio::spawn(async move { acquire_permit(&sem_q, &cancel_q).await.is_some() });

        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        assert!(!queued.is_finished(), "still queued behind the busy stage");

        cancel.store(true, Ordering::SeqCst);
        let got = tokio::time::timeout(std::time::Duration::from_millis(1_000), queued)
            .await
            .expect("Stop must release a queued wallet promptly")
            .unwrap();
        assert!(!got, "a cancelled wallet must not receive a permit");
    }

    // ---- per-wallet availability policy ----------------------------------

    #[test]
    fn availability_clamps_quantity_and_skips_at_zero() {
        assert_eq!(resolve_wallet_quantity(3, Some(0), false), None);
        assert_eq!(resolve_wallet_quantity(3, Some(1), false), Some(1));
        assert_eq!(resolve_wallet_quantity(3, Some(2), false), Some(2));
        assert_eq!(resolve_wallet_quantity(3, Some(3), false), Some(3));
        assert_eq!(resolve_wallet_quantity(3, Some(9), false), Some(3));
        // Availability unreadable → keep the requested quantity (prior behaviour).
        assert_eq!(resolve_wallet_quantity(3, None, false), Some(3));
        assert_eq!(resolve_wallet_quantity(0, None, false), Some(1));
    }

    #[test]
    fn mint_remaining_follows_availability_and_never_guesses() {
        // UI sentinel for "Mint remaining".
        let sentinel = 1_000_000u32;
        assert_eq!(resolve_wallet_quantity(sentinel, Some(0), true), None);
        assert_eq!(resolve_wallet_quantity(sentinel, Some(1), true), Some(1));
        assert_eq!(resolve_wallet_quantity(sentinel, Some(2), true), Some(2));
        assert_eq!(resolve_wallet_quantity(sentinel, Some(3), true), Some(3));
        // Unknown availability has nothing to clamp the sentinel against —
        // skip rather than sign for a million NFTs.
        assert_eq!(resolve_wallet_quantity(sentinel, None, true), None);
    }

    #[test]
    fn balance_gate_covers_value_plus_gas() {
        let gas = U256::from(10u64);
        let value = U256::from(100u64);
        assert_eq!(balance_deficit(U256::from(110u64), value, gas), None);
        assert_eq!(balance_deficit(U256::from(111u64), value, gas), None);
        assert_eq!(
            balance_deficit(U256::from(109u64), value, gas),
            Some(U256::from(1u64))
        );
        assert_eq!(
            balance_deficit(U256::ZERO, value, gas),
            Some(U256::from(110u64))
        );
    }

    #[test]
    fn countdown_reaches_the_log_only_near_the_open() {
        // A 55-hour wait used to write one line per second — 199k lines.
        assert!(!countdown_should_log(199_400));
        assert!(!countdown_should_log(61));
        // Last minute: every 10s.
        assert!(countdown_should_log(60));
        assert!(countdown_should_log(30));
        assert!(!countdown_should_log(59));
        assert!(!countdown_should_log(11));
        // Last 10 seconds: every second.
        for left in 1..=10 {
            assert!(countdown_should_log(left), "{left}s must be logged");
        }
    }

    #[test]
    fn countdown_log_volume_is_flat_for_any_wait() {
        // 60/50/40/30/20 in the last minute plus 10..1 — 15 lines, whether the
        // wait is a minute or two days.
        let n = (1..=199_400).filter(|l| countdown_should_log(*l)).count();
        assert_eq!(n, 15, "a whole wait must cost 15 log lines");
    }

    #[test]
    fn prep_failure_summary_names_the_stages_that_dropped_wallets() {
        let s = prep_failure_summary([2, 0, 0, 1]);
        assert!(s.contains("auth failed: 2"), "{s}");
        assert!(s.contains("insufficient balance: 1"), "{s}");
        assert!(!s.contains("nonce"), "{s}");
        assert_eq!(
            prep_failure_summary([0, 0, 0, 0]),
            "no wallets survived preparation"
        );
        // Stage indices must stay aligned with the counter array.
        assert_eq!(PrepareStage::Auth.idx(), 0);
        assert_eq!(PrepareStage::Phase.idx(), 1);
        assert_eq!(PrepareStage::Nonce.idx(), 2);
        assert_eq!(PrepareStage::Balance.idx(), 3);
    }

    #[test]
    fn lead_windows_are_bounded_on_both_sides() {
        let start = 1_000_000i64;
        assert!(within_lead_window(
            Some(start),
            start - PREFETCH_LEAD_SECS,
            PREFETCH_LEAD_SECS
        ));
        assert!(within_lead_window(
            Some(start),
            start - 1,
            PREFETCH_LEAD_SECS
        ));
        // Too early, already open, and "no schedule" all stay outside.
        assert!(!within_lead_window(
            Some(start),
            start - PREFETCH_LEAD_SECS - 1,
            PREFETCH_LEAD_SECS
        ));
        assert!(!within_lead_window(Some(start), start, PREFETCH_LEAD_SECS));
        assert!(!within_lead_window(None, start, PREFETCH_LEAD_SECS));
        assert!(within_lead_window(
            Some(start),
            start - NONCE_REFRESH_LEAD_SECS,
            NONCE_REFRESH_LEAD_SECS
        ));
        assert!(!within_lead_window(
            Some(start),
            start - NONCE_REFRESH_LEAD_SECS - 1,
            NONCE_REFRESH_LEAD_SECS
        ));
    }

    #[test]
    fn a_session_that_dies_before_the_race_ends_is_refreshed() {
        let start = 1_000_000i64;
        let margin = super::AUTH_REFRESH_MARGIN_SECS;
        // Prepared a minute before the phase — the usual case.
        let fresh = start - 60;
        // Comfortably past the open: leave it alone.
        assert!(!needs_session_refresh(
            Some(start + margin + 1),
            fresh,
            start,
            margin
        ));
        // Exactly the margin still covers the race — that is what the margin is
        // for, so leave it. One second short of it does not.
        assert!(!needs_session_refresh(
            Some(start + margin),
            fresh,
            start,
            margin
        ));
        assert!(needs_session_refresh(
            Some(start + margin - 1),
            fresh,
            start,
            margin
        ));
        // Already dead, and the classic case — dies between prep and the open.
        assert!(needs_session_refresh(Some(start - 1), fresh, start, margin));
        // No readable `exp` — OpenSea sometimes answers with a cookie session and
        // an empty token. A session obtained minutes ago is left alone; one that
        // has been waiting longer than the assumed lifetime is not.
        assert!(!needs_session_refresh(None, fresh, start, margin));
        let stale = start - crate::auth_cache::TOKEN_TTL_SECS - 1;
        assert!(needs_session_refresh(None, stale, start, margin));
    }

    #[test]
    fn the_refresh_starts_early_enough_for_the_whole_fleet() {
        // Six wallets at six at a time: one batch, so the floor applies.
        let small = session_refresh_lead_secs(6, 6);
        assert_eq!(small, 63);
        // 206 wallets six at a time is 35 batches — about a minute and a half of
        // handshakes, which a fixed lead would have cut off mid-way.
        let fleet = session_refresh_lead_secs(206, 6);
        assert_eq!(fleet, 165);
        // Never so late that the pre-fetch would still pick up a stale session.
        assert!(small > PREFETCH_LEAD_SECS);
        assert!(fleet > PREFETCH_LEAD_SECS);
        // Clamped, so a huge fleet cannot start refreshing before the token it
        // just issued would itself expire.
        assert_eq!(session_refresh_lead_secs(100_000, 1), 300);
        // A nonsense concurrency must not divide by zero.
        assert_eq!(session_refresh_lead_secs(10, 0), 90);
    }

    #[test]
    fn prefetch_keeps_trying_across_the_open_then_hands_off() {
        let start = 1_000_000i64;
        // Every attempt before the open is an expected 409 — never give up there,
        // which is exactly what the old 10s task deadline got wrong.
        assert!(!prefetch_expired(Some(start), start - PREFETCH_LEAD_SECS));
        assert!(!prefetch_expired(Some(start), start));
        // A live open measured 8s of OpenSea latency: the pre-fetch must still
        // own the request at that point, not have handed it back.
        assert!(!prefetch_expired(
            Some(start),
            start + PREFETCH_HANDOFF_SECS
        ));
        assert!(prefetch_expired(
            Some(start),
            start + PREFETCH_HANDOFF_SECS + 1
        ));
        // No schedule means no handoff clock; the wall-clock fallback covers it.
        assert!(!prefetch_expired(None, start + 3600));

        assert!(!phase_is_open(Some(start), start - 1));
        assert!(phase_is_open(Some(start), start));
        assert!(!phase_is_open(None, start));

        assert_eq!(millis_until_phase_open(None, 0), 0);
        assert_eq!(millis_until_phase_open(Some(1_000), 1_000_000), 0);
        assert_eq!(millis_until_phase_open(Some(1_000), 999_400), 600);
    }

    #[test]
    fn auto_task_gas_zero_keeps_settings_limit() {
        assert_eq!(resolve_opts_gas_limit(Some(0), Some(250_000)), 250_000);
        assert_eq!(resolve_opts_gas_limit(None, Some(250_000)), 250_000);
        assert_eq!(
            resolve_opts_gas_limit(Some(400_000), Some(250_000)),
            400_000
        );
        assert_eq!(resolve_opts_gas_limit(None, None), 250_000);
        assert_eq!(resolve_opts_gas_limit(Some(0), Some(0)), 0);
    }

    #[test]
    fn fire_lag_uses_millis_not_seconds() {
        // open at t=1000s, now = 1000s + 250ms
        assert_eq!(fire_lag_ms_from_clock(1000, 1_000_250), 250);
        // exactly on open
        assert_eq!(fire_lag_ms_from_clock(1000, 1_000_000), 0);
        // slightly early → 0
        assert_eq!(fire_lag_ms_from_clock(1000, 999_900), 0);
        // 1.5s late
        assert_eq!(fire_lag_ms_from_clock(1000, 1_001_500), 1500);
    }

    #[test]
    fn parse_at_time_invalid_is_err_not_silent() {
        // Core schedule path uses the same helper — invalid must error.
        assert!(crate::mint_ops::parse_at_time_unix("not-a-time").is_err());
        assert!(crate::mint_ops::parse_at_time_unix("2020-13-40T99:99:99Z").is_err());
        assert_eq!(
            crate::mint_ops::parse_at_time_unix("1700000000").unwrap(),
            Some(1_700_000_000)
        );
    }

    #[test]
    fn parse_calldata_rejects_empty() {
        assert!(parse_tx_calldata_hex("").is_err());
        assert!(parse_tx_calldata_hex("0x").is_err());
        assert!(parse_tx_calldata_hex("   ").is_err());
    }

    #[test]
    fn parse_calldata_rejects_invalid_hex() {
        assert!(parse_tx_calldata_hex("0xzz").is_err());
        assert!(parse_tx_calldata_hex("not-hex").is_err());
    }

    #[test]
    fn parse_calldata_ok_selector() {
        let b = parse_tx_calldata_hex("0xa0712d68").unwrap();
        assert_eq!(b.as_ref(), &[0xa0, 0x71, 0x2d, 0x68]);
        let b2 = parse_tx_calldata_hex("a0712d68").unwrap();
        assert_eq!(b.as_ref(), b2.as_ref());
    }

    #[test]
    fn mint_gas_estimate_applies_l2_floor() {
        // Base (8453): raw 21k estimate must floor to >= 150k
        let lim = resolve_mint_gas_limit(21_000, 1.15, 8453, false);
        assert!(lim >= 150_000, "lim={lim}");
        // Ethereum mainnet: no 150k floor
        let eth = resolve_mint_gas_limit(21_000, 1.15, 1, false);
        assert!(eth >= 21_000);
        assert!(eth < 150_000);
    }

    #[test]
    fn mint_gas_fixed_clamps_l2_floor() {
        let lim = resolve_mint_gas_limit(50_000, 1.0, 8453, true);
        assert_eq!(lim, 150_000);
        let eth = resolve_mint_gas_limit(50_000, 1.0, 1, true);
        assert_eq!(eth, 50_000);
    }

    #[test]
    fn generic_execution_reverted_is_retryable() {
        assert_eq!(classify_mint_error("execution reverted"), "retryable");
        assert_eq!(
            classify_mint_error("Error: execution reverted: unknown reason"),
            "retryable"
        );
        assert_eq!(
            classify_mint_error("RPC eth_estimateGas error: {\"message\":\"execution reverted\"}"),
            "retryable"
        );
    }

    #[test]
    fn known_contract_errors_are_fatal() {
        assert_eq!(
            classify_mint_error("execution reverted: InvalidProof"),
            "fatal"
        );
        assert_eq!(classify_mint_error("IncorrectPayment"), "fatal");
        assert_eq!(classify_mint_error("MintQuantityExceedsMaxSupply"), "fatal");
        assert_eq!(
            classify_mint_error("insufficient funds for gas * price + value"),
            "fatal"
        );
        assert_eq!(
            classify_mint_error(
                "RPC eth_estimateGas error: {\"code\":-32003,\"message\":\"EVM error: OutOfFunds\"}"
            ),
            "fatal"
        );
        assert_eq!(classify_mint_error("SignatureAlreadyUsed()"), "fatal");
        assert_eq!(classify_mint_error("PayerNotAllowed"), "fatal");
        assert_eq!(
            classify_mint_error("MintQuantityExceedsMaxMintedPerWallet"),
            "fatal"
        );
    }

    #[test]
    fn temporary_or_unknown_errors_are_retryable() {
        assert_eq!(classify_mint_error("timeout"), "retryable");
        assert_eq!(classify_mint_error("nonce too low"), "retryable");
        assert_eq!(
            classify_mint_error("replacement transaction underpriced"),
            "retryable"
        );
        assert_eq!(classify_mint_error(""), "retryable");
    }

    /// Real Wonkies / SeaDrop estimateGas blob from mint_wonkiescc0 log.
    const WONKIES_NOT_ACTIVE: &str = concat!(
        r#"RPC eth_estimateGas via https://eth-mainnet.g.alchemy....24dMEiRl error: {"code":3,"data":"0x"#,
        "13da22f2",
        "000000000000000000000000000000000000000000000000000000006a60daef",
        "000000000000000000000000000000000000000000000000000000006a60daf0",
        "000000000000000000000000000000000000000000000000000000006a60e900",
        r#"","message":"execution reverted"}"#
    );

    #[test]
    fn parse_not_active_from_wonkies_log() {
        let info = parse_not_active(WONKIES_NOT_ACTIVE).expect("decode NotActive");
        assert_eq!(info.chain_ts, 1_784_732_399); // 14:59:59 UTC
        assert_eq!(info.start_ts, 1_784_732_400); // 15:00:00
        assert_eq!(info.end_ts, 1_784_736_000); // 16:00:00
        let wait = info.start_ts.saturating_sub(info.chain_ts);
        assert_eq!(wait, 1);
    }

    #[test]
    fn format_not_active_includes_wait() {
        let info = NotActiveInfo {
            chain_ts: 1_784_732_399,
            start_ts: 1_784_732_400,
            end_ts: 1_784_736_000,
        };
        let s = format_not_active(&info);
        assert!(s.contains("NotActive:"), "{s}");
        assert!(s.contains("wait ~1s"), "{s}");
        assert!(s.contains("1784732399"), "{s}");
        assert!(s.contains("1784732400"), "{s}");
    }

    #[test]
    fn enrich_mint_rpc_error_decodes_selector() {
        let e = enrich_mint_rpc_error(WONKIES_NOT_ACTIVE);
        assert!(e.starts_with("NotActive:"), "{e}");
        assert!(e.contains("wait ~1s"), "{e}");
        // still classified retryable (not fatal)
        assert_eq!(classify_mint_error(WONKIES_NOT_ACTIVE), "retryable");
    }

    #[test]
    fn estimate_fail_policy_forces_fixed_near_open() {
        let start = 1_784_732_400i64;
        // wall 10s after open
        let (enriched, force, wait_ms) =
            estimate_fail_policy(WONKIES_NOT_ACTIVE, Some(start), start + 10);
        assert!(force, "should force fixed gas");
        assert!((150..=2_000).contains(&wait_ms), "wait_ms={wait_ms}");
        assert!(enriched.contains("NotActive"), "{enriched}");
    }

    #[test]
    fn estimate_fail_policy_forces_fixed_from_chain_wait_alone() {
        // Phase start far in past by wall, but decoded wait is 1s → still force fixed.
        let (enriched, force, wait_ms) =
            estimate_fail_policy(WONKIES_NOT_ACTIVE, Some(1_000_000), 2_000_000);
        assert!(force, "chain wait 1s ≤ {NOT_ACTIVE_CHAIN_WAIT_MAX_SECS}");
        assert!(wait_ms >= 150, "wait_ms={wait_ms}");
        assert!(enriched.contains("wait ~1s"), "{enriched}");
    }

    #[test]
    fn phase_open_lag_window() {
        let start = 1_000_000i64;
        assert!(in_phase_open_lag_window(Some(start), start));
        assert!(in_phase_open_lag_window(
            Some(start),
            start + PHASE_OPEN_LAG_WINDOW_SECS
        ));
        assert!(!in_phase_open_lag_window(
            Some(start),
            start + PHASE_OPEN_LAG_WINDOW_SECS + 1
        ));
        assert!(!in_phase_open_lag_window(Some(start), start - 5));
        assert!(!in_phase_open_lag_window(None, start));
    }

    #[test]
    fn parse_not_active_rejects_unrelated() {
        assert!(parse_not_active("timeout").is_none());
        assert!(parse_not_active("execution reverted: InvalidProof").is_none());
    }

    #[test]
    fn revert_retry_window_bounds() {
        let start = 1_000_000i64;
        assert!(!in_revert_retry_window(Some(start), start - 1), "not open yet");
        assert!(in_revert_retry_window(Some(start), start));
        assert!(in_revert_retry_window(
            Some(start),
            start + REVERT_RETRY_WINDOW_SECS
        ));
        assert!(
            !in_revert_retry_window(Some(start), start + REVERT_RETRY_WINDOW_SECS + 1),
            "too late — the drop is either long open or gone"
        );
        assert!(!in_revert_retry_window(None, start));
        assert!(!in_revert_retry_window(Some(0), start));
    }

    #[test]
    fn revert_retry_wait_sleeps_only_while_chain_clock_is_early() {
        let start = 1_000_000i64;
        // Chain 25s behind the stage start → wait ~24s, not a full 25 (the
        // resend needs its own send latency to reach the eligible block).
        assert_eq!(revert_retry_wait_secs((start - 25) as u64, Some(start)), 24);
        // One second short of the start → no more sleep, fire now.
        assert_eq!(revert_retry_wait_secs(start as u64 - 1, Some(start)), 0);
        // Already past the start → no sleep (revert was something else).
        assert_eq!(revert_retry_wait_secs((start + 5) as u64, Some(start)), 0);
        // Huge gap is capped so one bad probe cannot stall the worker.
        assert_eq!(
            revert_retry_wait_secs(0, Some(start)),
            REVERT_RETRY_MAX_SLEEP_SECS
        );
        // No schedule info → immediate resend, the window check still gates it.
        assert_eq!(revert_retry_wait_secs(0, None), 0);
    }

    #[test]
    fn chain_lag_fire_delay_only_for_timestamp_gated_local_builds() {
        let start = 1_000_000i64;
        // computersrh case: chain clock 25s behind → hold ~24s.
        assert_eq!(chain_lag_fire_delay((start - 25) as u64, Some(start), true), 24);
        // Not a timestamp-gated path (GQL intent / raw / custom) → wall clock.
        assert_eq!(chain_lag_fire_delay((start - 25) as u64, Some(start), false), 0);
        // Already eligible → no hold.
        assert_eq!(chain_lag_fire_delay((start + 1) as u64, Some(start), true), 0);
        // Borderline: exactly 1s behind → no hold (tx send latency covers it).
        assert_eq!(chain_lag_fire_delay(start as u64 - 1, Some(start), true), 0);
        // Absurd lag is capped; the revert-retry loop mops up the rest.
        assert_eq!(
            chain_lag_fire_delay(0, Some(start), true),
            CHAIN_LAG_DELAY_CAP_SECS
        );
        // No schedule → nothing to align to.
        assert_eq!(chain_lag_fire_delay(0, None, true), 0);
        assert!(MAX_REVERT_RETRIES >= 8, "a few blocks of drift must stay coverable");
    }

    #[test]
    fn prefetch_err_class_reads_http_status_first() {
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 401 unauthorized"),
            "http_401"
        );
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 403 forbidden"),
            "http_403"
        );
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 429 Too Many Requests"),
            "http_429"
        );
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 404 not found"),
            "http_4xx"
        );
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 503 unavailable"),
            "http_5xx"
        );
        assert_eq!(
            prefetch_err_class("Mint action GraphQL errors: [{\"message\":\"phase closed\"}]"),
            "gql_errors"
        );
        assert_eq!(
            prefetch_err_class(
                "Mint action GraphQL errors: [{\"extensions\":{\"affectedPath\":\"swap\",\"code\":\"FAILED_PRECONDITION\"},\"message\":\"Too Many Requests\"}]"
            ),
            "http_429",
            "GraphQL TMR is HTTP 200 — classify as throttle, not gql_errors"
        );
        assert_eq!(prefetch_err_class("mint action request failed"), "network");
        assert_eq!(prefetch_err_class("error sending request for url"), "other");
        assert_eq!(
            prefetch_err_class("Mint action failed: HTTP 429 rate limited; GraphQL errors: []"),
            "http_429",
            "HTTP status must win over the word errors"
        );
        assert_eq!(
            prefetch_err_class("connection timed out via proxy"),
            "network"
        );
        assert_eq!(prefetch_err_class("connect error: reset"), "network");
    }

    /// Shape taken verbatim from the 15 Aug run, where these arrived 1.6s before
    /// the phase opened and cost every wallet that saw one about two seconds.
    const THROTTLED: &str = "Mint action GraphQL errors: [{\"extensions\":{\"affectedPath\":\"swap\",\"code\":\"FAILED_PRECONDITION\",\"debugInfo\":{\"additionalInformation\":{\"cache-control\":\"no-store\",\"retry-after\":3.313023,\"x-cache\":{\"federated\":true}}},\"message\":\"Mint is not live yet\"}}]";

    #[test]
    fn retry_after_is_read_as_fractional_seconds() {
        assert_eq!(retry_after_ms(THROTTLED), Some(3313));
        assert_eq!(retry_after_ms("\"retry-after\":0.698139"), Some(698));
        assert_eq!(retry_after_ms("\"retry-after\": 2"), Some(2000));
        // Absent, malformed, or a non-wait are all "use our own backoff".
        assert_eq!(retry_after_ms("Mint action failed: HTTP 401"), None);
        assert_eq!(retry_after_ms("\"retry-after\":\"soon\""), None);
        assert_eq!(retry_after_ms("\"retry-after\":0"), None);
        assert_eq!(retry_after_ms("\"retry-after\":"), None);
    }

    /// Verbatim body from 20 Aug ntrpygenesis FCFS. Worker died at attempt 4/20
    /// after 100ms sleeps; OpenSea asked for 3.03s on the same session.
    const FCFS_THROTTLED: &str = "Mint action GraphQL errors: [{\"extensions\":{\"affectedPath\":\"swap\",\"code\":\"FAILED_PRECONDITION\",\"debugInfo\":{\"additionalInformation\":{\"cache-control\":\"no-store\",\"retry-after\":3.030461,\"x-cache\":{\"federation\":{\"status\":\"BYPASS\"}},\"x-ratelimit-remaining\":0,\"x-trace-id\":\"7e039192f718c2c13b4964d34f26b40e\"}}},\"message\":\"Too Many Requests\"}]";

    #[test]
    fn graphql_tmr_waits_retry_after_on_same_session() {
        assert_eq!(retry_after_ms(FCFS_THROTTLED), Some(3030));
        assert_eq!(
            throttle_backoff_ms(FCFS_THROTTLED, WORKER_RETRY_AFTER_MAX_MS),
            Some(3030)
        );
        assert_eq!(
            throttle_backoff_ms(FCFS_THROTTLED, 4_000),
            Some(3030),
            "prefetch cap still fits the 3s they send"
        );
        assert_eq!(
            throttle_backoff_ms(FCFS_THROTTLED, 1_000),
            Some(1_000),
            "cap must bind"
        );
        // The bug: attempt 4 of 20 gave up. Throttle must keep going.
        assert_eq!(gql_calldata_retry(FCFS_THROTTLED, 4, 20), Some(3030));
        assert_eq!(gql_calldata_retry(FCFS_THROTTLED, 19, 20), Some(3030));
        assert_eq!(gql_calldata_retry(FCFS_THROTTLED, 20, 20), None);
        // No parseable retry-after → still wait the 3s they typically send.
        assert_eq!(
            gql_calldata_retry("Mint action GraphQL errors: Too Many Requests", 4, 20),
            Some(3_000)
        );
        // Permanent empty mint-action still fails fast.
        const EMPTY: &str = "OpenSea mint action response has no transactionSubmissionData";
        assert_eq!(gql_calldata_retry(EMPTY, 1, 20), Some(100));
        assert_eq!(gql_calldata_retry(EMPTY, 3, 20), Some(100));
        assert_eq!(gql_calldata_retry(EMPTY, 4, 20), None);
    }

    #[test]
    fn gql_message_beats_a_blind_truncation() {
        assert_eq!(gql_message(THROTTLED), Some("Mint is not live yet"));
        // 200 bytes of that body is all headers — the reason we look for the
        // message at all.
        assert!(!crate::safe_truncate(THROTTLED, 200).contains("not live"));
        assert_eq!(gql_message("no json here"), None);
        assert_eq!(gql_message("{\"message\":\"\"}"), None);
    }

    #[test]
    fn only_the_first_callers_scout_and_the_gate_opens_once() {
        let gate = PrefetchGate::new(3);
        assert_eq!(
            (0..5).filter(|_| gate.claim_scout()).count(),
            3,
            "exactly PREFETCH_SCOUTS wallets poll before open"
        );
        assert!(!gate.is_open());
        assert!(gate.open_now(), "first opener releases the followers");
        assert!(!gate.open_now(), "later winners must not re-notify");
        assert!(gate.is_open());
    }
}
