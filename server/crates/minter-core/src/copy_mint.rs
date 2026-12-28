use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::KNOWN_MINT_SELECTORS;
use crate::api::{Session, SweepResultRow};
use crate::rpc::RpcClient;
use crate::strategy::{
    self, IntentProvenance, OpenCondition, RpcTransport, SimulationPolicy, TxIntent, TxStrategy,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub chain: String,
    pub watch: Vec<Address>,
    pub wallets: Vec<Address>,
    pub allow: Vec<Address>,
    pub deny: Vec<Address>,
    pub max_value: String,
    pub per_wallet_cap: u32,
    pub total_cap: u32,
    pub cooldown_sec: u64,
    pub dry_run: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            chain: "ethereum".into(),
            watch: vec![],
            wallets: vec![],
            allow: vec![],
            deny: vec![],
            max_value: "0".into(),
            per_wallet_cap: 1,
            total_cap: 5,
            cooldown_sec: 15,
            dry_run: true,
        }
    }
}

impl Config {
    pub fn chain_id(&self) -> Result<u64> {
        crate::types::chain_id_map()
            .get(self.chain.as_str())
            .copied()
            .ok_or_else(|| anyhow::anyhow!("Unknown copy mint network"))
    }

    pub fn validate(&mut self) -> Result<()> {
        self.chain = self.chain.trim().to_ascii_lowercase();
        self.chain_id()?;
        for list in [
            &mut self.watch,
            &mut self.wallets,
            &mut self.allow,
            &mut self.deny,
        ] {
            if list.len() > 128 || list.contains(&Address::ZERO) {
                bail!("Address lists must contain at most 128 nonzero addresses");
            }
            list.sort_unstable();
            list.dedup();
        }
        if self.watch.iter().any(|a| self.wallets.contains(a)) {
            bail!("Watched wallets must not also be copy wallets");
        }
        if !(1..=100).contains(&self.total_cap)
            || !(1..=self.total_cap).contains(&self.per_wallet_cap)
            || !(1..=3600).contains(&self.cooldown_sec)
        {
            bail!("Invalid copy mint limits (total 1–100, per wallet 1–total, cooldown 1–3600s)");
        }
        self.max_value = self.max_value.trim().to_string();
        if self.max_value.len() > 80 {
            bail!("Invalid maximum call value");
        }
        crate::amount::eth_to_wei(&self.max_value)?;
        Ok(())
    }
}

pub struct Candidate {
    pub hash: B256,
    pub contract: Address,
    source: Address,
    input: Bytes,
    value: U256,
    pub quantity: u32,
    recipient_arg: bool,
}

fn field<'a>(obj: &'a Value, key: &str) -> Option<&'a str> {
    obj.get(key)?.as_str()
}

impl Candidate {
    pub fn from_transaction(tx: &Value, cfg: &Config) -> Option<Self> {
        let source: Address = field(tx, "from")?.parse().ok()?;
        let contract: Address = field(tx, "to")?.parse().ok()?;
        if !cfg.watch.contains(&source)
            || cfg.wallets.contains(&source)
            || contract == Address::ZERO
            || cfg.deny.contains(&contract)
            || ((!cfg.allow.is_empty() || !cfg.dry_run) && !cfg.allow.contains(&contract))
        {
            return None;
        }
        let value = U256::from_str_radix(field(tx, "value")?.strip_prefix("0x")?, 16).ok()?;
        if value > crate::amount::eth_to_wei(&cfg.max_value).ok()? {
            return None;
        }
        let raw = field(tx, "input")?;
        if raw.len() > 138 {
            return None;
        }
        let input: Bytes = raw.parse().ok()?;
        let selector = input.get(..4)?;
        let (_, signature) = KNOWN_MINT_SELECTORS.iter().find(|(s, _)| *s == selector)?;
        let (recipient_arg, quantity) = match (*signature, input.len()) {
            ("mint()", 4) => (false, 1),
            ("mint(uint256)" | "publicMint(uint256)", 36) => (
                false,
                u32::try_from(U256::from_be_slice(&input[4..36])).ok()?,
            ),
            ("mint(address)", 36) | ("mint(address,uint256)", 68) => {
                if input[4..16] != [0; 12] || input[16..36] != source.as_slice()[..] {
                    return None;
                }
                let quantity = if input.len() == 68 {
                    u32::try_from(U256::from_be_slice(&input[36..68])).ok()?
                } else {
                    1
                };
                (true, quantity)
            }
            _ => return None,
        };
        if quantity == 0 || quantity > cfg.per_wallet_cap {
            return None;
        }
        Some(Self {
            hash: field(tx, "hash")?.parse().ok()?,
            contract,
            source,
            input,
            value,
            quantity,
            recipient_arg,
        })
    }

    pub fn confirms_mint(&self, receipt: &Value, block_hash: &str) -> bool {
        field(receipt, "status") == Some("0x1")
            && field(receipt, "transactionHash").and_then(|s| s.parse().ok()) == Some(self.hash)
            && field(receipt, "blockHash") == Some(block_hash)
            && crate::forward::collect_mint_ids(receipt, &self.source, Some(&self.contract)).len()
                == self.quantity as usize
    }

    fn intent(&self, chain_id: u64, from: Address) -> TxIntent {
        let mut data = self.input.to_vec();
        if self.recipient_arg {
            data[16..36].copy_from_slice(from.as_slice());
        }
        TxIntent {
            chain_id,
            from,
            to: self.contract,
            value: self.value,
            data: data.into(),
            quantity: self.quantity,
            open_condition: OpenCondition::None,
            provenance: IntentProvenance {
                adapter: "copy-mint".into(),
                source: format!("{:?}", self.hash),
                built_at_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            },
        }
    }
}

pub async fn execute(
    session: &Session,
    rpc: &RpcClient,
    cfg: &Config,
    candidate: &Candidate,
    wallet_indices: &[usize],
    run_id: &str,
) -> Result<Vec<SweepResultRow>> {
    if !session.is_unlocked() {
        bail!("Vault is locked");
    }
    let signers: Vec<_> = wallet_indices
        .iter()
        .filter_map(|&i| cfg.wallets.get(i))
        .filter_map(|address| session.signers.iter().find(|s| s.address() == *address))
        .cloned()
        .collect();
    if signers.is_empty() || signers.len() != wallet_indices.len() {
        bail!("Selected wallets not found in vault");
    }
    let chain_id = cfg.chain_id()?;
    if rpc.chain_id().await? != chain_id {
        bail!("RPC chain differs from the selected network");
    }
    let intents: Vec<_> = signers
        .iter()
        .map(|s| candidate.intent(chain_id, s.address()))
        .collect();
    let rows = if cfg.dry_run {
        strategy::dry_run_intents(&RpcTransport::new(rpc), &intents).await
    } else {
        let mut caps = session.settings.strategy_execution.base_caps()?;
        caps.max_attempts_per_wallet = 1;
        strategy::run_strategy_rpc(
            rpc,
            &signers,
            run_id,
            "copy-mint",
            TxStrategy::Standard,
            caps,
            SimulationPolicy::Required { max_age_ms: 0 },
            intents,
            None,
            session.notify_hub(),
        )
        .await?
    };
    Ok(rows.into_iter().map(SweepResultRow::from).collect())
}
