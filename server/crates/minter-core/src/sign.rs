use alloy::consensus::SignableTransaction;
use alloy::eips::Encodable2718;
use alloy::network::TxSignerSync;
use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct BuiltTx {
    pub chain_id: u64,
    pub nonce: u64,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
    pub gas_limit: u64,
    pub max_fee: U256,
    pub max_priority_fee: U256,
}

/// A contract deployment. Deliberately a separate type from [`BuiltTx`]: with a
/// nullable recipient on the shared struct, one `None` slipping through would
/// turn an ordinary transfer into a deployment that burns the value.
pub struct BuiltCreate {
    pub chain_id: u64,
    pub nonce: u64,
    pub init_code: Bytes,
    pub gas_limit: u64,
    pub max_fee: U256,
    pub max_priority_fee: U256,
}

/// Sign a contract creation. Same envelope as [`sign_transaction`], with
/// `TxKind::Create` and never any value attached.
pub fn sign_create_transaction(
    signer: &alloy::signers::local::LocalSigner<k256::ecdsa::SigningKey>,
    tx: &BuiltCreate,
) -> Result<(Bytes, B256)> {
    let (fee, tip) = checked_fees(tx.max_fee, tx.max_priority_fee)?;
    let mut eip1559 = alloy::consensus::TxEip1559 {
        chain_id: tx.chain_id,
        nonce: tx.nonce,
        gas_limit: tx.gas_limit,
        max_fee_per_gas: fee,
        max_priority_fee_per_gas: tip,
        to: alloy::primitives::TxKind::Create,
        value: U256::ZERO,
        input: tx.init_code.clone().into(),
        access_list: Default::default(),
    };

    let sig = signer
        .sign_transaction_sync(&mut eip1559)
        .context("failed to sign deployment")?;
    let signed = eip1559.into_signed(sig);
    let envelope: alloy::consensus::TxEnvelope = signed.into();
    let hash = *envelope.hash();
    Ok((envelope.encoded_2718().into(), hash))
}

pub fn sign_transaction(
    signer: &alloy::signers::local::LocalSigner<k256::ecdsa::SigningKey>,
    tx: &BuiltTx,
) -> Result<(Bytes, B256)> {
    let (fee, tip) = checked_fees(tx.max_fee, tx.max_priority_fee)?;
    let mut eip1559 = alloy::consensus::TxEip1559 {
        chain_id: tx.chain_id,
        nonce: tx.nonce,
        gas_limit: tx.gas_limit,
        max_fee_per_gas: fee,
        max_priority_fee_per_gas: tip,
        to: alloy::primitives::TxKind::Call(tx.to),
        value: tx.value,
        input: tx.data.clone().into(),
        access_list: Default::default(),
    };

    let sig = signer
        .sign_transaction_sync(&mut eip1559)
        .context("failed to sign transaction")?;
    let signed = eip1559.into_signed(sig);
    let envelope: alloy::consensus::TxEnvelope = signed.into();
    let hash = *envelope.hash();
    Ok((envelope.encoded_2718().into(), hash))
}

pub fn shorten_hash(hash: &B256) -> String {
    let hex = hex::encode(hash.as_slice());
    if hex.len() < 18 {
        return hex;
    }
    format!("{}...{}", &hex[..10], &hex[hex.len() - 8..])
}

pub fn shorten_address(addr: &Address) -> String {
    let hex = hex::encode(addr.as_slice());
    format!("{}...{}", &hex[..6], &hex[hex.len() - 4..])
}

fn checked_fees(fee: U256, tip: U256) -> Result<(u128, u128)> {
    anyhow::ensure!(tip <= fee, "priority exceeds max fee");
    Ok((
        u128::try_from(fee).context("max fee exceeds u128")?,
        u128::try_from(tip).context("priority exceeds u128")?,
    ))
}

#[test]
fn reject_fee_overflow_before_signing() {
    let max = U256::from(u128::MAX);
    assert_eq!(checked_fees(max, max).unwrap(), (u128::MAX, u128::MAX));
    assert!(checked_fees(max + U256::from(1), max).is_err());
    assert!(checked_fees(max, U256::MAX).is_err());
}
