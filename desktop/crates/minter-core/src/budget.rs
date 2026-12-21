//! Per-run execution gas reservations. A timeout does not prove non-delivery.
//! Keep reservations until the run ends and charge only the largest replacement
//! for each (wallet, nonce). A new nonce always needs a fresh reservation.
use alloy_primitives::{Address, U256};
use anyhow::{ensure, Context, Result};
use std::{collections::HashMap, sync::Mutex};

#[derive(Debug, Default)]
struct Reservations {
    nonce: HashMap<(Address, u64), U256>,
    wallet: HashMap<Address, U256>,
    total: U256,
    reverted: U256,
    unpriced: usize,
}

#[derive(Debug)]
pub(crate) struct GasBudget {
    wallet_limit: U256,
    run_limit: U256,
    state: Mutex<Reservations>,
}

impl GasBudget {
    pub fn new(env: &HashMap<String, String>) -> Result<Self> {
        let limit = |key: &str, default: u64| -> Result<U256> {
            let raw = env.get(key).cloned().or_else(|| std::env::var(key).ok());
            let Some(raw) = raw else {
                return Ok(U256::from(default));
            };
            let value =
                U256::from_str_radix(raw.trim(), 10).with_context(|| format!("invalid {key}"))?;
            ensure!(value > U256::ZERO, "{key} must be positive");
            Ok(value)
        };
        Ok(Self {
            wallet_limit: limit("MINTER_WALLET_GAS_WEI", 20_000_000_000_000_000)?,
            run_limit: limit("MINTER_RUN_GAS_WEI", 200_000_000_000_000_000)?,
            state: Mutex::default(),
        })
    }

    pub fn record_revert(&self, gas: u64, receipt: &serde_json::Value) {
        let price = receipt["effectiveGasPrice"]
            .as_str()
            .and_then(|v| v.strip_prefix("0x"))
            .and_then(|v| U256::from_str_radix(v, 16).ok());
        if let Ok(mut state) = self.state.lock() {
            if let Some(p) = price.filter(|_| gas > 0) {
                state.reverted = state
                    .reverted
                    .saturating_add(p.saturating_mul(U256::from(gas)));
            } else {
                state.unpriced += 1;
            }
        }
    }

    pub fn report(&self) -> Option<String> {
        let s = self.state.lock().ok()?;
        (s.reverted > U256::ZERO || s.unpriced > 0).then(|| {
            format!(
                "Reverted execution gas: {} wei recorded, {} receipts without price or gas usage",
                s.reverted, s.unpriced
            )
        })
    }

    pub fn reserve(&self, addr: Address, nonce: u64, gas: u64, fee: U256) -> Result<()> {
        let cost = fee
            .checked_mul(U256::from(gas))
            .context("gas cost overflow")?;
        let mut s = self
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("gas budget unavailable"))?;
        let key = (addr, nonce);
        let old = s.nonce.get(&key).copied().unwrap_or_default();
        if cost <= old {
            return Ok(());
        }
        let extra = cost - old;
        let wallet = s.wallet.get(&addr).copied().unwrap_or_default();
        ensure!(
            extra <= self.wallet_limit - wallet,
            "wallet gas budget exceeded ({} wei)",
            self.wallet_limit
        );
        ensure!(
            extra <= self.run_limit - s.total,
            "run gas budget exceeded ({} wei)",
            self.run_limit
        );
        s.total += extra;
        s.wallet.insert(addr, wallet + extra);
        s.nonce.insert(key, cost);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reservations_cover_replacements_and_new_nonces() {
        let b = GasBudget::new(&HashMap::from([
            ("MINTER_WALLET_GAS_WEI".into(), "10".into()),
            ("MINTER_RUN_GAS_WEI".into(), "15".into()),
        ]))
        .unwrap();
        let a = Address::ZERO;
        let c = Address::repeat_byte(1);
        let reserve = |addr, nonce, n: u64| b.reserve(addr, nonce, n, U256::from(1));
        reserve(a, 0, 7).unwrap();
        reserve(a, 0, 9).unwrap();
        reserve(a, 0, 4).unwrap();
        assert!(reserve(a, 1, 2).is_err());
        reserve(a, 1, 1).unwrap();
        assert!(reserve(c, 0, 6).is_err());
        reserve(c, 0, 5).unwrap();
        assert!(b.reserve(c, 0, 2, U256::MAX).is_err());
    }
    #[test]
    fn concurrent_workers_share_one_limit() {
        let b = GasBudget::new(&HashMap::from([
            ("MINTER_WALLET_GAS_WEI".into(), "10".into()),
            ("MINTER_RUN_GAS_WEI".into(), "10".into()),
        ]))
        .unwrap();
        std::thread::scope(|s| {
            let jobs: Vec<_> = (1u8..=8)
                .map(|i| {
                    let b = &b;
                    s.spawn(move || {
                        b.reserve(Address::repeat_byte(i), 0, 6, U256::from(1))
                            .is_ok()
                    })
                })
                .collect();
            assert_eq!(
                jobs.into_iter()
                    .map(|j| j.join().unwrap())
                    .filter(|ok| *ok)
                    .count(),
                1
            );
        });
    }
}

#[test]
fn receipt_cost_counts_only_known_prices() {
    let b = GasBudget::new(&HashMap::from([
        ("MINTER_WALLET_GAS_WEI".into(), "10".into()),
        ("MINTER_RUN_GAS_WEI".into(), "15".into()),
    ]))
    .unwrap();
    b.record_revert(100, &serde_json::json!({"effectiveGasPrice":"0x2"}));
    b.record_revert(10, &serde_json::json!({}));
    assert!(b.report().unwrap().contains("200 wei recorded, 1 receipts"));
}
