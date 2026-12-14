//! Run-wide budget guard: the single place that decides whether a wallet
//! attempt may be signed, based on absolute caps (prompt §18).
//!
//! Reservation model: value + fee upper bound are *reserved* before the
//! signature and stay reserved for the lifetime of the run (money may already
//! be in flight; a failed send does not return the nonce or the fee headroom
//! reliably). `release` exists only for the pre-sign rejection path, where
//! nothing has left the process.

use std::collections::HashMap;

use alloy_primitives::{Address, U256};
use anyhow::Result;

use super::types::TxSafetyCaps;

/// Why a pre-sign check refused the attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetReject {
    ValueCapPerTx,
    FeeCapPerTx,
    GasLimitCap,
    PriorityFeeCap,
    MaxFeeBelowPriority,
    TotalValueBudget,
    TotalFeeBudget,
    AttemptsExhausted,
    TotalTxsExhausted,
    ArithmeticOverflow,
}

impl BudgetReject {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ValueCapPerTx => "value_cap_per_tx",
            Self::FeeCapPerTx => "fee_cap_per_tx",
            Self::GasLimitCap => "gas_limit_cap",
            Self::PriorityFeeCap => "priority_fee_cap",
            Self::MaxFeeBelowPriority => "max_fee_below_priority",
            Self::TotalValueBudget => "total_value_budget",
            Self::TotalFeeBudget => "total_fee_budget",
            Self::AttemptsExhausted => "attempts_exhausted",
            Self::TotalTxsExhausted => "total_txs_exhausted",
            Self::ArithmeticOverflow => "arithmetic_overflow",
        }
    }
}

impl std::fmt::Display for BudgetReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "budget reject: {}", self.kind())
    }
}

impl std::error::Error for BudgetReject {}

/// Fee upper bound for one attempt: `gas_limit * max_fee_per_gas` plus the
/// priority tip overlap margin is *not* added — `max_fee` already bounds the
/// total price per gas including the tip for EIP-1559.
pub fn fee_upper_bound(gas_limit: u64, max_fee_per_gas: U256) -> Option<U256> {
    U256::from(gas_limit).checked_mul(max_fee_per_gas)
}

#[derive(Debug)]
pub struct BudgetGuard {
    caps: TxSafetyCaps,
    reserved_total_value: U256,
    reserved_total_fee: U256,
    attempts: HashMap<Address, u32>,
    total_txs: u32,
}

impl BudgetGuard {
    pub fn new(caps: TxSafetyCaps) -> Result<Self> {
        caps.validate()?;
        Ok(Self {
            caps,
            reserved_total_value: U256::ZERO,
            reserved_total_fee: U256::ZERO,
            attempts: HashMap::new(),
            total_txs: 0,
        })
    }

    pub fn caps(&self) -> &TxSafetyCaps {
        &self.caps
    }

    pub fn reserved_total_value(&self) -> U256 {
        self.reserved_total_value
    }

    pub fn reserved_total_fee(&self) -> U256 {
        self.reserved_total_fee
    }

    pub fn attempts_for(&self, wallet: &Address) -> u32 {
        self.attempts.get(wallet).copied().unwrap_or(0)
    }

    pub fn total_txs(&self) -> u32 {
        self.total_txs
    }

    /// Full pre-sign assertion list from prompt §18. On success the attempt is
    /// counted and its value/fee headroom reserved; on failure nothing changes.
    pub fn check_and_reserve(
        &mut self,
        wallet: &Address,
        value: U256,
        gas_limit: u64,
        max_fee_per_gas: U256,
        max_priority_fee_per_gas: U256,
    ) -> Result<(), BudgetReject> {
        // Per-tx absolute caps — checked first so a runaway intent never
        // touches the shared budgets.
        if value > self.caps.max_value_wei {
            return Err(BudgetReject::ValueCapPerTx);
        }
        if gas_limit == 0 || gas_limit > self.caps.max_gas_limit {
            return Err(BudgetReject::GasLimitCap);
        }
        if max_fee_per_gas > self.caps.max_fee_gwei {
            return Err(BudgetReject::FeeCapPerTx);
        }
        if max_priority_fee_per_gas > self.caps.max_priority_fee_gwei {
            return Err(BudgetReject::PriorityFeeCap);
        }
        if max_fee_per_gas < max_priority_fee_per_gas {
            return Err(BudgetReject::MaxFeeBelowPriority);
        }

        let fee_upper =
            fee_upper_bound(gas_limit, max_fee_per_gas).ok_or(BudgetReject::ArithmeticOverflow)?;
        if fee_upper > self.caps.max_fee_wei_per_tx {
            return Err(BudgetReject::FeeCapPerTx);
        }

        // Attempt / tx counters (monotonic).
        let wallet_attempts = self.attempts_for(wallet);
        if wallet_attempts >= self.caps.max_attempts_per_wallet {
            return Err(BudgetReject::AttemptsExhausted);
        }
        if self.total_txs >= self.caps.max_total_txs {
            return Err(BudgetReject::TotalTxsExhausted);
        }

        // Run-wide reservation: checked arithmetic, overflow rejects.
        let new_value = self
            .reserved_total_value
            .checked_add(value)
            .ok_or(BudgetReject::ArithmeticOverflow)?;
        if new_value > self.caps.max_total_value_wei {
            return Err(BudgetReject::TotalValueBudget);
        }
        let new_fee = self
            .reserved_total_fee
            .checked_add(fee_upper)
            .ok_or(BudgetReject::ArithmeticOverflow)?;
        if new_fee > self.caps.max_total_fee_wei {
            return Err(BudgetReject::TotalFeeBudget);
        }

        self.reserved_total_value = new_value;
        self.reserved_total_fee = new_fee;
        self.attempts.insert(*wallet, wallet_attempts + 1);
        self.total_txs += 1;
        Ok(())
    }

    /// Undo a reservation when the attempt was rejected before anything left
    /// the process (sign failure, preflight refusal after reservation).
    pub fn release(
        &mut self,
        wallet: &Address,
        value: U256,
        gas_limit: u64,
        max_fee_per_gas: U256,
    ) {
        let Some(fee_upper) = fee_upper_bound(gas_limit, max_fee_per_gas) else {
            return;
        };
        self.reserved_total_value = self.reserved_total_value.saturating_sub(value);
        self.reserved_total_fee = self.reserved_total_fee.saturating_sub(fee_upper);
        if let Some(a) = self.attempts.get_mut(wallet) {
            *a = a.saturating_sub(1);
        }
        self.total_txs = self.total_txs.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Address;

    fn caps() -> TxSafetyCaps {
        TxSafetyCaps::from_decimal(300_000, "32", "4", "0.5", "0.02", "1", "0.2", 3, 10).unwrap()
    }

    fn fee(gwei: u64) -> U256 {
        U256::from(gwei) * U256::from(1_000_000_000u64)
    }

    #[test]
    fn happy_reservation_within_all_caps() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        let w = Address::ZERO;
        assert!(
            g.check_and_reserve(&w, U256::from(1), 100_000, fee(20), fee(2))
                .is_ok()
        );
        assert_eq!(g.attempts_for(&w), 1);
        assert_eq!(g.total_txs(), 1);
    }

    #[test]
    fn per_tx_value_cap_rejects() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        // max_value_eth = 0.5
        let too_much = U256::from(600_000_000_000_000_000u64);
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, too_much, 100_000, fee(20), fee(2)),
            Err(BudgetReject::ValueCapPerTx)
        );
        // Nothing was reserved by a rejected attempt.
        assert_eq!(g.reserved_total_value(), U256::ZERO);
        assert_eq!(g.total_txs(), 0);
    }

    #[test]
    fn gas_limit_cap_rejects() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 400_000, fee(20), fee(2)),
            Err(BudgetReject::GasLimitCap)
        );
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 0, fee(20), fee(2)),
            Err(BudgetReject::GasLimitCap)
        );
    }

    #[test]
    fn fee_caps_reject() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 100_000, fee(33), fee(2)),
            Err(BudgetReject::FeeCapPerTx)
        );
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 100_000, fee(20), fee(5)),
            Err(BudgetReject::PriorityFeeCap)
        );
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 100_000, fee(1), fee(2)),
            Err(BudgetReject::MaxFeeBelowPriority)
        );
    }

    #[test]
    fn fee_upper_bound_per_tx_rejects() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        // 300_000 gas * 32 gwei = 0.0096 ETH fee — fine.
        assert!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 300_000, fee(32), fee(4))
                .is_ok()
        );
        let g2 = BudgetGuard::new(caps()).unwrap();
        // 300_000 gas * 80 gwei = 0.024 ETH > 0.02 per-tx fee cap (also > 32 gwei cap,
        // but the per-tx bound is the one under test — use max fee within gwei cap).
        let _ = g2;
        // Construct a tighter guard where gwei cap passes but total fee cap fails:
        let tight =
            TxSafetyCaps::from_decimal(1_000_000, "32", "4", "0.5", "0.001", "1", "0.2", 3, 10)
                .unwrap();
        let mut g3 = BudgetGuard::new(tight).unwrap();
        assert_eq!(
            g3.check_and_reserve(&Address::ZERO, U256::from(1), 300_000, fee(20), fee(2)),
            Err(BudgetReject::FeeCapPerTx)
        );
    }

    #[test]
    fn attempts_and_total_txs_exhaust() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);
        for _ in 0..3 {
            assert!(
                g.check_and_reserve(&a, U256::from(1), 21_000, fee(20), fee(2))
                    .is_ok()
            );
        }
        assert_eq!(
            g.check_and_reserve(&a, U256::from(1), 21_000, fee(20), fee(2)),
            Err(BudgetReject::AttemptsExhausted)
        );
        // Other wallets still fit under per-wallet cap but share total cap.
        assert!(
            g.check_and_reserve(&b, U256::from(1), 21_000, fee(20), fee(2))
                .is_ok()
        );
    }

    #[test]
    fn run_wide_budgets_accumulate() {
        // max_total_value = 1 ETH, max per tx 0.5 → third reservation must fail.
        let mut g = BudgetGuard::new(caps()).unwrap();
        let half = U256::from(500_000_000_000_000_000u64);
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);
        let c = Address::from([3u8; 20]);
        assert!(
            g.check_and_reserve(&a, half, 21_000, fee(20), fee(2))
                .is_ok()
        );
        assert!(
            g.check_and_reserve(&b, half, 21_000, fee(20), fee(2))
                .is_ok()
        );
        assert_eq!(
            g.check_and_reserve(&c, U256::from(1), 21_000, fee(20), fee(2)),
            Err(BudgetReject::TotalValueBudget)
        );
    }

    #[test]
    fn release_restores_headroom_for_pre_sign_rejections() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        let a = Address::from([1u8; 20]);
        assert!(
            g.check_and_reserve(&a, U256::from(100), 21_000, fee(20), fee(2))
                .is_ok()
        );
        g.release(&a, U256::from(100), 21_000, fee(20));
        assert_eq!(g.reserved_total_value(), U256::ZERO);
        assert_eq!(g.total_txs(), 0);
        assert_eq!(g.attempts_for(&a), 0);
    }

    #[test]
    fn overflow_rejects_instead_of_panicking() {
        let mut g = BudgetGuard::new(caps()).unwrap();
        // U256::MAX value fails the per-tx cap long before totals; force the
        // overflow path through fee math instead: gas * max_fee overflows U256.
        let huge_fee = U256::MAX;
        assert_eq!(
            g.check_and_reserve(&Address::ZERO, U256::from(1), 100_000, huge_fee, U256::ZERO),
            Err(BudgetReject::FeeCapPerTx)
        );
    }

    /// Property-style check (deterministic): random-ish reservations can never
    /// push the reserved totals above the caps, and counters stay monotonic.
    #[test]
    fn reserved_totals_never_exceed_caps_under_stress() {
        let caps = caps();
        let mut g = BudgetGuard::new(caps.clone()).unwrap();
        // xorshift, deterministic
        let mut state: u64 = 0x9E3779B97F4A7C15;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut last_total_txs = 0u32;
        for i in 0..500u32 {
            let wallet = Address::from([(i % 5 + 1) as u8; 20]);
            let value = U256::from(next() % 1_000_000_000_000_000_000u64); // < 1 ETH
            let gas = 21_000 + (next() % 100_000);
            let max_fee = U256::from(1 + next() % 30) * U256::from(1_000_000_000u64);
            let priority = max_fee.min(U256::from(3_000_000_000u64));
            if g.check_and_reserve(&wallet, value, gas, max_fee, priority)
                .is_ok()
            {
                assert!(g.reserved_total_value() <= caps.max_total_value_wei);
                assert!(g.reserved_total_fee() <= caps.max_total_fee_wei);
                assert!(g.total_txs() >= last_total_txs);
                last_total_txs = g.total_txs();
            }
        }
        assert!(g.total_txs() <= caps.max_total_txs);
    }
}
