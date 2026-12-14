//! Pure helpers with no state of their own. Ported from `lib.rs:431-447, 1281-1284, 1417-1425`.

use std::sync::Arc;

use crate::state::AppState;

/// The running binary's version.
///
/// Deliberately the *server* version, not MINTER's: this is the artifact the
/// operator deployed, and `PORTED_FROM.md` records which MINTER it was built
/// from. The UI renders whatever string it gets.
pub fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

pub fn explorer_tx_url(chain: String, tx_hash: String) -> String {
    minter_core::explorer_tx_url(&chain, &tx_hash)
}

/// Pure policy: LIVE confirm required?
pub fn live_confirm_required(_state: &Arc<AppState>, _dry_run: bool) -> bool {
    false
}

/// Pure policy: warn multi-wallet without proxies?
pub fn should_warn_no_proxy(wallet_count: u32, proxy_count: u32) -> bool {
    minter_core::should_warn_no_proxy(wallet_count as usize, proxy_count as usize)
}

pub fn no_proxy_warn_message(wallet_count: u32) -> String {
    minter_core::no_proxy_multi_wallet_message(wallet_count as usize)
}
