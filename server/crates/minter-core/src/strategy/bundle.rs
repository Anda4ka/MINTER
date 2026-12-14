//! Flashbots as a strategy, not a special case (prompt §11).
//!
//! Same [`TxIntent`] / [`TxSafetyCaps`] / ledger / event types as the public
//! mempool engine; only the transport differs: bundles go through a relay with
//! `eth_callBundle` preflight and a bounded resubmit window. The existing
//! `flashbots.rs` client is the production transport — this module never opens
//! its own sockets.
//!
//! Invariants:
//! - mainnet-only, enforced before any relay call;
//! - `simulate_first` revert blocks the submit (typed preflight failure);
//! - relay acceptance is NOT a receipt — success only via `status == 1`;
//! - no implicit public-mempool fallback (privacy/gas-risk rule);
//! - cancel is checked between every block submit.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, U256};
use anyhow::{Context, Result, bail};

use crate::flashbots::{BundleTx, FlashbotsClient};
use crate::rpc::RpcClient;
use crate::sign::{BuiltTx, sign_transaction};
use crate::types::Signer;

use super::engine::{NonceCoordinator, TxTransport, WalletSource};
use super::events::{EventBus, LedgerEntry, RunLedger, TxEvent};
use super::types::{
    ETHEREUM_MAINNET_CHAIN_ID, ErrorKind, RunState, TxIntent, TxSafetyCaps, TxStrategy,
    WalletTxState,
};

/// Receipt wait after the last bundle submit.
const BUNDLE_RECEIPT_DEADLINE_SEC: u64 = 120;

/// The relay-side operations the Flashbots strategy needs, on top of the
/// regular [`TxTransport`] reads.
pub trait BundleTransport: TxTransport {
    /// Simulate the bundle at `block_number`. `Ok(())` = no revert; the error
    /// message must be sanitized by the impl.
    fn call_bundle(
        &self,
        raws: &[Bytes],
        block_number: u64,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    /// Submit the bundle targeting `block_number`. `Ok(())` = relay accepted.
    fn send_bundle(
        &self,
        raws: &[Bytes],
        block_number: u64,
    ) -> impl std::future::Future<Output = Result<()>> + Send;

    fn block_number(&self) -> impl std::future::Future<Output = Result<u64>> + Send;
}

/// Production transport: existing [`RpcClient`] for reads + existing
/// [`FlashbotsClient`] for relay calls. `auth` is the relay auth signer (any
/// wallet key; its address only identifies the submitter to the relay).
pub struct FlashbotsTransport<'a> {
    rpc: &'a RpcClient,
    fb: &'a FlashbotsClient,
    auth: &'a Signer,
}

impl<'a> FlashbotsTransport<'a> {
    /// Mainnet gate lives in `FlashbotsClient::new` already; this constructor
    /// only assembles the pair.
    pub fn new(rpc: &'a RpcClient, fb: &'a FlashbotsClient, auth: &'a Signer) -> Self {
        Self { rpc, fb, auth }
    }
}

impl TxTransport for FlashbotsTransport<'_> {
    async fn chain_id(&self) -> Result<u64> {
        self.rpc.chain_id().await
    }
    async fn pending_nonce(&self, from: &Address) -> Result<u64> {
        self.rpc.nonce(from).await
    }
    async fn fee_quote(&self) -> Result<(U256, U256)> {
        self.rpc.fee_history().await
    }
    async fn eth_call_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> Result<Bytes> {
        self.rpc.eth_call_with_value(from, to, value, data).await
    }
    async fn estimate_gas_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> Result<u64> {
        self.rpc.estimate_gas(from, to, value, data).await
    }
    async fn get_code(&self, to: &Address) -> Result<Bytes> {
        self.rpc.get_code(to).await
    }
    async fn send_raw_until(
        &self,
        _raw: &Bytes,
        _budget: Duration,
    ) -> Result<crate::rpc::SendReport> {
        // Bundles never fall back to the public mempool (prompt §11: no
        // implicit fallback — it changes privacy and gas-risk).
        bail!("public mempool send is disabled for flashbots strategy");
    }
    async fn wait_any_receipt(
        &self,
        hashes: &[alloy_primitives::B256],
        deadline_sec: u64,
    ) -> Result<(alloy_primitives::B256, crate::rpc::ReceiptInfo)> {
        let (hash, receipt) = self
            .rpc
            .wait_for_any_receipt(hashes, deadline_sec)
            .await
            .map_err(|e| e.context("receipt wait"))?;
        Ok((hash, crate::rpc::parse_receipt(&receipt)))
    }

    async fn try_any_receipt(
        &self,
        hashes: &[alloy_primitives::B256],
    ) -> Result<Option<(alloy_primitives::B256, crate::rpc::ReceiptInfo)>> {
        for hash in hashes {
            match self.rpc.transaction_receipt_from(hash, 0).await {
                Ok(Some(receipt)) => return Ok(Some((*hash, crate::rpc::parse_receipt(&receipt)))),
                Ok(None) => {}
                Err(_) => {}
            }
        }
        Ok(None)
    }
}

impl BundleTransport for FlashbotsTransport<'_> {
    async fn call_bundle(&self, raws: &[Bytes], block_number: u64) -> Result<()> {
        let txs: Vec<BundleTx> = raws
            .iter()
            .map(|raw| BundleTx {
                from: self.auth.address(),
                raw: raw.clone().into(),
                tx_hash: crate::rpc::signed_tx_hash(raw),
            })
            .collect();
        let result = self.fb.call_bundle(self.auth, &txs, block_number).await?;
        // `eth_callBundle` result: {"results": [{"error": null | "..."}]}.
        // Any non-null error means the bundle reverts in simulation.
        if let Some(results) = result.get("results").and_then(|r| r.as_array()) {
            for entry in results {
                if let Some(err) = entry.get("error") {
                    if !err.is_null() {
                        bail!(
                            "bundle simulation revert: {}",
                            crate::safe_truncate(&err.to_string(), 200)
                        );
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_bundle(&self, raws: &[Bytes], block_number: u64) -> Result<()> {
        let txs: Vec<BundleTx> = raws
            .iter()
            .map(|raw| BundleTx {
                from: self.auth.address(),
                raw: raw.clone().into(),
                tx_hash: crate::rpc::signed_tx_hash(raw),
            })
            .collect();
        self.fb.send_bundle(self.auth, &txs, block_number).await?;
        Ok(())
    }

    async fn block_number(&self) -> Result<u64> {
        self.rpc.block_number().await
    }
}

/// Per-wallet result, mirroring [`super::engine::WalletOutcome`].
#[derive(Debug, Clone)]
pub struct FlashbotsWalletOutcome {
    pub wallet: Address,
    pub state: WalletTxState,
    pub nonce: Option<u64>,
    pub hashes: Vec<alloy_primitives::B256>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FlashbotsRunOutcome {
    pub run_id: String,
    pub state: RunState,
    pub submitted_blocks: Vec<u64>,
    pub relay_accepted: bool,
    pub wallets: Vec<FlashbotsWalletOutcome>,
}

/// Flashbots strategy entry point. Order per prompt §11: gate → prepare/sign
/// with caps → optional bundle simulation → submit current+1..=current+
/// max_blocks with resubmit pacing → receipts.
#[allow(clippy::too_many_arguments)]
pub async fn run_flashbots<T: BundleTransport>(
    transport: &T,
    wallets: &dyn WalletSource,
    events: &EventBus,
    cancel: Option<Arc<AtomicBool>>,
    run_id: &str,
    adapter: &str,
    strategy: TxStrategy,
    caps: TxSafetyCaps,
    intents: Vec<TxIntent>,
) -> Result<FlashbotsRunOutcome> {
    run_flashbots_with_receipt_deadline(
        transport,
        wallets,
        events,
        cancel,
        run_id,
        adapter,
        strategy,
        caps,
        intents,
        BUNDLE_RECEIPT_DEADLINE_SEC,
    )
    .await
}

/// Test seam: same as [`run_flashbots`] with a shorter receipt deadline.
#[allow(clippy::too_many_arguments)]
pub async fn run_flashbots_with_receipt_deadline<T: BundleTransport>(
    transport: &T,
    wallets: &dyn WalletSource,
    events: &EventBus,
    cancel: Option<Arc<AtomicBool>>,
    run_id: &str,
    adapter: &str,
    strategy: TxStrategy,
    caps: TxSafetyCaps,
    intents: Vec<TxIntent>,
    receipt_deadline_sec: u64,
) -> Result<FlashbotsRunOutcome> {
    let TxStrategy::Flashbots {
        max_blocks,
        resubmit_ms,
        simulate_first,
    } = strategy
    else {
        bail!("run_flashbots requires a Flashbots strategy");
    };
    strategy.validate().context("strategy validation")?;
    caps.validate().context("caps validation")?;
    if intents.is_empty() {
        bail!("no intents to run");
    }

    let cancelled = || cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst));

    // 1. Chain gate before any relay traffic.
    let chain_id = transport.chain_id().await?;
    if chain_id != ETHEREUM_MAINNET_CHAIN_ID {
        // Fail before any HTTP send to the relay (prompt §11 tests).
        bail!("flashbots strategy is Ethereum-mainnet only; transport chain is {chain_id}");
    }

    let mut budget = super::budget::BudgetGuard::new(caps.clone())?;
    let ledger = RunLedger::new(run_id);
    let nonces = NonceCoordinator::new();

    fn emit(
        events: &EventBus,
        run_id: &str,
        adapter: &str,
        wallet: Option<Address>,
        state: WalletTxState,
        nonce: Option<u64>,
        tx_hash: Option<alloy_primitives::B256>,
        error_kind: Option<ErrorKind>,
        message: String,
    ) {
        events.emit(TxEvent {
            event_id: 0,
            run_id: run_id.to_string(),
            ts_ms: 0,
            chain_id: ETHEREUM_MAINNET_CHAIN_ID,
            adapter: adapter.to_string(),
            strategy: "flashbots".into(),
            wallet,
            state,
            run_terminal: None,
            attempt: 1,
            nonce,
            tx_hash,
            gas_used: None,
            cost_wei: None,
            error_kind,
            message,
        });
    }

    // 2. Prepare and sign every wallet tx with caps enforced before signing.
    let (base_fee, suggested_priority) = transport.fee_quote().await?;
    let mut bundle_raws: Vec<Bytes> = Vec::new();
    let mut bundle_hashes: Vec<alloy_primitives::B256> = Vec::new();
    let mut wallet_infos: Vec<(Address, u64)> = Vec::new();

    for intent in &intents {
        if cancelled() {
            ledger.record(LedgerEntry {
                wallet: intent.from,
                attempt_no: 1,
                nonce: None,
                signed_hashes: vec![],
                state: WalletTxState::Unknown,
                provider_outcomes: vec![],
                simulation_block: None,
                receipt: None,
            });
            continue;
        }
        let wallet = intent.from;
        let nonce = nonces.reserve(transport, chain_id, &wallet).await?;
        let (max_fee, priority_fee) =
            super::engine::fee_within_caps(base_fee, suggested_priority, budget.caps())?;
        let gas_limit = transport
            .estimate_gas_exact(&wallet, &intent.to, intent.value, &intent.data)
            .await?
            .min(caps.max_gas_limit);
        if gas_limit == 0 {
            emit(
                events,
                run_id,
                adapter,
                Some(wallet),
                WalletTxState::RejectedBeforeSign,
                Some(nonce),
                None,
                Some(ErrorKind::Transient),
                "gas estimation returned zero".into(),
            );
            ledger.record(LedgerEntry {
                wallet,
                attempt_no: 1,
                nonce: Some(nonce),
                signed_hashes: vec![],
                state: WalletTxState::RejectedBeforeSign,
                provider_outcomes: vec![],
                simulation_block: None,
                receipt: None,
            });
            continue;
        }
        if let Err(reject) =
            budget.check_and_reserve(&wallet, intent.value, gas_limit, max_fee, priority_fee)
        {
            emit(
                events,
                run_id,
                adapter,
                Some(wallet),
                WalletTxState::RejectedBeforeSign,
                Some(nonce),
                None,
                Some(ErrorKind::UnknownRevert),
                reject.to_string(),
            );
            ledger.record(LedgerEntry {
                wallet,
                attempt_no: 1,
                nonce: Some(nonce),
                signed_hashes: vec![],
                state: WalletTxState::RejectedBeforeSign,
                provider_outcomes: vec![],
                simulation_block: None,
                receipt: None,
            });
            continue;
        }
        let signer = match wallets.signer_for(&wallet) {
            Ok(s) => s,
            Err(e) => {
                budget.release(&wallet, intent.value, gas_limit, max_fee);
                emit(
                    events,
                    run_id,
                    adapter,
                    Some(wallet),
                    WalletTxState::RejectedBeforeSign,
                    Some(nonce),
                    None,
                    None,
                    format!("wallet unavailable: {e:#}"),
                );
                ledger.record(LedgerEntry {
                    wallet,
                    attempt_no: 1,
                    nonce: Some(nonce),
                    signed_hashes: vec![],
                    state: WalletTxState::RejectedBeforeSign,
                    provider_outcomes: vec![],
                    simulation_block: None,
                    receipt: None,
                });
                continue;
            }
        };
        let built = BuiltTx {
            chain_id,
            nonce,
            to: intent.to,
            value: intent.value,
            data: intent.data.clone().into(),
            gas_limit,
            max_fee,
            max_priority_fee: priority_fee,
        };
        match sign_transaction(&signer, &built) {
            Ok((raw, hash)) => {
                nonces.bump_local(chain_id, &wallet);
                ledger.record(LedgerEntry {
                    wallet,
                    attempt_no: 1,
                    nonce: Some(nonce),
                    signed_hashes: vec![hash],
                    state: WalletTxState::Signed,
                    provider_outcomes: vec![],
                    simulation_block: None,
                    receipt: None,
                });
                emit(
                    events,
                    run_id,
                    adapter,
                    Some(wallet),
                    WalletTxState::Signed,
                    Some(nonce),
                    Some(hash),
                    None,
                    "signed (bundle)".into(),
                );
                bundle_raws.push(raw.into());
                bundle_hashes.push(hash);
                wallet_infos.push((wallet, nonce));
            }
            Err(e) => {
                budget.release(&wallet, intent.value, gas_limit, max_fee);
                emit(
                    events,
                    run_id,
                    adapter,
                    Some(wallet),
                    WalletTxState::RejectedBeforeSign,
                    Some(nonce),
                    None,
                    None,
                    format!("sign failed: {e:#}"),
                );
                ledger.record(LedgerEntry {
                    wallet,
                    attempt_no: 1,
                    nonce: Some(nonce),
                    signed_hashes: vec![],
                    state: WalletTxState::RejectedBeforeSign,
                    provider_outcomes: vec![],
                    simulation_block: None,
                    receipt: None,
                });
            }
        }
    }

    if bundle_raws.is_empty() {
        // Nothing survived preparation: typed preflight failure, zero relay
        // traffic (prompt §11: "callBundle revert → ноль sendBundle").
        return Ok(FlashbotsRunOutcome {
            run_id: run_id.to_string(),
            state: RunState::Failed,
            submitted_blocks: vec![],
            relay_accepted: false,
            wallets: summarize_fb(&ledger, &intents),
        });
    }

    let current_block = transport.block_number().await?;

    // 3. Bundle simulation (documented base block: first target, current+1).
    if simulate_first {
        if let Err(e) = transport.call_bundle(&bundle_raws, current_block + 1).await {
            emit(
                events,
                run_id,
                adapter,
                None,
                WalletTxState::RejectedBeforeSign,
                None,
                None,
                Some(ErrorKind::UnknownRevert),
                format!(
                    "bundle simulation failed: {}",
                    crate::safe_truncate(&e.to_string(), 200)
                ),
            );
            for (wallet, _) in &wallet_infos {
                ledger.record(LedgerEntry {
                    wallet: *wallet,
                    attempt_no: 1,
                    nonce: None,
                    signed_hashes: vec![],
                    state: WalletTxState::RejectedBeforeSign,
                    provider_outcomes: vec![],
                    simulation_block: Some(current_block),
                    receipt: None,
                });
            }
            return Ok(FlashbotsRunOutcome {
                run_id: run_id.to_string(),
                state: RunState::Failed,
                submitted_blocks: vec![],
                relay_accepted: false,
                wallets: summarize_fb(&ledger, &intents),
            });
        }
    }

    // 4. Submit to current+1 ..= current+max_blocks, strictly increasing,
    //    cancel-checked between blocks, resubmit pacing honored.
    let mut submitted_blocks = Vec::new();
    let mut relay_accepted = false;
    for i in 1..=max_blocks {
        if cancelled() {
            break;
        }
        let target = current_block.saturating_add(i);
        match transport.send_bundle(&bundle_raws, target).await {
            Ok(()) => {
                relay_accepted = true;
                submitted_blocks.push(target);
                emit(
                    events,
                    run_id,
                    adapter,
                    None,
                    WalletTxState::Broadcast,
                    None,
                    None,
                    None,
                    format!("bundle accepted for block {target}"),
                );
            }
            Err(e) => {
                crate::rlog!(
                    "flashbots submit block {target} failed: {}",
                    crate::safe_truncate(&e.to_string(), 160)
                );
            }
        }
        if i < max_blocks {
            tokio::time::sleep(Duration::from_millis(resubmit_ms)).await;
        }
    }

    // 5. Receipts by tx hashes; relay acceptance is not a receipt.
    let mut any_confirmed = false;
    if !bundle_hashes.is_empty() && !cancelled() {
        match transport
            .wait_any_receipt(&bundle_hashes, receipt_deadline_sec)
            .await
        {
            Ok((hash, receipt)) => {
                let state = if receipt.success {
                    any_confirmed = true;
                    WalletTxState::ConfirmedSuccess
                } else {
                    WalletTxState::ConfirmedRevert
                };
                let gas_used = receipt.gas_used;
                // Attribute the receipt to its wallet via the ledger hashes.
                let owner = wallet_infos
                    .iter()
                    .find(|(w, _)| ledger.hashes_for(w).contains(&hash))
                    .map(|(w, _)| *w);
                if let Some(wallet) = owner {
                    ledger.record(LedgerEntry {
                        wallet,
                        attempt_no: 1,
                        nonce: None,
                        signed_hashes: vec![hash],
                        state,
                        provider_outcomes: vec![],
                        simulation_block: None,
                        receipt: Some(receipt),
                    });
                    emit(
                        events,
                        run_id,
                        adapter,
                        Some(wallet),
                        state,
                        None,
                        Some(hash),
                        None,
                        format!("receipt: gas_used={gas_used}"),
                    );
                }
            }
            Err(_) => {
                // No receipt until the deadline: pending/unknown, NOT
                // confirmed (prompt §11 tests).
            }
        }
    }

    let state = if cancelled() {
        RunState::Cancelled
    } else if any_confirmed {
        RunState::Completed
    } else if relay_accepted {
        // Submitted but unresolved: still a completed execution whose
        // per-wallet detail says Unknown.
        RunState::Completed
    } else {
        RunState::Failed
    };

    Ok(FlashbotsRunOutcome {
        run_id: run_id.to_string(),
        state,
        submitted_blocks,
        relay_accepted,
        wallets: summarize_fb(&ledger, &intents),
    })
}

fn summarize_fb(ledger: &RunLedger, intents: &[TxIntent]) -> Vec<FlashbotsWalletOutcome> {
    let entries = ledger.entries();
    intents
        .iter()
        .map(|intent| {
            let mine: Vec<&LedgerEntry> =
                entries.iter().filter(|e| e.wallet == intent.from).collect();
            let latest = mine.iter().max_by_key(|e| e.attempt_no);
            FlashbotsWalletOutcome {
                wallet: intent.from,
                state: latest.map(|e| e.state).unwrap_or(WalletTxState::Pending),
                nonce: latest.and_then(|e| e.nonce),
                hashes: mine.iter().flat_map(|e| e.signed_hashes.clone()).collect(),
                error: None,
            }
        })
        .collect()
}
