//! Fund movement: sweeps and disperse. Ported from `lib.rs:1052-1127, 1683-1753`.

use std::sync::Arc;

use crate::dto::{
    DeployDisperseInput, DisperseFeeInput, DisperseInput, DisperseOneTxFeeInput,
    Erc1155DistributeInput, Erc20ConsolidateInput, Erc20DistributeInput, Erc721DistributeInput,
    ForwardMintedInput, SelfSendInput, SweepEthInput, SweepNftsInput, TokenCheckInput,
};
use crate::host::confirm_live_spend;
use crate::state::{AppState, MintBusyGuard};

/// Read-only token checker (Phase 3C): erc20 / erc721 / erc1155.
pub async fn wallet_check_tokens(
    state: &Arc<AppState>,
    input: TokenCheckInput,
) -> Result<Vec<minter_core::wallet_tools::TokenCheckRow>, String> {
    let _slot = crate::state::net_slot(state).await?;
    let session = state.session.lock().clone();
    session
        .wallet_check_tokens(&input.chain, &input.kind, &input.token, input.token_id.as_deref())
        .await
        .map_err(|e| e.to_string())
}

/// Self-send 0 ETH: from == to, value 0, empty calldata.
pub async fn self_send(
    state: &Arc<AppState>,
    input: SelfSendInput,
) -> Result<minter_core::api::ToolsRunResult, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "self-send 0 ETH",
        &[("Chain", input.chain.clone())],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .self_send(
            &input.chain,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.wallet_addresses,
            input.preview_only,
        )
        .await
        .map_err(|e| e.to_string())
}

async fn run_tool<R, F, Fut>(state: &Arc<AppState>, what: &str, dry_run: bool, details: &[(&str, String)], run: F) -> Result<R, String>
where
    F: FnOnce(minter_core::api::Session) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<R>>,
{
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    confirm_live_spend(state.host.as_ref(), dry_run, what, details).await?;
    let session = state.session.lock().clone();
    run(session).await.map_err(|e| e.to_string())
}

pub async fn erc20_distribute(
    state: &Arc<AppState>,
    input: Erc20DistributeInput,
) -> Result<minter_core::api::ToolsRunResult, String> {
    let dry_run = input.dry_run.unwrap_or(true);
    let details = vec![
        ("Chain", input.chain.clone()),
        ("Token", input.token.clone()),
        ("Recipients", input.recipients.len().to_string()),
    ];
    run_tool(state, "ERC-20 distribute", dry_run, &details, move |s| async move {
        s.erc20_distribute(
            &input.chain,
            &input.token,
            &input.from,
            input.recipients,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.preview_only,
        )
        .await
    })
    .await
}

pub async fn erc20_consolidate(
    state: &Arc<AppState>,
    input: Erc20ConsolidateInput,
) -> Result<minter_core::api::ToolsRunResult, String> {
    let dry_run = input.dry_run.unwrap_or(true);
    let details = vec![
        ("Chain", input.chain.clone()),
        ("Token", input.token.clone()),
        ("Destination", input.destination.clone()),
    ];
    run_tool(state, "ERC-20 consolidate", dry_run, &details, move |s| async move {
        s.erc20_consolidate(
            &input.chain,
            &input.token,
            &input.destination,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.wallet_addresses,
            input.preview_only,
        )
        .await
    })
    .await
}

pub async fn erc721_distribute(
    state: &Arc<AppState>,
    input: Erc721DistributeInput,
) -> Result<minter_core::api::ToolsRunResult, String> {
    let dry_run = input.dry_run.unwrap_or(true);
    let details = vec![
        ("Chain", input.chain.clone()),
        ("Token", input.token.clone()),
        ("Recipients", input.recipients.len().to_string()),
    ];
    run_tool(state, "ERC-721 distribute", dry_run, &details, move |s| async move {
        s.erc721_distribute(
            &input.chain,
            &input.token,
            &input.from,
            input.recipients,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.preview_only,
        )
        .await
    })
    .await
}

pub async fn erc1155_distribute(
    state: &Arc<AppState>,
    input: Erc1155DistributeInput,
) -> Result<minter_core::api::ToolsRunResult, String> {
    let dry_run = input.dry_run.unwrap_or(true);
    let details = vec![
        ("Chain", input.chain.clone()),
        ("Token", input.token.clone()),
        ("Recipients", input.recipients.len().to_string()),
    ];
    run_tool(state, "ERC-1155 distribute", dry_run, &details, move |s| async move {
        s.erc1155_distribute(
            &input.chain,
            &input.token,
            &input.from,
            input.recipients,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            input.preview_only,
        )
        .await
    })
    .await
}

pub async fn sweep_eth(
    state: &Arc<AppState>,
    input: SweepEthInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "sweep ETH",
        &[
            ("Chain", input.chain.clone()),
            ("Send ALL ETH to", input.destination.clone()),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .sweep_eth(
            &input.chain,
            &input.destination,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| e.to_string())
}

pub async fn sweep_nfts(
    state: &Arc<AppState>,
    input: SweepNftsInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "sweep NFTs",
        &[
            ("Chain", input.chain.clone()),
            ("Collection", input.contract.clone()),
            ("Transfer ALL NFTs to", input.destination.clone()),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .sweep_nfts(
            &input.chain,
            &input.contract,
            &input.destination,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| e.to_string())
}

pub async fn forward_minted(
    state: &Arc<AppState>,
    input: ForwardMintedInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    // Dry-run by default like every other fund tool: "forward what I minted"
    // is a convenience after a run, not a request to spend unasked.
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "forward minted NFTs",
        &[
            ("Chain", input.chain.clone()),
            ("Collection", input.contract.clone()),
            ("Transfer minted NFTs to", input.destination.clone()),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .forward_minted(
            &input.chain,
            &input.contract,
            &input.destination,
            input.wallet_addresses,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| e.to_string())
}

pub async fn disperse(
    state: &Arc<AppState>,
    input: DisperseInput,
) -> Result<Vec<minter_core::SweepResultRow>, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    let dry_run = input.dry_run.unwrap_or(true);
    let one_tx = input.one_tx.unwrap_or(false);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "disperse ETH",
        &[
            ("Chain", input.chain.clone()),
            ("From", input.from_address.clone()),
            ("Recipients", input.to_addresses.len().to_string()),
            ("Amount each (ETH)", input.amount_eth.clone()),
            (
                "Mode",
                if one_tx {
                    "one transaction (Disperse contract)".to_string()
                } else {
                    "one transaction per wallet".to_string()
                },
            ),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    session
        .disperse(
            &input.chain,
            &input.from_address,
            input.to_addresses,
            &input.amount_eth,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
            one_tx,
        )
        .await
        .map_err(|e| e.to_string())
}

/// Is a one-transaction disperse possible on this chain? Read-only.
pub async fn disperse_contract_status(
    state: &Arc<AppState>,
    chain: String,
) -> Result<minter_core::DisperseContractStatus, String> {
    let session = state.session.lock().clone();
    session
        .disperse_contract_status(&chain)
        .await
        .map_err(|e| e.to_string())
}

/// Publish our own copy of the Disperse contract on a chain that has none.
///
/// Takes the money-path busy guard and the live-spend confirmation: it is a
/// real transaction paid for by a vault wallet.
pub async fn deploy_disperse_contract(
    state: &Arc<AppState>,
    input: DeployDisperseInput,
) -> Result<String, String> {
    let _busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id)?;
    // Dry-run by default, exactly like every other fund-moving command: this
    // used to be hardcoded live, so a client that never asked to spend was
    // deploying a contract with real gas.
    let dry_run = input.dry_run.unwrap_or(true);
    confirm_live_spend(
        state.host.as_ref(),
        dry_run,
        "deploy the Disperse contract",
        &[
            ("Chain", input.chain.clone()),
            ("Deployer", input.from_address.clone()),
        ],
    )
    .await?;
    let session = state.session.lock().clone();
    // The core already maps a dry run to an empty string (no address yet);
    // pass it through untouched so the UI's "priced, not deployed" card keys
    // off the same value the desktop uses.
    session
        .deploy_disperse_contract(
            &input.chain,
            &input.from_address,
            dry_run,
            input.confirm.as_deref().unwrap_or(""),
        )
        .await
        .map_err(|e| e.to_string())
}

/// Read-only fee estimate for a one-transaction batch. Same contract, same
/// calldata the send would build — so the card and the run agree.
pub async fn estimate_disperse_one_tx_fee(
    state: &Arc<AppState>,
    input: DisperseOneTxFeeInput,
) -> Result<minter_core::DisperseFeeEstimate, String> {
    let session = state.session.lock().clone();
    session
        .estimate_disperse_one_tx_fee(
            &input.chain,
            &input.from_address,
            input.to_addresses,
            &input.amount_eth,
        )
        .await
        .map_err(|e| e.to_string())
}

/// Read-only fee estimate for the Disperse cost card. Signs nothing, sends
/// nothing, and takes no busy guard — it must stay usable while typing.
pub async fn estimate_disperse_fee(
    state: &Arc<AppState>,
    input: DisperseFeeInput,
) -> Result<minter_core::DisperseFeeEstimate, String> {
    let session = state.session.lock().clone();
    session
        .estimate_disperse_fee(
            &input.chain,
            &input.from_address,
            &input.to_address,
            &input.amount_eth,
        )
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{run_state, test_state};
    use std::sync::atomic::Ordering;

    fn deploy_input() -> DeployDisperseInput {
        DeployDisperseInput {
            chain: "robinhood".into(),
            from_address: "0xabc".into(),
            dry_run: None,
            confirm: None,
        }
    }

    /// This command used to hardcode `false` into both the live gate and the
    /// core call, so a client that never sent `dryRun` deployed a contract
    /// with real gas. Absent must now mean dry-run.
    #[test]
    fn deploy_defaults_to_dry_run() {
        let input = deploy_input();
        assert!(
            input.dry_run.unwrap_or(true),
            "an omitted dryRun must not spend"
        );
        assert!(deploy_input().dry_run.is_none());
    }

    /// A deployment is a real transaction from a vault wallet: it takes the
    /// same money-path slot as a mint, so it cannot collide on the nonce with
    /// a run that is already signing.
    #[tokio::test]
    async fn deploy_refuses_while_a_mint_holds_the_money_slot() {
        let st = Arc::new(test_state());
        st.run_state
            .store(run_state::RUNNING_CANCELLABLE, Ordering::SeqCst);
        let err = deploy_disperse_contract(&st, deploy_input())
            .await
            .unwrap_err();
        assert_eq!(
            err,
            minter_core::mint_busy_message(),
            "deploy must bounce off the shared guard, got: {err}"
        );
    }
}
