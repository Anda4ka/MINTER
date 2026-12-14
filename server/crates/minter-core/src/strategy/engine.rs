//! Strategy engine: the single state machine that takes [`TxIntent`]s plus a
//! [`TxStrategy`] and drives prepare → (wait) → simulate → sign → broadcast →
//! receipt for each wallet (prompt §5/§7/§8/§9).
//!
//! Reuse rules (prompt §3): the engine never opens its own sockets. Sending is
//! [`TxTransport::send_raw_until`] — in production backed by
//! `rpc.rs::send_raw_transaction_until` (parallel fanout + bounded waves +
//! already-known semantics). Receipts come from `rpc.rs::wait_for_any_receipt`.
//! Flashbots lives in [`super::bundle`] on the same types.
//!
//! Cancellation is the repository-wide `Arc<AtomicBool>` convention, checked
//! between every wait/RPC (prompt §2: preserve Stop semantics). Waiting on a
//! wall-clock target computes the target once from wall time and then sleeps
//! on the monotonic clock, so a mid-run clock jump cannot re-aim a fired run
//! (prompt §9.4).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, B256, U256};
use anyhow::{Context, Result, bail};

use crate::rpc::{ReceiptInfo, SendReport, parse_receipt};
use crate::sign::{BuiltTx, sign_transaction};
use crate::types::Signer;

use super::budget::BudgetGuard;
use super::events::{EventBus, LedgerEntry, RunLedger, TxEvent};
use super::types::{
    ErrorKind, OpenCondition, RunState, SimulationPolicy, TxIntent, TxSafetyCaps, TxStrategy,
    WalletTxState, classify_error,
};

/// How long one fanout-send may wave-retry before the attempt is treated as
/// not-broadcast (receipt reconciliation may still find the tx later).
const SEND_WAVE_BUDGET: Duration = Duration::from_secs(15);
/// Receipt wait for a broadcast attempt.
const RECEIPT_DEADLINE_SEC: u64 = 90;
/// Max consecutive transient probe/simulation errors before the wallet stops.
const MAX_TRANSIENT_STREAK: u32 = 3;
/// Wall-clock drift (system-time jump) beyond which a scheduled run disarms
/// instead of firing at a wrong time (prompt §9.4).
const CLOCK_JUMP_TOLERANCE_MS: u64 = 5_000;
/// Suggested-priority fallback (gwei) when the transport reports none.
const FALLBACK_PRIORITY_GWEI: u64 = 2;
/// Cancel-check slice for monotonic waits: Stop stays responsive.
const WAIT_SLICE: Duration = Duration::from_millis(200);

// ---------------------------------------------------------------------------
// Transport abstraction
// ---------------------------------------------------------------------------

/// Everything the engine needs from the RPC layer. Production impl:
/// [`RpcTransport`] over `&RpcClient` (existing primitives, no second client).
/// Errors must already be sanitized (no full URLs / secrets) by the impl.
pub trait TxTransport: Send + Sync {
    fn chain_id(&self) -> impl std::future::Future<Output = Result<u64>> + Send;
    fn pending_nonce(
        &self,
        from: &Address,
    ) -> impl std::future::Future<Output = Result<u64>> + Send;
    /// `(base_fee_wei, suggested_priority_wei)`.
    fn fee_quote(&self) -> impl std::future::Future<Output = Result<(U256, U256)>> + Send;
    /// Exact simulation: the call must carry the real `from`, `to`, `value`
    /// and `data` — never a zero-address stand-in (prompt §8).
    fn eth_call_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> impl std::future::Future<Output = Result<Bytes>> + Send;
    fn estimate_gas_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> impl std::future::Future<Output = Result<u64>> + Send;
    fn get_code(&self, to: &Address) -> impl std::future::Future<Output = Result<Bytes>> + Send;
    /// Bounded fanout broadcast of one signed raw tx (reuses
    /// `send_raw_transaction_until` semantics: `already known` /
    /// `nonce too low` resolve to the locally computed hash).
    fn send_raw_until(
        &self,
        raw: &Bytes,
        budget: Duration,
    ) -> impl std::future::Future<Output = Result<SendReport>> + Send;
    /// Poll until any of `hashes` has a receipt. Returns the winning hash and
    /// the parsed receipt.
    fn wait_any_receipt(
        &self,
        hashes: &[B256],
        deadline_sec: u64,
    ) -> impl std::future::Future<Output = Result<(B256, ReceiptInfo)>> + Send;
    /// Single non-blocking receipt poll across `hashes` (spam quick check
    /// between attempts). `Ok(None)` = nothing mined/known yet.
    fn try_any_receipt(
        &self,
        hashes: &[B256],
    ) -> impl std::future::Future<Output = Result<Option<(B256, ReceiptInfo)>>> + Send;
}

/// `TxTransport` over the existing [`crate::rpc::RpcClient`].
pub struct RpcTransport<'a> {
    rpc: &'a crate::rpc::RpcClient,
}

impl<'a> RpcTransport<'a> {
    pub fn new(rpc: &'a crate::rpc::RpcClient) -> Self {
        Self { rpc }
    }
}

impl TxTransport for RpcTransport<'_> {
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

    async fn send_raw_until(&self, raw: &Bytes, budget: Duration) -> Result<SendReport> {
        self.rpc.send_raw_transaction_until(raw, budget).await
    }

    async fn wait_any_receipt(
        &self,
        hashes: &[B256],
        deadline_sec: u64,
    ) -> Result<(B256, ReceiptInfo)> {
        let (hash, receipt) = self
            .rpc
            .wait_for_any_receipt(hashes, deadline_sec)
            .await
            .map_err(|e| e.context("receipt wait"))?;
        Ok((hash, parse_receipt(&receipt)))
    }

    async fn try_any_receipt(&self, hashes: &[B256]) -> Result<Option<(B256, ReceiptInfo)>> {
        for hash in hashes {
            match self.rpc.transaction_receipt_from(hash, 0).await {
                Ok(Some(receipt)) => return Ok(Some((*hash, parse_receipt(&receipt)))),
                Ok(None) => {}
                Err(e) => {
                    // Transient poll error on one hash: try the rest.
                    crate::rlog!(
                        "receipt quick-poll error: {}",
                        crate::safe_truncate(&e.to_string(), 120)
                    );
                }
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Wallet source / open probe
// ---------------------------------------------------------------------------

/// Resolves a vault wallet to its local signer. The engine never sees keys on
/// disk, only ephemeral signer handles.
pub trait WalletSource: Send + Sync {
    fn signer_for(&self, address: &Address) -> Result<Signer>;
}

/// Read-only open condition for monitor/snipe (prompt §9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenState {
    pub open: bool,
    pub sold_out: bool,
}

pub trait OpenProbe: Send + Sync {
    fn probe_open(&self, id: &str) -> impl std::future::Future<Output = Result<OpenState>> + Send;
}

/// Default probe for runs without an adapter-specific condition: probing is an
/// error, so a `Probe` open condition fails fast instead of silently passing.
pub struct NoProbe;

impl OpenProbe for NoProbe {
    async fn probe_open(&self, _id: &str) -> Result<OpenState> {
        bail!("no open probe configured for this run");
    }
}

// ---------------------------------------------------------------------------
// Nonce coordinator (prompt §10)
// ---------------------------------------------------------------------------

/// Per-run nonce coordinator scoped to `(chain_id, wallet)`. The initial value
/// comes from `pending`; local increments happen only after a tx was actually
/// signed. Nonces are never "returned" on cancel — the raw tx may already have
/// left the process.
#[derive(Default)]
pub struct NonceCoordinator {
    inner: std::sync::Mutex<HashMap<(u64, Address), u64>>,
}

impl NonceCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// First reservation for a wallet fetches the pending nonce; later ones
    /// continue the local sequence.
    pub async fn reserve<T: TxTransport>(
        &self,
        transport: &T,
        chain_id: u64,
        wallet: &Address,
    ) -> Result<u64> {
        let existing = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.get(&(chain_id, *wallet)).copied()
        };
        match existing {
            Some(n) => Ok(n),
            None => {
                let pending = transport.pending_nonce(wallet).await?;
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                // Re-check under the lock: a concurrent reservation may have
                // won the race while the RPC call was in flight.
                if let Some(n) = guard.get(&(chain_id, *wallet)) {
                    return Ok(*n);
                }
                guard.insert((chain_id, *wallet), pending);
                Ok(pending)
            }
        }
    }

    /// Advance the local sequence after a successful signature.
    pub fn bump_local(&self, chain_id: u64, wallet: &Address) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = guard.get_mut(&(chain_id, *wallet)) {
            *n = n.saturating_add(1);
        }
    }
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

/// Per-wallet final result.
#[derive(Debug, Clone)]
pub struct WalletOutcome {
    pub wallet: Address,
    pub state: WalletTxState,
    pub attempts: u32,
    pub nonces: Vec<u64>,
    pub hashes: Vec<B256>,
    pub receipt: Option<ReceiptInfo>,
    pub error: Option<String>,
}

/// Whole-run result.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub run_id: String,
    pub state: RunState,
    pub wallets: Vec<WalletOutcome>,
}

/// The strategy engine. One instance per run; cheap to build.
pub struct StrategyEngine<'a, T: TxTransport, P: OpenProbe = NoProbe> {
    transport: &'a T,
    probe: &'a P,
    wallets: &'a dyn WalletSource,
    events: EventBus,
    cancel: Option<Arc<AtomicBool>>,
    /// Wall-clock seam (unix ms); monotonic waits always use tokio time.
    wall_now_ms: Box<dyn Fn() -> u64 + Send + Sync>,
    /// Receipt wait deadline per broadcast attempt (test seam).
    receipt_deadline_sec: u64,
}

impl<'a, T: TxTransport> StrategyEngine<'a, T, NoProbe> {
    pub fn new(transport: &'a T, wallets: &'a dyn WalletSource) -> Self {
        Self {
            transport,
            probe: &NoProbe,
            wallets,
            events: EventBus::default(),
            cancel: None,
            wall_now_ms: Box::new(now_unix_ms),
            receipt_deadline_sec: RECEIPT_DEADLINE_SEC,
        }
    }

    /// Attach an adapter-specific open probe (monitor/snipe conditions).
    pub fn with_probe<P2: OpenProbe>(self, probe: &'a P2) -> StrategyEngine<'a, T, P2> {
        StrategyEngine {
            transport: self.transport,
            probe,
            wallets: self.wallets,
            events: self.events,
            cancel: self.cancel,
            wall_now_ms: self.wall_now_ms,
            receipt_deadline_sec: self.receipt_deadline_sec,
        }
    }
}

impl<'a, T: TxTransport, P: OpenProbe> StrategyEngine<'a, T, P> {
    pub fn with_events(mut self, events: EventBus) -> Self {
        self.events = events;
        self
    }

    pub fn with_cancel(mut self, cancel: Option<Arc<AtomicBool>>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Test seam for the wall clock.
    pub fn with_wall_now_fn(mut self, f: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        self.wall_now_ms = Box::new(f);
        self
    }

    /// Test seam: shorten the receipt wait so "no receipt" paths do not take
    /// 90 real seconds in tests.
    pub fn with_receipt_deadline_sec(mut self, sec: u64) -> Self {
        self.receipt_deadline_sec = sec;
        self
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
    }

    fn now_ms(&self) -> u64 {
        (self.wall_now_ms)()
    }

    #[allow(clippy::too_many_arguments)]
    fn event(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        wallet: Option<Address>,
        state: WalletTxState,
        attempt: u32,
        nonce: Option<u64>,
        tx_hash: Option<B256>,
        error_kind: Option<ErrorKind>,
        message: String,
    ) {
        self.events.emit(TxEvent {
            event_id: 0,
            run_id: run_id.to_string(),
            ts_ms: 0,
            chain_id,
            adapter: adapter.to_string(),
            strategy: strategy.name().to_string(),
            wallet,
            state,
            run_terminal: None,
            attempt,
            nonce,
            tx_hash,
            gas_used: None,
            cost_wei: None,
            error_kind,
            message,
        });
    }

    /// Run one strategy over the intents. `Flashbots` is routed by
    /// [`super::bundle::run_flashbots`] (same types, relay transport).
    pub async fn run(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: TxStrategy,
        caps: TxSafetyCaps,
        sim_policy: SimulationPolicy,
        intents: Vec<TxIntent>,
    ) -> Result<RunOutcome> {
        strategy.validate().context("strategy validation")?;
        caps.validate().context("caps validation")?;
        if intents.is_empty() {
            bail!("no intents to run");
        }
        if matches!(strategy, TxStrategy::Flashbots { .. }) {
            bail!("route Flashbots through strategy::bundle::run_flashbots");
        }

        // Validating: chain sanity against the transport before anything else.
        let transport_chain = self.transport.chain_id().await?;
        for intent in &intents {
            if intent.chain_id != transport_chain {
                // Endpoint quarantine semantics (prompt §10): a mismatched
                // endpoint fails the run before any signature.
                bail!(
                    "RPC endpoint chain {transport_chain} != intent chain {} for wallet {} — refusing to sign",
                    intent.chain_id,
                    crate::sign::shorten_address(&intent.from)
                );
            }
        }

        let chain_id = transport_chain;
        let mut budget = BudgetGuard::new(caps.clone())?;
        let ledger = RunLedger::new(run_id);

        match strategy {
            TxStrategy::Standard => {
                self.run_pass(
                    run_id,
                    adapter,
                    &strategy,
                    chain_id,
                    &mut budget,
                    sim_policy,
                    &intents,
                    &ledger,
                    FireTiming::Immediate,
                )
                .await;
            }
            TxStrategy::Monitor {
                poll_ms,
                max_wait_sec,
            } => {
                if let Err(e) = self.wait_open(&intents, poll_ms, max_wait_sec).await {
                    let kind = if self.cancelled() {
                        ErrorKind::Cancelled
                    } else {
                        classify_error(&e.to_string())
                    };
                    self.event(
                        run_id,
                        adapter,
                        &strategy,
                        chain_id,
                        None,
                        WalletTxState::RejectedBeforeSign,
                        0,
                        None,
                        None,
                        Some(kind),
                        crate::safe_truncate(&e.to_string(), 200).to_string(),
                    );
                    for intent in &intents {
                        ledger.record(LedgerEntry {
                            wallet: intent.from,
                            attempt_no: 1,
                            nonce: None,
                            signed_hashes: vec![],
                            state: WalletTxState::RejectedBeforeSign,
                            provider_outcomes: vec![],
                            simulation_block: None,
                            receipt: None,
                        });
                    }
                } else {
                    self.run_pass(
                        run_id,
                        adapter,
                        &strategy,
                        chain_id,
                        &mut budget,
                        sim_policy,
                        &intents,
                        &ledger,
                        FireTiming::Immediate,
                    )
                    .await;
                }
            }
            TxStrategy::Spam { .. } => {
                self.run_spam(
                    run_id, adapter, &strategy, chain_id, budget, sim_policy, &intents, &ledger,
                )
                .await;
            }
            TxStrategy::Scheduled {
                at,
                pre_sign_lead_sec,
                early_broadcast_ms,
            } => {
                self.run_scheduled(
                    run_id,
                    adapter,
                    &strategy,
                    chain_id,
                    &mut budget,
                    sim_policy,
                    &intents,
                    &ledger,
                    at,
                    pre_sign_lead_sec,
                    early_broadcast_ms,
                )
                .await;
            }
            TxStrategy::Flashbots { .. } => unreachable!("routed above"),
        }

        let mut wallets = summarize(&ledger, &intents);
        let any_sent = wallets
            .iter()
            .any(|w| !w.hashes.is_empty() && w.state != WalletTxState::RejectedBeforeSign);
        let state = if self.cancelled() {
            RunState::Cancelled
        } else if any_sent {
            RunState::Completed
        } else {
            RunState::Failed
        };
        for w in wallets.iter_mut() {
            if w.state == WalletTxState::Pending {
                // Should not happen: every intent reaches a terminal or
                // broadcast state in every path. Fail loud, not silent.
                w.state = WalletTxState::Unknown;
                w.error
                    .get_or_insert_with(|| "engine left wallet pending".to_string());
            }
        }
        Ok(RunOutcome {
            run_id: run_id.to_string(),
            state,
            wallets,
        })
    }

    // -- standard / monitor fire -------------------------------------------

    /// One ordered pass: validate → prepare (nonce, fees, gas) → simulate →
    /// budget-reserve → sign → fanout → receipt, for every wallet once.
    #[allow(clippy::too_many_arguments)]
    async fn run_pass(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        budget: &mut BudgetGuard,
        sim_policy: SimulationPolicy,
        intents: &[TxIntent],
        ledger: &RunLedger,
        timing: FireTiming,
    ) {
        let nonces = NonceCoordinator::new();
        for intent in intents {
            if self.cancelled() {
                self.record_state(ledger, &intent.from, 1, WalletTxState::Unknown);
                continue;
            }
            self.fire_intent(
                run_id,
                adapter,
                strategy,
                chain_id,
                budget,
                sim_policy,
                intent,
                ledger,
                &nonces,
                timing,
                1,
                Confirm::WaitReceipt,
            )
            .await;
        }
    }

    /// Prepare + sign + send + confirm one intent once. Shared by standard,
    /// monitor fire and scheduled fire.
    #[allow(clippy::too_many_arguments)]
    async fn fire_intent(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        budget: &mut BudgetGuard,
        sim_policy: SimulationPolicy,
        intent: &TxIntent,
        ledger: &RunLedger,
        nonces: &NonceCoordinator,
        timing: FireTiming,
        attempt: u32,
        confirm: Confirm,
    ) -> WalletTxState {
        let wallet = intent.from;
        // Validating shape.
        if let Err(e) = validate_intent_shape(intent) {
            self.event(
                run_id,
                adapter,
                strategy,
                chain_id,
                Some(wallet),
                WalletTxState::RejectedBeforeSign,
                attempt,
                None,
                None,
                Some(ErrorKind::UnknownRevert),
                e.to_string(),
            );
            self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
            return WalletTxState::RejectedBeforeSign;
        }

        // Preparing: nonce + fees + gas.
        let nonce = match nonces.reserve(self.transport, chain_id, &wallet).await {
            Ok(n) => n,
            Err(e) => {
                return self.transient_failure(
                    run_id, adapter, strategy, chain_id, intent, attempt, ledger, e,
                );
            }
        };
        let (base_fee, suggested_priority) = match self.transport.fee_quote().await {
            Ok(q) => q,
            Err(e) => {
                return self.transient_failure(
                    run_id, adapter, strategy, chain_id, intent, attempt, ledger, e,
                );
            }
        };
        let (max_fee, priority_fee) =
            match fee_within_caps(base_fee, suggested_priority, budget.caps()) {
                Ok(f) => f,
                Err(e) => {
                    self.event(
                        run_id,
                        adapter,
                        strategy,
                        chain_id,
                        Some(wallet),
                        WalletTxState::RejectedBeforeSign,
                        attempt,
                        Some(nonce),
                        None,
                        Some(ErrorKind::UnknownRevert),
                        e.to_string(),
                    );
                    self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
                    return WalletTxState::RejectedBeforeSign;
                }
            };
        let gas_limit = match self
            .gas_limit_for(intent, budget.caps().max_gas_limit)
            .await
        {
            Ok(g) => g,
            Err(e) => {
                return self.transient_failure(
                    run_id, adapter, strategy, chain_id, intent, attempt, ledger, e,
                );
            }
        };

        // Simulating (policy-gated, per-wallet, exact params).
        if self
            .simulate_intent(
                run_id, adapter, strategy, chain_id, intent, sim_policy, attempt, nonce, ledger,
            )
            .await
            .is_err()
        {
            // Events/ledger already recorded; a simulation refusal is a
            // terminal pre-sign rejection for this wallet.
            self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
            return WalletTxState::RejectedBeforeSign;
        }

        // Budget check before the signature (prompt §18).
        if let Err(reject) =
            budget.check_and_reserve(&wallet, intent.value, gas_limit, max_fee, priority_fee)
        {
            self.event(
                run_id,
                adapter,
                strategy,
                chain_id,
                Some(wallet),
                WalletTxState::RejectedBeforeSign,
                attempt,
                Some(nonce),
                None,
                Some(ErrorKind::UnknownRevert),
                reject.to_string(),
            );
            self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
            return WalletTxState::RejectedBeforeSign;
        }

        // Signing.
        let signer = match self.wallets.signer_for(&wallet) {
            Ok(s) => s,
            Err(e) => {
                budget.release(&wallet, intent.value, gas_limit, max_fee);
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    WalletTxState::RejectedBeforeSign,
                    attempt,
                    Some(nonce),
                    None,
                    None,
                    format!("wallet unavailable: {e:#}"),
                );
                self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
                return WalletTxState::RejectedBeforeSign;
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
        let (raw, hash) = match sign_transaction(&signer, &built) {
            Ok(s) => s,
            Err(e) => {
                budget.release(&wallet, intent.value, gas_limit, max_fee);
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    WalletTxState::RejectedBeforeSign,
                    attempt,
                    Some(nonce),
                    None,
                    None,
                    format!("sign failed: {e:#}"),
                );
                self.record_state(ledger, &wallet, attempt, WalletTxState::RejectedBeforeSign);
                return WalletTxState::RejectedBeforeSign;
            }
        };
        nonces.bump_local(chain_id, &wallet);
        ledger.record(LedgerEntry {
            wallet,
            attempt_no: attempt,
            nonce: Some(nonce),
            signed_hashes: vec![hash],
            state: WalletTxState::Signed,
            provider_outcomes: vec![],
            simulation_block: None,
            receipt: None,
        });
        self.event(
            run_id,
            adapter,
            strategy,
            chain_id,
            Some(wallet),
            WalletTxState::Signed,
            attempt,
            Some(nonce),
            Some(hash),
            None,
            "signed".into(),
        );

        // Scheduled timing: hold the signed tx until its fire moment.
        if let FireTiming::HoldUntil { fire_at_unix } = timing {
            if let Err(e) = self.monotonic_sleep_until(fire_at_unix).await {
                // Cancelled while armed: the tx never left the process.
                budget.release(&wallet, intent.value, gas_limit, max_fee);
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    WalletTxState::Dropped,
                    attempt,
                    Some(nonce),
                    Some(hash),
                    Some(ErrorKind::Cancelled),
                    e.to_string(),
                );
                self.record_state(ledger, &wallet, attempt, WalletTxState::Dropped);
                return WalletTxState::Dropped;
            }
        }

        // Broadcasting via the existing fanout.
        match self.transport.send_raw_until(&raw, SEND_WAVE_BUDGET).await {
            Ok(report) => {
                let mut outcomes = vec![format!("winner {}", report.winner)];
                outcomes.extend(report.losers.iter().cloned());
                ledger.record(LedgerEntry {
                    wallet,
                    attempt_no: attempt,
                    nonce: Some(nonce),
                    signed_hashes: vec![hash],
                    state: WalletTxState::Broadcast,
                    provider_outcomes: outcomes,
                    simulation_block: None,
                    receipt: None,
                });
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    WalletTxState::Broadcast,
                    attempt,
                    Some(nonce),
                    Some(report.hash),
                    None,
                    format!("broadcast via {}", report.winner),
                );
                if confirm == Confirm::WaitReceipt {
                    self.confirm_hashes(
                        run_id,
                        adapter,
                        strategy,
                        chain_id,
                        &wallet,
                        attempt,
                        &[hash],
                        ledger,
                    )
                    .await
                } else {
                    // Spam: receipts are polled between attempts and fully
                    // reconciled after the wallet's loop ends — a pending
                    // receipt must not block the next attempt.
                    WalletTxState::Broadcast
                }
            }
            Err(e) => {
                let kind = classify_error(&e.to_string());
                let state = if kind == ErrorKind::TerminalWallet {
                    WalletTxState::Dropped
                } else {
                    WalletTxState::Unknown
                };
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    state,
                    attempt,
                    Some(nonce),
                    Some(hash),
                    Some(kind),
                    crate::safe_truncate(&e.to_string(), 200).to_string(),
                );
                self.record_state(ledger, &wallet, attempt, state);
                state
            }
        }
    }

    /// Receipt reconciliation: success only via `status == 1`; missing receipt
    /// until the deadline stays `Unknown`, never success (prompt §10).
    async fn confirm_hashes(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        wallet: &Address,
        attempt: u32,
        hashes: &[B256],
        ledger: &RunLedger,
    ) -> WalletTxState {
        if hashes.is_empty() {
            return WalletTxState::Unknown;
        }
        match self
            .transport
            .wait_any_receipt(hashes, self.receipt_deadline_sec)
            .await
        {
            Ok((hash, receipt)) => {
                let state = if receipt.success {
                    WalletTxState::ConfirmedSuccess
                } else {
                    WalletTxState::ConfirmedRevert
                };
                let gas_used = receipt.gas_used;
                ledger.record(LedgerEntry {
                    wallet: *wallet,
                    attempt_no: attempt,
                    nonce: None,
                    signed_hashes: vec![hash],
                    state,
                    provider_outcomes: vec![],
                    simulation_block: None,
                    receipt: Some(receipt),
                });
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(*wallet),
                    state,
                    attempt,
                    None,
                    Some(hash),
                    None,
                    format!("receipt: gas_used={gas_used}"),
                );
                state
            }
            Err(_) => {
                // Deadline passed with no receipt: ambiguous, not a failure
                // and definitely not a success.
                self.record_state(ledger, wallet, attempt, WalletTxState::Unknown);
                WalletTxState::Unknown
            }
        }
    }

    // -- simulation ----------------------------------------------------------

    /// Per-wallet exact simulation. `Ok(())` = allowed to proceed (including
    /// BestEffort with transport noise). `Err(())` = refused before sign.
    #[allow(clippy::too_many_arguments)]
    async fn simulate_intent(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        intent: &TxIntent,
        sim_policy: SimulationPolicy,
        attempt: u32,
        nonce: u64,
        ledger: &RunLedger,
    ) -> std::result::Result<(), ()> {
        let result = self
            .transport
            .eth_call_exact(&intent.from, &intent.to, intent.value, &intent.data)
            .await;
        match result {
            Ok(_) => {
                self.record_state(ledger, &intent.from, attempt, WalletTxState::Simulated);
                Ok(())
            }
            Err(e) => {
                let msg = e.to_string();
                let kind = classify_error(&msg);
                // Required: any failure blocks. BestEffort: deterministic
                // revert blocks, transport noise may pass (prompt §8).
                let refused = match sim_policy {
                    SimulationPolicy::Off => false,
                    SimulationPolicy::Required { .. } => true,
                    SimulationPolicy::BestEffort { .. } => {
                        !matches!(kind, ErrorKind::Transient | ErrorKind::RateLimited)
                    }
                };
                if refused {
                    self.event(
                        run_id,
                        adapter,
                        strategy,
                        chain_id,
                        Some(intent.from),
                        WalletTxState::RejectedBeforeSign,
                        attempt,
                        Some(nonce),
                        None,
                        Some(kind),
                        format!("simulation refused: {}", crate::safe_truncate(&msg, 160)),
                    );
                    Err(())
                } else {
                    Ok(())
                }
            }
        }
    }

    async fn gas_limit_for(&self, intent: &TxIntent, cap: u64) -> Result<u64> {
        let mut gas = self
            .transport
            .estimate_gas_exact(&intent.from, &intent.to, intent.value, &intent.data)
            .await;
        if gas.is_err() {
            // One bounded retry, mirroring the bounded wave semantics.
            gas = self
                .transport
                .estimate_gas_exact(&intent.from, &intent.to, intent.value, &intent.data)
                .await;
        }
        let gas = gas?;
        if gas == 0 {
            bail!("gas estimation returned zero");
        }
        Ok(gas.min(cap))
    }

    // -- monitor open wait ----------------------------------------------------

    /// Wait for the open condition shared by the intents (prompt §9.1):
    /// stop-checks between every sleep/RPC, mandatory max wait, sold-out is
    /// terminal, first confirmed open fires exactly once (single waiter by
    /// construction).
    async fn wait_open(&self, intents: &[TxIntent], poll_ms: u64, max_wait_sec: u64) -> Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(max_wait_sec);
        if let Some(earliest) = intents
            .iter()
            .filter_map(|i| match i.open_condition {
                OpenCondition::WallClock { at_unix } => Some(at_unix),
                _ => None,
            })
            .min()
        {
            let now_sec = (self.now_ms() / 1000) as i64;
            if earliest > now_sec {
                let target =
                    tokio::time::Instant::now() + Duration::from_secs((earliest - now_sec) as u64);
                loop {
                    if self.cancelled() {
                        bail!("cancelled while waiting for open");
                    }
                    if tokio::time::Instant::now() >= target.min(deadline) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(poll_ms.min(1_000))).await;
                }
            }
        }
        let probe_ids: Vec<String> = intents
            .iter()
            .filter_map(|i| match &i.open_condition {
                OpenCondition::Probe { id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        if probe_ids.is_empty() {
            return Ok(());
        }
        loop {
            if self.cancelled() {
                bail!("cancelled while waiting for open");
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("monitor max wait elapsed before open");
            }
            let mut open = false;
            for id in &probe_ids {
                match self.probe.probe_open(id).await {
                    Ok(state) if state.sold_out => {
                        bail!("drop sold out while monitoring");
                    }
                    Ok(state) if state.open => open = true,
                    Ok(_) => {}
                    Err(e) => {
                        // Read-only probe errors are transient noise; keep
                        // polling within the deadline.
                        crate::rlog!(
                            "open probe error: {}",
                            crate::safe_truncate(&e.to_string(), 120)
                        );
                    }
                }
            }
            if open {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(poll_ms)).await;
        }
    }

    // -- scheduled ------------------------------------------------------------

    /// Scheduled/pre-sign flow (prompt §9.4): expensive reads finish at
    /// T−lead, a clock-jump guard disarms a run whose wall time moved
    /// unexpectedly, and the signed tx is held to its fire moment
    /// (T minus the early-broadcast window).
    #[allow(clippy::too_many_arguments)]
    async fn run_scheduled(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        budget: &mut BudgetGuard,
        sim_policy: SimulationPolicy,
        intents: &[TxIntent],
        ledger: &RunLedger,
        at: i64,
        pre_sign_lead_sec: u64,
        early_broadcast_ms: u64,
    ) {
        let now_sec = (self.now_ms() / 1000) as i64;
        let pre_sign_at = at.saturating_sub(pre_sign_lead_sec as i64);
        if now_sec < pre_sign_at {
            // Monotonic wait to T−lead; wall clock only computed the target.
            if let Err(e) = self.monotonic_sleep_until(pre_sign_at).await {
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    None,
                    WalletTxState::Dropped,
                    0,
                    None,
                    None,
                    Some(ErrorKind::Cancelled),
                    e.to_string(),
                );
                return;
            }
            // Clock-jump guard: wall time must have moved roughly as expected.
            let wall_now = self.now_ms() as i64;
            let expected_ms = pre_sign_at.saturating_mul(1000);
            let drift = wall_now.abs_diff(expected_ms);
            if drift > CLOCK_JUMP_TOLERANCE_MS {
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    None,
                    WalletTxState::Dropped,
                    0,
                    None,
                    None,
                    Some(ErrorKind::UnknownRevert),
                    format!("clock jump detected (drift {drift}ms) — run disarmed"),
                );
                for intent in intents {
                    self.record_state(ledger, &intent.from, 1, WalletTxState::Dropped);
                }
                return;
            }
        }
        let fire_at_unix = at.saturating_sub((early_broadcast_ms / 1000) as i64);
        self.run_pass(
            run_id,
            adapter,
            strategy,
            chain_id,
            budget,
            sim_policy,
            intents,
            ledger,
            FireTiming::HoldUntil { fire_at_unix },
        )
        .await;
    }

    /// Sleep until a wall-clock unix second, monotonically: the target instant
    /// is computed once from wall time, then tokio time owns the wait so a
    /// system-clock jump cannot re-aim it. Cancel-aware.
    async fn monotonic_sleep_until(&self, at_unix: i64) -> Result<()> {
        let now_sec = (self.now_ms() / 1000) as i64;
        if now_sec >= at_unix {
            return Ok(());
        }
        let target = tokio::time::Instant::now() + Duration::from_secs((at_unix - now_sec) as u64);
        loop {
            if self.cancelled() {
                bail!("cancelled while arming");
            }
            if tokio::time::Instant::now() >= target {
                return Ok(());
            }
            tokio::time::sleep(WAIT_SLICE).await;
        }
    }

    // -- controlled spam -------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    async fn run_spam(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        mut budget: BudgetGuard,
        sim_policy: SimulationPolicy,
        intents: &[TxIntent],
        ledger: &RunLedger,
    ) {
        let TxStrategy::Spam {
            pre_start_sec,
            delay_ms,
            max_attempts_per_wallet,
            max_total_txs,
            mainnet_override,
        } = *strategy
        else {
            unreachable!("run_spam called with a non-spam strategy")
        };
        // Mainnet gate: spam defaults to forbidden on Ethereum mainnet and
        // needs an explicit override with the shrunk ceilings (validated in
        // TxStrategy::validate; re-checked here for defense in depth).
        if chain_id == super::types::ETHEREUM_MAINNET_CHAIN_ID && mainnet_override != Some(true) {
            self.event(
                run_id,
                adapter,
                strategy,
                chain_id,
                None,
                WalletTxState::RejectedBeforeSign,
                0,
                None,
                None,
                Some(ErrorKind::TerminalWallet),
                "spam is disabled on Ethereum mainnet without an explicit override".into(),
            );
            for intent in intents {
                self.record_state(ledger, &intent.from, 1, WalletTxState::RejectedBeforeSign);
            }
            return;
        }
        let run_deadline = tokio::time::Instant::now()
            + Duration::from_secs(super::types::HARD_SPAM_MAX_DURATION_SEC);
        // The effective ceilings are the stricter of strategy and caps: a
        // strategy may not promise more than the absolute caps allow.
        let effective_attempts = max_attempts_per_wallet.min(budget.caps().max_attempts_per_wallet);
        let effective_total = max_total_txs.min(budget.caps().max_total_txs);

        let nonces = NonceCoordinator::new();
        for intent in intents {
            let wallet = intent.from;
            // Run-wide tx budget already exhausted by earlier wallets: an
            // expected stop, recorded as a pre-sign refusal.
            if budget.total_txs() >= effective_total {
                self.event(
                    run_id,
                    adapter,
                    strategy,
                    chain_id,
                    Some(wallet),
                    WalletTxState::RejectedBeforeSign,
                    0,
                    None,
                    None,
                    None,
                    "run tx budget exhausted".into(),
                );
                self.record_state(ledger, &wallet, 1, WalletTxState::RejectedBeforeSign);
                continue;
            }
            if validate_intent_shape(intent).is_err() {
                self.record_state(ledger, &wallet, 1, WalletTxState::RejectedBeforeSign);
                continue;
            }
            // T−pre_start wait when a wall-clock open is known.
            if let OpenCondition::WallClock { at_unix } = intent.open_condition {
                let wait_until = at_unix.saturating_sub(pre_start_sec as i64);
                let now_sec = (self.now_ms() / 1000) as i64;
                if wait_until > now_sec {
                    let target = tokio::time::Instant::now()
                        + Duration::from_secs((wait_until - now_sec) as u64);
                    while tokio::time::Instant::now() < target {
                        if self.cancelled() || tokio::time::Instant::now() >= run_deadline {
                            break;
                        }
                        tokio::time::sleep(WAIT_SLICE).await;
                    }
                }
            }

            let mut attempts_used = 0u32;
            let mut transient_streak = 0u32;
            let mut sent_hashes: Vec<B256> = vec![];
            let mut wallet_state = WalletTxState::Pending;
            // One attempt = one potentially-mining tx (prompt §9): probes
            // that never reach signing do not consume attempts.
            while attempts_used < effective_attempts && budget.total_txs() < effective_total {
                if self.cancelled() {
                    wallet_state = WalletTxState::Unknown;
                    break;
                }
                if tokio::time::Instant::now() >= run_deadline {
                    crate::rlog!(
                        "spam run deadline reached for wallet {}",
                        crate::sign::shorten_address(&wallet)
                    );
                    break;
                }

                match self
                    .transport
                    .eth_call_exact(&intent.from, &intent.to, intent.value, &intent.data)
                    .await
                {
                    Ok(_) => {
                        // Deterministic open: fall through to the fire path.
                    }
                    Err(e) => {
                        let kind = classify_error(&e.to_string());
                        match kind {
                            ErrorKind::TerminalWallet => {
                                self.event(
                                    run_id,
                                    adapter,
                                    strategy,
                                    chain_id,
                                    Some(wallet),
                                    WalletTxState::RejectedBeforeSign,
                                    attempts_used + 1,
                                    None,
                                    None,
                                    Some(kind),
                                    crate::safe_truncate(&e.to_string(), 160).to_string(),
                                );
                                wallet_state = WalletTxState::RejectedBeforeSign;
                                break;
                            }
                            ErrorKind::Transient
                            | ErrorKind::RateLimited
                            | ErrorKind::UnknownRevert
                            | ErrorKind::Underpriced
                            | ErrorKind::Cancelled => {
                                // Transient: retry within bounds. Unknown
                                // revert: do not hammer a reverting contract.
                                transient_streak += 1;
                                if transient_streak >= MAX_TRANSIENT_STREAK {
                                    wallet_state = if kind == ErrorKind::UnknownRevert {
                                        WalletTxState::RejectedBeforeSign
                                    } else {
                                        WalletTxState::Unknown
                                    };
                                    break;
                                }
                                Self::spam_sleep(delay_ms).await;
                                continue;
                            }
                        }
                    }
                }

                // Open: sign + fanout-send without waiting for the receipt.
                attempts_used += 1;
                let state = self
                    .fire_intent(
                        run_id,
                        adapter,
                        strategy,
                        chain_id,
                        &mut budget,
                        sim_policy,
                        intent,
                        ledger,
                        &nonces,
                        FireTiming::Immediate,
                        attempts_used,
                        Confirm::SendOnly,
                    )
                    .await;
                if let Some(h) = latest_hash(ledger, &wallet) {
                    if !sent_hashes.contains(&h) {
                        sent_hashes.push(h);
                    }
                }
                match state {
                    WalletTxState::RejectedBeforeSign => {
                        // A genuine refusal (simulation revert, wallet
                        // unavailable) stops the wallet; an attempts/tx
                        // budget exhaustion is an expected stop recorded as
                        // Dropped, not a failure.
                        let budget_exhausted = budget.attempts_for(&wallet)
                            >= budget.caps().max_attempts_per_wallet
                            || budget.total_txs() >= budget.caps().max_total_txs;
                        wallet_state = if budget_exhausted {
                            WalletTxState::Dropped
                        } else {
                            WalletTxState::RejectedBeforeSign
                        };
                        break;
                    }
                    WalletTxState::Dropped => {
                        // Terminal send classification (e.g. insufficient
                        // funds): stop, reconcile what was sent.
                        wallet_state = state;
                        break;
                    }
                    _ => {}
                }
                // Quick receipt poll between attempts: confirmed success
                // stops new attempts for this wallet (prompt §9).
                if !sent_hashes.is_empty() {
                    match self.transport.try_any_receipt(&sent_hashes).await {
                        Ok(Some((hash, receipt))) => {
                            let final_state = if receipt.success {
                                WalletTxState::ConfirmedSuccess
                            } else {
                                WalletTxState::ConfirmedRevert
                            };
                            ledger.record(LedgerEntry {
                                wallet,
                                attempt_no: attempts_used,
                                nonce: None,
                                signed_hashes: vec![hash],
                                state: final_state,
                                provider_outcomes: vec![],
                                simulation_block: None,
                                receipt: Some(receipt),
                            });
                            wallet_state = final_state;
                            break;
                        }
                        Ok(None) | Err(_) => {
                            // Nothing mined yet (or poll unsupported): keep
                            // going within the attempt budget.
                        }
                    }
                }
                Self::spam_sleep(delay_ms).await;
            }
            // Receipt reconciliation for everything already sent.
            if !sent_hashes.is_empty()
                && !matches!(
                    wallet_state,
                    WalletTxState::ConfirmedSuccess | WalletTxState::ConfirmedRevert
                )
            {
                wallet_state = self
                    .confirm_hashes(
                        run_id,
                        adapter,
                        strategy,
                        chain_id,
                        &wallet,
                        attempts_used,
                        &sent_hashes,
                        ledger,
                    )
                    .await;
            }
            if wallet_state == WalletTxState::Pending {
                wallet_state = if attempts_used >= max_attempts_per_wallet {
                    WalletTxState::Dropped
                } else {
                    WalletTxState::Unknown
                };
            }
            ledger.record(LedgerEntry {
                wallet,
                attempt_no: attempts_used,
                nonce: None,
                signed_hashes: sent_hashes.clone(),
                state: wallet_state,
                provider_outcomes: vec![],
                simulation_block: None,
                receipt: None,
            });
        }
    }

    /// Spam pacing: delay plus bounded jitter (0..=25% of the delay).
    async fn spam_sleep(delay_ms: u64) {
        let jitter = if delay_ms >= 8 {
            let mut b = [0u8; 1];
            if getrandom::getrandom(&mut b).is_ok() {
                (b[0] as u64 % (delay_ms / 4)).max(1)
            } else {
                0
            }
        } else {
            0
        };
        tokio::time::sleep(Duration::from_millis(delay_ms.saturating_add(jitter))).await;
    }

    fn transient_failure(
        &self,
        run_id: &str,
        adapter: &str,
        strategy: &TxStrategy,
        chain_id: u64,
        intent: &TxIntent,
        attempt: u32,
        ledger: &RunLedger,
        e: anyhow::Error,
    ) -> WalletTxState {
        self.event(
            run_id,
            adapter,
            strategy,
            chain_id,
            Some(intent.from),
            WalletTxState::Unknown,
            attempt,
            None,
            None,
            Some(ErrorKind::Transient),
            crate::safe_truncate(&e.to_string(), 200).to_string(),
        );
        self.record_state(ledger, &intent.from, attempt, WalletTxState::Unknown);
        WalletTxState::Unknown
    }

    fn record_state(
        &self,
        ledger: &RunLedger,
        wallet: &Address,
        attempt: u32,
        state: WalletTxState,
    ) {
        ledger.record(LedgerEntry {
            wallet: *wallet,
            attempt_no: attempt.max(1),
            nonce: None,
            signed_hashes: vec![],
            state,
            provider_outcomes: vec![],
            simulation_block: None,
            receipt: None,
        });
    }
}

/// When a signed tx may leave the process.
#[derive(Debug, Clone, Copy)]
enum FireTiming {
    Immediate,
    /// Hold the signed tx until this wall-clock unix second (scheduled).
    HoldUntil {
        fire_at_unix: i64,
    },
}

/// Whether `fire_intent` waits for the receipt itself (standard/monitor/
/// scheduled) or returns right after the fanout send (spam: receipts are
/// quick-polled between attempts and fully reconciled after the loop).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    WaitReceipt,
    SendOnly,
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn validate_intent_shape(intent: &TxIntent) -> Result<()> {
    if intent.quantity == 0 {
        bail!("intent quantity must be >= 1");
    }
    if !intent.data.is_empty() && intent.data.len() < 4 {
        bail!("calldata shorter than a 4-byte selector");
    }
    Ok(())
}

/// Fee policy (prompt §8.4): `max_fee >= base_fee + priority`, both capped by
/// the absolute caps; the effective cap is the min of quote-derived and config.
/// Shared with the Flashbots bundle path.
pub(crate) fn fee_within_caps(
    base_fee: U256,
    suggested_priority: U256,
    caps: &TxSafetyCaps,
) -> Result<(U256, U256)> {
    let fallback = U256::from(FALLBACK_PRIORITY_GWEI) * U256::from(1_000_000_000u64);
    let priority = if suggested_priority.is_zero() {
        fallback
    } else {
        suggested_priority
    }
    .min(caps.max_priority_fee_gwei);
    // Headroom over base fee: 2x base + tip is the classic EIP-1559 margin.
    let quoted_max = base_fee
        .saturating_mul(U256::from(2u64))
        .saturating_add(priority);
    let max_fee = quoted_max.min(caps.max_fee_gwei);
    if max_fee < base_fee.saturating_add(priority) {
        bail!(
            "fee caps too low for current base fee (max fee cap {} wei < base+tip {} wei)",
            max_fee,
            base_fee.saturating_add(priority)
        );
    }
    Ok((max_fee, priority))
}

fn latest_hash(ledger: &RunLedger, wallet: &Address) -> Option<B256> {
    ledger
        .entries()
        .into_iter()
        .filter(|e| &e.wallet == wallet)
        .max_by_key(|e| e.attempt_no)
        .and_then(|e| e.signed_hashes.last().copied())
}

fn summarize(ledger: &RunLedger, intents: &[TxIntent]) -> Vec<WalletOutcome> {
    let entries = ledger.entries();
    intents
        .iter()
        .map(|intent| {
            let wallet = intent.from;
            let mine: Vec<&LedgerEntry> = entries.iter().filter(|e| e.wallet == wallet).collect();
            let latest = mine.iter().max_by_key(|e| e.attempt_no);
            let attempts = mine.iter().map(|e| e.attempt_no).max().unwrap_or(0);
            WalletOutcome {
                wallet,
                state: latest.map(|e| e.state).unwrap_or(WalletTxState::Pending),
                attempts,
                nonces: mine.iter().filter_map(|e| e.nonce).collect(),
                hashes: mine.iter().flat_map(|e| e.signed_hashes.clone()).collect(),
                receipt: latest.and_then(|e| e.receipt.clone()),
                error: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fee_policy_caps_and_validates_ordering() {
        let caps =
            TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10).unwrap();
        let gwei = U256::from(1_000_000_000u64);
        // base 10 gwei, tip 2 gwei → max = 22 gwei, under the 50 cap.
        let (mf, pf) =
            fee_within_caps(U256::from(10u64) * gwei, U256::from(2u64) * gwei, &caps).unwrap();
        assert_eq!(mf, U256::from(22u64) * gwei);
        assert_eq!(pf, U256::from(2u64) * gwei);

        // Priority above its cap is clamped.
        let (_, pf) =
            fee_within_caps(U256::from(10u64) * gwei, U256::from(9u64) * gwei, &caps).unwrap();
        assert_eq!(pf, U256::from(5u64) * gwei);

        // A base fee so high that base+tip exceeds the max-fee cap must fail.
        assert!(fee_within_caps(U256::from(60u64) * gwei, U256::from(2u64) * gwei, &caps).is_err());
    }

    #[test]
    fn intent_shape_requires_selector_and_quantity() {
        let mut intent = test_intent();
        assert!(validate_intent_shape(&intent).is_ok());
        intent.data = Bytes::from(vec![1u8, 2u8]);
        assert!(validate_intent_shape(&intent).is_err());
        let mut intent2 = test_intent();
        intent2.quantity = 0;
        assert!(validate_intent_shape(&intent2).is_err());
    }

    fn test_intent() -> TxIntent {
        TxIntent {
            chain_id: 1,
            from: Address::ZERO,
            to: Address::from([7u8; 20]),
            value: U256::ZERO,
            data: Bytes::from(vec![0x63, 0x64, 0x65, 0x66]),
            quantity: 1,
            open_condition: OpenCondition::None,
            provenance: super::super::types::IntentProvenance {
                adapter: "test".into(),
                source: "unit".into(),
                built_at_ms: 0,
            },
        }
    }
}
