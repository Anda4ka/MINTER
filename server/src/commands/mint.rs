//! The OpenSea mint path. Ported from `lib.rs:1155-1279, 2276-2287, 1417-1430`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use minter_core::api::MintOptions;
use minter_core::progress::MintReporter;

use crate::dto::{MintStatus, RunMintInput};
use crate::reporters::HostMintReporter;
use crate::state::{
    buy_slot, cached_rpc, net_slot, now_unix, now_unix_ms, push_os_buy_result, run_state, AppState,
    MintBusyGuard, MintRunSnapshot, MintSnapshotGuard, OsBuyResult, RunLabel,
};

fn mint_chain_override(chain: Option<&str>) -> Option<String> {
    chain
        .map(str::trim)
        .filter(|c| !c.is_empty() && *c != "auto")
        .map(str::to_owned)
}

pub async fn run_mint(
    state: &Arc<AppState>,
    input: RunMintInput,
) -> Result<minter_core::MintRunSummary, String> {
    let busy = MintBusyGuard::try_acquire_cancellable(&state.run_state, &state.run_id)?;
    let session = state.session.lock().clone();
    let dry_run = input.dry_run.unwrap_or(session.dry_run);
    let chain_override = mint_chain_override(input.chain_override.as_deref());
    let snapshot = MintSnapshotGuard::start(
        state,
        &busy,
        RunLabel {
            task_id: input.task_id,
            task_name: input.task_name,
            slug: Some(input.slug.clone()),
            dry_run,
            started_at: now_unix(),
            kind: crate::state::run_kind::MINT.to_string(),
        },
        chain_override.clone(),
    );
    let out = async {
    let wallets = input.wallet_addresses.and_then(|v| {
        let v: Vec<String> = v.into_iter().filter(|s| !s.trim().is_empty()).collect();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    });
    // Validate at_time early for clearer UI errors
    let at_time = if let Some(ref raw) = input.at_time {
        match minter_core::parse_at_time_unix(raw) {
            Ok(None) => None,
            Ok(Some(ts)) => Some(ts.to_string()),
            Err(e) => {
                return Err(e);
            }
        }
    } else {
        None
    };
    let opts = MintOptions {
        slug: input.slug,
        quantity: input.quantity.unwrap_or(1).max(1),
        dry_run,
        auto_phase: input.phase_index.is_none(),
        phase_index: input.phase_index,
        at_time,
        use_gql: None,
        // The task must opt into bypass, even on profiles with legacy fast defaults.
        skip_preflight: Some(false),
        quiet: Some(false),
        priority_fee_gwei: input.priority_fee_gwei,
        gas_limit: input.gas_limit,
        wallet_addresses: wallets,
        chain_override,
        proxy_overrides: input.proxy_overrides,
        wallet_quantities: input.wallet_quantities,
        skip_estimate_on_open: Some(input.skip_estimate_on_open.unwrap_or(false)),
        use_flashbots: input.use_flashbots,
        auto_forward: input.auto_forward,
        forward_to: input.forward_to,
        // Engine mode comes from settings via the Session (Phase 2.5).
        execution_engine: None,
        strategy: None,
        strategy_execution: None,
    };
    // A Task Start is an explicit operator action; no extra confirmation.
    let confirm = if dry_run {
        input.confirm.unwrap_or_default()
    } else {
        "LIVE".to_string()
    };
    // Reset one-shot first-confirm gate for this run
    state.mint_first_confirm.store(false, Ordering::SeqCst);
    let beep = session.settings.beep;
    let reporter: Arc<dyn MintReporter> = Arc::new(HostMintReporter {
        state: state.clone(),
        run_id: busy.run_id(),
        first_confirm: state.mint_first_confirm.clone(),
        beep,
    });
    let cancel = state.arm_mint_cancel(busy.run_id());
    session
        .run_opensea_mint_cancellable(opts, &confirm, reporter, cancel)
        .await
        .map_err(|e| {
            let s = e.to_string();
            let lower = s.to_lowercase();
            if lower.contains("chain")
                && (lower.contains("mismatch") || lower.contains("wrong network"))
            {
                // Keep the original error — it names the actual chains, which
                // is the one detail the user needs to fix the run. The canned
                // message rendered literally as "collection expects
                // 'collection', RPC reports 'RPC'".
                format!(
                    "{s} — open Settings → Connection and set an RPC / Alchemy network matching the collection"
                )
            } else if lower.contains("401") || lower.contains("unauthorized") {
                format!("{} ({s})", minter_core::reauth_required_message())
            } else {
                s
            }
        })
    }.await;
    snapshot.finish(&out);
    out
}

pub fn mint_snapshot(state: &Arc<AppState>, run_id: Option<u64>) -> Option<MintRunSnapshot> {
    let snapshots = state.mint_snapshots.lock();
    snapshots
        .iter()
        .rev()
        .find(|s| run_id.is_none_or(|id| s.run_id == id))
        .cloned()
}

/// What is running right now, if anything.
///
/// The browser client is not the only thing that knows about a run: it can be
/// reloaded or replaced mid-mint. This is how the page that comes back learns
/// there is a run to adopt, and which of its task cards owns it.
pub fn mint_status(state: &Arc<AppState>) -> MintStatus {
    let st = state.run_state.load(Ordering::SeqCst);
    let running = st != run_state::IDLE;
    let label = if running {
        state.run_label.lock().clone().unwrap_or_default()
    } else {
        RunLabel::default()
    };
    MintStatus {
        running,
        cancellable: st == run_state::RUNNING_CANCELLABLE,
        run_id: if running {
            state.run_id.load(Ordering::SeqCst)
        } else {
            0
        },
        task_id: label.task_id,
        task_name: label.task_name,
        slug: label.slug,
        dry_run: label.dry_run,
        started_at: label.started_at,
        kind: if running && label.kind.is_empty() {
            // Legacy labels predate the field; a running slot was a mint.
            crate::state::run_kind::MINT.to_string()
        } else {
            label.kind
        },
    }
}

pub fn cancel_mint(state: &Arc<AppState>, expected_run_id: Option<u64>) -> Result<String, String> {
    let target = state.mint_cancel.lock();
    // Single load: "running?" and "cancellable?" are one atomic, so Stop can no
    // longer observe a half-published state and wrongly report a cancellable
    // run as unstoppable.
    let st = state.run_state.load(Ordering::SeqCst);
    if st == run_state::IDLE {
        return Ok("No mint running".into());
    }
    let run_id = state.run_id.load(Ordering::SeqCst);
    if expected_run_id.is_some_and(|id| id != run_id) {
        return Err("The selected mint is no longer active; the current run was not stopped.".into());
    }
    // Only some money paths poll the cancel token. Reporting "cancel requested"
    // for the others (raw_mint, sweeps, disperse) told the operator their funds
    // were held back while the sends carried on to completion.
    if st != run_state::RUNNING_CANCELLABLE {
        return Err("This operation cannot be stopped mid-run — it will finish on its own.".into());
    }
    let Some((_, cancel)) = target.as_ref().filter(|(id, _)| *id == run_id) else {
        return Ok("No mint running".into());
    };
    cancel.store(true, Ordering::SeqCst);
    Ok("Stopping… cancel requested".into())
}

pub fn mint_running(state: &Arc<AppState>) -> bool {
    state.mint_running()
}

pub async fn list_drop_phases(
    state: &Arc<AppState>,
    slug: String,
) -> Result<minter_core::DropPhasesResult, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .list_drop_phases(&slug)
        .await
        .map_err(|e| e.to_string())
}

pub async fn list_scatter_lists(
    state: &Arc<AppState>,
    slug: String,
) -> Result<minter_core::DropPhasesResult, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .list_scatter_lists(&slug)
        .await
        .map_err(|e| e.to_string())
}

pub async fn run_scatter_mint(
    state: &Arc<AppState>,
    input: RunMintInput,
) -> Result<minter_core::MintRunSummary, String> {
    let busy = MintBusyGuard::try_acquire_cancellable(&state.run_state, &state.run_id)?;
    let session = state.session.lock().clone();
    let dry_run = input.dry_run.unwrap_or(session.dry_run);
    let chain_override = mint_chain_override(input.chain_override.as_deref());
    let snapshot = MintSnapshotGuard::start(
        state,
        &busy,
        RunLabel {
            task_id: input.task_id,
            task_name: input.task_name,
            slug: Some(input.slug.clone()),
            dry_run,
            started_at: now_unix(),
            kind: crate::state::run_kind::SCATTER.to_string(),
        },
        chain_override.clone(),
    );
    let out = async {
        let wallets = input.wallet_addresses.and_then(|v| {
            let v: Vec<String> = v.into_iter().filter(|s| !s.trim().is_empty()).collect();
            if v.is_empty() {
                None
            } else {
                Some(v)
            }
        });
        let at_time = if let Some(ref raw) = input.at_time {
            match minter_core::parse_at_time_unix(raw) {
                Ok(None) => None,
                Ok(Some(ts)) => Some(ts.to_string()),
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        let opts = MintOptions {
            slug: input.slug,
            quantity: input.quantity.unwrap_or(1).max(1),
            dry_run,
            auto_phase: input.phase_index.is_none(),
            phase_index: input.phase_index,
            at_time,
            use_gql: None,
            skip_preflight: None,
            quiet: Some(false),
            priority_fee_gwei: input.priority_fee_gwei,
            gas_limit: input.gas_limit,
            wallet_addresses: wallets,
            chain_override,
            proxy_overrides: input.proxy_overrides,
            wallet_quantities: input.wallet_quantities,
            skip_estimate_on_open: Some(input.skip_estimate_on_open.unwrap_or(true)),
            use_flashbots: input.use_flashbots,
            auto_forward: input.auto_forward,
            forward_to: input.forward_to,
            // Scatter stays on the legacy path in this session: TxIntent parity
            // for the scatter command is not accepted yet (prompt §3.2).
            execution_engine: Some("legacy".to_string()),
            strategy: None,
            strategy_execution: None,
        };
        let confirm = if dry_run {
            input.confirm.unwrap_or_default()
        } else {
            "LIVE".to_string()
        };
        state.mint_first_confirm.store(false, Ordering::SeqCst);
        let beep = session.settings.beep;
        let reporter: Arc<dyn MintReporter> = Arc::new(HostMintReporter {
            state: state.clone(),
            run_id: busy.run_id(),
            first_confirm: state.mint_first_confirm.clone(),
            beep,
        });
        let cancel = state.arm_mint_cancel(busy.run_id());
        session
            .run_scatter_mint_cancellable(opts, &confirm, reporter, cancel)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    snapshot.finish(&out);
    out
}

pub fn parse_at_time(raw: String) -> Result<Option<i64>, String> {
    minter_core::parse_at_time_unix(&raw)
}

pub async fn scan_os_listings(
    state: &Arc<AppState>,
    slug: String,
    classify: Option<bool>,
) -> Result<minter_core::os_market::OsListingsReport, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_listings(&rest, &slug, classify.unwrap_or(true))
        .await
        .map_err(|e| e.to_string())
}

pub async fn poll_os_listings(
    state: &Arc<AppState>,
    slug: String,
    classify_new: Option<u32>,
    traits: Option<Vec<minter_core::os_market::OsTraitFilter>>,
    deep: Option<bool>,
) -> Result<minter_core::os_market::OsListingsReport, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    let traits = traits.unwrap_or_default();
    let classify = classify_new.unwrap_or(if traits.is_empty() { 3 } else { 8 });
    minter_core::os_market::poll_collection_listings(
        &rest,
        &slug,
        classify,
        &traits,
        deep.unwrap_or(false),
    )
    .await
    .map_err(|e| e.to_string())
}

pub async fn os_collection_info(
    state: &Arc<AppState>,
    slug: String,
) -> Result<minter_core::os_market::OsCollectionInfo, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_info(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

pub async fn os_collection_sales(
    state: &Arc<AppState>,
    slug: String,
) -> Result<Vec<minter_core::os_market::OsSaleRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_sales(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

pub async fn os_collection_traits(
    state: &Arc<AppState>,
    slug: String,
) -> Result<minter_core::os_market::OsCollectionTraits, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_traits(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

/// Chart terminal bootstrap: sales + listing events for a lookback window.
pub async fn os_chart_events(
    state: &Arc<AppState>,
    slug: String,
    after: Option<i64>,
) -> Result<minter_core::os_market::OsChartEventsReport, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_chart_events(&rest, &slug, after.unwrap_or(0))
        .await
        .map_err(|e| e.to_string())
}

/// Terminal header + chart history: floor, 1h/24h change, 24h volume, holders,
/// authoritative floor_prices series. Server-side caches keep it off the hot
/// listings cadence (stats ~45 s, floor history ~90 s per collection). The
/// 1H/24H header metrics always come from a one_day series; `timeframe` only
/// selects the granularity of `floorHistory` the chart consumes.
pub async fn os_collection_dashboard(
    state: &Arc<AppState>,
    slug: String,
    timeframe: Option<String>,
) -> Result<minter_core::os_market::OsCollectionDashboard, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    let tf = timeframe.filter(|d| !d.trim().is_empty());
    minter_core::os_market::fetch_collection_dashboard(&rest, &slug, tf.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Feed the live listed count (known exactly from the book poll) into the
/// cached dashboard so LISTED / % never waits for the next stats refresh.
/// Supply comes from the page's collection info; without it the % is skipped.
pub fn os_dashboard_note_listed(
    _state: &Arc<AppState>,
    slug: &str,
    listed: u64,
    supply: Option<u64>,
) {
    minter_core::os_market::note_dashboard_listed(slug, listed, supply);
}

/// Universal activity tape: targeted sale + listing pages plus one mixed
/// page, merged with per-kind quotas into a single row model.
pub async fn os_collection_activity(
    state: &Arc<AppState>,
    slug: String,
) -> Result<Vec<minter_core::os_market::OsActivityRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_activity(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

/// Bid side of the depth profile: standing collection/trait offers as
/// per-NFT price levels (server-side 30 s cache — offers move slowly).
pub async fn os_depth_bids(
    state: &Arc<AppState>,
    slug: String,
) -> Result<Vec<minter_core::os_market::OsBidLevel>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    minter_core::os_market::fetch_collection_depth_bids(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuyOsListingInput {
    pub token_id: u64,
    pub price_eth: f64,
    pub price_wei: String,
    pub order_hash: String,
    pub protocol: String,
    pub chain: String,
    pub contract: Option<String>,
    pub tags: Option<Vec<String>>,
    pub is_leg: Option<bool>,
    pub wallet: String,
    pub dry_run: Option<bool>,
}

pub async fn buy_os_listing(
    state: &Arc<AppState>,
    input: BuyOsListingInput,
) -> Result<String, String> {
    // Own permit, outside `net_limit`: a slow listings scan used to eat every
    // net slot and the buy click bounced with "Too many network checks".
    // Taken FIRST, before the busy guard: the wait (≤8 s) must not hold the
    // money-path flag, so background polls keep running and a mint that
    // starts meanwhile simply wins the slot instead of queueing behind us.
    let _slot = buy_slot(state).await?;
    // Same MintBusyGuard as every other money path (audit B1): the buy signs
    // with a Session clone, and a concurrent mint/transfer signing with the
    // same wallet broadcasts two transactions with conflicting nonces.
    // NON-cancellable on purpose — an in-flight Seaport fulfillment cannot
    // be safely aborted mid-broadcast, so Stop must not promise it can.
    // This also covers `lock_vault`'s `mint_running()` check: locking can no
    // longer report "Locked" while the buy still holds a signer copy.
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    let want = minter_core::mint_ops::normalize_addr_key(&input.wallet);
    let pinned = super::ui_state::load_wallet_meta(state)?
        .buyer_wallet
        .as_deref()
        .map(minter_core::mint_ops::normalize_addr_key)
        .filter(|s| !s.is_empty());
    match pinned {
        None => return Err("Pin a buyer wallet first (OS Buy ★)".into()),
        Some(p) if p != want => {
            return Err("Buy only from the pinned buyer wallet".into());
        }
        _ => {}
    }
    let signer = session
        .signers
        .iter()
        .find(|s| minter_core::mint_ops::normalize_addr_key(&format!("{:?}", s.address())) == want)
        .cloned()
        .ok_or_else(|| "Wallet not in unlocked vault".to_string())?;
    let chain = if input.chain.trim().is_empty() {
        "robinhood"
    } else {
        input.chain.trim()
    };
    let urls = minter_core::api::collect_rpc_urls_for_chain(&session.env, Some(chain), &[]);
    if urls.is_empty() {
        return Err(format!("No RPC for chain {chain}"));
    }
    let rpc = cached_rpc(state, chain, urls);
    let row = minter_core::os_market::OsListingRow {
        token_id: input.token_id,
        price_eth: input.price_eth,
        price_wei: input.price_wei,
        order_hash: input.order_hash,
        protocol: input.protocol,
        chain: chain.to_string(),
        contract: input.contract.unwrap_or_default(),
        tags: input.tags.unwrap_or_default(),
        is_leg: input.is_leg.unwrap_or(false),
        rarity_rank: None,
        rarity_of: None,
        image_url: None,
        created_at: None,
    };
    let dry = input.dry_run.unwrap_or(session.dry_run);
    let gas = minter_core::types::GasParams::from_env(&session.env);
    // Publish what the slot is occupied by, so a page that reloads mid-buy
    // sees "OS BUY" instead of adopting a mint that does not exist. Set just
    // before the network call and cleared right after — the guard's drop
    // makes the label unobservable on early returns anyway (mint_status only
    // reads it while the run state is not IDLE).
    *state.run_label.lock() = Some(RunLabel {
        task_id: None,
        task_name: Some("OS BUY".into()),
        slug: None,
        dry_run: dry,
        started_at: now_unix(),
        kind: crate::state::run_kind::BUY.to_string(),
    });
    let outcome = minter_core::os_market::buy_listing(
        &rest,
        &row,
        &signer,
        &rpc,
        &gas,
        session.settings.gas_limit.max(250_000),
        dry,
    )
    .await
    .map_err(|e| e.to_string());
    *state.run_label.lock() = None;
    let outcome = outcome?;
    match outcome {
        minter_core::os_market::BuyOutcome::DryRun(msg) => Ok(msg),
        minter_core::os_market::BuyOutcome::Sent(sent) => {
            // Reply as soon as the tx is broadcast. Waiting up to 90 s for the
            // receipt here froze every BUY button and the sniper behind one
            // pending tx; the detached task below records the outcome where
            // `os_buy_results` can serve it to the UI.
            let token_id = input.token_id;
            let chain = chain.to_string();
            let state = state.clone();
            let rpc = rpc.clone();
            let sent = minter_core::os_market::BuySent {
                hash: sent.hash,
                fun: sent.fun,
            };
            let reply = format!(
                "{} {:?} broadcast — confirming on chain…",
                sent.fun, sent.hash
            );
            tokio::spawn(async move {
                let confirm = minter_core::os_market::confirm_buy(&rpc, &sent, 90)
                    .await
                    .unwrap_or_else(|e| {
                        minter_core::os_market::BuyConfirm::Unconfirmed(e.to_string())
                    });
                push_os_buy_result(
                    &state,
                    OsBuyResult {
                        token_id,
                        chain,
                        tx_hash: format!("{:?}", sent.hash),
                        ok: confirm.is_success(),
                        message: confirm.message().to_string(),
                        at: now_unix_ms(),
                    },
                );
            });
            Ok(reply)
        }
    }
}

/// Recent buy confirmations for the UI: the broadcast reply returns before the
/// receipt lands, so the page polls this until its SENDING rows resolve.
pub fn os_buy_results(state: &Arc<AppState>) -> Vec<OsBuyResult> {
    state.os_buy_results.lock().clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{run_state, test_state, MintBusyGuard};
    use std::sync::atomic::Ordering;

    fn buy_input() -> BuyOsListingInput {
        BuyOsListingInput {
            token_id: 7,
            price_eth: 0.1,
            price_wei: "100000000000000000".into(),
            order_hash: "0xoh".into(),
            protocol: "seaport".into(),
            chain: "robinhood".into(),
            contract: None,
            tags: None,
            is_leg: None,
            wallet: "0xabc".into(),
            dry_run: Some(true),
        }
    }

    /// Audit B1: a buy and a mint/transfer must never sign with the same
    /// wallet concurrently — two broadcasts from one key conflict on the
    /// nonce. Proves `buy_os_listing` takes the money-path guard: with the
    /// slot held (as any mint would hold it), the buy refuses with the busy
    /// message BEFORE touching the vault or the network.
    #[tokio::test]
    async fn buy_refuses_while_a_mint_holds_the_money_slot() {
        let st = Arc::new(test_state());
        st.run_state
            .store(run_state::RUNNING_CANCELLABLE, Ordering::SeqCst);
        let err = buy_os_listing(&st, buy_input()).await.unwrap_err();
        assert_eq!(
            err,
            minter_core::mint_busy_message(),
            "the buy must bounce off the shared guard, got: {err}"
        );
    }

    /// Audit B1, other direction: a non-cancellable money path (raw mint,
    /// sweep, disperse — exactly the paths that take `try_acquire`) also
    /// excludes the buy.
    #[tokio::test]
    async fn buy_refuses_while_a_non_cancellable_transfer_holds_the_slot() {
        let st = Arc::new(test_state());
        st.run_state.store(run_state::RUNNING, Ordering::SeqCst);
        let err = buy_os_listing(&st, buy_input()).await.unwrap_err();
        assert_eq!(err, minter_core::mint_busy_message());
    }

    /// Audit B1: `lock_vault` must not report "Locked" while a buy is still
    /// signing with its Session clone. The buy holds the same
    /// `MintBusyGuard` a mint does, so the existing `mint_running()` check
    /// covers it — proven here by holding the guard exactly as the buy does.
    #[tokio::test]
    async fn manual_lock_refuses_while_a_buy_holds_the_money_slot() {
        let st = Arc::new(test_state());
        let _buy_guard = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
        let err = super::super::vault::lock_vault(&st).unwrap_err();
        assert!(
            err.contains("Cannot lock vault"),
            "lock must refuse during an in-flight buy, got: {err}"
        );
        drop(_buy_guard);
        assert!(super::super::vault::lock_vault(&st).is_ok());
    }

    /// The buy publishes its identity, so a reloaded page can tell the
    /// slot's occupant is a buy (not adoptable as a mint) — and Stop is
    /// honestly reported as impossible for it.
    #[tokio::test]
    async fn a_buy_in_flight_reports_kind_buy_and_is_not_cancellable() {
        let st = Arc::new(test_state());
        *st.run_label.lock() = Some(RunLabel {
            task_id: None,
            task_name: Some("OS BUY".into()),
            slug: None,
            dry_run: false,
            started_at: now_unix(),
            kind: crate::state::run_kind::BUY.to_string(),
        });
        // Non-cancellable RUNNING, exactly as buy_os_listing acquires it.
        let _g = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
        let ms = mint_status(&st);
        assert!(ms.running);
        assert!(
            !ms.cancellable,
            "a buy cannot be safely stopped mid-broadcast"
        );
        assert_eq!(ms.kind, crate::state::run_kind::BUY);
        assert_eq!(ms.task_name.as_deref(), Some("OS BUY"));
        assert_eq!(
            cancel_mint(&st, None).unwrap_err(),
            "This operation cannot be stopped mid-run — it will finish on its own."
        );
    }

    /// Legacy labels (pre-`kind`) still read as a mint while running.
    #[test]
    fn mint_status_defaults_an_untyped_running_label_to_mint() {
        let st = Arc::new(test_state());
        *st.run_label.lock() = Some(RunLabel::default());
        let _g = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
        assert_eq!(mint_status(&st).kind, crate::state::run_kind::MINT);
    }

    #[tokio::test]
    async fn task_snapshots_keep_the_request_chain_and_distinguish_scatter() {
        let st = Arc::new(test_state());
        let input = || {
            serde_json::from_value(serde_json::json!({
                "slug": "test",
                "chainOverride": " base ",
                "atTime": "invalid time"
            }))
            .unwrap()
        };

        assert!(run_mint(&st, input()).await.is_err());
        let mint = serde_json::to_value(mint_snapshot(&st, None)).unwrap();
        assert_eq!(mint["chain"], "base");
        assert_eq!(mint["kind"], "mint");

        assert!(run_scatter_mint(&st, input()).await.is_err());
        let scatter = serde_json::to_value(mint_snapshot(&st, None)).unwrap();
        assert_eq!(scatter["chain"], "base");
        assert_eq!(scatter["kind"], "scatter");
    }
}
