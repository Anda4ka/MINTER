//! Strategy layer (MNTD port, phases 1–2): a single engine that drives
//! standard / monitor / spam / scheduled strategies over [`TxIntent`]s with
//! absolute [`TxSafetyCaps`], a shared run ledger and a typed event bus, plus
//! the Flashbots bundle strategy on the same types (prompt §5).
//!
//! Production wiring status: the module is exercised by its own test suite
//! and is NOT yet routed from any HTTP command — adapters move onto it one at
//! a time after parity acceptance (prompt §20: migration without big bang).
//!
//! Cancellation, busy-guard and receipt semantics of the existing paths are
//! untouched.

pub mod budget;
pub mod bundle;
pub mod engine;
pub mod events;
pub mod types;
pub mod wiring;

pub use budget::{BudgetGuard, BudgetReject};
pub use bundle::{
    BundleTransport, FlashbotsRunOutcome, FlashbotsTransport, FlashbotsWalletOutcome,
    run_flashbots, run_flashbots_with_receipt_deadline,
};
pub use engine::{
    NoProbe, NonceCoordinator, OpenProbe, OpenState, RpcTransport, RunOutcome, StrategyEngine,
    TxTransport, WalletOutcome, WalletSource,
};
pub use events::{EventBus, LedgerEntry, RunLedger, TxEvent};
pub use types::{
    ErrorKind, IntentProvenance, OpenCondition, RunState, SimulationPolicy, TxIntent, TxSafetyCaps,
    TxStrategy, WalletTxState, classify_error,
};
pub use wiring::{
    ExecutionEngine, RunCapsOverride, StrategyExecutionSettings, dry_run_intents, effective_caps,
    opensea_intent, raw_intents, raw_wallet_calldata, run_strategy_flashbots, run_strategy_rpc,
    wallet_outcome_to_mint_result,
};
