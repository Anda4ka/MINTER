//! Typed run/tx event bus (prompt §7).
//!
//! The event type is sanitized *by construction*: it can carry only fields the
//! prompt allowlists (ids, chain, adapter, strategy, wallet, phase, attempt,
//! nonce, hash, gas/cost, error kind, message). Private keys, raw signed txs,
//! bearer/cookie/proxy credentials, API keys, CAPTCHA tokens and full RPC URLs
//! have no place to appear in it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use alloy_primitives::{Address, B256, U256};
use tokio::sync::broadcast;

use super::types::{ErrorKind, WalletTxState};

/// One observable transition of one wallet's attempt (or of the run itself,
/// with `wallet: None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxEvent {
    pub event_id: u64,
    pub run_id: String,
    pub ts_ms: u64,
    pub chain_id: u64,
    pub adapter: String,
    pub strategy: String,
    pub wallet: Option<Address>,
    pub state: WalletTxState,
    pub run_terminal: Option<&'static str>,
    pub attempt: u32,
    pub nonce: Option<u64>,
    pub tx_hash: Option<B256>,
    pub gas_used: Option<u64>,
    pub cost_wei: Option<U256>,
    pub error_kind: Option<ErrorKind>,
    pub message: String,
}

impl TxEvent {
    /// Rendered wallet label: shortened address, never a full identifier in
    /// logs that third parties might see.
    pub fn wallet_label(&self) -> String {
        self.wallet
            .as_ref()
            .map(crate::sign::shorten_address)
            .unwrap_or_else(|| "-".to_string())
    }
}

/// Broadcast bus: UI/SSE, run ledger log and (later) notification sinks all
/// subscribe to the same stream. Sending never blocks the hot path — there is
/// no receiver-aware backpressure by design, slow consumers just lag.
#[derive(Clone)]
pub struct EventBus {
    inner: Arc<EventBusInner>,
}

struct EventBusInner {
    sender: broadcast::Sender<TxEvent>,
    next_event_id: AtomicU64,
    /// Wall-clock source, overridable in tests.
    now_ms: Box<dyn Fn() -> u64 + Send + Sync>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new(512)
    }
}

impl EventBus {
    pub fn new(capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self {
            inner: Arc::new(EventBusInner {
                sender,
                next_event_id: AtomicU64::new(1),
                now_ms: Box::new(|| {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)
                }),
            }),
        }
    }

    /// Test seam: inject a deterministic clock.
    pub fn with_now_fn(capacity: usize, now_ms: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        let (sender, _) = broadcast::channel(capacity.max(1));
        Self {
            inner: Arc::new(EventBusInner {
                sender,
                next_event_id: AtomicU64::new(1),
                now_ms: Box::new(now_ms),
            }),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TxEvent> {
        self.inner.sender.subscribe()
    }

    /// Assign the next monotonic event id and publish. Returns the id.
    /// Failing to publish (no subscribers) is not an error.
    pub fn emit(&self, mut event: TxEvent) -> u64 {
        event.event_id = self.inner.next_event_id.fetch_add(1, Ordering::Relaxed);
        event.ts_ms = (self.inner.now_ms)();
        let id = event.event_id;
        let _ = self.inner.sender.send(event);
        id
    }
}

/// Per-run structured ledger: the durable twin of the event stream. Holds the
/// wallet → attempts/nonce/hashes/receipt mapping the final report is built
/// from. Never stores raw signed txs (prompt §18).
#[derive(Debug, Default)]
pub struct RunLedger {
    run_id: String,
    entries: Mutex<Vec<LedgerEntry>>,
}

#[derive(Debug, Clone)]
pub struct LedgerEntry {
    pub wallet: Address,
    pub attempt_no: u32,
    pub nonce: Option<u64>,
    pub signed_hashes: Vec<B256>,
    pub state: WalletTxState,
    pub provider_outcomes: Vec<String>,
    pub simulation_block: Option<u64>,
    pub receipt: Option<crate::rpc::ReceiptInfo>,
}

impl RunLedger {
    pub fn new(run_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            entries: Mutex::new(Vec::new()),
        }
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Record (or advance) the newest attempt for a wallet. State transitions
    /// are monotonic: a later entry never moves backwards past a terminal
    /// state for the same attempt.
    pub fn record(&self, entry: LedgerEntry) {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard
            .iter_mut()
            .find(|e| e.wallet == entry.wallet && e.attempt_no == entry.attempt_no)
        {
            if let Some(n) = entry.nonce {
                existing.nonce = Some(n);
            }
            for h in entry.signed_hashes {
                if !existing.signed_hashes.contains(&h) {
                    existing.signed_hashes.push(h);
                }
            }
            for o in entry.provider_outcomes {
                if !existing.provider_outcomes.contains(&o) {
                    existing.provider_outcomes.push(o);
                }
            }
            if entry.simulation_block.is_some() {
                existing.simulation_block = entry.simulation_block;
            }
            if entry.receipt.is_some() {
                existing.receipt = entry.receipt;
            }
            if !existing.state.is_terminal() || entry.state == existing.state {
                existing.state = entry.state;
            } else {
                // Existing state is terminal and the update disagrees: a
                // terminal state never rolls back (no hidden
                // "send error → success" transitions, prompt §7).
            }
        } else {
            guard.push(entry);
        }
    }

    pub fn entries(&self) -> Vec<LedgerEntry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The current state for a wallet (its latest attempt).
    pub fn wallet_state(&self, wallet: &Address) -> Option<WalletTxState> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter(|e| &e.wallet == wallet)
            .max_by_key(|e| e.attempt_no)
            .map(|e| e.state)
    }

    /// All distinct signed hashes for one wallet across its attempts.
    pub fn hashes_for(&self, wallet: &Address) -> Vec<B256> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in guard.iter().filter(|e| &e.wallet == wallet) {
            for h in &e.signed_hashes {
                if seen.insert(*h) {
                    out.push(*h);
                }
            }
        }
        out
    }

    /// All distinct signed hashes across all wallets/attempts.
    pub fn all_hashes(&self) -> Vec<alloy_primitives::B256> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in guard.iter() {
            for h in &e.signed_hashes {
                if seen.insert(*h) {
                    out.push(*h);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_ids_are_monotonic_and_ts_injected() {
        let bus = EventBus::with_now_fn(8, || 1_728_000_000_000u64);
        let e1 = TxEvent {
            event_id: 0,
            run_id: "r1".into(),
            ts_ms: 0,
            chain_id: 1,
            adapter: "opensea".into(),
            strategy: "standard".into(),
            wallet: None,
            state: WalletTxState::Pending,
            run_terminal: None,
            attempt: 0,
            nonce: None,
            tx_hash: None,
            gas_used: None,
            cost_wei: None,
            error_kind: None,
            message: "created".into(),
        };
        let id1 = {
            let mut rx = bus.subscribe();
            let id1 = bus.emit(e1.clone());
            let id2 = bus.emit(e1);
            assert!(id2 > id1);
            let got = rx.try_recv().unwrap();
            assert_eq!(got.ts_ms, 1_728_000_000_000);
            id1
        };
        assert!(id1 > 0);
    }

    #[test]
    fn ledger_dedupes_hashes_and_keeps_terminal_states() {
        let ledger = RunLedger::new("r1");
        let w = Address::ZERO;
        let h = B256::ZERO;
        ledger.record(LedgerEntry {
            wallet: w,
            attempt_no: 1,
            nonce: Some(7),
            signed_hashes: vec![h],
            state: WalletTxState::Broadcast,
            provider_outcomes: vec!["a: ok".into()],
            simulation_block: Some(10),
            receipt: None,
        });
        // Same attempt advanced to terminal success.
        ledger.record(LedgerEntry {
            wallet: w,
            attempt_no: 1,
            nonce: None,
            signed_hashes: vec![h, B256::from([9u8; 32])],
            state: WalletTxState::ConfirmedSuccess,
            provider_outcomes: vec![],
            simulation_block: None,
            receipt: Some(crate::rpc::ReceiptInfo {
                success: true,
                gas_used: 21_000,
                block_number: 11,
            }),
        });
        // A late non-terminal update must not roll the terminal state back.
        ledger.record(LedgerEntry {
            wallet: w,
            attempt_no: 1,
            nonce: None,
            signed_hashes: vec![],
            state: WalletTxState::Signed,
            provider_outcomes: vec![],
            simulation_block: None,
            receipt: None,
        });
        assert_eq!(
            ledger.wallet_state(&w),
            Some(WalletTxState::ConfirmedSuccess)
        );
        assert_eq!(ledger.all_hashes().len(), 2);
        let entries = ledger.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].nonce, Some(7));
    }
}
