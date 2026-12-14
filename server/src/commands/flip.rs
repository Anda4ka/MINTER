//! Flip Offer commands — accept collection offers from the pinned flip wallet.

use std::sync::Arc;

use crate::host::confirm_live_spend;
use crate::state::{net_slot, AppState, MintBusyGuard, RunLabel};
use minter_core::mint_ops::normalize_addr_key;
use minter_core::types::GasParams;
use serde::Deserialize;

fn session_key(
    state: &Arc<AppState>,
) -> Result<(minter_core::api::Session, minter_core::os_router::OsRest), String> {
    let session = state.session.lock().clone();
    let rest = session.os_rest().map_err(|e| e.to_string())?;
    Ok((session, rest))
}

fn signer_for(session: &minter_core::api::Session, wallet: &str) -> Result<minter_core::types::Signer, String> {
    let want = normalize_addr_key(wallet);
    session
        .signers
        .iter()
        .find(|s| normalize_addr_key(&format!("{:?}", s.address())) == want)
        .cloned()
        .ok_or_else(|| "Flip wallet not in unlocked vault".to_string())
}

/// The Flip wallet must be the pinned one. Both Flip spends sign with it, and
/// the desktop's whole misclick story for this page is "only the ★ wallet can
/// sell" (`PORTED_FROM.md`, `flip_sell` row) — an approve is the same key and
/// the same trust, so it gets the same rule.
fn require_pinned_flip_wallet(state: &Arc<AppState>, wallet: &str) -> Result<(), String> {
    let pinned = super::ui_state::load_wallet_meta(state)?
        .flip_wallet
        .as_deref()
        .map(normalize_addr_key)
        .filter(|s| !s.is_empty());
    let want = normalize_addr_key(wallet);
    match pinned {
        None => Err("Pin a Flip wallet first (★)".into()),
        Some(p) if p != want => Err("Sell only from the pinned Flip wallet".into()),
        _ => Ok(()),
    }
}

/// Publish what the money-path slot is occupied by, so a page that reloads
/// mid-flip sees "FLIP" instead of adopting a mint that does not exist.
///
/// Non-cancellable on purpose: a signed Seaport fulfillment cannot be safely
/// aborted mid-broadcast, so Stop must not promise it can.
fn flip_label(action: &str, dry_run: bool) -> RunLabel {
    RunLabel {
        task_id: None,
        task_name: Some(format!("FLIP {action}")),
        slug: None,
        dry_run,
        started_at: crate::state::now_unix(),
        kind: crate::state::run_kind::FLIP.to_string(),
    }
}

pub async fn flip_inventory(
    state: &Arc<AppState>,
    wallet: String,
    chain: Option<String>,
) -> Result<minter_core::os_flip::FlipInventory, String> {
    let _slot = net_slot(state).await?;
    let (_, rest) = session_key(state)?;
    minter_core::os_flip::list_flip_inventory(&rest, chain.as_deref().unwrap_or("robinhood"), &wallet)
        .await
        .map_err(|e| e.to_string())
}

pub async fn flip_best_offer(
    state: &Arc<AppState>,
    slug: String,
) -> Result<Option<minter_core::os_flip::FlipOffer>, String> {
    let _slot = net_slot(state).await?;
    let (_, rest) = session_key(state)?;
    minter_core::os_flip::best_collection_offer(&rest, &slug)
        .await
        .map_err(|e| e.to_string())
}

pub async fn flip_eth_usd(state: &Arc<AppState>) -> Result<f64, String> {
    let _slot = net_slot(state).await?;
    Ok(minter_core::os_flip::eth_usd().await)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipApprovalInput {
    pub wallet: String,
    pub contract: String,
    pub chain: Option<String>,
}

pub async fn flip_approval_status(
    state: &Arc<AppState>,
    input: FlipApprovalInput,
) -> Result<minter_core::os_flip::FlipApproval, String> {
    let _slot = net_slot(state).await?;
    let (session, _) = session_key(state)?;
    let chain = input.chain.as_deref().unwrap_or("robinhood");
    let urls = minter_core::api::collect_rpc_urls_for_chain(&session.env, Some(chain), &[]);
    if urls.is_empty() {
        return Err(format!("No RPC for chain {chain}"));
    }
    let rpc = minter_core::rpc::RpcClient::new(urls);
    let owner = minter_core::os_flip::parse_addr(&input.wallet)?;
    let nft = minter_core::os_flip::parse_addr(&input.contract)?;
    minter_core::os_flip::approval_status(&rpc, owner, nft)
        .await
        .map_err(|e| e.to_string())
}

pub async fn flip_approve(
    state: &Arc<AppState>,
    input: FlipApprovalInput,
) -> Result<String, String> {
    // Same money-path slot as every other spend (audit B1): this signs with a
    // Session clone, and a concurrent mint/transfer/sell from the same wallet
    // would broadcast a second transaction with a conflicting nonce. It also
    // covers `lock_vault`'s `mint_running()` check and the idle watchdog.
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    require_pinned_flip_wallet(state, &input.wallet)?;
    confirm_live_spend(
        state.host.as_ref(),
        false,
        "approve Seaport for this collection",
        &[
            ("Wallet", input.wallet.clone()),
            ("Collection", input.contract.clone()),
            (
                "Chain",
                input.chain.clone().unwrap_or_else(|| "robinhood".into()),
            ),
        ],
    )
    .await?;
    let _slot = net_slot(state).await?;
    let (session, _) = session_key(state)?;
    let chain = input.chain.as_deref().unwrap_or("robinhood");
    let urls = minter_core::api::collect_rpc_urls_for_chain(&session.env, Some(chain), &[]);
    if urls.is_empty() {
        return Err(format!("No RPC for chain {chain}"));
    }
    let rpc = minter_core::rpc::RpcClient::new(urls);
    let signer = signer_for(&session, &input.wallet)?;
    let nft = minter_core::os_flip::parse_addr(&input.contract)?;
    let gas = GasParams::from_env(&session.env);
    *state.run_label.lock() = Some(flip_label("approve", false));
    let out = minter_core::os_flip::send_approval(&rpc, &signer, nft, &gas, false)
        .await
        .map_err(|e| e.to_string());
    *state.run_label.lock() = None;
    out
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlipSellInput {
    pub wallet: String,
    pub slug: String,
    pub contract: String,
    pub chain: Option<String>,
    pub token_ids: Vec<u64>,
    pub min_eth: Option<f64>,
    pub dry_run: Option<bool>,
}

pub async fn flip_sell(
    state: &Arc<AppState>,
    input: FlipSellInput,
) -> Result<Vec<minter_core::os_flip::FlipSellRow>, String> {
    // A dump signs one fulfillment per NFT with the same wallet. Without this
    // slot a mint started alongside it would reuse the nonce of a broadcast
    // that is already in the mempool (audit B1), and `lock_vault` would report
    // "Locked" while the signer copy is still live.
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    require_pinned_flip_wallet(state, &input.wallet)?;
    if input.slug.trim().is_empty() || input.contract.trim().is_empty() {
        return Err("Pick one collection — refusing mixed dump".into());
    }
    // Dry-run by default, like every other fund-moving command: a client that
    // omits the flag must not start selling real NFTs.
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "accept the collection offer",
        &[
            ("Wallet", input.wallet.clone()),
            ("Collection", input.slug.clone()),
            ("NFTs", input.token_ids.len().to_string()),
            (
                "Min price (ETH)",
                input
                    .min_eth
                    .map(|m| format!("{m:.5}"))
                    .unwrap_or_else(|| "none".into()),
            ),
        ],
    )
    .await?;
    let _slot = net_slot(state).await?;
    let (session, rest) = session_key(state)?;
    let chain = input.chain.as_deref().unwrap_or("robinhood");
    let urls = minter_core::api::collect_rpc_urls_for_chain(&session.env, Some(chain), &[]);
    if urls.is_empty() {
        return Err(format!("No RPC for chain {chain}"));
    }
    let rpc = minter_core::rpc::RpcClient::new(urls);
    let signer = signer_for(&session, &input.wallet)?;
    let gas = GasParams::from_env(&session.env);
    *state.run_label.lock() = Some(flip_label("sell", dry_run));
    let out = minter_core::os_flip::accept_offers_for_collection(
        &rest,
        &signer,
        &rpc,
        &gas,
        &input.slug,
        &input.contract,
        &input.token_ids,
        input.min_eth,
        dry_run,
    )
    .await
    .map_err(|e| e.to_string());
    *state.run_label.lock() = None;
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{run_state, test_state, MintBusyGuard};
    use std::sync::atomic::Ordering;

    fn sell_input() -> FlipSellInput {
        FlipSellInput {
            wallet: "0xabc".into(),
            slug: "azuki".into(),
            contract: "0x0000000000000000000000000000000000000001".into(),
            chain: Some("robinhood".into()),
            token_ids: vec![1],
            min_eth: None,
            dry_run: Some(true),
        }
    }

    fn approve_input() -> FlipApprovalInput {
        FlipApprovalInput {
            wallet: "0xabc".into(),
            contract: "0x0000000000000000000000000000000000000001".into(),
            chain: Some("robinhood".into()),
        }
    }

    /// A state whose `wallet_meta.json` lives in its own temp directory.
    ///
    /// `test_state` uses the default (relative) config path, so two tests that
    /// write a pin would share one file in the repo cwd and race. The pin is
    /// read from disk, so it needs a private directory.
    fn pinned_state(label: &str, flip_wallet: Option<&str>) -> Arc<AppState> {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "minter_flip_test_{}_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut st = test_state();
        st.session = parking_lot::Mutex::new(minter_core::api::Session::with_paths(
            dir.join("keys.vault"),
            dir.join("config.json"),
            dir.join(".env"),
        ));
        let meta = crate::dto::WalletMetaFile {
            flip_wallet: flip_wallet.map(str::to_string),
            ..crate::dto::WalletMetaFile::empty()
        };
        crate::statefiles::save_json_file(&crate::statefiles::wallet_meta_path(&st), &meta)
            .unwrap();
        Arc::new(st)
    }

    /// Audit B1, Flip edition: a dump signs one fulfillment per NFT with the
    /// pinned wallet. Alongside a mint it would reuse a nonce that is already
    /// in the mempool. Both Flip spends must bounce off the shared slot before
    /// touching the vault, the network or the pinned-wallet file.
    #[tokio::test]
    async fn flip_spends_refuse_while_a_mint_holds_the_money_slot() {
        let st = Arc::new(test_state());
        st.run_state
            .store(run_state::RUNNING_CANCELLABLE, Ordering::SeqCst);
        let err = flip_sell(&st, sell_input()).await.unwrap_err();
        assert_eq!(
            err,
            minter_core::mint_busy_message(),
            "flip_sell must bounce off the shared guard, got: {err}"
        );
        let err = flip_approve(&st, approve_input()).await.unwrap_err();
        assert_eq!(
            err,
            minter_core::mint_busy_message(),
            "flip_approve must bounce off the shared guard, got: {err}"
        );
    }

    /// A non-cancellable money path (raw mint, sweep, disperse) holds the slot
    /// too — the Flip spends must refuse against that as well.
    #[tokio::test]
    async fn flip_spends_refuse_while_a_non_cancellable_transfer_holds_the_slot() {
        let st = Arc::new(test_state());
        st.run_state.store(run_state::RUNNING, Ordering::SeqCst);
        assert_eq!(
            flip_sell(&st, sell_input()).await.unwrap_err(),
            minter_core::mint_busy_message()
        );
        assert_eq!(
            flip_approve(&st, approve_input()).await.unwrap_err(),
            minter_core::mint_busy_message()
        );
    }

    /// `lock_vault` must not report "Locked" while a Flip spend still holds a
    /// live signer copy. It checks `mint_running()`, which the Flip guard sets.
    #[tokio::test]
    async fn manual_lock_refuses_while_a_flip_holds_the_money_slot() {
        let st = Arc::new(test_state());
        let guard = MintBusyGuard::try_acquire(&st.run_state, &st.run_id).unwrap();
        let err = super::super::vault::lock_vault(&st).unwrap_err();
        assert!(
            err.contains("Cannot lock vault"),
            "lock must refuse during an in-flight flip, got: {err}"
        );
        drop(guard);
        assert!(super::super::vault::lock_vault(&st).is_ok());
    }

    /// The Flip wallet pin is the only sell-side misclick protection this page
    /// has (there is no typed-LIVE ceremony headless). An approve signs with
    /// the same key, so it enforces the same rule.
    #[tokio::test]
    async fn flip_spends_require_the_pinned_wallet() {
        // No pin at all.
        let st = pinned_state("no-pin", None);
        let err = flip_sell(&st, sell_input()).await.unwrap_err();
        assert!(err.contains("Pin a Flip wallet"), "got: {err}");
        let err = flip_approve(&st, approve_input()).await.unwrap_err();
        assert!(err.contains("Pin a Flip wallet"), "got: {err}");

        // A different wallet pinned.
        let st = pinned_state("other-pin", Some("0xdef"));
        let err = flip_sell(&st, sell_input()).await.unwrap_err();
        assert!(err.contains("pinned Flip wallet"), "got: {err}");
        let err = flip_approve(&st, approve_input()).await.unwrap_err();
        assert!(err.contains("pinned Flip wallet"), "got: {err}");

        // Pinned and matching (case-insensitively): the pin check passes, and
        // the next failure is the missing vault session — past every gate
        // under test.
        let st = pinned_state("match-pin", Some("0xABC"));
        let err = flip_approve(&st, approve_input()).await.unwrap_err();
        assert!(
            !err.contains("Pin a Flip wallet") && !err.contains("pinned Flip wallet"),
            "the matching pin must pass, got: {err}"
        );
    }

    /// A mixed dump is refused outright: the slug and the contract are what
    /// scope the sell, and an empty one would let the core walk every
    /// collection the wallet holds.
    #[tokio::test]
    async fn flip_sell_refuses_an_unscoped_collection() {
        let st = pinned_state("unscoped", Some("0xabc"));
        let mut input = sell_input();
        input.slug = "  ".into();
        let err = flip_sell(&st, input).await.unwrap_err();
        assert!(err.contains("refusing mixed dump"), "got: {err}");
    }
}
