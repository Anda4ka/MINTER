use alloy_primitives::{Address, U256};
use anyhow::{Context, Result};

use crate::abi::*;
use crate::autodetect::WALLET_PLACEHOLDER;
use crate::gas;
use crate::nonce;
use crate::rpc::RpcClient;
use crate::sign::*;
use crate::types::*;

use crate::types::Signer;

#[derive(Clone)]
pub struct RawMintConfig {
    pub contract: Address,
    pub function: String,
    pub params: Vec<String>,
    pub value: U256,
    pub gas: GasParams,
    pub dry_run: bool,
}

pub async fn discover_functions(
    rpc: &RpcClient,
    contract: &Address,
) -> Result<Vec<(String, String)>> {
    let bytecode = rpc
        .get_code(contract)
        .await
        .context("failed to get bytecode")?;
    if bytecode.is_empty() {
        anyhow::bail!("No bytecode at contract address. Is this a valid contract?");
    }
    let selectors = extract_selectors(&bytecode);
    let mut results = Vec::new();

    for sel in &selectors {
        let _hex_sel = hex::encode(sel);
        for (known_sel, sig) in KNOWN_MINT_SELECTORS {
            if known_sel == sel {
                results.push((sig.to_string(), "hardcoded".to_string()));
            }
        }
        let remote = lookup_4byte(sel).await;
        for sig in remote {
            if !results.iter().any(|(s, _)| s == &sig) {
                results.push((sig, "4byte".to_string()));
            }
        }
    }

    Ok(results)
}

/// Best-effort verified ABI from Blockscout-compatible explorers.
async fn fetch_explorer_abi_functions(
    explorer_base: &str,
    address: &Address,
) -> Vec<(String, String)> {
    let url = format!(
        "{}/api?module=contract&action=getabi&address={:?}",
        explorer_base.trim_end_matches('/'),
        address
    );
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let resp = match client.get(&url).send().await {
        Ok(r) if r.status().is_success() => r,
        _ => return vec![],
    };
    let data: serde_json::Value = match resp.json().await {
        Ok(d) => d,
        Err(_) => return vec![],
    };
    let result = data.get("result").and_then(|v| v.as_str()).unwrap_or("");
    if result.is_empty() || result == "Contract source code not verified" {
        return vec![];
    }
    let abi: Vec<serde_json::Value> = match serde_json::from_str(result) {
        Ok(a) => a,
        Err(_) => return vec![],
    };
    let mut out = Vec::new();
    for item in abi {
        if item.get("type").and_then(|t| t.as_str()) != Some("function") {
            continue;
        }
        let name = match item.get("name").and_then(|n| n.as_str()) {
            Some(n) if !n.is_empty() => n,
            _ => continue,
        };
        let inputs = item
            .get("inputs")
            .and_then(|i| i.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|inp| inp.get("type").and_then(|t| t.as_str()).map(str::to_string))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sig = format!("{name}({})", inputs.join(","));
        out.push((sig, "explorer".to_string()));
    }
    out
}

/// Mint-like signatures from the verified explorer ABI of a contract or its
/// proxy implementation.
pub async fn explorer_abi(chain: &str, contract: &Address) -> Vec<String> {
    let Some(base) = explorer_api_for_chain(Some(chain)) else {
        return Vec::new();
    };
    fetch_explorer_abi_functions(base, contract)
        .await
        .into_iter()
        .map(|(sig, _)| sig)
        .collect()
}

fn explorer_api_for_chain(chain: Option<&str>) -> Option<&'static str> {
    match chain.map(str::to_ascii_lowercase).as_deref() {
        Some("robinhood" | "robinhood_chain" | "robinhood-chain") => {
            Some("https://robinhoodchain.blockscout.com")
        }
        Some("base") => Some("https://base.blockscout.com"),
        Some("ethereum" | "mainnet" | "eth") => Some("https://eth.blockscout.com"),
        Some("optimism" | "op") => Some("https://optimism.blockscout.com"),
        Some("arbitrum" | "arb") => Some("https://arbitrum.blockscout.com"),
        Some("polygon" | "matic") => Some("https://polygon.blockscout.com"),
        Some("zora") => Some("https://explorer.zora.energy"),
        Some("blast") => Some("https://blast.blockscout.com"),
        Some("shape") => Some("https://shapescan.xyz"),
        Some("ink" | "ink_chain" | "ink-chain") => Some("https://explorer.inkonchain.com"),
        Some("arc" | "arc_chain" | "arc-chain") => Some("https://explorer.arc.io"),
        _ => None,
    }
}

/// Calldata for one wallet: `{wallet}` params become its address.
fn wallet_calldata(config: &RawMintConfig, addr: Address) -> Result<alloy_primitives::Bytes> {
    let params: Vec<String> = config
        .params
        .iter()
        .map(|p| {
            if p.trim() == WALLET_PLACEHOLDER {
                format!("{addr:?}")
            } else {
                p.clone()
            }
        })
        .collect();
    build_calldata(&config.function, &params)
}

pub async fn run_raw_mint(
    signers: &[Signer],
    rpc: &RpcClient,
    config: &RawMintConfig,
) -> Vec<MintResult> {
    let calldatas: Result<Vec<_>> = signers
        .iter()
        .map(|s| wallet_calldata(config, s.address()))
        .collect();
    let calldatas = match calldatas {
        Ok(c) => c,
        Err(e) => {
            crate::rlog!("Failed to build calldata: {}", e);
            return signers
                .iter()
                .map(|s| MintResult {
                    address: s.address(),
                    tx_hash: None,
                    status: WalletStatus::Failed,
                    gas_used: None,
                    block_number: None,
                    error: Some(e.to_string()),
                })
                .collect();
        }
    };

    let (base_fee, network_priority) = rpc
        .fee_history()
        .await
        .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
    let (max_fee, max_priority_fee) =
        match gas::calculate_fees(&config.gas, base_fee, network_priority) {
            Ok(f) => f,
            Err(e) => {
                crate::rlog!("Gas calculation failed: {}", e);
                return vec![];
            }
        };
    let chain_id = match rpc.chain_id().await {
        Ok(id) => id,
        Err(_) if config.dry_run => 1,
        Err(e) => {
            return signers
                .iter()
                .map(|s| MintResult {
                    address: s.address(),
                    tx_hash: None,
                    status: WalletStatus::Failed,
                    gas_used: None,
                    block_number: None,
                    error: Some(format!("chain_id: {e}")),
                })
                .collect();
        }
    };

    crate::rlog!("\nSummary:");
    crate::rlog!("  Contract:  {:?}", config.contract);
    crate::rlog!("  Function:  {}", config.function);
    crate::rlog!("  Value:     {} wei", config.value);
    crate::rlog!(
        "  Gas:       max={}gwei priority={}gwei",
        max_fee / U256::from(1e9 as u64),
        max_priority_fee / U256::from(1e9 as u64)
    );
    crate::rlog!("  Wallets:   {}", signers.len());

    let mut handles = Vec::new();
    for (signer, calldata) in signers.iter().zip(calldatas) {
        let rpc = rpc.clone();
        let config = (*config).clone();
        let chain_id = chain_id;
        let max_fee = max_fee;
        let max_priority_fee = max_priority_fee;
        let gas_multiplier = config.gas.gas_multiplier;
        let signer = signer.clone();
        handles.push(tokio::spawn(async move {
            let addr = signer.address();
            crate::rlog!("\nWallet: {}", shorten_address(&addr));

            // Balance check
            if let Ok(balance) = rpc.balance(&addr).await {
                let min_needed = config.value + max_fee * U256::from(50000);
                if balance < min_needed {
                    crate::rlog!("  [WARN] Low balance: {} wei", balance);
                }
            }

            let mut wallet_nonce = nonce::lock(chain_id, addr, config.dry_run).await;
            let nonce = match rpc
                .nonce(&addr)
                .await
                .map(|n| wallet_nonce.next_nonce(n))
            {
                Ok(n) => n,
                Err(e) => {
                    return MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("nonce: {}", e)),
                    };
                }
            };

            print!("  Simulating...");
            let gas_estimate = match rpc
                .estimate_gas(&addr, &config.contract, config.value, &calldata)
                .await
            {
                Ok(g) => {
                    crate::rlog!(" OK gas={}", g);
                    g
                }
                Err(e) => {
                    crate::rlog!(" FAILED: {}", e);
                    return MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("sim: {}", e)),
                    };
                }
            };
            let gas_limit = (gas_estimate as f64 * gas_multiplier) as u64;

            if config.dry_run {
                crate::rlog!("  DRY RUN OK");
                return MintResult {
                    address: addr,
                    tx_hash: None,
                    status: WalletStatus::DryRunOk,
                    gas_used: Some(gas_estimate),
                    block_number: None,
                    error: None,
                };
            }

            let tx = BuiltTx {
                chain_id,
                nonce,
                to: config.contract,
                value: config.value,
                data: calldata,
                gas_limit,
                max_fee,
                max_priority_fee,
            };

            let (raw, _signed_hash) = match sign_transaction(&signer, &tx) {
                Ok((r, h)) => (r, h),
                Err(e) => {
                    return MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("sign: {}", e)),
                    };
                }
            };

            print!("  Sending...");
            let tx_hash = match wallet_nonce.broadcast(&rpc, nonce, &raw).await {
                Ok(h) => {
                    crate::rlog!(" OK {}", shorten_hash(&h));
                    h
                }
                Err(e) => {
                    crate::rlog!(" FAILED: {}", e);
                    return MintResult {
                        address: addr,
                        tx_hash: None,
                        status: WalletStatus::Failed,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("send: {}", e)),
                    };
                }
            };
            drop(wallet_nonce);

            print!("  Receipt...");
            match rpc.wait_for_receipt(&tx_hash, 120).await {
                Ok(receipt) => {
                    let info = crate::rpc::parse_receipt(&receipt);
                    if info.success {
                        crate::rlog!(" CONFIRMED block={} gas={}", info.block_number, info.gas_used);
                        MintResult {
                            address: addr,
                            tx_hash: Some(tx_hash),
                            status: WalletStatus::Confirmed,
                            gas_used: Some(info.gas_used),
                            block_number: Some(info.block_number),
                            error: None,
                        }
                    } else {
                        crate::rlog!(" REVERTED block={}", info.block_number);
                        MintResult {
                            address: addr,
                            tx_hash: Some(tx_hash),
                            status: WalletStatus::Failed,
                            gas_used: Some(info.gas_used),
                            block_number: Some(info.block_number),
                            error: Some("reverted".to_string()),
                        }
                    }
                }
                Err(e) => {
                    crate::rlog!(" timeout: {}", e);
                    MintResult {
                        address: addr,
                        tx_hash: Some(tx_hash),
                        status: WalletStatus::Sent,
                        gas_used: None,
                        block_number: None,
                        error: Some(format!("receipt: {}", e)),
                    }
                }
            }
        }));
    }

    let mut results = Vec::new();
    for handle in handles {
        match handle.await {
            Ok(result) => results.push(result),
            Err(e) => crate::rlog!("Task panicked: {}", e),
        }
    }
    results
}

#[cfg(test)]
mod wallet_placeholder_tests {
    use super::*;

    #[test]
    fn each_wallet_gets_its_own_address() {
        let config = RawMintConfig {
            contract: Address::ZERO,
            function: "mint(address,uint256)".into(),
            params: vec![WALLET_PLACEHOLDER.into(), "1".into()],
            value: U256::ZERO,
            gas: GasParams::default(),
            dry_run: true,
        };
        let addr = Address::repeat_byte(7);
        let data = wallet_calldata(&config, addr).unwrap();
        assert_eq!(&data[16..36], addr.as_slice());
    }
}
