//! Arbitrary-contract paths: raw mint, timed sniper, probes.
//! Ported from `lib.rs:735-760, 1553-1681`.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use minter_core::progress::MintReporter;

use crate::dto::{CustomAdaptRunInput, CustomDecodeInput, RawMintInput, RawProbeInput};
use crate::host::confirm_live_spend;
use crate::reporters::HostMintReporter;
use crate::state::{
    net_slot, now_unix, run_kind, AppState, MintBusyGuard, MintSnapshotGuard, RunLabel,
};

fn raw_label(contract: &str, dry_run: bool) -> RunLabel {
    RunLabel {
        kind: run_kind::RAW.into(),
        slug: Some(contract.into()),
        dry_run,
        started_at: now_unix(),
        ..RunLabel::default()
    }
}

pub async fn raw_mint(
    state: &Arc<AppState>,
    input: RawMintInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    let snapshot = MintSnapshotGuard::start(
        state,
        &busy,
        raw_label(&input.contract, dry_run),
        Some(input.chain.clone()),
    );
    let out = async {
        // Arbitrary contract + calldata + value: the highest-risk command in the
        // app. Show exactly what will be signed.
        confirm_live_spend(
            state.host.as_ref(),
            dry_run,
            "raw contract call",
            &[
                ("Chain", input.chain.clone()),
                ("Contract", input.contract.clone()),
                ("Function", input.function.clone()),
                (
                    "Value per wallet (ETH)",
                    input.value_eth.clone().unwrap_or_else(|| "0".into()),
                ),
            ],
        )
        .await?;
        let session = state.session.lock().clone();
        state.mint_first_confirm.store(false, Ordering::SeqCst);
        let reporter = HostMintReporter {
            state: state.clone(),
            run_id: busy.run_id(),
            first_confirm: state.mint_first_confirm.clone(),
            beep: false,
        };
        let gas_mult = input
            .gas_multiplier
            .as_deref()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|m| *m > 0.0);
        session
            .raw_mint(
                &input.chain,
                &input.contract,
                &input.function,
                input.params.unwrap_or_default(),
                input.value_eth.as_deref().unwrap_or("0"),
                dry_run,
                input.confirm.as_deref().unwrap_or(""),
                input.wallet_addresses,
                input.use_flashbots.unwrap_or(false),
                input.priority_fee_gwei.as_deref(),
                input.max_fee_gwei.as_deref(),
                gas_mult,
                input.gas_limit,
                input.wallet_params.unwrap_or_default(),
                &reporter,
            )
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    snapshot.finish(&out);
    out
}

pub async fn raw_sniper(
    state: &Arc<AppState>,
    input: minter_core::RawSniperInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let busy = MintBusyGuard::try_acquire_cancellable(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    let snapshot = MintSnapshotGuard::start(
        state,
        &busy,
        raw_label(&input.contract, dry_run),
        Some(input.chain.clone()),
    );
    let out = async {
        // Pre-signed transactions cannot be recalled once the clock fires, so this
        // must be confirmed before any signing happens.
        confirm_live_spend(
            state.host.as_ref(),
            dry_run,
            "raw sniper",
            &[
                ("Chain", input.chain.clone()),
                ("Contract", input.contract.clone()),
                (
                    "Value per wallet (ETH)",
                    input.value_eth.clone().unwrap_or_else(|| "0".into()),
                ),
                (
                    "Fires at",
                    input
                        .at_time
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| "immediately".into()),
                ),
            ],
        )
        .await?;
        let session = state.session.lock().clone();
        state.mint_first_confirm.store(false, Ordering::SeqCst);
        let beep = session.settings.beep;
        let reporter: Arc<dyn MintReporter> = Arc::new(HostMintReporter {
            state: state.clone(),
            run_id: busy.run_id(),
            first_confirm: state.mint_first_confirm.clone(),
            beep,
        });
        let cancel = state.mint_cancel.clone();
        cancel.store(false, Ordering::SeqCst);
        state.cancel_target.store(busy.run_id(), Ordering::SeqCst);
        session
            .raw_sniper(input, cancel, Some(reporter))
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    snapshot.finish(&out);
    out
}

pub async fn probe_raw(
    state: &Arc<AppState>,
    input: RawProbeInput,
) -> Result<minter_core::RawProbeRow, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .probe_raw(
            &input.chain,
            &input.contract,
            input.quantity.unwrap_or(1),
            input.preset.as_deref().unwrap_or("mintBayPublic"),
        )
        .await
        .map_err(|e| e.to_string())
}

/// Custom Contract decode/adapt (Phase 3A): read-only decode + preview.
pub async fn custom_decode(
    state: &Arc<AppState>,
    input: CustomDecodeInput,
) -> Result<minter_core::custom_contract::AdaptPreview, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .custom_decode(&input.chain, &input.tx_hash, input.value_eth.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Thirdweb read-only inspection (Phase 3B): fixture-gated detector.
pub async fn thirdweb_inspect(
    state: &Arc<AppState>,
    input: crate::dto::ThirdwebInspectInput,
) -> Result<minter_core::custom_contract::ThirdwebInspection, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .thirdweb_inspect(&input.chain, &input.contract)
        .await
        .map_err(|e| e.to_string())
}

/// Custom Contract adapt run: per-wallet rebuild of the decoded call through
/// the engine; dry by default, LIVE needs the typed confirm.
pub async fn custom_adapt_run(
    state: &Arc<AppState>,
    input: CustomAdaptRunInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "custom contract adapt",
        &[
            ("Chain", input.chain.clone()),
            ("Source tx", input.tx_hash.clone()),
            (
                "Value per wallet (ETH)",
                input.value_eth.clone().unwrap_or_else(|| "source".into()),
            ),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .custom_adapt_run(
            &input.chain,
            &input.tx_hash,
            input.value_eth.as_deref(),
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.wallet_addresses,
        )
        .await
        .map_err(|e| e.to_string())
}

pub async fn detect_raw_mint(
    state: &Arc<AppState>,
    chain: String,
    contract: String,
    url: String,
    quantity: u64,
) -> Result<minter_core::autodetect::DetectReport, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .detect_raw_mint(&chain, &contract, &url, quantity)
        .await
        .map_err(|e| e.to_string())
}

pub async fn discover_raw_functions(
    state: &Arc<AppState>,
    contract: String,
    chain: String,
) -> Result<Vec<minter_core::DiscoveredFunction>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .discover_raw_functions(&contract, &chain)
        .await
        .map_err(|e| e.to_string())
}
