//! Scatter public-mint orchestration.
//!
//! Public lists: encode `mint` locally, wait for `start_time`, blast like the
//! raw sniper. Private lists: `POST /v1/mint` per wallet at T0.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Context, Result, bail};
use tokio::sync::Semaphore;

use crate::api::{
    DropPhasesResult, MintOptions, StageRow, SweepResultRow, collect_rpc_urls_for_chain,
};
use crate::export;
use crate::forward;
use crate::gas;
use crate::mint::{MintRunSummary, resolve_opts_gas_limit};
use crate::mint_ops::{expand_wallet_quantities, normalize_addr_key, parse_at_time_unix};
use crate::progress::{FileTeeReporter, MintEvent, MintReporter};
use crate::proxy::ProxyManager;
use crate::rpc;
use crate::scatter::{
    self, ScatterCollection, ScatterMintList, decode_invite_start, decode_u256_word,
    encode_public_mint, invites_calldata, minted_calldata, parse_scatter_slug,
    total_supply_calldata,
};
use crate::sign::{BuiltTx, shorten_hash, sign_transaction};
use crate::types::*;

const PREP_LEAD_SECS: i64 = 5;
const DEFAULT_CONCURRENCY: usize = 32;
const RECEIPT_WAIT_SECS: u64 = 90;
/// Wall-clock drift, measured against a monotonic clock, beyond which the wait
/// is abandoned instead of firing at a wrong moment. Same rule and same value
/// as the strategy engine's `CLOCK_JUMP_TOLERANCE_MS` (engine.rs): an NTP step
/// or a VM resume must disarm the run, not re-aim it.
const CLOCK_JUMP_TOLERANCE_MS: u64 = 5_000;

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn cancelled(cancel: &Option<Arc<AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .is_some_and(|c| c.load(Ordering::SeqCst))
}

fn log_always(reporter: &dyn MintReporter, msg: impl Into<String>) {
    reporter.report(MintEvent::message(msg));
}

fn report_phase(reporter: &dyn MintReporter, phase: &str, label: impl Into<String>) {
    let label = label.into();
    reporter.report(MintEvent::phase(phase, label.clone()));
    log_always(reporter, format!("[{}] {label}", phase.to_uppercase()));
}

fn report_wallet(
    reporter: &dyn MintReporter,
    address: Address,
    status: Option<WalletStatus>,
    detail: Option<String>,
    tx_hash: Option<B256>,
    error: Option<String>,
) {
    reporter.report(MintEvent::wallet(address, status, detail, tx_hash, error));
}

async fn sample_scatter_fees(
    rpc: &rpc::RpcClient,
    gas: &GasParams,
    chain_id: u64,
    reporter: &dyn MintReporter,
) -> (U256, U256) {
    let (base, prio) = match rpc.fee_history().await {
        Ok(f) => f,
        Err(e) => {
            log_always(reporter, format!("WARN fee_history ({e}) — 1 gwei fallback"));
            (U256::from(1_000_000_000u64), U256::from(1_000_000_000u64))
        }
    };
    let (mut mf, pf) = gas::calculate_fees(gas, base, prio).unwrap_or((
        base.saturating_mul(U256::from(2u64)).saturating_add(prio),
        prio,
    ));
    // Robinhood base swings in the last seconds of a drop. 2× sampled base + tip.
    if chain_id == 4663 {
        mf = mf.max(base.saturating_mul(U256::from(2u64)).saturating_add(pf));
    }
    (mf, pf)
}

fn fail_result(address: Address, error: impl Into<String>) -> MintResult {
    MintResult {
        address,
        tx_hash: None,
        status: WalletStatus::Failed,
        gas_used: None,
        block_number: None,
        error: Some(error.into()),
    }
}

fn fmt_utc(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn fmt_left(secs: i64) -> String {
    let s = secs.max(0);
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    if h > 0 {
        format!("{h}h {m:02}m {sec:02}s")
    } else if m > 0 {
        format!("{m}m {sec:02}s")
    } else {
        format!("{sec}s")
    }
}

fn wei_eth(v: U256) -> String {
    crate::amount::wei_to_eth_string(v)
}

async fn read_onchain_start(rpc: &rpc::RpcClient, contract: Address, key: B256) -> Option<i64> {
    let data = invites_calldata(key);
    let out = rpc.eth_call(&Address::ZERO, &contract, &data).await.ok()?;
    decode_invite_start(out.as_ref()).map(|t| t as i64)
}

async fn read_total_supply(rpc: &rpc::RpcClient, contract: Address) -> Option<u64> {
    let out = rpc
        .eth_call(&Address::ZERO, &contract, &total_supply_calldata())
        .await
        .ok()?;
    decode_u256_word(out.as_ref()).and_then(|v| u64::try_from(v).ok())
}

async fn read_minted(rpc: &rpc::RpcClient, contract: Address, minter: Address, key: B256) -> Option<u64> {
    let out = rpc
        .eth_call(&Address::ZERO, &contract, &minted_calldata(minter, key))
        .await
        .ok()?;
    decode_u256_word(out.as_ref()).and_then(|v| u64::try_from(v).ok())
}

/// Wall-clock wait. `target` = when to return; `unlock_at` = T0 shown in the banner.
///
/// The wait is anchored to a **monotonic** deadline computed from the first
/// wall-clock reading, so a clock step cannot move it. Every slice also
/// compares how much wall time passed against how much monotonic time passed:
/// a jump beyond [`CLOCK_JUMP_TOLERANCE_MS`] disarms the run instead of firing
/// at the wrong second (the strategy engine does the same).
async fn sleep_until_open(
    target: i64,
    unlock_at: i64,
    cancel: &Option<Arc<AtomicBool>>,
    reporter: &dyn MintReporter,
    waiting: &[Address],
) -> Result<(), String> {
    let mut last_log = i64::MIN;
    let mut last_wallet_tick = i64::MIN;
    let start_wall_ms = now_unix_ms();
    let start_mono = std::time::Instant::now();
    let deadline = start_mono
        + Duration::from_millis(target.saturating_sub(now_unix()).max(0) as u64 * 1000);
    loop {
        if cancelled(cancel) {
            return Err("cancelled by user".into());
        }
        let mono = start_mono.elapsed();
        if std::time::Instant::now() >= deadline {
            return Ok(());
        }
        // Drift between the two clocks since the wait started. `abs_diff`
        // because a backwards step is just as dangerous as a forwards one.
        let wall_elapsed_ms = now_unix_ms().saturating_sub(start_wall_ms);
        let drift = wall_elapsed_ms.abs_diff(mono.as_millis() as u64);
        if drift > CLOCK_JUMP_TOLERANCE_MS {
            return Err(format!(
                "clock jump detected (drift {drift}ms) — run disarmed before it signed anything"
            ));
        }
        let now = now_unix();
        let left = unlock_at - now;
        let should_log = left <= 10
            || (left <= 60 && left % 10 == 0)
            || (left <= 300 && left % 30 == 0)
            || left % 60 == 0;
        reporter.report(MintEvent::phase(
            "wait",
            format!("unlocks in {} · T0 {}", fmt_left(left.max(0)), fmt_utc(unlock_at)),
        ));
        if should_log && left != last_log {
            last_log = left;
            log_always(
                reporter,
                format!("WAIT unlocks in {} · T0 {}", fmt_left(left.max(0)), fmt_utc(unlock_at)),
            );
        }
        if now - last_wallet_tick >= 60 {
            last_wallet_tick = now;
            for addr in waiting {
                report_wallet(
                    reporter,
                    *addr,
                    Some(WalletStatus::Wait),
                    Some(format!("waiting unlock {}", fmt_left(left.max(0)))),
                    None,
                    None,
                );
            }
        }
        let slice_ms = if left > 30 {
            1000
        } else if left > 2 {
            200
        } else {
            20
        };
        tokio::time::sleep(Duration::from_millis(slice_ms)).await;
    }
}

fn pick_list(lists: &[ScatterMintList], idx: Option<usize>) -> Result<&ScatterMintList> {
    if lists.is_empty() {
        bail!("No Scatter mint lists");
    }
    if let Some(i) = idx {
        return lists
            .get(i)
            .ok_or_else(|| anyhow::anyhow!("Scatter list index {i} out of range"));
    }
    lists
        .iter()
        .find(|l| l.public)
        .or_else(|| lists.first())
        .ok_or_else(|| anyhow::anyhow!("No Scatter mint list"))
}

fn clamp_qty(requested: u32, wallet_limit: u64) -> u32 {
    let req = requested.max(1);
    if wallet_limit == 0 || wallet_limit >= u32::MAX as u64 {
        return req;
    }
    req.min(wallet_limit as u32).max(1)
}

struct WalletOk {
    signer: Signer,
    qty: u32,
    value: U256,
    #[allow(dead_code)]
    nonce: u64,
    #[allow(dead_code)]
    balance: U256,
}

async fn check_one_wallet(
    rpc: &rpc::RpcClient,
    signer: &Signer,
    contract: Address,
    key: B256,
    want_qty: u32,
    unit_price: U256,
    wallet_limit: u64,
    gas_cost: U256,
    reporter: &dyn MintReporter,
) -> Result<WalletOk, MintResult> {
    let addr = signer.address();
    let short = format!("{addr:?}");
    let short = &short[0..10];

    report_wallet(
        reporter,
        addr,
        Some(WalletStatus::CheckNonce),
        Some("reading nonce".into()),
        None,
        None,
    );
    let nonce = match rpc.nonce(&addr).await {
        Ok(n) => n,
        Err(e) => {
            let err = format!("nonce: {e}");
            report_wallet(
                reporter,
                addr,
                Some(WalletStatus::Failed),
                None,
                None,
                Some(err.clone()),
            );
            return Err(fail_result(addr, err));
        }
    };
    report_wallet(
        reporter,
        addr,
        Some(WalletStatus::CheckNonce),
        Some(format!("nonce={nonce}")),
        None,
        None,
    );

    let already = read_minted(rpc, contract, addr, key).await.unwrap_or(0);
    let left_on_list = if wallet_limit == 0 || wallet_limit >= u32::MAX as u64 {
        want_qty
    } else {
        wallet_limit.saturating_sub(already) as u32
    };
    if left_on_list == 0 {
        let err = format!("already minted {already}/{wallet_limit} on this list");
        report_wallet(
            reporter,
            addr,
            Some(WalletStatus::Failed),
            None,
            None,
            Some(err.clone()),
        );
        return Err(fail_result(addr, err));
    }
    let qty = want_qty.min(left_on_list).max(1);
    let value = unit_price.saturating_mul(U256::from(qty));
    let needed = value.saturating_add(gas_cost);

    report_wallet(
        reporter,
        addr,
        Some(WalletStatus::CheckBalance),
        Some("reading balance".into()),
        None,
        None,
    );
    let balance = match rpc.balance(&addr).await {
        Ok(b) => b,
        Err(e) => {
            // RPC fail ≠ empty wallet. Let it through; send will fail if broke.
            log_always(reporter, format!("  [{short}] balance RPC failed: {e} — keeping"));
            report_wallet(
                reporter,
                addr,
                Some(WalletStatus::CheckBalance),
                Some("balance unread (kept)".into()),
                None,
                None,
            );
            return Ok(WalletOk {
                signer: signer.clone(),
                qty,
                value,
                nonce,
                balance: U256::ZERO,
            });
        }
    };
    if balance < needed {
        let err = format!(
            "low balance: have {} ETH, need {} ETH (mint {} + gas {})",
            wei_eth(balance),
            wei_eth(needed),
            wei_eth(value),
            wei_eth(gas_cost)
        );
        log_always(reporter, format!("  [{short}] {err}"));
        report_wallet(
            reporter,
            addr,
            Some(WalletStatus::Failed),
            None,
            None,
            Some(err.clone()),
        );
        return Err(fail_result(addr, err));
    }
    log_always(
        reporter,
        format!(
            "  [{short}] OK nonce={nonce} bal={} ETH qty={qty} minted={already} need={} ETH",
            wei_eth(balance),
            wei_eth(needed)
        ),
    );
    report_wallet(
        reporter,
        addr,
        Some(WalletStatus::CheckBalance),
        Some(format!(
            "bal={} ETH · qty={qty} · nonce={nonce}",
            wei_eth(balance)
        )),
        None,
        None,
    );
    Ok(WalletOk {
        signer: signer.clone(),
        qty,
        value,
        nonce,
        balance,
    })
}

/// Collection + lists in the same shape the Tasks modal already consumes.
pub async fn list_as_drop_phases(slug: &str) -> Result<DropPhasesResult> {
    let slug = parse_scatter_slug(slug);
    let col = scatter::fetch_collection(&slug).await?;
    let lists = scatter::fetch_lists(&slug).await?;
    if lists.is_empty() {
        bail!("Scatter collection `{slug}` has no mint lists");
    }
    let recommended = lists.iter().position(|l| l.public).unwrap_or(0);
    let stages: Vec<StageRow> = lists
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let kind = if l.public { "PUBLIC" } else { "ALLOWLIST" };
            StageRow {
                index: i,
                label: l.name.clone(),
                stage_type: kind.into(),
                eligible: if l.public {
                    "public".into()
                } else {
                    "allowlist".into()
                },
                price_eth: Some(l.token_price.clone()),
                max_mintable: if l.wallet_limit == 0 || l.wallet_limit >= u32::MAX as u64 {
                    None
                } else {
                    Some(l.wallet_limit as i64)
                },
                stage_index: Some(i as i64),
                recommended: i == recommended,
                start_time: l.start_time.filter(|&t| t > 0),
            }
        })
        .collect();
    Ok(DropPhasesResult {
        slug: col.slug,
        name: col.name,
        chain: col.chain,
        address: format!("{:?}", col.address),
        recommended_index: recommended,
        stages,
    })
}

pub async fn run_scatter_mint(
    signers: &[Signer],
    env: &HashMap<String, String>,
    _proxies: &ProxyManager,
    opts: &MintOptions,
    reporter: Arc<dyn MintReporter>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<MintRunSummary> {
    if signers.is_empty() {
        bail!("No wallets loaded. Add keys first.");
    }
    let slug = parse_scatter_slug(&opts.slug);
    if slug.is_empty() {
        bail!("Scatter slug required");
    }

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

    let started = Instant::now();
    report_phase(
        reporter.as_ref(),
        "prep",
        format!("Scatter · fetching `{slug}`…"),
    );

    let col: ScatterCollection = scatter::fetch_collection(&slug).await?;
    let lists = scatter::fetch_lists(&slug).await?;
    let list = pick_list(&lists, opts.phase_index)?.clone();

    if !list.is_native() {
        bail!(
            "Scatter list `{}` is ERC-20 ({}). Native ETH lists only for now.",
            list.name,
            list.currency_symbol
        );
    }

    let chain_for_rpc = opts
        .chain_override
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty() && *c != "auto")
        .unwrap_or(col.chain.as_str());

    log_always(
        reporter.as_ref(),
        format!(
            "Collection {} · {:?} · {}/{} minted · list `{}` {} ETH · wallet_limit={} · public={}",
            col.name,
            col.address,
            col.num_items,
            col.max_items,
            list.name,
            list.token_price,
            list.wallet_limit,
            list.public
        ),
    );

    let urls = collect_rpc_urls_for_chain(env, Some(chain_for_rpc), &[]);
    if urls.is_empty() {
        bail!("No RPC URLs for chain `{chain_for_rpc}`. Set RPC in Settings.");
    }
    let rpc_url_count = urls.len();
    let mut rpc = rpc::RpcClient::new(urls);
    if let Err(e) = rpc.sort_by_fastest_provider().await {
        log_always(reporter.as_ref(), format!("RPC probe failed: {e}"));
    }
    let chain_id = rpc.chain_id().await.context("RPC chain id")?;
    reporter.report(MintEvent::chain(chain_id));
    if chain_id != col.chain_id {
        log_always(
            reporter.as_ref(),
            format!(
                "WARN: RPC chainId {chain_id} ≠ collection chainId {}",
                col.chain_id
            ),
        );
    }

    let selected: Vec<Signer> = if let Some(ref addrs) = opts.wallet_addresses {
        if addrs.is_empty() {
            bail!("No wallets selected for this task");
        }
        let want: std::collections::HashSet<String> =
            addrs.iter().map(|a| normalize_addr_key(a)).collect();
        let picked: Vec<Signer> = signers
            .iter()
            .filter(|s| want.contains(&normalize_addr_key(&format!("{:?}", s.address()))))
            .cloned()
            .collect();
        if picked.is_empty() {
            bail!("Selected wallets not found in unlocked vault");
        }
        picked
    } else {
        signers.to_vec()
    };

    let addr_list: Vec<String> = selected
        .iter()
        .map(|s| format!("{:?}", s.address()))
        .collect();
    let qty_map = expand_wallet_quantities(
        opts.quantity.max(1),
        &addr_list,
        opts.wallet_quantities.as_ref(),
    );

    let unit_price = list.price_wei()?;
    let gas_limit = resolve_opts_gas_limit(
        opts.gas_limit,
        env.get("GAS_LIMIT").and_then(|v| v.parse::<u64>().ok()),
    )
    .max(21_000);
    let mut gas = GasParams::from_env(env);
    if let Some(ref prio) = opts.priority_fee_gwei {
        if let Ok(w) = crate::gas::gwei_str_to_wei(prio.trim()) {
            if !w.is_zero() {
                gas.priority_fee = Some(w);
            }
        }
    }

    let extra_at = match opts.at_time.as_deref() {
        Some(raw) => parse_at_time_unix(raw).map_err(|e| anyhow::anyhow!(e))?,
        None => None,
    };
    let onchain_start = read_onchain_start(&rpc, col.address, list.root).await;
    if let Some(ts) = onchain_start {
        log_always(
            reporter.as_ref(),
            format!("On-chain invites.start = {}", fmt_utc(ts)),
        );
    } else {
        log_always(
            reporter.as_ref(),
            "WARN: could not read on-chain invites.start — using API / at_time",
        );
    }
    // Contract start is the real unlock. API / at_time can only delay, not open early.
    let mut fire_at = [list.start_time, extra_at, onchain_start]
        .into_iter()
        .flatten()
        .max();

    let forward_to = if opts.auto_forward.unwrap_or(false) {
        Some(forward::parse_destination(
            opts.forward_to.as_deref().unwrap_or(""),
        )?)
    } else {
        None
    };

    // Only the ceiling is wanted this early: it sizes the balance reserve below.
    // The tip that actually gets signed comes from the T-5s resample.
    let (mut max_fee, _) = sample_scatter_fees(&rpc, &gas, chain_id, reporter.as_ref()).await;
    let mint_gas_cost = U256::from(gas_limit).saturating_mul(max_fee);
    let fwd_gas_cost = if forward_to.is_some() {
        U256::from(80_000u64).saturating_mul(max_fee)
    } else {
        U256::ZERO
    };
    let mut gas_reserve = mint_gas_cost.saturating_add(fwd_gas_cost);

    log_always(
        reporter.as_ref(),
        format!(
            "RPC chainId={chain_id} (collection {}) · {} URL(s) · gas_limit={gas_limit} · max_fee={} wei",
            col.chain_id,
            rpc_url_count,
            max_fee
        ),
    );
    if list.public {
        log_always(
            reporter.as_ref(),
            "Public list: calldata is local. Proxies unused (no Scatter HTTP at T0).",
        );
    } else {
        log_always(
            reporter.as_ref(),
            "Allowlist: POST /v1/mint per wallet at T0 (proxies help if you add them).",
        );
    }
    if chain_id != col.chain_id {
        bail!(
            "RPC chainId {chain_id} ≠ collection chainId {} — fix Settings → Connection",
            col.chain_id
        );
    }
    if let Some(onchain_supply) = read_total_supply(&rpc, col.address).await {
        let left = col.max_items.saturating_sub(onchain_supply);
        log_always(
            reporter.as_ref(),
            format!("On-chain supply {onchain_supply}/{} · remaining {left}", col.max_items),
        );
        if left == 0 {
            bail!("Collection sold out on-chain ({onchain_supply}/{})", col.max_items);
        }
    }

    report_phase(
        reporter.as_ref(),
        "check",
        format!("Checking {} wallet(s): nonce · balance · minted…", selected.len()),
    );
    let check_sem = Arc::new(Semaphore::new(DEFAULT_CONCURRENCY.min(selected.len().max(1))));
    let mut check_handles = Vec::new();
    for signer in selected.iter() {
        let permit = match check_sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        let rpc = rpc.clone();
        let signer = signer.clone();
        let reporter = reporter.clone();
        let key = list.root;
        let contract = col.address;
        let want = {
            let k = normalize_addr_key(&format!("{:?}", signer.address()));
            clamp_qty(
                qty_map.get(&k).copied().unwrap_or(opts.quantity.max(1)),
                list.wallet_limit,
            )
        };
        let unit_price = unit_price;
        let wallet_limit = list.wallet_limit;
        let cancel = cancel.clone();
        check_handles.push(tokio::spawn(async move {
            let _permit = permit;
            if cancelled(&cancel) {
                return Err(fail_result(signer.address(), "cancelled by user"));
            }
            check_one_wallet(
                &rpc,
                &signer,
                contract,
                key,
                want,
                unit_price,
                wallet_limit,
                gas_reserve,
                reporter.as_ref(),
            )
            .await
        }));
    }

    let mut ok_wallets: Vec<WalletOk> = Vec::new();
    let mut results: Vec<MintResult> = Vec::new();
    for h in check_handles {
        match h.await {
            Ok(Ok(w)) => ok_wallets.push(w),
            Ok(Err(r)) => results.push(r),
            Err(e) => log_always(reporter.as_ref(), format!("check join: {e}")),
        }
    }
    log_always(
        reporter.as_ref(),
        format!(
            "Checks: {}/{} ready · {} skip · {} ETH/mint + ~{} ETH gas{}",
            ok_wallets.len(),
            selected.len(),
            results.len(),
            list.token_price,
            wei_eth(mint_gas_cost),
            if forward_to.is_some() { " + forward reserve" } else { "" }
        ),
    );
    if ok_wallets.is_empty() {
        report_phase(
            reporter.as_ref(),
            "error",
            "No wallet passed nonce/balance/minted checks",
        );
        return finish(
            slug,
            chain_for_rpc,
            &list.name,
            opts.dry_run,
            started,
            results,
            Some(format!("{:?}", col.address)),
            mint_log_path,
            reporter.as_ref(),
        );
    }
    for w in &ok_wallets {
        report_wallet(
            reporter.as_ref(),
            w.signer.address(),
            Some(WalletStatus::Wait),
            Some(format!(
                "ready qty={} · waiting {}",
                w.qty,
                fire_at.map(fmt_utc).unwrap_or_else(|| "T0".into())
            )),
            None,
            None,
        );
    }

    let waiting: Vec<Address> = ok_wallets.iter().map(|w| w.signer.address()).collect();

    // Wait until prep window (T−5s). Re-read on-chain start so a delayed list
    // cannot fire against the stale API timestamp.
    if let Some(at) = fire_at {
        let prep_at = at.saturating_sub(PREP_LEAD_SECS);
        if now_unix() < prep_at {
            sleep_until_open(prep_at, at, &cancel, reporter.as_ref(), &waiting)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
        }
    }
    if cancelled(&cancel) {
        bail!("cancelled by user");
    }

    // Declared here, assigned by the resample: nothing signs with a tip sampled
    // at task start, which may be minutes or hours stale.
    let mut max_priority_fee;
    {
        let (mf, pf) = sample_scatter_fees(&rpc, &gas, chain_id, reporter.as_ref()).await;
        max_fee = mf;
        max_priority_fee = pf;
        gas_reserve = U256::from(gas_limit)
            .saturating_mul(max_fee)
            .saturating_add(if forward_to.is_some() {
                U256::from(80_000u64).saturating_mul(max_fee)
            } else {
                U256::ZERO
            });
        log_always(
            reporter.as_ref(),
            format!("T-5s fees max_fee={max_fee} wei tip={max_priority_fee} wei"),
        );
    }

    report_phase(
        reporter.as_ref(),
        "prep",
        format!(
            "Pre-sign {} wallet(s) · gas={gas_limit} · list `{}`",
            ok_wallets.len(),
            list.name
        ),
    );

    let concurrency = DEFAULT_CONCURRENCY.min(ok_wallets.len().max(1));
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut prep_handles = Vec::new();

    for w in ok_wallets {
        let signer = w.signer;
        let qty = w.qty;
        let value = w.value;
        let permit = match sem.clone().acquire_owned().await {
            Ok(p) => p,
            Err(_) => break,
        };
        let rpc = rpc.clone();
        let list = list.clone();
        let col_addr = col.address;
        let chain_id = chain_id;
        let data = if list.public {
            encode_public_mint(list.root, qty as u64)
        } else {
            Bytes::new()
        };
        let reporter = reporter.clone();
        let cancel = cancel.clone();
        let dry_run = opts.dry_run;
        let col_chain_id = col.chain_id;
        let gas_reserve = gas_reserve;

        prep_handles.push(tokio::spawn(async move {
            let _permit = permit;
            let addr = signer.address();
            if cancelled(&cancel) {
                return Err((addr, "cancelled by user".into()));
            }
            report_wallet(
                reporter.as_ref(),
                addr,
                Some(WalletStatus::Calldata),
                Some(format!("qty={qty} value={value} wei")),
                None,
                None,
            );

            let data = if list.public {
                data
            } else {
                match scatter::fetch_mint_transaction(
                    col_addr,
                    col_chain_id,
                    addr,
                    &list.id,
                    qty,
                )
                .await
                {
                    Ok(tx) => tx.data,
                    Err(e) => return Err((addr, format!("scatter API: {e}"))),
                }
            };

            // Fresh balance at T−5s — a wallet can be drained during the wait.
            if let Ok(bal) = rpc.balance(&addr).await {
                let need = value.saturating_add(gas_reserve);
                if bal < need {
                    return Err((
                        addr,
                        format!(
                            "low balance at fire: have {} ETH, need {} ETH",
                            wei_eth(bal),
                            wei_eth(need)
                        ),
                    ));
                }
            }

            let nonce = match rpc.nonce(&addr).await {
                Ok(n) => n,
                Err(e) => return Err((addr, format!("nonce: {e}"))),
            };
            let tx = BuiltTx {
                chain_id,
                nonce,
                to: col_addr,
                value,
                data: data.clone(),
                gas_limit,
                max_fee,
                max_priority_fee,
            };
            let (raw, hash) = match sign_transaction(&signer, &tx) {
                Ok(x) => x,
                Err(e) => return Err((addr, format!("sign: {e}"))),
            };
            report_wallet(
                reporter.as_ref(),
                addr,
                Some(WalletStatus::Sim),
                Some(format!(
                    "signed {} nonce={nonce} qty={qty}{}",
                    shorten_hash(&hash),
                    if dry_run { " (dry)" } else { "" }
                )),
                Some(hash),
                None,
            );
            Ok(Prepared {
                signer,
                raw,
                hash,
                nonce,
                qty,
                value,
                to: col_addr,
                data,
                gas_limit,
            })
        }));
    }

    let mut prepared = Vec::new();
    for h in prep_handles {
        match h.await {
            Ok(Ok(p)) => prepared.push(p),
            Ok(Err((addr, e))) => {
                report_wallet(
                    reporter.as_ref(),
                    addr,
                    Some(WalletStatus::Failed),
                    None,
                    None,
                    Some(e.clone()),
                );
                results.push(fail_result(addr, e));
            }
            Err(e) => log_always(reporter.as_ref(), format!("prep join: {e}")),
        }
    }

    if prepared.is_empty() {
        return finish(
            slug,
            chain_for_rpc,
            &list.name,
            opts.dry_run,
            started,
            results,
            Some(format!("{:?}", col.address)),
            mint_log_path,
            reporter.as_ref(),
        );
    }

    if opts.dry_run {
        for p in prepared {
            report_wallet(
                reporter.as_ref(),
                p.signer.address(),
                Some(WalletStatus::DryRunOk),
                Some(format!("pre-signed {}", shorten_hash(&p.hash))),
                Some(p.hash),
                None,
            );
            results.push(MintResult {
                address: p.signer.address(),
                tx_hash: Some(p.hash),
                status: WalletStatus::DryRunOk,
                gas_used: Some(gas_limit),
                block_number: None,
                error: None,
            });
        }
        return finish(
            slug,
            chain_for_rpc,
            &list.name,
            true,
            started,
            results,
            Some(format!("{:?}", col.address)),
            mint_log_path,
            reporter.as_ref(),
        );
    }

    // Refresh on-chain start at T0 — owner can push the list later.
    if let Some(ts) = read_onchain_start(&rpc, col.address, list.root).await {
        fire_at = Some(fire_at.map(|a| a.max(ts)).unwrap_or(ts));
        if ts > now_unix() {
            log_always(
                reporter.as_ref(),
                format!("On-chain start still closed until {}", fmt_utc(ts)),
            );
        }
    }
    if let Some(at) = fire_at {
        if now_unix() < at {
            sleep_until_open(at, at, &cancel, reporter.as_ref(), &[])
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        }
    }
    if cancelled(&cancel) {
        bail!("cancelled by user");
    }

    {
        let (mf, pf) = sample_scatter_fees(&rpc, &gas, chain_id, reporter.as_ref()).await;
        if mf > max_fee {
            log_always(
                reporter.as_ref(),
                format!("T0 fee bump {max_fee} → {mf} wei — re-signing {}", prepared.len()),
            );
            for p in prepared.iter_mut() {
                let tx = BuiltTx {
                    chain_id,
                    nonce: p.nonce,
                    to: p.to,
                    value: p.value,
                    data: p.data.clone(),
                    gas_limit: p.gas_limit,
                    max_fee: mf,
                    max_priority_fee: pf,
                };
                match sign_transaction(&p.signer, &tx) {
                    Ok((raw, hash)) => {
                        p.raw = raw;
                        p.hash = hash;
                    }
                    Err(e) => log_always(reporter.as_ref(), format!("re-sign {}: {e}", p.signer.address())),
                }
            }
            max_fee = mf;
            max_priority_fee = pf;
        }
    }

    report_phase(
        reporter.as_ref(),
        "fire",
        format!("BLAST {} Scatter tx(s)", prepared.len()),
    );

    let send_sem = Arc::new(Semaphore::new(concurrency));
    let mut send_handles = Vec::new();
    for p in prepared {
        let permit = match send_sem.clone().acquire_owned().await {
            Ok(x) => x,
            Err(_) => break,
        };
        let rpc = rpc.clone();
        let reporter = reporter.clone();
        let dest = forward_to;
        let nft = col.address;
        send_handles.push(tokio::spawn(async move {
            let addr = p.signer.address();
            let send_res = rpc.race_send(&p.raw).await;
            drop(permit);
            match send_res {
                Ok(tx_hash) => {
                    report_wallet(
                        reporter.as_ref(),
                        addr,
                        Some(WalletStatus::Sent),
                        Some(format!("SEND OK {}", shorten_hash(&tx_hash))),
                        Some(tx_hash),
                        None,
                    );
                    match rpc.wait_for_receipt(&tx_hash, RECEIPT_WAIT_SECS).await {
                        Ok(receipt) => {
                            let info = rpc::parse_receipt(&receipt);
                            if info.success {
                                let mut detail = format!("block={}", info.block_number);
                                if let Some(dest) = dest {
                                    let fwd = forward::forward_minted_from_receipt(
                                        &rpc,
                                        &p.signer,
                                        &nft,
                                        dest,
                                        &receipt,
                                        chain_id,
                                        max_fee,
                                        max_priority_fee,
                                        false,
                                        Some(reporter.as_ref()),
                                    )
                                    .await;
                                    match fwd {
                                        Ok(rep) => detail = format!("{detail} · {}", rep.summary()),
                                        Err(e) => {
                                            detail = format!("{detail} · fwd fail: {e}");
                                        }
                                    }
                                }
                                report_wallet(
                                    reporter.as_ref(),
                                    addr,
                                    Some(WalletStatus::Confirmed),
                                    Some(detail),
                                    Some(tx_hash),
                                    None,
                                );
                                MintResult {
                                    address: addr,
                                    tx_hash: Some(tx_hash),
                                    status: WalletStatus::Confirmed,
                                    gas_used: Some(info.gas_used),
                                    block_number: Some(info.block_number),
                                    error: None,
                                }
                            } else {
                                let err = format!("reverted block={}", info.block_number);
                                report_wallet(
                                    reporter.as_ref(),
                                    addr,
                                    Some(WalletStatus::Failed),
                                    None,
                                    Some(tx_hash),
                                    Some(err.clone()),
                                );
                                MintResult {
                                    address: addr,
                                    tx_hash: Some(tx_hash),
                                    status: WalletStatus::Failed,
                                    gas_used: Some(info.gas_used),
                                    block_number: Some(info.block_number),
                                    error: Some(err),
                                }
                            }
                        }
                        Err(e) => {
                            let err = format!("receipt: {e}");
                            report_wallet(
                                reporter.as_ref(),
                                addr,
                                Some(WalletStatus::Sent),
                                Some("sent, receipt timeout".into()),
                                Some(tx_hash),
                                Some(err.clone()),
                            );
                            MintResult {
                                address: addr,
                                tx_hash: Some(tx_hash),
                                status: WalletStatus::Sent,
                                gas_used: None,
                                block_number: None,
                                error: Some(err),
                            }
                        }
                    }
                }
                Err(e) => {
                    let err = format!("send: {e}");
                    report_wallet(
                        reporter.as_ref(),
                        addr,
                        Some(WalletStatus::Failed),
                        None,
                        None,
                        Some(err.clone()),
                    );
                    fail_result(addr, err)
                }
            }
        }));
    }

    for h in send_handles {
        match h.await {
            Ok(r) => results.push(r),
            Err(e) => log_always(reporter.as_ref(), format!("send join: {e}")),
        }
    }

    finish(
        slug,
        chain_for_rpc,
        &list.name,
        false,
        started,
        results,
        Some(format!("{:?}", col.address)),
        mint_log_path,
        reporter.as_ref(),
    )
}

struct Prepared {
    signer: Signer,
    raw: Bytes,
    hash: B256,
    nonce: u64,
    #[allow(dead_code)]
    qty: u32,
    value: U256,
    to: Address,
    data: Bytes,
    gas_limit: u64,
}

fn finish(
    slug: String,
    chain: &str,
    phase: &str,
    dry_run: bool,
    started: Instant,
    results: Vec<MintResult>,
    nft_contract: Option<String>,
    mint_log_path: Option<String>,
    reporter: &dyn MintReporter,
) -> Result<MintRunSummary> {
    let elapsed = started.elapsed().as_millis() as u64;
    let confirmed = results
        .iter()
        .filter(|r| matches!(r.status, WalletStatus::Confirmed | WalletStatus::DryRunOk))
        .count();
    let failed = results
        .iter()
        .filter(|r| matches!(r.status, WalletStatus::Failed))
        .count();
    report_phase(
        reporter,
        "done",
        format!("Done: {confirmed} ok · {failed} fail · {elapsed}ms"),
    );
    if let Some(ref p) = mint_log_path {
        log_always(reporter, format!("Log file: {p}"));
    }

    let mut export_json = None;
    let mut export_csv = None;
    let run = export::MintRunExport {
        slug: slug.clone(),
        chain: chain.to_string(),
        phase: phase.to_string(),
        started_at: chrono::Utc::now().to_rfc3339(),
        elapsed_ms: elapsed,
        quiet: false,
        skip_preflight: true,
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
        total: results.len(),
    };
    match export::write_mint_results(&run) {
        Ok((json_p, csv_p)) => {
            export_json = Some(export::path_display(&json_p));
            export_csv = Some(export::path_display(&csv_p));
            log_always(
                reporter,
                format!(
                    "Results: {} | {}",
                    export_json.as_deref().unwrap_or("-"),
                    export_csv.as_deref().unwrap_or("-")
                ),
            );
        }
        Err(e) => log_always(reporter, format!("Export failed: {e}")),
    }

    let wallets: Vec<SweepResultRow> = results.iter().cloned().map(SweepResultRow::from).collect();
    Ok(MintRunSummary {
        slug,
        chain: chain.to_string(),
        phase: phase.to_string(),
        dry_run,
        elapsed_ms: elapsed,
        results,
        confirmed,
        failed,
        export_json,
        export_csv,
        wallets,
        nft_contract,
    })
}
