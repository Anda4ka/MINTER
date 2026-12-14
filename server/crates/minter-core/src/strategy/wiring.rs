//! Production wiring (Phase 2.5): routes existing commands onto the engine
//! behind the reversible `strategy_execution.engine` rollback setting.
//!
//! Contract (prompt §3):
//! - `legacy` (default) keeps every existing command byte-for-byte on the
//!   pre-engine paths;
//! - `strategy` really sends supported commands through [`StrategyEngine`] /
//!   [`super::bundle::run_flashbots`];
//! - there is NO automatic fallback from strategy to legacy after an error —
//!   a mid-run fallback could re-send a transaction that already left the
//!   process;
//! - the mode is read once per run, never switched mid-run.
//!
//! Adapters build immutable [`TxIntent`]s from the same calldata/param
//! builders the legacy paths use (parity by construction, prompt §3.3).

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use alloy_primitives::{Address, U256};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::amount;
use crate::raw_mint::RawMintConfig;
use crate::rpc::RpcClient;
use crate::strategy::bundle::{run_flashbots_with_receipt_deadline, FlashbotsTransport};
use crate::strategy::engine::{RpcTransport, StrategyEngine, WalletOutcome, WalletSource};
use crate::strategy::events::EventBus;
use crate::strategy::types::{
    IntentProvenance, SimulationPolicy, TxIntent, TxSafetyCaps, TxStrategy, WalletTxState,
    ETH_DECIMALS, GWEI_DECIMALS,
};
use crate::types::{MintResult, Signer, WalletStatus};

// ---------------------------------------------------------------------------
// Rollback setting (prompt §3.1)
// ---------------------------------------------------------------------------

/// Which execution engine a command uses. Persisted in `config.json` under
/// `strategyExecution.engine`; default `legacy` for every pre-existing
/// config/task (serde default), so rollback never needs a migration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionEngine {
    #[default]
    #[serde(rename = "legacy")]
    Legacy,
    #[serde(rename = "strategy")]
    Strategy,
}

impl ExecutionEngine {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Strategy => "strategy",
        }
    }

    /// Parse the wire/config spelling. Unknown values are a validation error,
    /// never a silent legacy (prompt §10: invalid config → error).
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "legacy" => Ok(Self::Legacy),
            "strategy" => Ok(Self::Strategy),
            other => bail!("unknown execution engine '{other}' (expected legacy|strategy)"),
        }
    }
}

/// Versioned strategy-execution settings block. All money caps are decimal
/// strings parsed without `f64`; they are ceilings the run can only lower.
/// Field names serialize snake_case like the rest of `config.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StrategyExecutionSettings {
    pub engine: ExecutionEngine,
    pub max_gas_limit: u64,
    pub max_fee_gwei: String,
    pub max_priority_fee_gwei: String,
    pub max_value_eth: String,
    pub max_fee_eth_per_tx: String,
    pub max_total_value_eth: String,
    pub max_total_fee_eth: String,
    pub max_attempts_per_wallet: u32,
    pub max_total_txs: u32,
}

impl Default for StrategyExecutionSettings {
    fn default() -> Self {
        Self {
            engine: ExecutionEngine::default(),
            max_gas_limit: 1_500_000,
            max_fee_gwei: "64".to_string(),
            max_priority_fee_gwei: "4".to_string(),
            max_value_eth: "5".to_string(),
            max_fee_eth_per_tx: "0.05".to_string(),
            max_total_value_eth: "10".to_string(),
            max_total_fee_eth: "1".to_string(),
            max_attempts_per_wallet: 8,
            max_total_txs: 64,
        }
    }
}

impl StrategyExecutionSettings {
    /// Base caps from settings alone; validated, never clamped.
    pub fn base_caps(&self) -> Result<TxSafetyCaps> {
        TxSafetyCaps::from_decimal(
            self.max_gas_limit,
            &self.max_fee_gwei,
            &self.max_priority_fee_gwei,
            &self.max_value_eth,
            &self.max_fee_eth_per_tx,
            &self.max_total_value_eth,
            &self.max_total_fee_eth,
            self.max_attempts_per_wallet,
            self.max_total_txs,
        )
        .context("strategy execution settings")
    }
}

/// Per-run overrides. The run may only LOWER a cap — raising above settings is
/// a validation error, not a clamp (prompt §3.4/§10).
#[derive(Debug, Clone, Default)]
pub struct RunCapsOverride {
    pub max_fee_gwei: Option<String>,
    pub max_priority_fee_gwei: Option<String>,
    pub max_value_eth: Option<String>,
    pub gas_limit: Option<u64>,
}

fn min_units(settings: &str, run: Option<&str>, decimals: u32, what: &str) -> Result<U256> {
    let base =
        amount::decimal_to_units(settings, decimals).with_context(|| format!("settings {what}"))?;
    match run {
        None => Ok(base),
        Some(r) => {
            let r = amount::decimal_to_units(r, decimals)
                .with_context(|| format!("run override {what}"))?;
            Ok(base.min(r))
        }
    }
}

/// Effective caps = settings ⊓ run overrides (prompt §3.4: the run can only
/// tighten). Attempt/total caps come from settings alone.
pub fn effective_caps(
    settings: &StrategyExecutionSettings,
    run: &RunCapsOverride,
) -> Result<TxSafetyCaps> {
    let caps = TxSafetyCaps {
        max_gas_limit: run
            .gas_limit
            .map(|g| g.min(settings.max_gas_limit))
            .unwrap_or(settings.max_gas_limit),
        max_fee_gwei: min_units(
            &settings.max_fee_gwei,
            run.max_fee_gwei.as_deref(),
            GWEI_DECIMALS,
            "maxFeeGwei",
        )?,
        max_priority_fee_gwei: min_units(
            &settings.max_priority_fee_gwei,
            run.max_priority_fee_gwei.as_deref(),
            GWEI_DECIMALS,
            "maxPriorityFeeGwei",
        )?,
        max_value_wei: min_units(
            &settings.max_value_eth,
            run.max_value_eth.as_deref(),
            ETH_DECIMALS,
            "maxValueEth",
        )?,
        max_fee_wei_per_tx: amount::decimal_to_units(&settings.max_fee_eth_per_tx, ETH_DECIMALS)?,
        max_total_value_wei: amount::decimal_to_units(&settings.max_total_value_eth, ETH_DECIMALS)?,
        max_total_fee_wei: amount::decimal_to_units(&settings.max_total_fee_eth, ETH_DECIMALS)?,
        max_attempts_per_wallet: settings.max_attempts_per_wallet,
        max_total_txs: settings.max_total_txs,
    };
    caps.validate().context("effective strategy caps")?;
    Ok(caps)
}

// ---------------------------------------------------------------------------
// Wallet source over unlocked signers
// ---------------------------------------------------------------------------

/// [`WalletSource`] over the session's already-unlocked signers.
pub struct SignerSource<'a> {
    signers: &'a [Signer],
}

impl<'a> SignerSource<'a> {
    pub fn new(signers: &'a [Signer]) -> Self {
        Self { signers }
    }
}

impl WalletSource for SignerSource<'_> {
    fn signer_for(&self, address: &Address) -> Result<Signer> {
        self.signers
            .iter()
            .find(|s| s.address() == *address)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("signer not unlocked for {address:?}"))
    }
}

// ---------------------------------------------------------------------------
// Intent builders (parity by construction with the legacy paths)
// ---------------------------------------------------------------------------

/// Per-wallet calldata via the exact legacy builders: `params_for_wallet` +
/// `abi::build_calldata`. Both the legacy raw loop and this wiring call it,
/// so intent parity is structural, not best-effort.
pub fn raw_wallet_calldata(
    config: &RawMintConfig,
    addr: Address,
) -> Result<alloy_primitives::Bytes> {
    let params = crate::raw_mint::params_for_wallet(&config.params, &config.wallet_params, addr)?;
    Ok(crate::abi::build_calldata(&config.function, &params)?)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Build one intent per selected signer for the raw path.
pub fn raw_intents(
    signers: &[Signer],
    chain_id: u64,
    config: &RawMintConfig,
    adapter: &str,
    quantity: u32,
) -> Result<Vec<TxIntent>> {
    let built_at_ms = now_ms();
    let mut intents = Vec::with_capacity(signers.len());
    for signer in signers {
        let from = signer.address();
        let data = raw_wallet_calldata(config, from)
            .with_context(|| format!("calldata for {}", crate::sign::shorten_address(&from)))?;
        intents.push(TxIntent {
            chain_id,
            from,
            to: config.contract,
            value: config.value,
            data: data.into(),
            quantity,
            open_condition: crate::strategy::types::OpenCondition::None,
            provenance: IntentProvenance {
                adapter: adapter.to_string(),
                source: "raw calldata builder".to_string(),
                built_at_ms,
            },
        });
    }
    Ok(intents)
}

/// Build an intent from an OpenSea `CalldataTx` `(to, value, data)` produced
/// by the same `fetch_calldata_reauth` the legacy worker uses.
pub fn opensea_intent(
    from: Address,
    chain_id: u64,
    to: Address,
    value: U256,
    data: alloy_primitives::Bytes,
    quantity: u32,
) -> TxIntent {
    TxIntent {
        chain_id,
        from,
        to,
        value,
        data: data.into(),
        quantity,
        open_condition: crate::strategy::types::OpenCondition::None,
        provenance: IntentProvenance {
            adapter: "opensea".to_string(),
            source: "gql calldata (fetch_calldata_reauth)".to_string(),
            built_at_ms: now_ms(),
        },
    }
}

// ---------------------------------------------------------------------------
// Dry run (stops before sign; prompt §3.3)
// ---------------------------------------------------------------------------

/// Strategy-mode dry run: per-intent `get_code` + exact `eth_estimateGas`
/// through the transport, then stop. Never signs, never broadcasts.
pub async fn dry_run_intents<T: crate::strategy::engine::TxTransport>(
    transport: &T,
    intents: &[TxIntent],
) -> Vec<MintResult> {
    let mut out = Vec::with_capacity(intents.len());
    for intent in intents {
        let from = intent.from;
        let estimate = async {
            let code = transport.get_code(&intent.to).await?;
            if code.is_empty() {
                bail!("target {:?} has no contract code", intent.to);
            }
            transport
                .estimate_gas_exact(&from, &intent.to, intent.value, &intent.data)
                .await
        }
        .await;
        out.push(match estimate {
            Ok(gas) => MintResult {
                address: from,
                tx_hash: None,
                status: WalletStatus::DryRunOk,
                gas_used: Some(gas),
                block_number: None,
                error: None,
            },
            Err(e) => MintResult {
                address: from,
                tx_hash: None,
                status: WalletStatus::Failed,
                gas_used: None,
                block_number: None,
                error: Some(crate::safe_truncate(&e.to_string(), 200).to_string()),
            },
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Outcome mapping
// ---------------------------------------------------------------------------

/// Map an engine wallet outcome onto the legacy result row. `Unknown` (no
/// receipt before the deadline) stays visibly non-success: status `Sent` plus
/// an explicit UNKNOWN error, never `Confirmed`.
pub fn wallet_outcome_to_mint_result(w: &WalletOutcome) -> MintResult {
    use WalletTxState as S;
    let hash = w.hashes.last().copied();
    let (status, error) = match w.state {
        S::ConfirmedSuccess => (WalletStatus::Confirmed, None),
        S::ConfirmedRevert => (
            WalletStatus::Failed,
            Some(
                w.error
                    .clone()
                    .unwrap_or_else(|| "reverted on-chain".into()),
            ),
        ),
        S::Unknown => (
            WalletStatus::Sent,
            Some(format!(
                "no receipt before deadline — outcome UNKNOWN{}",
                w.error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default()
            )),
        ),
        S::Dropped | S::Replaced => (
            WalletStatus::Failed,
            Some(
                w.error
                    .clone()
                    .unwrap_or_else(|| format!("tx {}", state_label(w.state))),
            ),
        ),
        S::RejectedBeforeSign => (WalletStatus::Failed, w.error.clone()),
        // Non-terminal snapshot states: reported as sent, error if any.
        S::Pending | S::Prepared | S::Simulated | S::Signed | S::Broadcast => {
            (WalletStatus::Sent, w.error.clone())
        }
    };
    MintResult {
        address: w.wallet,
        tx_hash: hash,
        status,
        gas_used: w.receipt.as_ref().map(|r| r.gas_used),
        block_number: w.receipt.as_ref().map(|r| r.block_number),
        error,
    }
}

/// Honest lowercase label for a wallet state (DTO/UI side).
pub fn state_label(state: WalletTxState) -> &'static str {
    use WalletTxState as S;
    match state {
        S::Pending => "pending",
        S::Prepared => "prepared",
        S::Simulated => "simulated",
        S::Signed => "signed",
        S::Broadcast => "broadcast",
        S::RejectedBeforeSign => "rejected",
        S::ConfirmedSuccess => "confirmed",
        S::ConfirmedRevert => "reverted",
        S::Dropped => "dropped",
        S::Replaced => "replaced",
        S::Unknown => "unknown",
    }
}

// ---------------------------------------------------------------------------
// Execution entry points
// ---------------------------------------------------------------------------

/// Log the event bus to the run log (temporary observer; Phase 5 adds real
/// sinks on the same bus).
fn spawn_event_logger(events: &EventBus, run_id: &str) -> tokio::task::JoinHandle<()> {
    let mut rx = events.subscribe();
    let run_id = run_id.to_string();
    tokio::spawn(async move {
        while let Ok(ev) = rx.recv().await {
            if ev.run_id != run_id {
                continue;
            }
            crate::rlog!(
                "[strategy] {} {} #{} {}{}",
                ev.strategy,
                ev.wallet_label(),
                ev.attempt,
                state_label(ev.state),
                ev.tx_hash.map(|h| format!(" {h:?}")).unwrap_or_default()
            );
        }
    })
}

/// Run a non-flashbots strategy over the RPC transport. Public seams are
/// minimal: adapters hand over intents + strategy + caps; the engine owns
/// validation/sim/nonce/sign/send/receipt/cancel.
#[allow(clippy::too_many_arguments)]
pub async fn run_strategy_rpc(
    rpc: &RpcClient,
    signers: &[Signer],
    run_id: &str,
    adapter: &str,
    strategy: TxStrategy,
    caps: TxSafetyCaps,
    sim_policy: SimulationPolicy,
    intents: Vec<TxIntent>,
    cancel: Option<Arc<AtomicBool>>,
    notify: Option<Arc<crate::notify::NotifyHub>>,
) -> Result<Vec<MintResult>> {
    let transport = RpcTransport::new(rpc);
    run_strategy_transport(
        &transport, signers, run_id, adapter, strategy, caps, sim_policy, intents, cancel, notify,
    )
    .await
}

/// Transport-generic engine run (unit-test seam over mock transports).
#[allow(clippy::too_many_arguments)]
pub async fn run_strategy_transport<T: crate::strategy::engine::TxTransport>(
    transport: &T,
    signers: &[Signer],
    run_id: &str,
    adapter: &str,
    strategy: TxStrategy,
    caps: TxSafetyCaps,
    sim_policy: SimulationPolicy,
    intents: Vec<TxIntent>,
    cancel: Option<Arc<AtomicBool>>,
    notify: Option<Arc<crate::notify::NotifyHub>>,
) -> Result<Vec<MintResult>> {
    let events = EventBus::default();
    let logger = spawn_event_logger(&events, run_id);
    if let Some(hub) = &notify {
        hub.attach(&events);
    }
    let wallets = SignerSource::new(signers);
    let outcome = StrategyEngine::new(transport, &wallets)
        .with_events(events.clone())
        .with_cancel(cancel)
        .run(run_id, adapter, strategy, caps, sim_policy, intents)
        .await;
    drop(events);
    let _ = logger.await;
    let outcome = outcome?;
    Ok(outcome
        .wallets
        .iter()
        .map(wallet_outcome_to_mint_result)
        .collect())
}

/// Run the Flashbots bundle strategy over the production relay transport.
#[allow(clippy::too_many_arguments)]
pub async fn run_strategy_flashbots(
    rpc: &RpcClient,
    fb: &crate::flashbots::FlashbotsClient,
    auth: &Signer,
    signers: &[Signer],
    run_id: &str,
    adapter: &str,
    strategy: TxStrategy,
    caps: TxSafetyCaps,
    intents: Vec<TxIntent>,
    cancel: Option<Arc<AtomicBool>>,
    notify: Option<Arc<crate::notify::NotifyHub>>,
) -> Result<Vec<MintResult>> {
    let transport = FlashbotsTransport::new(rpc, fb, auth);
    let events = EventBus::default();
    let logger = spawn_event_logger(&events, run_id);
    if let Some(hub) = &notify {
        hub.attach(&events);
    }
    let wallets = SignerSource::new(signers);
    let outcome = run_flashbots_with_receipt_deadline(
        &transport, &wallets, &events, cancel, run_id, adapter, strategy, caps, intents, 45,
    )
    .await;
    drop(events);
    let _ = logger.await;
    let outcome = outcome?;
    Ok(outcome
        .wallets
        .iter()
        .map(|w| {
            let as_engine = WalletOutcome {
                wallet: w.wallet,
                state: w.state,
                attempts: 1,
                nonces: w.nonce.map(|n| vec![n]).unwrap_or_default(),
                hashes: w.hashes.clone(),
                receipt: None,
                error: w.error.clone(),
            };
            wallet_outcome_to_mint_result(&as_engine)
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::{ReceiptInfo, SendReport};
    use crate::strategy::engine::TxTransport;
    use alloy_primitives::bytes::Bytes;
    use alloy_primitives::B256;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    fn test_signer(seed: u8) -> Signer {
        // Seed 0 is the zero key (invalid); keep seeds nonzero.
        let seed = seed.max(1);
        alloy::signers::local::LocalSigner::from_bytes(&alloy_primitives::B256::from([seed; 32]))
            .expect("test signer")
    }

    fn settings() -> StrategyExecutionSettings {
        StrategyExecutionSettings::default()
    }

    /// Mock transport: deterministic chain/fees/nonce/code/estimate, a
    /// counting broadcast, and an injectable receipt / send-error script.
    struct MockTransport {
        chain_id: u64,
        sends: AtomicUsize,
        signs_observed: Mutex<Vec<Bytes>>,
        send_result: Mutex<Result<(), String>>,
        receipt_result: Mutex<Result<Option<ReceiptInfo>, String>>,
    }

    impl MockTransport {
        fn ok(chain_id: u64) -> Self {
            Self {
                chain_id,
                sends: AtomicUsize::new(0),
                signs_observed: Mutex::new(Vec::new()),
                send_result: Mutex::new(Ok(())),
                receipt_result: Mutex::new(Ok(Some(ReceiptInfo {
                    success: true,
                    gas_used: 42_000,
                    block_number: 100,
                }))),
            }
        }

        fn sends(&self) -> usize {
            self.sends.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl TxTransport for MockTransport {
        async fn chain_id(&self) -> Result<u64> {
            Ok(self.chain_id)
        }
        async fn pending_nonce(&self, _from: &Address) -> Result<u64> {
            Ok(7)
        }
        async fn fee_quote(&self) -> Result<(U256, U256)> {
            Ok((U256::from(10_000_000_000u64), U256::from(1_000_000_000u64)))
        }
        async fn eth_call_exact(
            &self,
            _from: &Address,
            _to: &Address,
            _value: U256,
            _data: &Bytes,
        ) -> Result<Bytes> {
            Ok(Bytes::new())
        }
        async fn estimate_gas_exact(
            &self,
            _from: &Address,
            _to: &Address,
            _value: U256,
            _data: &Bytes,
        ) -> Result<u64> {
            Ok(120_000)
        }
        async fn get_code(&self, _to: &Address) -> Result<Bytes> {
            Ok(Bytes::from_static(&[0x60, 0x80, 0x60, 0x40]))
        }
        async fn send_raw_until(
            &self,
            raw: &Bytes,
            _budget: std::time::Duration,
        ) -> Result<SendReport> {
            self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.signs_observed
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(raw.clone());
            let err = self
                .send_result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .err()
                .cloned();
            match err {
                Some(msg) => bail!("{msg}"),
                None => Ok(SendReport {
                    hash: crate::rpc::signed_tx_hash(raw),
                    winner: "mock-rpc".to_string(),
                    nodes_tried: 3, // fanout is internal: one logical attempt
                    losers: vec!["mock-a: slow".to_string(), "mock-b: slow".to_string()],
                }),
            }
        }
        async fn wait_any_receipt(
            &self,
            _hashes: &[B256],
            _deadline_sec: u64,
        ) -> Result<(B256, ReceiptInfo)> {
            let guard = self
                .receipt_result
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            match guard {
                Ok(Some(info)) => Ok((B256::from([9; 32]), info)),
                Ok(None) => bail!("no receipt before deadline"),
                Err(e) => bail!("{e}"),
            }
        }
        async fn try_any_receipt(&self, _hashes: &[B256]) -> Result<Option<(B256, ReceiptInfo)>> {
            Ok(None)
        }
    }

    fn mock_intent(from: Address, chain_id: u64) -> TxIntent {
        TxIntent {
            chain_id,
            from,
            to: Address::from([7u8; 20]),
            value: U256::from(1_000_000_000_000_000u64),
            data: Bytes::from_static(&[0x63, 0x64, 0x65, 0x66]),
            quantity: 1,
            open_condition: crate::strategy::types::OpenCondition::None,
            provenance: IntentProvenance {
                adapter: "test".into(),
                source: "unit".into(),
                built_at_ms: 0,
            },
        }
    }

    #[tokio::test]
    async fn live_mock_reaches_broadcast_and_receipt_confirmation() {
        let signer = test_signer(3);
        let transport = MockTransport::ok(8453);
        let intents = vec![mock_intent(signer.address(), 8453)];
        let out = run_strategy_transport(
            &transport,
            std::slice::from_ref(&signer),
            "t",
            "test",
            TxStrategy::Standard,
            TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10).unwrap(),
            SimulationPolicy::Off,
            intents,
            None,
            None,
        )
        .await
        .expect("run");
        assert_eq!(transport.sends(), 1, "one logical attempt, one broadcast");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, crate::types::WalletStatus::Confirmed);
        assert!(out[0].tx_hash.is_some());
        assert_eq!(out[0].gas_used, Some(42_000));
    }

    #[tokio::test]
    async fn missing_receipt_is_unknown_never_success() {
        let signer = test_signer(4);
        let transport = MockTransport::ok(8453);
        *transport
            .receipt_result
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Ok(None);
        let intents = vec![mock_intent(signer.address(), 8453)];
        let out = run_strategy_transport(
            &transport,
            std::slice::from_ref(&signer),
            "t",
            "test",
            TxStrategy::Standard,
            TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10).unwrap(),
            SimulationPolicy::Off,
            intents,
            None,
            None,
        )
        .await
        .expect("run");
        assert_ne!(out[0].status, crate::types::WalletStatus::Confirmed);
        assert!(out[0].error.as_deref().unwrap_or("").contains("UNKNOWN"));
    }

    #[tokio::test]
    async fn nonce_too_low_without_receipt_is_not_success() {
        let signer = test_signer(5);
        let transport = MockTransport::ok(8453);
        *transport
            .send_result
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Err("nonce too low".to_string());
        let intents = vec![mock_intent(signer.address(), 8453)];
        let out = run_strategy_transport(
            &transport,
            std::slice::from_ref(&signer),
            "t",
            "test",
            TxStrategy::Standard,
            TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10).unwrap(),
            SimulationPolicy::Off,
            intents,
            None,
            None,
        )
        .await
        .expect("run");
        assert_ne!(out[0].status, crate::types::WalletStatus::Confirmed);
    }

    #[tokio::test]
    async fn cancelled_before_run_signs_nothing() {
        let signer = test_signer(6);
        let transport = MockTransport::ok(8453);
        let cancel = Arc::new(AtomicBool::new(true));
        let intents = vec![mock_intent(signer.address(), 8453)];
        let out = run_strategy_transport(
            &transport,
            std::slice::from_ref(&signer),
            "t",
            "test",
            TxStrategy::Standard,
            TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10).unwrap(),
            SimulationPolicy::Off,
            intents,
            Some(cancel),
            None,
        )
        .await
        .expect("run");
        assert_eq!(transport.sends(), 0, "cancel before run → no broadcast");
        assert_ne!(out[0].status, crate::types::WalletStatus::Confirmed);
    }

    #[tokio::test]
    async fn dry_run_intents_never_sign_or_broadcast() {
        let signer = test_signer(7);
        let transport = MockTransport::ok(8453);
        let intents = vec![mock_intent(signer.address(), 8453)];
        let out = dry_run_intents(&transport, &intents).await;
        assert_eq!(transport.sends(), 0, "dry run must not broadcast");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, crate::types::WalletStatus::DryRunOk);
        assert!(out[0].tx_hash.is_none(), "dry run signs nothing");
    }

    #[tokio::test]
    async fn dry_run_intentions_fail_closed_on_eoa_target() {
        let signer = test_signer(8);
        let intent = mock_intent(signer.address(), 8453);
        // Override get_code to empty via a purpose-built mock.
        struct EoaTransport(MockTransport);
        impl TxTransport for EoaTransport {
            async fn chain_id(&self) -> Result<u64> {
                self.0.chain_id().await
            }
            async fn pending_nonce(&self, from: &Address) -> Result<u64> {
                self.0.pending_nonce(from).await
            }
            async fn fee_quote(&self) -> Result<(U256, U256)> {
                self.0.fee_quote().await
            }
            async fn eth_call_exact(
                &self,
                from: &Address,
                to: &Address,
                value: U256,
                data: &Bytes,
            ) -> Result<Bytes> {
                self.0.eth_call_exact(from, to, value, data).await
            }
            async fn estimate_gas_exact(
                &self,
                from: &Address,
                to: &Address,
                value: U256,
                data: &Bytes,
            ) -> Result<u64> {
                self.0.estimate_gas_exact(from, to, value, data).await
            }
            async fn get_code(&self, _to: &Address) -> Result<Bytes> {
                Ok(Bytes::new())
            }
            async fn send_raw_until(
                &self,
                raw: &Bytes,
                budget: std::time::Duration,
            ) -> Result<SendReport> {
                self.0.send_raw_until(raw, budget).await
            }
            async fn wait_any_receipt(
                &self,
                hashes: &[B256],
                deadline_sec: u64,
            ) -> Result<(B256, ReceiptInfo)> {
                self.0.wait_any_receipt(hashes, deadline_sec).await
            }
            async fn try_any_receipt(
                &self,
                hashes: &[B256],
            ) -> Result<Option<(B256, ReceiptInfo)>> {
                self.0.try_any_receipt(hashes).await
            }
        }
        let eoa = EoaTransport(MockTransport::ok(8453));
        let out = dry_run_intents(&eoa, std::slice::from_ref(&intent)).await;
        assert_eq!(out[0].status, crate::types::WalletStatus::Failed);
        assert!(out[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("no contract code"));
    }

    /// run_strategy_rpc takes a real RpcClient; the mock-based paths are
    /// exercised through the engine directly here (same caps/policy path).
    async fn engine_over_mock(
        transport: &MockTransport,
        signer: &Signer,
        intents: Vec<TxIntent>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Vec<MintResult> {
        let wallets = SignerSource::new(std::slice::from_ref(signer));
        let events = EventBus::default();
        let engine = crate::strategy::StrategyEngine::new(transport, &wallets)
            .with_events(events)
            .with_cancel(cancel)
            .with_receipt_deadline_sec(1);
        let outcome = engine
            .run(
                "t",
                "test",
                TxStrategy::Standard,
                TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10)
                    .unwrap(),
                SimulationPolicy::Off,
                intents,
            )
            .await
            .expect("engine run");
        outcome
            .wallets
            .iter()
            .map(wallet_outcome_to_mint_result)
            .collect()
    }

    #[tokio::test]
    async fn live_mock_engine_broadcast_and_receipt() {
        let signer = test_signer(9);
        let transport = MockTransport::ok(1);
        let out = engine_over_mock(
            &transport,
            &signer,
            vec![mock_intent(signer.address(), 1)],
            None,
        )
        .await;
        assert_eq!(transport.sends(), 1);
        assert_eq!(out[0].status, crate::types::WalletStatus::Confirmed);
    }

    #[tokio::test]
    async fn missing_receipt_engine_is_unknown() {
        let signer = test_signer(10);
        let transport = MockTransport::ok(1);
        *transport
            .receipt_result
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Ok(None);
        let out = engine_over_mock(
            &transport,
            &signer,
            vec![mock_intent(signer.address(), 1)],
            None,
        )
        .await;
        assert_ne!(out[0].status, crate::types::WalletStatus::Confirmed);
        assert!(out[0].error.as_deref().unwrap_or("").contains("UNKNOWN"));
    }

    #[tokio::test]
    async fn cancelled_engine_never_broadcasts() {
        let signer = test_signer(11);
        let transport = MockTransport::ok(1);
        let out = engine_over_mock(
            &transport,
            &signer,
            vec![mock_intent(signer.address(), 1)],
            Some(Arc::new(AtomicBool::new(true))),
        )
        .await;
        assert_eq!(transport.sends(), 0);
        assert_ne!(out[0].status, crate::types::WalletStatus::Confirmed);
    }

    #[tokio::test]
    async fn chain_mismatch_quarantines_before_sign() {
        let signer = test_signer(12);
        let transport = MockTransport::ok(1);
        // Intent declares chain 8453, transport is chain 1 → engine must
        // refuse before any signature.
        let wallets = SignerSource::new(std::slice::from_ref(&signer));
        let engine = crate::strategy::StrategyEngine::new(&transport, &wallets)
            .with_events(EventBus::default());
        let err = engine
            .run(
                "t",
                "test",
                TxStrategy::Standard,
                TxSafetyCaps::from_decimal(300_000, "50", "5", "1", "0.05", "2", "0.5", 3, 10)
                    .unwrap(),
                SimulationPolicy::Off,
                vec![mock_intent(signer.address(), 8453)],
            )
            .await
            .expect_err("chain mismatch must fail the run");
        assert!(err.to_string().contains("refusing to sign"));
        assert_eq!(transport.sends(), 0);
    }

    #[test]
    fn execution_engine_defaults_to_legacy_and_roundtrips() {
        assert_eq!(ExecutionEngine::default(), ExecutionEngine::Legacy);
        assert_eq!(
            ExecutionEngine::parse("legacy").unwrap(),
            ExecutionEngine::Legacy
        );
        assert_eq!(
            ExecutionEngine::parse("strategy").unwrap(),
            ExecutionEngine::Strategy
        );
        assert!(ExecutionEngine::parse("turbo").is_err());
        let j = serde_json::to_string(&ExecutionEngine::Strategy).unwrap();
        assert_eq!(j, r#""strategy""#);
    }

    #[test]
    fn settings_block_deserializes_without_the_field() {
        // Old config.json: no strategyExecution key at all → legacy.
        let s: StrategyExecutionSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.engine, ExecutionEngine::Legacy);
        // Unknown sub-fields survive via serde(default) struct level; the
        // engine value itself must be valid.
        let s: Result<StrategyExecutionSettings, _> =
            serde_json::from_str(r#"{"engine":"wormhole"}"#);
        assert!(s.is_err());
    }

    #[test]
    fn effective_caps_run_only_lowers() {
        let base = settings();
        let run = RunCapsOverride {
            max_fee_gwei: Some("10".into()),
            max_priority_fee_gwei: Some("1".into()),
            max_value_eth: Some("0.1".into()),
            gas_limit: Some(200_000),
        };
        let caps = effective_caps(&base, &run).unwrap();
        assert_eq!(caps.max_fee_gwei, U256::from(10_000_000_000u64));
        assert_eq!(caps.max_priority_fee_gwei, U256::from(1_000_000_000u64));
        assert_eq!(caps.max_value_wei, U256::from(100_000_000_000_000_000u64));
        assert_eq!(caps.max_gas_limit, 200_000);
        // A run above settings is tightened down to settings, not rejected:
        // effective caps are a composition, and raising was never possible.
        let raise = RunCapsOverride {
            max_fee_gwei: Some("9999".into()),
            ..Default::default()
        };
        let caps = effective_caps(&base, &raise).unwrap();
        assert_eq!(caps.max_fee_gwei, U256::from(64_000_000_000u64));
    }

    #[test]
    fn effective_caps_invalid_settings_fail() {
        let mut base = settings();
        base.max_fee_gwei = "0".into();
        assert!(effective_caps(&base, &RunCapsOverride::default()).is_err());
    }

    #[test]
    fn raw_intents_match_legacy_calldata_builders() {
        use std::collections::HashMap;
        let signer = test_signer(0);
        let config = RawMintConfig {
            contract: "0x000000000000000000000000000000000000dEaD"
                .parse()
                .unwrap(),
            function: "mint(uint256)".into(),
            params: vec!["2".into()],
            value: U256::from(1_000_000_000_000_000_000u64),
            gas: Default::default(),
            dry_run: true,
            use_flashbots: false,
            flashbots: Default::default(),
            gas_limit: None,
            wallet_params: HashMap::new(),
        };
        let intents = raw_intents(std::slice::from_ref(&signer), 8453, &config, "raw", 2).unwrap();
        assert_eq!(intents.len(), 1);
        let i = &intents[0];
        assert_eq!(i.from, signer.address());
        assert_eq!(i.to, config.contract);
        assert_eq!(i.value, config.value);
        assert_eq!(i.chain_id, 8453);
        assert_eq!(i.quantity, 2);
        // Same bytes as the legacy per-wallet build.
        let legacy = crate::abi::build_calldata(
            &config.function,
            &crate::raw_mint::params_for_wallet(
                &config.params,
                &config.wallet_params,
                signer.address(),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(i.data.as_ref(), legacy.as_ref());
    }

    #[test]
    fn raw_intents_require_per_wallet_params_when_map_present() {
        use std::collections::HashMap;
        let signer = test_signer(1);
        let mut wallet_params = HashMap::new();
        wallet_params.insert(
            format!("{:?}", test_support_other_address()).to_ascii_lowercase(),
            vec!["9".into()],
        );
        let config = RawMintConfig {
            contract: "0x000000000000000000000000000000000000dEaD"
                .parse()
                .unwrap(),
            function: "mint(uint256)".into(),
            params: vec![],
            value: U256::ZERO,
            gas: Default::default(),
            dry_run: true,
            use_flashbots: false,
            flashbots: Default::default(),
            gas_limit: None,
            wallet_params,
        };
        assert!(raw_intents(std::slice::from_ref(&signer), 1, &config, "raw", 1).is_err());
    }

    fn test_support_other_address() -> Address {
        Address::from([0xaa; 20])
    }

    #[test]
    fn unknown_outcome_is_never_success() {
        let w = WalletOutcome {
            wallet: Address::from([1; 20]),
            state: WalletTxState::Unknown,
            attempts: 1,
            nonces: vec![0],
            hashes: vec![alloy_primitives::B256::from([2; 32])],
            receipt: None,
            error: None,
        };
        let r = wallet_outcome_to_mint_result(&w);
        assert_ne!(r.status, WalletStatus::Confirmed);
        assert!(r.error.unwrap().contains("UNKNOWN"));
    }
}
