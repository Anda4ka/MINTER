//! Multi-wallet batch runs: auth warm-up, auth test, WL/eligibility checks.
//! Ported from `lib.rs:1432-1542`.

use std::sync::Arc;

use crate::dto::{CheckEligibilityWalletsInput, WarmAuthInput};
use crate::reporters::HostBatchReporter;
use crate::state::{net_slot, AppState};

pub async fn test_auth(
    state: &Arc<AppState>,
    all_wallets: bool,
) -> Result<Vec<minter_core::AuthTestRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .test_auth(all_wallets)
        .await
        .map_err(|e| e.to_string())
}

/// Pre-auth wallets into the SIWE cache so mint Start hits CACHED OK.
pub async fn warm_auth(
    state: &Arc<AppState>,
    input: Option<WarmAuthInput>,
) -> Result<Vec<minter_core::AuthTestRow>, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    let (addrs, overrides) = match input {
        Some(i) => (i.wallet_addresses, i.proxy_overrides),
        None => (None, None),
    };
    session
        .warm_auth(addrs, overrides)
        .await
        .map_err(|e| e.to_string())
}

pub async fn check_eligibility(
    state: &Arc<AppState>,
    slug: String,
) -> Result<minter_core::EligibilityResult, String> {
    let _slot = net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .check_eligibility(&slug)
        .await
        .map_err(|e| e.to_string())
}

/// Multi-wallet WL / eligibility (proxies by vault index).
///
/// Takes a batch slot so N concurrent runs cannot be launched. That also fixes
/// a shared-token bug: `batch_cancel.reset()` on a second run silently
/// **un-cancelled** the first one the operator had just stopped, and both runs
/// emitted onto the same `batch-event` channel, interleaving rows from different
/// runs into one table.
pub async fn check_eligibility_wallets(
    state: &Arc<AppState>,
    input: CheckEligibilityWalletsInput,
) -> Result<minter_core::WalletEligibilityReport, String> {
    // Serialize batch runs: only one may hold this slot at a time.
    let _batch = state
        .batch_limit
        .try_acquire()
        .map_err(|_| String::from("A wallet check is already running — Stop it first"))?;
    let _slot = net_slot(state).await?;

    let session = state.session.lock().clone();
    let wallets = input.wallet_addresses.and_then(|v| {
        let v: Vec<String> = v.into_iter().filter(|s| !s.trim().is_empty()).collect();
        if v.is_empty() {
            None
        } else {
            Some(v)
        }
    });
    let reporter: Arc<dyn minter_core::batch::BatchReporter> = Arc::new(HostBatchReporter {
        host: state.host.clone(),
    });
    // Safe to reset now: the slot above guarantees no other run is in flight, so
    // this cannot revive a run the operator just cancelled.
    state.batch_cancel.reset();
    let cancel = state.batch_cancel.clone();
    session
        .check_eligibility_wallets_streaming(
            &input.slug,
            wallets,
            input.concurrency,
            Some(reporter),
            Some(cancel),
        )
        .await
        .map_err(|e| e.to_string())
}

/// Stop an in-flight batch run. Rows already checked are kept and exported.
pub fn cancel_batch(state: &Arc<AppState>) -> Result<String, String> {
    // No run holding the slot means there is nothing to stop; say so instead of
    // arming a flag that the next run would inherit.
    if state.batch_limit.available_permits() > 0 {
        return Ok("No wallet check running".into());
    }
    state.batch_cancel.cancel();
    Ok("Stopping… finishing in-flight wallets".into())
}
