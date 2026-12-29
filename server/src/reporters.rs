//! Progress reporters that forward `minter-core` events to the host.
//!
//! Ported from `lib.rs:134-221`. The channel names and payload shapes are the
//! desktop ones verbatim, because the unmodified `app.js` listens for exactly
//! these.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use minter_core::progress::{MintEvent, MintReporter};
use serde_json::Value;

use crate::host::Host;
use crate::state::AppState;

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Forwards batch (WL check / auth test / …) progress as `batch-event`, so long
/// multi-wallet runs show rows as they finish instead of nothing until the whole
/// set completes.
pub struct HostBatchReporter {
    pub host: Arc<dyn Host>,
}

impl minter_core::batch::BatchReporter for HostBatchReporter {
    fn report(&self, event: minter_core::batch::BatchEvent) {
        self.host.emit("batch-event", to_value(&event));
    }
}

/// Forwards mint progress as `mint-event`, plus two derived one-off channels.
pub struct HostMintReporter {
    pub state: Arc<AppState>,
    pub run_id: u64,
    /// Once per mint run: first on-chain confirm only.
    pub first_confirm: Arc<AtomicBool>,
    /// Snapshot of `Settings.beep` at mint start (the UI must honor it).
    pub beep: bool,
}

impl MintReporter for HostMintReporter {
    fn report(&self, event: MintEvent) {
        let host = &self.state.host;
        let mut snapshots = self.state.mint_snapshots.lock();
        let Some(snapshot) = snapshots
            .back_mut()
            .filter(|s| s.run_id == self.run_id && s.running)
        else {
            return;
        };
        snapshot.record(&event);
        let mut payload = to_value(&event);
        payload["runId"] = self.run_id.into();
        payload["revision"] = snapshot.revision.into();
        payload["kind"] = snapshot.label.kind.as_str().into();
        host.emit("mint-event", payload);
        drop(snapshots);
        // First on-chain confirm only (not every wallet, not dry-run OK).
        if let Some(ref st) = event.status {
            if minter_core::mint_ops::is_on_chain_confirm_status(st) {
                // false → true once; subsequent wallets skip emit
                if self
                    .first_confirm
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    if self.beep {
                        host.beep();
                    }
                    host.emit(
                        "mint-first-confirm",
                        serde_json::json!({
                            "address": event.address,
                            "status": event.status,
                            "txHash": event.tx_hash,
                            "beep": self.beep,
                        }),
                    );
                }
            }
        }
        if let Some(ref d) = event.detail {
            let dl = d.to_lowercase();
            if dl.contains("re-auth") || dl.contains("401") {
                host.emit("mint-reauth", to_value(&event));
            }
        }
        if let Some(ref m) = event.message {
            let ml = m.to_lowercase();
            if ml.contains("401") || ml.contains("re-auth") {
                host.emit("mint-reauth", to_value(&event));
            }
        }
    }
}
