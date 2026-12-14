//! Strategy-facing types: user-selectable strategies, absolute safety caps,
//! per-wallet transaction intents, simulation policy and run/wallet states.
//!
//! Units: everything monetary is integer wei (`U256`). Gwei-denominated caps
//! keep their prompt-facing names but hold wei internally; build them with
//! [`TxSafetyCaps::from_gwei_decimal`], which parses decimal strings without
//! ever going through `f64`.

use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, U256};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::amount;

// ---------------------------------------------------------------------------
// Hard code-level ceilings
//
// Config can only lower these, never raise them (prompt §9/§11). They exist so
// a runaway config file cannot turn a bounded strategy into an unbounded one.
// ---------------------------------------------------------------------------

pub const MIN_POLL_MS: u64 = 50;
pub const MAX_POLL_MS: u64 = 60_000;
pub const HARD_MAX_ATTEMPTS_PER_WALLET: u32 = 64;
pub const HARD_MAX_TOTAL_TXS: u32 = 512;
/// Mainnet spam needs an explicit override AND shrinks to these much smaller
/// ceilings (prompt §9: "намного меньшие caps").
pub const HARD_MAINNET_SPAM_ATTEMPTS: u32 = 8;
pub const HARD_MAINNET_SPAM_TOTAL_TXS: u32 = 32;
pub const HARD_MAX_FLASHBOTS_BLOCKS: u64 = 24;
pub const MIN_FLASHBOTS_RESUBMIT_MS: u64 = 200;
pub const MAX_PRE_SIGN_LEAD_SEC: u64 = 600;
pub const MAX_EARLY_BROADCAST_MS: u64 = 2_000;
/// Engine-level hard wall for a spam run: guarantees termination even when
/// every other stop condition fails to trigger.
pub const HARD_SPAM_MAX_DURATION_SEC: u64 = 1_800;
pub const ETHEREUM_MAINNET_CHAIN_ID: u64 = 1;
pub const GWEI_DECIMALS: u32 = 9;
pub const ETH_DECIMALS: u32 = 18;

// ---------------------------------------------------------------------------
// TxStrategy
// ---------------------------------------------------------------------------

/// One logical transaction strategy. `Standard` is the plain
/// build → simulate → sign → fanout → receipt path; the others layer timing
/// and repetition policy on top of the same engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
pub enum TxStrategy {
    Standard,
    Monitor {
        poll_ms: u64,
        max_wait_sec: u64,
    },
    Spam {
        pre_start_sec: u64,
        delay_ms: u64,
        max_attempts_per_wallet: u32,
        max_total_txs: u32,
        /// Explicit opt-in for Ethereum mainnet spam. `None`/`false` refuses
        /// mainnet up front (prompt §9). Does NOT unlock the big ceilings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mainnet_override: Option<bool>,
    },
    Scheduled {
        /// Wall-clock target, unix seconds.
        at: i64,
        pre_sign_lead_sec: u64,
        early_broadcast_ms: u64,
    },
    Flashbots {
        max_blocks: u64,
        resubmit_ms: u64,
        simulate_first: bool,
    },
}

impl TxStrategy {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Monitor { .. } => "monitor",
            Self::Spam { .. } => "spam",
            Self::Scheduled { .. } => "scheduled",
            Self::Flashbots { .. } => "flashbots",
        }
    }

    /// Validate against the hard ceilings. Invalid values are an error, never
    /// a silent clamp (prompt §6: monetary caps must fail validation).
    pub fn validate(&self) -> Result<()> {
        match *self {
            Self::Standard => Ok(()),
            Self::Monitor {
                poll_ms,
                max_wait_sec,
            } => {
                if !(MIN_POLL_MS..=MAX_POLL_MS).contains(&poll_ms) {
                    bail!("monitor poll_ms {poll_ms} outside {MIN_POLL_MS}..={MAX_POLL_MS}");
                }
                if max_wait_sec == 0 {
                    bail!(
                        "monitor max_wait_sec must be > 0 (explicit 'until Stop' is not modeled here)"
                    );
                }
                Ok(())
            }
            Self::Spam {
                pre_start_sec,
                delay_ms,
                max_attempts_per_wallet,
                max_total_txs,
                mainnet_override,
            } => {
                // MNTD semantics (0 = unlimited) are deliberately NOT ported:
                // here 0 means disabled/invalid (prompt §9).
                if max_attempts_per_wallet == 0 {
                    bail!(
                        "spam max_attempts_per_wallet must be > 0 (0 is disabled, not unlimited)"
                    );
                }
                if max_total_txs == 0 {
                    bail!("spam max_total_txs must be > 0 (0 is disabled, not unlimited)");
                }
                if max_attempts_per_wallet > HARD_MAX_ATTEMPTS_PER_WALLET {
                    bail!(
                        "spam max_attempts_per_wallet {max_attempts_per_wallet} above hard ceiling {HARD_MAX_ATTEMPTS_PER_WALLET}"
                    );
                }
                if max_total_txs > HARD_MAX_TOTAL_TXS {
                    bail!(
                        "spam max_total_txs {max_total_txs} above hard ceiling {HARD_MAX_TOTAL_TXS}"
                    );
                }
                if mainnet_override == Some(true) {
                    if max_attempts_per_wallet > HARD_MAINNET_SPAM_ATTEMPTS {
                        bail!(
                            "mainnet spam max_attempts_per_wallet capped at {HARD_MAINNET_SPAM_ATTEMPTS}"
                        );
                    }
                    if max_total_txs > HARD_MAINNET_SPAM_TOTAL_TXS {
                        bail!("mainnet spam max_total_txs capped at {HARD_MAINNET_SPAM_TOTAL_TXS}");
                    }
                }
                if delay_ms == 0 && max_attempts_per_wallet > 1 {
                    bail!("spam delay_ms 0 with more than one allowed attempt is a retry storm");
                }
                if pre_start_sec > MAX_PRE_SIGN_LEAD_SEC {
                    bail!("spam pre_start_sec {pre_start_sec} above {MAX_PRE_SIGN_LEAD_SEC}");
                }
                Ok(())
            }
            Self::Scheduled {
                at,
                pre_sign_lead_sec,
                early_broadcast_ms,
            } => {
                if at == 0 {
                    bail!("scheduled 'at' must be a nonzero unix timestamp");
                }
                if pre_sign_lead_sec == 0 || pre_sign_lead_sec > MAX_PRE_SIGN_LEAD_SEC {
                    bail!(
                        "scheduled pre_sign_lead_sec {pre_sign_lead_sec} outside 1..={MAX_PRE_SIGN_LEAD_SEC}"
                    );
                }
                if early_broadcast_ms > MAX_EARLY_BROADCAST_MS {
                    bail!(
                        "scheduled early_broadcast_ms {early_broadcast_ms} above safe window {MAX_EARLY_BROADCAST_MS}"
                    );
                }
                Ok(())
            }
            Self::Flashbots {
                max_blocks,
                resubmit_ms,
                ..
            } => {
                if max_blocks == 0 || max_blocks > HARD_MAX_FLASHBOTS_BLOCKS {
                    bail!(
                        "flashbots max_blocks {max_blocks} outside 1..={HARD_MAX_FLASHBOTS_BLOCKS}"
                    );
                }
                if resubmit_ms < MIN_FLASHBOTS_RESUBMIT_MS {
                    bail!("flashbots resubmit_ms {resubmit_ms} below {MIN_FLASHBOTS_RESUBMIT_MS}");
                }
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TxSafetyCaps
// ---------------------------------------------------------------------------

/// Absolute money/path caps enforced before every signature (prompt §18).
///
/// The `gwei`-named fields carry wei internally (1 gwei = 1e9 wei); the names
/// follow the prompt's settings schema so the eventual settings DTO maps 1:1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxSafetyCaps {
    pub max_gas_limit: u64,
    /// Cap for `max_fee_per_gas`, stored as wei.
    pub max_fee_gwei: U256,
    /// Cap for `max_priority_fee_per_gas`, stored as wei.
    pub max_priority_fee_gwei: U256,
    pub max_value_wei: U256,
    pub max_fee_wei_per_tx: U256,
    pub max_total_value_wei: U256,
    pub max_total_fee_wei: U256,
    pub max_attempts_per_wallet: u32,
    pub max_total_txs: u32,
}

impl TxSafetyCaps {
    /// Build caps from decimal strings exactly as a settings DTO would supply
    /// them. `*_eth` use 18 decimals, `*_gwei` use 9. No `f64` anywhere.
    #[allow(clippy::too_many_arguments)]
    pub fn from_decimal(
        max_gas_limit: u64,
        max_fee_gwei: &str,
        max_priority_fee_gwei: &str,
        max_value_eth: &str,
        max_fee_eth_per_tx: &str,
        max_total_value_eth: &str,
        max_total_fee_eth: &str,
        max_attempts_per_wallet: u32,
        max_total_txs: u32,
    ) -> Result<Self> {
        let caps = Self {
            max_gas_limit,
            max_fee_gwei: amount::decimal_to_units(max_fee_gwei, GWEI_DECIMALS)?,
            max_priority_fee_gwei: amount::decimal_to_units(max_priority_fee_gwei, GWEI_DECIMALS)?,
            max_value_wei: amount::decimal_to_units(max_value_eth, ETH_DECIMALS)?,
            max_fee_wei_per_tx: amount::decimal_to_units(max_fee_eth_per_tx, ETH_DECIMALS)?,
            max_total_value_wei: amount::decimal_to_units(max_total_value_eth, ETH_DECIMALS)?,
            max_total_fee_wei: amount::decimal_to_units(max_total_fee_eth, ETH_DECIMALS)?,
            max_attempts_per_wallet,
            max_total_txs,
        };
        caps.validate()?;
        Ok(caps)
    }

    /// Every monetary cap must be nonzero: a zero cap rejects everything, an
    /// absent cap is a configuration error, and `inf` is not representable.
    pub fn validate(&self) -> Result<()> {
        if self.max_gas_limit == 0 {
            bail!("caps: max_gas_limit must be > 0");
        }
        if self.max_fee_gwei.is_zero() {
            bail!("caps: max_fee_gwei must be > 0");
        }
        if self.max_priority_fee_gwei.is_zero() {
            bail!("caps: max_priority_fee_gwei must be > 0");
        }
        if self.max_value_wei.is_zero() {
            bail!("caps: max_value_wei must be > 0");
        }
        if self.max_fee_wei_per_tx.is_zero() {
            bail!("caps: max_fee_wei_per_tx must be > 0");
        }
        if self.max_total_value_wei.is_zero() {
            bail!("caps: max_total_value_wei must be > 0");
        }
        if self.max_total_fee_wei.is_zero() {
            bail!("caps: max_total_fee_wei must be > 0");
        }
        if self.max_attempts_per_wallet == 0
            || self.max_attempts_per_wallet > HARD_MAX_ATTEMPTS_PER_WALLET
        {
            bail!(
                "caps: max_attempts_per_wallet {0} outside 1..={HARD_MAX_ATTEMPTS_PER_WALLET}",
                self.max_attempts_per_wallet
            );
        }
        if self.max_total_txs == 0 || self.max_total_txs > HARD_MAX_TOTAL_TXS {
            bail!(
                "caps: max_total_txs {0} outside 1..={HARD_MAX_TOTAL_TXS}",
                self.max_total_txs
            );
        }
        if self.max_priority_fee_gwei > self.max_fee_gwei {
            bail!("caps: priority fee cap above max fee cap");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// TxIntent
// ---------------------------------------------------------------------------

/// How the engine learns "the drop is open" for monitor/spam strategies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OpenCondition {
    /// Always fire (standard flow).
    None,
    /// Open at this wall-clock unix second (monotonic waits are derived).
    WallClock { at_unix: i64 },
    /// Adapter-specific probe key, resolved by the engine's [`OpenProbe`].
    Probe { id: String },
}

/// Where an intent came from — every intent must be explainable (prompt §15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntentProvenance {
    /// Adapter that built this intent, e.g. "opensea", "raw".
    pub adapter: String,
    /// Human-readable source, e.g. "phase calldata builder".
    pub source: String,
    pub built_at_ms: u64,
}

/// Immutable per-wallet execution intent. Built by an adapter, consumed by the
/// engine; the engine never rewrites `to`, `value` or `data`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxIntent {
    pub chain_id: u64,
    pub from: Address,
    pub to: Address,
    pub value: U256,
    pub data: Bytes,
    /// Mint quantity metadata (the adapter already folded it into `data`).
    pub quantity: u32,
    pub open_condition: OpenCondition,
    pub provenance: IntentProvenance,
}

// ---------------------------------------------------------------------------
// Simulation
// ---------------------------------------------------------------------------

/// Preflight/simulation policy. This is a technical check, NOT a user-facing
/// dry-run: even `Required` ends in a live send when it passes (prompt §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SimulationPolicy {
    Off,
    Required { max_age_ms: u64 },
    BestEffort { max_age_ms: u64 },
}

/// Sanitized revert description: selector hex + length only, never the full
/// revert payload (prompt §8: record selector/data safely).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedRevert {
    pub selector_hex: Option<String>,
    pub raw_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SimulationResult {
    pub ok: bool,
    pub block_number: Option<u64>,
    pub revert: Option<DecodedRevert>,
    pub gas_estimate: Option<u64>,
    pub observed_at_ms: u64,
}

// ---------------------------------------------------------------------------
// Run / wallet states (prompt §7)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    Created,
    Validating,
    Preparing,
    Armed,
    Waiting,
    Firing,
    Confirming,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalletTxState {
    Pending,
    Prepared,
    Simulated,
    Signed,
    Broadcast,
    RejectedBeforeSign,
    ConfirmedSuccess,
    ConfirmedRevert,
    Dropped,
    Replaced,
    Unknown,
}

impl WalletTxState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::ConfirmedSuccess
                | Self::ConfirmedRevert
                | Self::RejectedBeforeSign
                | Self::Dropped
                | Self::Replaced
        )
    }
}

// ---------------------------------------------------------------------------
// Error classification (prompt §8 error policy)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Terminal for the wallet: no retry (insufficient funds, sale closed,
    /// sold out, invalid proof).
    TerminalWallet,
    /// Transport/RPC transient: bounded retry/fanout within the deadline.
    Transient,
    /// Underpriced / replacement too low: one policy-controlled bump.
    Underpriced,
    /// HTTP/rpc 429: honor cooldown, no retry storm.
    RateLimited,
    /// Revert we could not classify.
    UnknownRevert,
    Cancelled,
}

/// Classify a (sanitized) error message into the engine's retry policy.
/// Message text is matched on lowercase substrings, same as `rpc.rs`.
pub fn classify_error(msg: &str) -> ErrorKind {
    let m = msg.to_ascii_lowercase();
    if crate::safety_policy::is_rate_limit_error(&m) {
        return ErrorKind::RateLimited;
    }
    if m.contains("insufficient funds")
        || m.contains("sale not active")
        || m.contains("sale closed")
        || m.contains("sold out")
        || m.contains("minted out")
        || m.contains("not eligible")
        || m.contains("invalid proof")
        || m.contains("allowlist")
    {
        return ErrorKind::TerminalWallet;
    }
    if m.contains("underpriced") || m.contains("replacement transaction") {
        return ErrorKind::Underpriced;
    }
    if m.contains("revert") || m.contains("execution reverted") {
        return ErrorKind::UnknownRevert;
    }
    ErrorKind::Transient
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategy_serde_is_camel_cased_and_tagged() {
        let s = TxStrategy::Monitor {
            poll_ms: 250,
            max_wait_sec: 60,
        };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(j, r#"{"kind":"monitor","pollMs":250,"maxWaitSec":60}"#);
        let back: TxStrategy = serde_json::from_str(&j).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn spam_mainnet_override_defaults_to_absent() {
        let j = r#"{"kind":"spam","preStartSec":10,"delayMs":500,"maxAttemptsPerWallet":3,"maxTotalTxs":9}"#;
        let s: TxStrategy = serde_json::from_str(j).unwrap();
        assert_eq!(
            s,
            TxStrategy::Spam {
                pre_start_sec: 10,
                delay_ms: 500,
                max_attempts_per_wallet: 3,
                max_total_txs: 9,
                mainnet_override: None
            }
        );
    }

    #[test]
    fn zero_spam_caps_are_invalid_not_unlimited() {
        let s = TxStrategy::Spam {
            pre_start_sec: 0,
            delay_ms: 100,
            max_attempts_per_wallet: 0,
            max_total_txs: 5,
            mainnet_override: None,
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn spam_hard_ceilings_enforced() {
        let s = TxStrategy::Spam {
            pre_start_sec: 0,
            delay_ms: 100,
            max_attempts_per_wallet: HARD_MAX_ATTEMPTS_PER_WALLET + 1,
            max_total_txs: 5,
            mainnet_override: None,
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn mainnet_spam_caps_shrink() {
        let ok = TxStrategy::Spam {
            pre_start_sec: 0,
            delay_ms: 100,
            max_attempts_per_wallet: 8,
            max_total_txs: 32,
            mainnet_override: Some(true),
        };
        assert!(ok.validate().is_ok());
        let too_hot = TxStrategy::Spam {
            pre_start_sec: 0,
            delay_ms: 100,
            max_attempts_per_wallet: 9,
            max_total_txs: 32,
            mainnet_override: Some(true),
        };
        assert!(too_hot.validate().is_err());
    }

    #[test]
    fn monitor_poll_bounds() {
        let bad = TxStrategy::Monitor {
            poll_ms: 10,
            max_wait_sec: 1,
        };
        assert!(bad.validate().is_err());
        let good = TxStrategy::Monitor {
            poll_ms: 250,
            max_wait_sec: 1,
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn flashbots_bounds() {
        let bad = TxStrategy::Flashbots {
            max_blocks: 1,
            resubmit_ms: 100,
            simulate_first: true,
        };
        assert!(bad.validate().is_err());
        let good = TxStrategy::Flashbots {
            max_blocks: 5,
            resubmit_ms: 200,
            simulate_first: true,
        };
        assert!(good.validate().is_ok());
    }

    #[test]
    fn caps_from_decimal_parse_without_f64() {
        let caps = TxSafetyCaps::from_decimal(300_000, "32", "4", "0.5", "0.02", "2", "0.5", 3, 32)
            .unwrap();
        assert_eq!(caps.max_fee_gwei, U256::from(32_000_000_000u64));
        assert_eq!(caps.max_value_wei, U256::from(500_000_000_000_000_000u64));
    }

    #[test]
    fn caps_zero_money_is_invalid() {
        assert!(
            TxSafetyCaps::from_decimal(300_000, "0", "4", "0.5", "0.02", "2", "0.5", 3, 32)
                .is_err()
        );
    }

    #[test]
    fn caps_attempts_ceiling() {
        assert!(
            TxSafetyCaps::from_decimal(300_000, "32", "4", "0.5", "0.02", "2", "0.5", 999, 32)
                .is_err()
        );
    }

    #[test]
    fn error_classification_matches_policy() {
        assert_eq!(
            classify_error("execution reverted: SOLD OUT"),
            ErrorKind::TerminalWallet
        );
        assert_eq!(
            classify_error("insufficient funds for gas * price + value"),
            ErrorKind::TerminalWallet
        );
        assert_eq!(
            classify_error("429 Too Many Requests"),
            ErrorKind::RateLimited
        );
        assert_eq!(
            classify_error("replacement transaction underpriced"),
            ErrorKind::Underpriced
        );
        assert_eq!(
            classify_error("connection reset by peer"),
            ErrorKind::Transient
        );
        assert_eq!(
            classify_error("revert: UnknownCustomError()"),
            ErrorKind::UnknownRevert
        );
    }
}
