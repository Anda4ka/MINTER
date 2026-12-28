//! Integration tests for the strategy engine (MNTD port phases 1–2, prompt
//! §19 "Strategy" row). Two transport layers are exercised:
//!
//! - `MockTransport`: in-memory, counts sends and simulates probe/receipt
//!   behavior — no sockets, no external services, deterministic;
//! - a real `RpcClient` against a method-dispatching local JSON-RPC server
//!   (the `spawn_mock` pattern from `rpc.rs` tests) for the parity check:
//!   the engine's Standard path must ride the same broadcast/receipt
//!   semantics as the production paths.
//!
//! No real money, no third-party APIs.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, B256, U256};
use anyhow::{Result, bail};

use minter_core::rpc::{ReceiptInfo, RpcClient, SendReport, signed_tx_hash};
use minter_core::strategy::engine::{TxTransport, WalletSource};
use minter_core::strategy::{
    BundleTransport, EventBus, OpenCondition, OpenProbe, OpenState, RunState, SimulationPolicy,
    StrategyEngine, TxIntent, TxSafetyCaps, TxStrategy, WalletTxState,
};

const GWEI: u128 = 1_000_000_000;
const BASE_CHAIN_ID: u64 = 8453;

// ---------------------------------------------------------------------------
// Test doubles
// ---------------------------------------------------------------------------

/// What `eth_call_exact` does for the current probe.
#[derive(Debug, Clone)]
enum CallBehavior {
    Ok,
    Revert(&'static str),
    Transient(&'static str),
}

struct MockTransport {
    chain_id: u64,
    base_fee_gwei: u64,
    priority_gwei: u64,
    gas_estimate: u64,
    call_behavior: Mutex<CallBehavior>,
    sends: Mutex<Vec<Bytes>>,
    send_error: Mutex<Option<String>>,
    receipts: Mutex<HashMap<B256, ReceiptInfo>>,
    /// When set, the first quick receipt poll mines all sends as successes
    /// (deterministic spam-success timing).
    mine_on_poll: AtomicBool,
    mined: AtomicBool,
}

impl MockTransport {
    fn new(chain_id: u64) -> Self {
        Self {
            chain_id,
            base_fee_gwei: 10,
            priority_gwei: 2,
            gas_estimate: 120_000,
            call_behavior: Mutex::new(CallBehavior::Ok),
            send_error: Mutex::new(None),
            receipts: Mutex::new(HashMap::new()),
            sends: Mutex::new(Vec::new()),
            mine_on_poll: AtomicBool::new(false),
            mined: AtomicBool::new(false),
        }
    }

    fn send_count(&self) -> usize {
        self.sends.lock().expect("sends").len()
    }

    /// Mark every already-sent raw tx as mined with the given status.
    fn mine_all_sends(&self, success: bool) {
        let sends = self.sends.lock().expect("sends").clone();
        let mut receipts = self.receipts.lock().expect("receipts");
        for raw in sends {
            receipts.insert(
                signed_tx_hash(&raw),
                ReceiptInfo {
                    success,
                    gas_used: 100_000,
                    block_number: 42,
                },
            );
        }
    }
}

impl TxTransport for MockTransport {
    async fn chain_id(&self) -> Result<u64> {
        Ok(self.chain_id)
    }

    async fn pending_nonce(&self, _from: &Address) -> Result<u64> {
        Ok(0)
    }

    async fn fee_quote(&self) -> Result<(U256, U256)> {
        Ok((
            U256::from(self.base_fee_gwei) * U256::from(GWEI),
            U256::from(self.priority_gwei) * U256::from(GWEI),
        ))
    }

    async fn eth_call_exact(
        &self,
        _from: &Address,
        _to: &Address,
        _value: U256,
        _data: &Bytes,
    ) -> Result<Bytes> {
        match self.call_behavior.lock().expect("call").clone() {
            CallBehavior::Ok => Ok(Bytes::new()),
            CallBehavior::Revert(msg) => bail!("execution reverted: {msg}"),
            CallBehavior::Transient(msg) => bail!("{msg}"),
        }
    }

    async fn estimate_gas_exact(
        &self,
        _from: &Address,
        _to: &Address,
        _value: U256,
        _data: &Bytes,
    ) -> Result<u64> {
        Ok(self.gas_estimate)
    }

    async fn get_code(&self, _to: &Address) -> Result<Bytes> {
        Ok(Bytes::from(vec![0x60u8, 0x80]))
    }

    async fn send_raw_until(&self, raw: &Bytes, _budget: Duration) -> Result<SendReport> {
        if let Some(err) = self.send_error.lock().expect("senderr").clone() {
            bail!("{err}");
        }
        self.sends.lock().expect("sends").push(raw.clone());
        Ok(SendReport {
            hash: signed_tx_hash(raw),
            winner: "mock:1".to_string(),
            nodes_tried: 1,
            losers: vec![],
        })
    }

    async fn wait_any_receipt(
        &self,
        hashes: &[B256],
        deadline_sec: u64,
    ) -> Result<(B256, ReceiptInfo)> {
        // Poll like the real RPC layer does, so late mining is observed.
        let deadline = std::time::Instant::now() + Duration::from_secs(deadline_sec);
        loop {
            for hash in hashes {
                if let Some(r) = self.receipts.lock().expect("receipts").get(hash) {
                    return Ok((*hash, r.clone()));
                }
            }
            if std::time::Instant::now() >= deadline {
                bail!("Receipt timeout for {} hash(es)", hashes.len());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn try_any_receipt(&self, hashes: &[B256]) -> Result<Option<(B256, ReceiptInfo)>> {
        if self.mine_on_poll.load(Ordering::SeqCst)
            && self
                .mined
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            self.mine_all_sends(true);
        }
        for hash in hashes {
            if let Some(r) = self.receipts.lock().expect("receipts").get(hash) {
                return Ok(Some((*hash, r.clone())));
            }
        }
        Ok(None)
    }
}

/// One deterministic test wallet (fixed key → fixed address).
struct TestWallets {
    signer: minter_core::types::Signer,
    address: Address,
}

impl TestWallets {
    fn new(seed: u8) -> Self {
        let key = B256::from([seed; 32]);
        let signer = alloy::signers::local::LocalSigner::from_bytes(&key).expect("test signer");
        let address = signer.address();
        Self { signer, address }
    }
}

impl WalletSource for TestWallets {
    fn signer_for(&self, _address: &Address) -> Result<minter_core::types::Signer> {
        Ok(self.signer.clone())
    }
}

/// Probe whose openness follows a shared flag (monitor tests).
struct FlagProbe(Arc<AtomicBool>);

impl OpenProbe for FlagProbe {
    async fn probe_open(&self, _id: &str) -> Result<OpenState> {
        Ok(OpenState {
            open: self.0.load(Ordering::SeqCst),
            sold_out: false,
        })
    }
}

struct NeverOpen;

impl OpenProbe for NeverOpen {
    async fn probe_open(&self, _id: &str) -> Result<OpenState> {
        Ok(OpenState {
            open: false,
            sold_out: false,
        })
    }
}

fn caps() -> TxSafetyCaps {
    TxSafetyCaps::from_decimal(300_000, "50", "5", "0.001", "0.01", "0.01", "1", 3, 10)
        .expect("caps")
}

fn intent_for(chain_id: u64, from: Address, open: OpenCondition) -> TxIntent {
    TxIntent {
        chain_id,
        from,
        to: Address::from([7u8; 20]),
        value: U256::ZERO,
        data: Bytes::from_static(&[0x63, 0x64, 0x65, 0x66]),
        quantity: 1,
        open_condition: open,
        provenance: minter_core::strategy::IntentProvenance {
            adapter: "test".into(),
            source: "integration".into(),
            built_at_ms: 0,
        },
    }
}

fn spam_strategy() -> TxStrategy {
    TxStrategy::Spam {
        pre_start_sec: 0,
        delay_ms: 10,
        max_attempts_per_wallet: 4,
        max_total_txs: 8,
        mainnet_override: None,
    }
}

// ---------------------------------------------------------------------------
// Standard
// ---------------------------------------------------------------------------

#[tokio::test]
async fn standard_without_receipt_is_unknown_never_success() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(1);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_receipt_deadline_sec(0)
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("standard run");

    // Receipt absent → Unknown, and the run reports completion with detail,
    // never a fabricated success.
    assert_eq!(outcome.wallets[0].state, WalletTxState::Unknown);
    assert_eq!(transport.send_count(), 1, "exactly one logical send");
    assert_eq!(outcome.wallets[0].hashes.len(), 1);
}

#[tokio::test]
async fn standard_confirms_success_only_by_receipt() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(2);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    // Mine the send as soon as it lands: patch the receipt map via a small
    // delayed task sharing the transport through Arc.
    let shared = Arc::new(transport);
    let miner = {
        let shared = shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            shared.mine_all_sends(true);
        })
    };

    let outcome = StrategyEngine::new(shared.as_ref(), &wallets)
        .with_receipt_deadline_sec(5)
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("standard run");
    miner.await.expect("miner task");

    assert_eq!(outcome.wallets[0].state, WalletTxState::ConfirmedSuccess);
    assert_eq!(transport_eq(&shared).send_count(), 1);
    assert!(
        outcome.wallets[0]
            .receipt
            .as_ref()
            .expect("receipt")
            .success
    );
}

fn transport_eq(t: &Arc<MockTransport>) -> &MockTransport {
    t.as_ref()
}

#[tokio::test]
async fn standard_simulation_revert_blocks_signature() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(3);
    {
        let mut call = transport.call_behavior.lock().expect("call");
        *call = CallBehavior::Revert("SOLD OUT");
    }
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Required { max_age_ms: 1_000 },
            vec![intent],
        )
        .await
        .expect("standard run");

    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
    assert_eq!(transport.send_count(), 0, "revert blocks the signature");
    assert_eq!(outcome.state, RunState::Failed);
}

#[tokio::test]
async fn standard_budget_violation_rejects_before_sign() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(4);
    // 1 ETH value vs 0.001 ETH per-tx cap.
    let mut intent = intent_for(1, wallets.address, OpenCondition::None);
    intent.value = U256::from(1_000_000_000_000_000_000u64);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("standard run");

    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
    assert_eq!(transport.send_count(), 0);
}

#[tokio::test]
async fn standard_cancel_prevents_any_send() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(5);
    let cancel = Arc::new(AtomicBool::new(true));
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_cancel(Some(cancel))
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("standard run");

    assert_eq!(outcome.state, RunState::Cancelled);
    assert_eq!(transport.send_count(), 0);
}

#[tokio::test]
async fn chain_mismatch_fails_run_before_signatures() {
    let transport = MockTransport::new(137);
    let wallets = TestWallets::new(6);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let engine = StrategyEngine::new(&transport, &wallets);
    let result = engine
        .run(
            "it",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await;
    assert!(result.is_err(), "endpoint quarantine: chain mismatch");
    assert_eq!(transport.send_count(), 0);
}

// ---------------------------------------------------------------------------
// Monitor
// ---------------------------------------------------------------------------

#[tokio::test]
async fn monitor_fires_once_after_open() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(7);
    let open_flag = Arc::new(AtomicBool::new(false));
    let flag_for_task = open_flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        flag_for_task.store(true, Ordering::SeqCst);
    });
    let probe = FlagProbe(open_flag);
    let intent = intent_for(
        1,
        wallets.address,
        OpenCondition::Probe { id: "drop".into() },
    );

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_probe(&probe)
        .with_receipt_deadline_sec(0)
        .run(
            "it",
            "test",
            TxStrategy::Monitor {
                poll_ms: 50,
                max_wait_sec: 5,
            },
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("monitor run");

    assert_eq!(transport.send_count(), 1, "single fire after open");
    assert_eq!(outcome.wallets[0].hashes.len(), 1);
}

#[tokio::test]
async fn monitor_timeout_sends_nothing() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(8);
    let probe = NeverOpen;
    let intent = intent_for(
        1,
        wallets.address,
        OpenCondition::Probe { id: "drop".into() },
    );

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_probe(&probe)
        .run(
            "it",
            "test",
            TxStrategy::Monitor {
                poll_ms: 50,
                max_wait_sec: 1,
            },
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("monitor run");

    assert_eq!(transport.send_count(), 0);
    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
    assert_eq!(outcome.state, RunState::Failed);
}

// ---------------------------------------------------------------------------
// Spam
// ---------------------------------------------------------------------------

#[tokio::test]
async fn spam_attempts_continue_with_sequential_nonces_until_stop() {
    let transport = MockTransport::new(BASE_CHAIN_ID);
    let wallets = TestWallets::new(9);
    let intent = intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_receipt_deadline_sec(0)
        .run(
            "it",
            "test",
            spam_strategy(),
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("spam run");

    // No receipt ever appears: attempts continue to the effective per-wallet
    // cap (min of strategy 4 and caps 3), each with its own sequential nonce;
    // the budget stop is recorded as Dropped, not a failure.
    assert!(
        transport.send_count() >= 2,
        "attempts continue after a broadcast without receipt (got {})",
        transport.send_count()
    );
    assert_eq!(transport.send_count(), 3, "effective cap is min(4, caps 3)");
    assert_eq!(outcome.wallets[0].nonces.len(), transport.send_count());
    let mut sorted = outcome.wallets[0].nonces.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), transport.send_count(), "nonces sequential");
    // Attempts exhausted with receipts outstanding: Unknown, never a
    // fabricated success or a failure (sent != confirmed).
    assert_eq!(outcome.wallets[0].state, WalletTxState::Unknown);
}

#[tokio::test]
async fn spam_receipt_success_stops_attempts() {
    let transport = MockTransport::new(BASE_CHAIN_ID);
    transport.mine_on_poll.store(true, Ordering::SeqCst);
    let wallets = TestWallets::new(10);
    let intent = intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None);

    // The first quick receipt poll between attempts mines the send: success
    // must stop new attempts after exactly one tx.
    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_receipt_deadline_sec(5)
        .run(
            "it",
            "test",
            spam_strategy(),
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("spam run");

    assert_eq!(outcome.wallets[0].state, WalletTxState::ConfirmedSuccess);
    assert_eq!(
        transport.send_count(),
        1,
        "success stops new attempts after the first tx"
    );
}

#[tokio::test]
async fn spam_sold_out_is_terminal_no_sends() {
    let transport = MockTransport::new(BASE_CHAIN_ID);
    let wallets = TestWallets::new(11);
    {
        let mut call = transport.call_behavior.lock().expect("call");
        *call = CallBehavior::Revert("SOLD OUT");
    }
    let intent = intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .run(
            "it",
            "test",
            spam_strategy(),
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("spam run");

    assert_eq!(
        transport.send_count(),
        0,
        "terminal revert stops the wallet"
    );
    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
}

#[tokio::test]
async fn spam_mainnet_blocked_without_override() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(12);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .run(
            "it",
            "test",
            spam_strategy(),
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("spam run");

    assert_eq!(
        transport.send_count(),
        0,
        "no mainnet spam without override"
    );
    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
}

#[tokio::test]
async fn spam_transient_probe_errors_do_not_consume_attempts() {
    let transport = MockTransport::new(BASE_CHAIN_ID);
    let wallets = TestWallets::new(13);
    {
        let mut call = transport.call_behavior.lock().expect("call");
        *call = CallBehavior::Transient("connection reset by peer");
    }
    let intent = intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .run(
            "it",
            "test",
            spam_strategy(),
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("spam run");

    assert_eq!(transport.send_count(), 0);
    assert_eq!(outcome.wallets[0].attempts, 0, "probes are not attempts");
    assert_eq!(outcome.wallets[0].state, WalletTxState::Unknown);
}

#[tokio::test]
async fn spam_total_txs_cap_stops_the_run() {
    let transport = MockTransport::new(BASE_CHAIN_ID);
    let wallets = TestWallets::new(14);
    let w2 = TestWallets::new(15);
    let intents = vec![
        intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None),
        intent_for(BASE_CHAIN_ID, w2.address, OpenCondition::None),
    ];
    let tight = TxSafetyCaps::from_decimal(300_000, "50", "5", "0.001", "0.01", "0.01", "1", 3, 1)
        .expect("caps");

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_receipt_deadline_sec(0)
        .run(
            "it",
            "test",
            TxStrategy::Spam {
                pre_start_sec: 0,
                delay_ms: 10,
                max_attempts_per_wallet: 1,
                max_total_txs: 1,
                mainnet_override: None,
            },
            tight,
            SimulationPolicy::Off,
            intents,
        )
        .await
        .expect("spam run");

    assert_eq!(transport.send_count(), 1, "total txs cap enforced");
    assert_eq!(outcome.wallets[1].state, WalletTxState::RejectedBeforeSign);
}

// ---------------------------------------------------------------------------
// Scheduled
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scheduled_pre_signs_and_fires_at_target() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(16);
    let at = chrono::Utc::now().timestamp() + 1;
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let started = std::time::Instant::now();
    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_receipt_deadline_sec(0)
        .run(
            "it",
            "test",
            TxStrategy::Scheduled {
                at,
                pre_sign_lead_sec: 5,
                early_broadcast_ms: 0,
            },
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("scheduled run");

    assert_eq!(transport.send_count(), 1);
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "held the signed tx to T (elapsed {}ms)",
        started.elapsed().as_millis()
    );
    assert_eq!(outcome.wallets[0].hashes.len(), 1);
}

#[tokio::test]
async fn scheduled_clock_jump_disarms_without_sending() {
    let transport = MockTransport::new(1);
    let wallets = TestWallets::new(17);
    let base_ms = chrono::Utc::now().timestamp_millis();
    let at = base_ms / 1000 + 6;
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    // Call-counting fake wall clock: the first read (run_scheduled entry)
    // returns true time so the pre-sign branch is entered; every later read
    // jumps +10s, so the monotonic wait returns immediately and the drift
    // guard disarms the run.
    let calls = AtomicU64::new(0);
    let fake_now = move || {
        let n = calls.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            base_ms as u64
        } else {
            (base_ms + 10_000) as u64
        }
    };

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_wall_now_fn(fake_now)
        .run(
            "it",
            "test",
            TxStrategy::Scheduled {
                at,
                pre_sign_lead_sec: 5,
                early_broadcast_ms: 0,
            },
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("scheduled run");

    assert_eq!(transport.send_count(), 0, "disarmed run sends nothing");
    assert_eq!(outcome.wallets[0].state, WalletTxState::Dropped);
    assert_eq!(outcome.state, RunState::Failed);
}

// ---------------------------------------------------------------------------
// Parity: engine Standard over the REAL RpcClient + local JSON-RPC mock
// ---------------------------------------------------------------------------

/// Minimal method-dispatching JSON-RPC server (pattern: `rpc.rs` tests).
/// One request per connection, as the engine's per-node calls are.
type RpcLogic = Arc<dyn Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync>;

async fn spawn_rpc_mock(logic: RpcLogic) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let logic = logic.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                // Read until EOF or a complete-looking JSON body.
                loop {
                    match tokio::time::timeout(Duration::from_millis(250), sock.read(&mut chunk))
                        .await
                    {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.ends_with(b"}") {
                                break;
                            }
                        }
                        Ok(Err(_)) => return,
                    }
                }
                let body = String::from_utf8_lossy(&buf).to_string();
                // Split HTTP headers from the JSON-RPC body.
                let json_part = body
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b)
                    .unwrap_or(&body)
                    .to_string();
                let req: serde_json::Value = serde_json::from_str(&json_part).unwrap_or_default();
                let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let resp = logic(method, &req);
                let out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp.to_string().len(),
                    resp
                );
                let _ = sock.write_all(out.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

/// The engine's Standard path over the real `RpcClient` fanout: one logical
/// send, hash equals the locally computed signed hash of the exact bytes that
/// hit the wire, success anchored to the receipt (parity with the production
/// send semantics in `rpc.rs`).
#[tokio::test]
async fn parity_standard_over_real_rpc_client_confirms_by_receipt() {
    let sends: Mutex<Vec<Bytes>> = Mutex::new(Vec::new());
    let sends = Arc::new(sends);
    let sends_logic = sends.clone();

    let url = spawn_rpc_mock(Arc::new(move |method, req| {
        use serde_json::json;
        match method {
            "eth_chainId" => json!({"jsonrpc":"2.0","id":1,"result":"0x1"}),
            "eth_getTransactionCount" => json!({"jsonrpc":"2.0","id":1,"result":"0x0"}),
            // No reward field below. The fallback must ask this network for a tip.
            "eth_maxPriorityFeePerGas" => json!({"jsonrpc":"2.0","id":1,"result":"0x59682f00"}),
            "eth_feeHistory" => json!({
                "jsonrpc":"2.0","id":1,
                "result": {"baseFeePerGas": [format!("0x{:x}", 10u128 * GWEI)]}
            }),
            "eth_estimateGas" => {
                json!({"jsonrpc":"2.0","id":1,"result": format!("0x{:x}", 120_000u64)})
            }
            "eth_call" => json!({"jsonrpc":"2.0","id":1,"result":"0x"}),
            "eth_sendRawTransaction" => {
                let raw_hex = req["params"][0].as_str().unwrap_or("0x");
                let raw = hex::decode(raw_hex.trim_start_matches("0x")).unwrap_or_default();
                if !raw.is_empty() {
                    sends_logic.lock().unwrap().push(Bytes::from(raw));
                }
                // A full 32-byte hash: rpc.rs validates send results.
                json!({"jsonrpc":"2.0","id":1,"result":"0x1111111111111111111111111111111111111111111111111111111111111111"})
            }
            "eth_getTransactionReceipt" => {
                json!({"jsonrpc":"2.0","id":1,"result": {
                    "status": "0x1", "gasUsed": "0x186a0", "blockNumber": "0x2a"
                }})
            }
            _ => json!({"jsonrpc":"2.0","id":1,"result":null}),
        }
    }))
    .await;

    let rpc = RpcClient::new(vec![url]);
    let transport = minter_core::strategy::RpcTransport::new(&rpc);
    let wallets = TestWallets::new(21);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = StrategyEngine::new(&transport, &wallets)
        .with_events(EventBus::new(64))
        .run(
            "parity",
            "test",
            TxStrategy::Standard,
            caps(),
            SimulationPolicy::Off,
            vec![intent],
        )
        .await
        .expect("parity run");

    let captured = sends.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "one logical tx over the real fanout");
    assert_eq!(outcome.wallets[0].state, WalletTxState::ConfirmedSuccess);
    assert_eq!(outcome.wallets[0].hashes[0], signed_tx_hash(&captured[0]));
    assert!(
        outcome.wallets[0]
            .receipt
            .as_ref()
            .expect("receipt")
            .success
    );
}

// ---------------------------------------------------------------------------
// Flashbots strategy (mock bundle transport)
// ---------------------------------------------------------------------------

struct MockBundleTransport {
    inner: MockTransport,
    chain_id: u64,
    call_bundle_revert: AtomicBool,
    send_ok: AtomicBool,
    call_bundles: AtomicU64,
    send_bundles: Mutex<Vec<u64>>,
    block: AtomicU64,
}

impl MockBundleTransport {
    fn new(chain_id: u64) -> Self {
        Self {
            inner: MockTransport::new(chain_id),
            chain_id,
            call_bundle_revert: AtomicBool::new(false),
            send_ok: AtomicBool::new(true),
            call_bundles: AtomicU64::new(0),
            send_bundles: Mutex::new(Vec::new()),
            block: AtomicU64::new(100),
        }
    }
}

impl TxTransport for MockBundleTransport {
    async fn chain_id(&self) -> Result<u64> {
        Ok(self.chain_id)
    }
    async fn pending_nonce(&self, from: &Address) -> Result<u64> {
        self.inner.pending_nonce(from).await
    }
    async fn fee_quote(&self) -> Result<(U256, U256)> {
        self.inner.fee_quote().await
    }
    async fn eth_call_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> Result<Bytes> {
        self.inner.eth_call_exact(from, to, value, data).await
    }
    async fn estimate_gas_exact(
        &self,
        from: &Address,
        to: &Address,
        value: U256,
        data: &Bytes,
    ) -> Result<u64> {
        self.inner.estimate_gas_exact(from, to, value, data).await
    }
    async fn get_code(&self, to: &Address) -> Result<Bytes> {
        self.inner.get_code(to).await
    }
    async fn send_raw_until(&self, raw: &Bytes, budget: Duration) -> Result<SendReport> {
        self.inner.send_raw_until(raw, budget).await
    }
    async fn wait_any_receipt(
        &self,
        hashes: &[B256],
        deadline_sec: u64,
    ) -> Result<(B256, ReceiptInfo)> {
        self.inner.wait_any_receipt(hashes, deadline_sec).await
    }
    async fn try_any_receipt(&self, hashes: &[B256]) -> Result<Option<(B256, ReceiptInfo)>> {
        self.inner.try_any_receipt(hashes).await
    }
}

impl BundleTransport for MockBundleTransport {
    async fn call_bundle(&self, _raws: &[Bytes], _block_number: u64) -> Result<()> {
        self.call_bundles.fetch_add(1, Ordering::SeqCst);
        if self.call_bundle_revert.load(Ordering::SeqCst) {
            bail!("bundle simulation revert: SOLD OUT");
        }
        Ok(())
    }
    async fn send_bundle(&self, raws: &[Bytes], block_number: u64) -> Result<()> {
        if !self.send_ok.load(Ordering::SeqCst) {
            bail!("relay unreachable");
        }
        self.send_bundles.lock().unwrap().push(block_number);
        // Mining the bundle txs makes receipts resolvable: the receipts are
        // keyed by the locally computed hash of each provided raw tx.
        let mut receipts = self.inner.receipts.lock().expect("receipts");
        for raw in raws {
            receipts.insert(
                signed_tx_hash(raw),
                ReceiptInfo {
                    success: true,
                    gas_used: 100_000,
                    block_number,
                },
            );
        }
        Ok(())
    }
    async fn block_number(&self) -> Result<u64> {
        Ok(self.block.load(Ordering::SeqCst))
    }
}

#[tokio::test]
async fn flashbots_non_mainnet_fails_before_any_relay_call() {
    let transport = MockBundleTransport::new(BASE_CHAIN_ID);
    let wallets = TestWallets::new(30);
    let intent = intent_for(BASE_CHAIN_ID, wallets.address, OpenCondition::None);

    let result = minter_core::strategy::run_flashbots(
        &transport,
        &wallets,
        &EventBus::new(16),
        None,
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 3,
            resubmit_ms: 200,
            simulate_first: true,
        },
        caps(),
        vec![intent],
    )
    .await;

    assert!(result.is_err(), "non-mainnet must fail up front");
    assert_eq!(transport.call_bundles.load(Ordering::SeqCst), 0);
    assert!(transport.send_bundles.lock().unwrap().is_empty());
    assert_eq!(transport.inner.send_count(), 0);
}

#[tokio::test]
async fn flashbots_simulation_revert_blocks_submit() {
    let transport = MockBundleTransport::new(1);
    transport.call_bundle_revert.store(true, Ordering::SeqCst);
    let wallets = TestWallets::new(31);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = minter_core::strategy::run_flashbots(
        &transport,
        &wallets,
        &EventBus::new(16),
        None,
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 3,
            resubmit_ms: 200,
            simulate_first: true,
        },
        caps(),
        vec![intent],
    )
    .await
    .expect("flashbots run");

    assert_eq!(transport.call_bundles.load(Ordering::SeqCst), 1);
    assert!(
        transport.send_bundles.lock().unwrap().is_empty(),
        "zero sendBundle after a simulation revert"
    );
    assert_eq!(outcome.state, RunState::Failed);
    assert_eq!(outcome.wallets[0].state, WalletTxState::RejectedBeforeSign);
}

#[tokio::test]
async fn flashbots_happy_submits_strictly_increasing_blocks_and_confirms() {
    let transport = MockBundleTransport::new(1);
    let wallets = TestWallets::new(32);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = minter_core::strategy::run_flashbots(
        &transport,
        &wallets,
        &EventBus::new(16),
        None,
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 3,
            resubmit_ms: 200,
            simulate_first: true,
        },
        caps(),
        vec![intent],
    )
    .await
    .expect("flashbots run");

    let blocks = transport.send_bundles.lock().unwrap().clone();
    assert_eq!(blocks, vec![101, 102, 103], "strictly increasing targets");
    assert!(outcome.relay_accepted);
    assert_eq!(outcome.wallets[0].state, WalletTxState::ConfirmedSuccess);
    assert_eq!(outcome.state, RunState::Completed);
}

#[tokio::test]
async fn flashbots_cancel_between_blocks_stops_submits() {
    let transport = MockBundleTransport::new(1);
    let wallets = TestWallets::new(33);
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        flag.store(true, Ordering::SeqCst);
    });
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = minter_core::strategy::run_flashbots(
        &transport,
        &wallets,
        &EventBus::new(16),
        Some(cancel),
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 5,
            resubmit_ms: 200,
            simulate_first: false,
        },
        caps(),
        vec![intent],
    )
    .await
    .expect("flashbots run");

    let blocks = transport.send_bundles.lock().unwrap().len();
    assert!(
        blocks < 5,
        "cancel stops further block submits (got {blocks})"
    );
    assert_eq!(outcome.state, RunState::Cancelled);
}

#[tokio::test]
async fn flashbots_all_relays_fail_report_no_submit() {
    let transport = MockBundleTransport::new(1);
    transport.send_ok.store(false, Ordering::SeqCst);
    let wallets = TestWallets::new(34);
    let intent = intent_for(1, wallets.address, OpenCondition::None);

    let outcome = minter_core::strategy::run_flashbots_with_receipt_deadline(
        &transport,
        &wallets,
        &EventBus::new(16),
        None,
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 2,
            resubmit_ms: 200,
            simulate_first: false,
        },
        caps(),
        vec![intent],
        0,
    )
    .await
    .expect("flashbots run");

    assert!(!outcome.relay_accepted, "all submits failed");
    assert_eq!(outcome.state, RunState::Failed);
}

/// Relay accepted but no receipt until the deadline: pending/unknown, never
/// confirmed (prompt §11: relay acceptance is not a receipt).
#[tokio::test]
async fn flashbots_relay_acceptance_without_receipt_is_not_confirmed() {
    struct NeverMineTransport<'a> {
        inner: &'a MockBundleTransport,
    }

    impl TxTransport for NeverMineTransport<'_> {
        async fn chain_id(&self) -> Result<u64> {
            self.inner.chain_id().await
        }
        async fn pending_nonce(&self, from: &Address) -> Result<u64> {
            self.inner.pending_nonce(from).await
        }
        async fn fee_quote(&self) -> Result<(U256, U256)> {
            self.inner.fee_quote().await
        }
        async fn eth_call_exact(
            &self,
            from: &Address,
            to: &Address,
            value: U256,
            data: &Bytes,
        ) -> Result<Bytes> {
            self.inner.eth_call_exact(from, to, value, data).await
        }
        async fn estimate_gas_exact(
            &self,
            from: &Address,
            to: &Address,
            value: U256,
            data: &Bytes,
        ) -> Result<u64> {
            self.inner.estimate_gas_exact(from, to, value, data).await
        }
        async fn get_code(&self, to: &Address) -> Result<Bytes> {
            self.inner.get_code(to).await
        }
        async fn send_raw_until(&self, raw: &Bytes, budget: Duration) -> Result<SendReport> {
            self.inner.send_raw_until(raw, budget).await
        }
        async fn wait_any_receipt(
            &self,
            _hashes: &[B256],
            _deadline_sec: u64,
        ) -> Result<(B256, ReceiptInfo)> {
            bail!("no receipt in time")
        }
        async fn try_any_receipt(&self, hashes: &[B256]) -> Result<Option<(B256, ReceiptInfo)>> {
            self.inner.try_any_receipt(hashes).await
        }
    }

    impl BundleTransport for NeverMineTransport<'_> {
        async fn call_bundle(&self, raws: &[Bytes], block: u64) -> Result<()> {
            self.inner.call_bundle(raws, block).await
        }
        async fn send_bundle(&self, _raws: &[Bytes], block: u64) -> Result<()> {
            // Relay accepts, chain never mines.
            self.inner.send_bundles.lock().unwrap().push(block);
            Ok(())
        }
        async fn block_number(&self) -> Result<u64> {
            self.inner.block_number().await
        }
    }

    let transport = MockBundleTransport::new(1);
    let wallets = TestWallets::new(35);
    let intent = intent_for(1, wallets.address, OpenCondition::None);
    let never = NeverMineTransport { inner: &transport };

    let outcome = minter_core::strategy::run_flashbots(
        &never,
        &wallets,
        &EventBus::new(16),
        None,
        "it",
        "test",
        TxStrategy::Flashbots {
            max_blocks: 1,
            resubmit_ms: 200,
            simulate_first: false,
        },
        caps(),
        vec![intent],
    )
    .await
    .expect("flashbots run");

    assert!(outcome.relay_accepted, "relay said yes");
    assert_eq!(
        outcome.wallets[0].state,
        WalletTxState::Signed,
        "no receipt → not confirmed"
    );
}
