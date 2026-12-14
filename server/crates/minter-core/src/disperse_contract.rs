//! Sending native coin to many wallets in **one** transaction, through the
//! Disperse contract.
//!
//! The per-wallet path in [`crate::disperse`] sends one transaction each and
//! waits for every receipt in turn: 206 wallets means 206 confirmations back to
//! back. This path hands the whole list to a contract that pays everyone inside
//! a single transaction — one nonce, one confirmation, and all-or-nothing.
//!
//! It is not automatically cheaper. Paying a **never-used** address from inside
//! a contract costs 25 000 gas for account creation on top of the transfer,
//! which a top-level transaction does not pay separately — so funding fresh
//! burners costs more gas here than sending one by one. What it buys is time
//! and atomicity, and on already-funded addresses it is cheaper as well.

use alloy_primitives::{address, Address, Bytes, U256};
use anyhow::{bail, Context, Result};

use crate::disperse::DisperseConfig;
use crate::rpc::RpcClient;
use crate::sign::{shorten_hash, sign_create_transaction, sign_transaction, BuiltCreate, BuiltTx};
use crate::sweep::fmt_eth;
use crate::types::{GasParams, MintResult, Signer, WalletStatus};

/// disperse.app's contract, at the same address on every chain it reached.
///
/// Hardcoded, never operator-supplied: `disperseEther` is paid the entire batch
/// in one `value`, so a wrong address here loses every recipient's funds at
/// once instead of one transfer.
pub const CANONICAL_DISPERSE: Address = address!("d152f549545093347a162dce210e7293f1452150");

/// `disperseEther(address[],uint256[])`. Asserted against keccak in the tests
/// rather than trusted from a table.
pub const DISPERSE_ETHER_SELECTOR: [u8; 4] = [0xe6, 0x3d, 0x38, 0xed];

/// Runtime bytecode of the contract above, read from Ethereum mainnet and
/// cross-checked byte-for-byte against four independent public RPCs
/// (publicnode, drpc, merkle, mevblocker).
///
/// Serves two purposes: proving that what sits at an address on some chain is
/// really this contract before any funds are sent, and being the payload when
/// deploying our own copy to a chain that never got one.
const RUNTIME_HEX: &str = concat!(
    "608060405260043610610057576000357c01000000000000000000000000000000000000000000000000000000009004",
    "63ffffffff16806351ba162c1461005c578063c73a2d60146100cf578063e63d38ed14610142575b600080fd5b348015",
    "61006857600080fd5b506100cd600480360381019080803573ffffffffffffffffffffffffffffffffffffffff169060",
    "200190929190803590602001908201803590602001919091929391929390803590602001908201803590602001919091",
    "929391929390505050610188565b005b3480156100db57600080fd5b50610140600480360381019080803573ffffffff",
    "ffffffffffffffffffffffffffffffff1690602001909291908035906020019082018035906020019190919293919293",
    "90803590602001908201803590602001919091929391929390505050610309565b005b61018660048036038101908080",
    "359060200190820180359060200191909192939192939080359060200190820180359060200191909192939192939050",
    "50506105b0565b005b60008090505b84849050811015610301578573ffffffffffffffffffffffffffffffffffffffff",
    "166323b872dd3387878581811015156101c457fe5b9050602002013573ffffffffffffffffffffffffffffffffffffff",
    "ff1686868681811015156101ef57fe5b905060200201356040518463ffffffff167c0100000000000000000000000000",
    "000000000000000000000000000000028152600401808473ffffffffffffffffffffffffffffffffffffffff1673ffff",
    "ffffffffffffffffffffffffffffffffffff1681526020018373ffffffffffffffffffffffffffffffffffffffff1673",
    "ffffffffffffffffffffffffffffffffffffffff16815260200182815260200193505050506020604051808303816000",
    "87803b1580156102ae57600080fd5b505af11580156102c2573d6000803e3d6000fd5b505050506040513d6020811015",
    "6102d857600080fd5b810190808051906020019092919050505015156102f457600080fd5b808060010191505061018e",
    "565b505050505050565b60008060009150600090505b8585905081101561034657838382818110151561032e57fe5b90",
    "506020020135820191508080600101915050610315565b8673ffffffffffffffffffffffffffffffffffffffff166323",
    "b872dd3330856040518463ffffffff167c01000000000000000000000000000000000000000000000000000000000281",
    "52600401808473ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffff",
    "ff1681526020018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffff",
    "ffffff1681526020018281526020019350505050602060405180830381600087803b15801561041d57600080fd5b505a",
    "f1158015610431573d6000803e3d6000fd5b505050506040513d602081101561044757600080fd5b8101908080519060",
    "200190929190505050151561046357600080fd5b600090505b858590508110156105a7578673ffffffffffffffffffff",
    "ffffffffffffffffffff1663a9059cbb878784818110151561049d57fe5b9050602002013573ffffffffffffffffffff",
    "ffffffffffffffffffff1686868581811015156104c857fe5b905060200201356040518363ffffffff167c0100000000",
    "000000000000000000000000000000000000000000000000028152600401808373ffffffffffffffffffffffffffffff",
    "ffffffffff1673ffffffffffffffffffffffffffffffffffffffff168152602001828152602001925050506020604051",
    "80830381600087803b15801561055457600080fd5b505af1158015610568573d6000803e3d6000fd5b50505050604051",
    "3d602081101561057e57600080fd5b8101908080519060200190929190505050151561059a57600080fd5b8080600101",
    "915050610468565b50505050505050565b600080600091505b858590508210156106555785858381811015156105d157",
    "fe5b9050602002013573ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffff",
    "ffffffff166108fc858585818110151561061557fe5b9050602002013590811502906040516000604051808303818588",
    "88f19350505050158015610647573d6000803e3d6000fd5b5081806001019250506105b8565b3073ffffffffffffffff",
    "ffffffffffffffffffffffff1631905060008111156106c0573373ffffffffffffffffffffffffffffffffffffffff16",
    "6108fc829081150290604051600060405180830381858888f193505050501580156106be573d6000803e3d6000fd5b50",
    "5b5050505050505600a165627a7a72305820104eaf57909eb0d29f37ba9e3196e8e88438f83546136cf61270ca5d3b49",
    "1e160029",
);

/// The contract's runtime bytecode as bytes.
pub fn runtime_code() -> Vec<u8> {
    // Parsing a compile-time constant we wrote ourselves; a failure here is a
    // corrupted source file, not a runtime condition.
    hex::decode(RUNTIME_HEX).expect("RUNTIME_HEX is valid hex")
}

/// Init code that deploys [`runtime_code`] verbatim.
///
/// The contract holds no state and has no constructor, so returning its runtime
/// unchanged produces a byte-identical contract. The 12-byte prologue is the
/// standard one: push the length, copy the tail of this init code into memory,
/// return it.
pub fn deploy_init_code() -> Vec<u8> {
    let runtime = runtime_code();
    let len = u16::try_from(runtime.len()).expect("runtime fits in u16");
    let mut init = Vec::with_capacity(12 + runtime.len());
    init.push(0x61); // PUSH2 <len>
    init.extend_from_slice(&len.to_be_bytes());
    init.push(0x80); // DUP1
    init.push(0x60); // PUSH1 0x0c — runtime starts right after this prologue
    init.push(0x0c);
    init.push(0x60); // PUSH1 0x00
    init.push(0x00);
    init.push(0x39); // CODECOPY(dest=0, offset=0x0c, len)
    init.push(0x60); // PUSH1 0x00
    init.push(0x00);
    init.push(0xf3); // RETURN(offset=0, len)
    debug_assert_eq!(init.len(), 12, "runtime offset in the prologue must match");
    init.extend_from_slice(&runtime);
    init
}

/// ABI-encode `disperseEther(address[] recipients, uint256[] values)`.
///
/// Both arrays are dynamic, so the head carries two offsets and the tail two
/// length-prefixed bodies. Hand-rolled and tested rather than reflected: this
/// is the calldata that moves the whole batch.
pub fn disperse_ether_calldata(recipients: &[Address], values: &[U256]) -> Result<Bytes> {
    if recipients.len() != values.len() {
        bail!(
            "disperse: {} recipient(s) but {} amount(s)",
            recipients.len(),
            values.len()
        );
    }
    if recipients.is_empty() {
        bail!("disperse: no recipients");
    }
    let n = recipients.len();
    let mut out = Vec::with_capacity(4 + 64 + 64 * n + 64);
    out.extend_from_slice(&DISPERSE_ETHER_SELECTOR);
    // Head: two offsets, measured from the first byte after the selector.
    let off_recipients = 64u64;
    let off_values = 64 + 32 + 32 * n as u64;
    out.extend_from_slice(&U256::from(off_recipients).to_be_bytes::<32>());
    out.extend_from_slice(&U256::from(off_values).to_be_bytes::<32>());
    // Tail 1: recipients.
    out.extend_from_slice(&U256::from(n as u64).to_be_bytes::<32>());
    for a in recipients {
        out.extend_from_slice(&[0u8; 12]);
        out.extend_from_slice(a.as_slice());
    }
    // Tail 2: values.
    out.extend_from_slice(&U256::from(n as u64).to_be_bytes::<32>());
    for v in values {
        out.extend_from_slice(&v.to_be_bytes::<32>());
    }
    Ok(Bytes::from(out))
}

/// What is actually deployed at an address on the chain we are about to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContractState {
    /// Exactly the bytecode we expect — safe to send to.
    Ready,
    /// No code at all. The chain never got a Disperse; deploying one is the fix.
    Missing,
    /// Code, but not ours. Refuse: something else lives there.
    Mismatch { deployed_bytes: usize },
}

/// Read the code at `at` and compare it with the bytecode we trust.
///
/// This runs before every batch, not once at startup: an RPC can be swapped, a
/// chain can be swapped, and the answer must describe the chain the money is
/// about to move on.
pub async fn contract_state(rpc: &RpcClient, at: Address) -> Result<ContractState> {
    let code = rpc.get_code(&at).await?;
    if code.is_empty() {
        return Ok(ContractState::Missing);
    }
    if code.as_ref() == runtime_code().as_slice() {
        return Ok(ContractState::Ready);
    }
    Ok(ContractState::Mismatch {
        deployed_bytes: code.len(),
    })
}

/// Where our own deployments are remembered, keyed by chain id.
///
/// A copy we publish lands at an address derived from the deployer and its
/// nonce, not at the canonical one — so without writing it down, deploying
/// would achieve nothing: the next send would look at the canonical address,
/// find nothing, and refuse.
const DEPLOYED_FILE: &str = "disperse_contracts.json";

fn deployed_path() -> std::path::PathBuf {
    match std::env::current_dir() {
        Ok(dir) => dir.join(DEPLOYED_FILE),
        Err(_) => std::path::PathBuf::from(DEPLOYED_FILE),
    }
}

fn read_deployed() -> std::collections::BTreeMap<String, String> {
    std::fs::read_to_string(deployed_path())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// The copy we deployed on `chain_id`, if we deployed one.
pub fn recorded_contract(chain_id: u64) -> Option<Address> {
    read_deployed()
        .get(&chain_id.to_string())
        .and_then(|s| s.parse().ok())
}

/// Remember a deployment. Never overwrites silently — a chain gets one entry,
/// and a second deployment replaces it only because the operator asked again.
pub fn record_contract(chain_id: u64, addr: Address) -> Result<()> {
    let mut map = read_deployed();
    map.insert(chain_id.to_string(), format!("{addr:?}"));
    let json = serde_json::to_string_pretty(&map)?;
    std::fs::write(deployed_path(), json)
        .with_context(|| format!("write {}", deployed_path().display()))?;
    Ok(())
}

/// Which contract this chain should use, and whether it is usable.
///
/// The canonical address first — it is the one disperse.app published and the
/// one most chains have. Only if nothing valid is there do we fall back to a
/// copy we deployed ourselves, and that copy is verified the same way.
pub async fn resolve_contract(
    rpc: &RpcClient,
    chain_id: u64,
) -> Result<(Address, ContractState)> {
    let canonical = contract_state(rpc, CANONICAL_DISPERSE).await?;
    if canonical == ContractState::Ready {
        return Ok((CANONICAL_DISPERSE, canonical));
    }
    if let Some(ours) = recorded_contract(chain_id) {
        let state = contract_state(rpc, ours).await?;
        if state == ContractState::Ready {
            return Ok((ours, state));
        }
        // Recorded but no longer valid: report on our own address, since that is
        // the one the operator would otherwise expect to work.
        return Ok((ours, state));
    }
    Ok((CANONICAL_DISPERSE, canonical))
}

/// Pay every destination the same `amount` in a single transaction.
///
/// Every row it returns describes one destination and carries the batch's tx
/// hash, because that is the truth: they were paid together or not at all.
pub async fn run_disperse_one_tx(
    from: &Signer,
    destinations: &[Address],
    rpc: &RpcClient,
    config: &DisperseConfig,
    contract: Address,
) -> Vec<MintResult> {
    let from_addr = from.address();
    // The contract would happily pay the sender out of the sender's own money;
    // the per-transaction path refuses it, so this one does too.
    let (targets, skipped): (Vec<Address>, Vec<Address>) = destinations
        .iter()
        .partition(|d| **d != from_addr);
    let fail_all = |msg: String| -> Vec<MintResult> {
        destinations
            .iter()
            .map(|d| failed_row(*d, msg.clone()))
            .collect()
    };
    if targets.is_empty() {
        return fail_all("no destinations other than the source wallet".into());
    }

    let chain_id = match rpc.chain_id().await {
        Ok(0) => return fail_all("RPC returned invalid chain id 0".into()),
        Ok(id) => id,
        Err(e) => return fail_all(format!("chain_id: {e}")),
    };

    // Check what is deployed *now*, on the chain this batch will actually use.
    match contract_state(rpc, contract).await {
        Ok(ContractState::Ready) => {}
        Ok(ContractState::Missing) => {
            return fail_all(format!(
                "no Disperse contract at {contract:?} on chain {chain_id} — deploy one or send per wallet"
            ));
        }
        Ok(ContractState::Mismatch { deployed_bytes }) => {
            return fail_all(format!(
                "the code at {contract:?} on chain {chain_id} is not Disperse ({deployed_bytes} bytes) — refusing to send"
            ));
        }
        Err(e) => return fail_all(format!("could not read the contract's code: {e}")),
    }

    let (base_fee, network_priority) = match rpc.fee_history().await {
        Ok(f) => f,
        Err(e) => {
            crate::rlog!("WARN fee_history failed ({e}) — falling back to 1 gwei");
            (U256::from(1_000_000_000u64), U256::from(1_000_000_000u64))
        }
    };
    let (max_fee, max_priority_fee) =
        match crate::gas::calculate_fees(&config.gas, base_fee, network_priority) {
            Ok(f) => f,
            Err(e) => return fail_all(format!("gas: {e}")),
        };

    let values = vec![config.amount; targets.len()];
    let calldata = match disperse_ether_calldata(&targets, &values) {
        Ok(d) => d,
        Err(e) => return fail_all(format!("calldata: {e}")),
    };
    let total_value = config
        .amount
        .saturating_mul(U256::from(targets.len() as u64));

    // No fallback gas limit here. `resolve_call_gas` would guess 250 000, which
    // is roughly what fifteen recipients need — the batch would run out of gas,
    // burn the fee and deliver nothing.
    let estimated = match rpc
        .estimate_gas(&from_addr, &contract, total_value, &calldata)
        .await
    {
        Ok(g) => g,
        Err(e) => {
            return fail_all(format!(
                "eth_estimateGas failed for the batch ({e}) — refusing to send blind"
            ));
        }
    };
    let gas_limit = crate::gas::apply_gas_limit(
        estimated,
        config.gas.gas_multiplier,
        chain_id,
        21_000,
    );
    let gas_cost = max_fee.saturating_mul(U256::from(gas_limit));
    let total_need = total_value.saturating_add(gas_cost);

    crate::rlog!("\nDisperse (one transaction):");
    crate::rlog!("  From:        {:?}", from_addr);
    crate::rlog!("  Contract:    {:?}", contract);
    crate::rlog!("  To:          {} wallet(s)", targets.len());
    crate::rlog!("  Amount each: {} ETH", fmt_eth(config.amount));
    crate::rlog!("  Total value: {} ETH", fmt_eth(total_value));
    crate::rlog!("  Chain ID:    {}", chain_id);
    crate::rlog!("  Gas:         estimate={} limit={}", estimated, gas_limit);

    let balance = match rpc.balance(&from_addr).await {
        Ok(b) => b,
        Err(e) => return fail_all(format!("from balance: {e}")),
    };
    if balance < total_need {
        return fail_all(format!(
            "insufficient balance: need ~{} ETH for {} destination(s) + gas, have {}",
            fmt_eth(total_need),
            targets.len(),
            fmt_eth(balance)
        ));
    }

    let mut rows: Vec<MintResult> = skipped
        .iter()
        .map(|d| failed_row(*d, "destination is source wallet".into()))
        .collect();

    if config.dry_run {
        crate::rlog!("  Mode:        DRY RUN");
        rows.extend(targets.iter().map(|d| MintResult {
            address: *d,
            tx_hash: None,
            status: WalletStatus::DryRunOk,
            gas_used: Some(gas_limit),
            block_number: None,
            error: None,
        }));
        return rows;
    }

    let nonce = match rpc.nonce(&from_addr).await {
        Ok(n) => n,
        Err(e) => return fail_all(format!("nonce: {e}")),
    };
    let tx = BuiltTx {
        chain_id,
        nonce,
        to: contract,
        value: total_value,
        data: calldata,
        gas_limit,
        max_fee,
        max_priority_fee,
    };
    let (raw, _) = match sign_transaction(from, &tx) {
        Ok(v) => v,
        Err(e) => return fail_all(format!("sign: {e}")),
    };
    let hash = match rpc.race_send(&raw).await {
        Ok(h) => h,
        Err(e) => return fail_all(format!("send: {e}")),
    };
    crate::rlog!("  SENT {}", shorten_hash(&hash));

    match rpc.wait_for_receipt(&hash, 180).await {
        Ok(receipt) => {
            let info = crate::rpc::parse_receipt(&receipt);
            crate::rlog!(
                "  batch receipt: success={} gas_used={:?} block={:?}",
                info.success,
                info.gas_used,
                info.block_number
            );
            rows.extend(targets.iter().map(|d| MintResult {
                address: *d,
                tx_hash: Some(hash),
                status: if info.success {
                    WalletStatus::Confirmed
                } else {
                    WalletStatus::Failed
                },
                // The batch's gas belongs to the batch, not to any one wallet.
                gas_used: None,
                block_number: Some(info.block_number),
                error: if info.success {
                    None
                } else {
                    Some("the batch transaction reverted — nobody was paid".into())
                },
            }));
        }
        Err(e) => {
            // Pending, not failed: the transaction is out there with a hash.
            rows.extend(targets.iter().map(|d| MintResult {
                address: *d,
                tx_hash: Some(hash),
                status: WalletStatus::Sent,
                gas_used: None,
                block_number: None,
                error: Some(format!("receipt: {e}")),
            }));
        }
    }
    rows
}

/// Deploy our own copy of the contract to a chain that has none.
///
/// Returns the address it landed at, having read the code back to prove it is
/// the bytecode we meant to publish.
///
/// `dry_run` prices and checks the deployment (chain id, fees, gas estimate,
/// balance) and then stops before signing — the same shape as the mint path's
/// dry run, so the operator can see the cost card without spending gas.
pub async fn deploy_disperse(
    from: &Signer,
    rpc: &RpcClient,
    gas_params: &GasParams,
    dry_run: bool,
) -> Result<Address> {
    let from_addr = from.address();
    let chain_id = match rpc.chain_id().await? {
        0 => bail!("RPC returned invalid chain id 0 — refusing to sign"),
        id => id,
    };
    let init_code = Bytes::from(deploy_init_code());
    let (base_fee, network_priority) = rpc
        .fee_history()
        .await
        .unwrap_or((U256::from(1_000_000_000u64), U256::from(1_000_000_000u64)));
    let (max_fee, max_priority_fee) =
        crate::gas::calculate_fees(gas_params, base_fee, network_priority)?;
    let estimated = rpc.estimate_create_gas(&from_addr, &init_code).await?;
    let gas_limit =
        crate::gas::apply_gas_limit(estimated, gas_params.gas_multiplier, chain_id, 100_000);
    let cost = max_fee.saturating_mul(U256::from(gas_limit));
    let balance = rpc.balance(&from_addr).await?;
    if balance < cost {
        bail!(
            "insufficient balance to deploy: need ~{} ETH, have {}",
            fmt_eth(cost),
            fmt_eth(balance)
        );
    }
    crate::rlog!(
        "Deploying Disperse on chain {chain_id}: {} bytes, gas limit {gas_limit}, up to {} ETH",
        init_code.len(),
        fmt_eth(cost)
    );
    if dry_run {
        // No nonce, no signature, no broadcast: a dry run must not consume a
        // nonce the next real send would then be built on top of.
        crate::rlog!(
            "  dry-run: would deploy {} bytes, gas limit {gas_limit}, up to {} ETH",
            init_code.len(),
            fmt_eth(cost)
        );
        return Ok(Address::ZERO);
    }

    let nonce = rpc.nonce(&from_addr).await?;
    let create = BuiltCreate {
        chain_id,
        nonce,
        init_code,
        gas_limit,
        max_fee,
        max_priority_fee,
    };
    let (raw, _) = sign_create_transaction(from, &create)?;
    let hash = rpc
        .race_send(&raw)
        .await
        .map_err(|e| anyhow::anyhow!("deploy send failed: {e}"))?;
    crate::rlog!("  deploy sent {}", shorten_hash(&hash));

    let receipt = rpc.wait_for_receipt(&hash, 180).await?;
    let info = crate::rpc::parse_receipt(&receipt);
    if !info.success {
        bail!("deployment reverted (tx {})", shorten_hash(&hash));
    }
    let deployed: Address = receipt
        .get("contractAddress")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .context("receipt carried no contractAddress")?;

    // Read it back: a deployment that "succeeded" without leaving the expected
    // code behind must not be handed to the operator as usable.
    match contract_state(rpc, deployed).await? {
        ContractState::Ready => {
            crate::rlog!("  deployed and verified at {deployed:?}");
            // Remember it, or the next send would look at the canonical address,
            // find nothing there, and refuse — as if we had never deployed.
            if let Err(e) = record_contract(chain_id, deployed) {
                crate::rlog!("  WARN could not record the deployment: {e}");
            }
            Ok(deployed)
        }
        other => bail!("deployed to {deployed:?} but the code does not match ({other:?})"),
    }
}

fn failed_row(address: Address, error: String) -> MintResult {
    MintResult {
        address,
        tx_hash: None,
        status: WalletStatus::Failed,
        gas_used: None,
        block_number: None,
        error: Some(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::keccak256;

    #[test]
    fn selector_is_the_keccak_of_the_signature() {
        // The one fact that decides where the money goes inside the contract.
        let hash = keccak256(b"disperseEther(address[],uint256[])");
        assert_eq!(&hash[..4], &DISPERSE_ETHER_SELECTOR[..]);
    }

    #[test]
    fn runtime_is_the_bytecode_we_read_from_mainnet() {
        let code = runtime_code();
        assert_eq!(code.len(), 1780, "runtime length changed");
        // A Solidity dispatcher, and the three functions Disperse exposes.
        assert_eq!(&code[..4], &[0x60, 0x80, 0x60, 0x40]);
        let hex = hex::encode(&code);
        for sel in ["e63d38ed", "c73a2d60", "51ba162c"] {
            assert_eq!(hex.matches(sel).count(), 1, "selector {sel} not in dispatcher");
        }
    }

    #[test]
    fn init_code_returns_the_runtime_unchanged() {
        let init = deploy_init_code();
        let runtime = runtime_code();
        // Prologue, then the runtime verbatim at the offset the prologue names.
        assert_eq!(&init[12..], runtime.as_slice());
        assert_eq!(init[0], 0x61);
        assert_eq!(u16::from_be_bytes([init[1], init[2]]) as usize, runtime.len());
        assert_eq!(init[5], 0x0c, "CODECOPY must start at the end of the prologue");
    }

    #[test]
    fn calldata_lays_out_two_dynamic_arrays() {
        let a1 = address!("1111111111111111111111111111111111111111");
        let a2 = address!("2222222222222222222222222222222222222222");
        let data = disperse_ether_calldata(&[a1, a2], &[U256::from(7u64), U256::from(9u64)])
            .expect("encodes");
        // selector + 2 offsets + (len + 2 words) * 2
        assert_eq!(data.len(), 4 + 64 + 96 + 96);
        assert_eq!(&data[..4], &DISPERSE_ETHER_SELECTOR[..]);
        let word = |i: usize| U256::from_be_slice(&data[4 + 32 * i..4 + 32 * (i + 1)]);
        assert_eq!(word(0), U256::from(64u64), "offset of recipients");
        // 64 head bytes, then the recipients body: one length word + two entries.
        assert_eq!(word(1), U256::from(160u64), "offset of values");
        assert_eq!(word(2), U256::from(2u64), "recipient count");
        // Addresses are left-padded into 32-byte words.
        assert_eq!(&data[4 + 96 + 12..4 + 96 + 32], a1.as_slice());
        assert_eq!(&data[4 + 128 + 12..4 + 128 + 32], a2.as_slice());
        assert_eq!(word(5), U256::from(2u64), "value count");
        assert_eq!(word(6), U256::from(7u64));
        assert_eq!(word(7), U256::from(9u64));
    }

    #[test]
    fn calldata_refuses_a_mismatched_or_empty_batch() {
        let a = address!("1111111111111111111111111111111111111111");
        assert!(disperse_ether_calldata(&[a], &[]).is_err());
        assert!(disperse_ether_calldata(&[], &[]).is_err());
    }
}
