//! Shared application state and the money-path run slot.
//!
//! Ported from `minter-desktop/src-tauri/src/lib.rs` (see PORTED_FROM.md). The
//! concurrency invariants here are all previously-fixed incidents — read the
//! doc comments before changing any of them.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use minter_core::api::Session;
use minter_core::progress::{sanitize_log_text, MintEvent};
use parking_lot::Mutex;

use crate::host::Host;

/// Money-path run state as a single atomic, so "is a run active?" and "does it
/// observe the cancel token?" can never be observed out of sync.
///
/// Two separate `AtomicBool`s were set in sequence, so `cancel_mint` could see
/// `running == true` with `cancellable == false` and tell the operator a
/// cancellable live run could not be stopped.
pub mod run_state {
    pub const IDLE: u8 = 0;
    pub const RUNNING: u8 = 1;
    pub const RUNNING_CANCELLABLE: u8 = 2;
}

/// What occupies the money-path slot. The UI reads it to tell a mint
/// (adoptable, stoppable) from an OS buy or a Flip spend (seconds-long, not
/// stoppable).
pub mod run_kind {
    pub const MINT: &str = "mint";
    pub const SCATTER: &str = "scatter";
    pub const RAW: &str = "raw";
    pub const BUY: &str = "buy";
    pub const FLIP: &str = "flip";
}

/// Identity of the run in flight, so a page that did not start it can adopt it.
#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunLabel {
    /// The UI's task id. `None` for runs with no task card behind them —
    /// raw mint, for instance.
    pub task_id: Option<String>,
    pub task_name: Option<String>,
    pub slug: Option<String>,
    pub dry_run: bool,
    pub started_at: u64,
    /// Run kind from [`run_kind`]. Empty (legacy) reads as a mint.
    pub kind: String,
}

const MINT_SNAPSHOT_LIMIT: usize = 5;
const MINT_LOG_LIMIT: usize = 200;

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MintRunSnapshot {
    pub run_id: u64,
    pub running: bool,
    pub cancellable: bool,
    pub revision: u64,
    #[serde(flatten)]
    pub label: RunLabel,
    chain: Option<String>,
    stage: String,
    phase_label: Option<String>,
    message: Option<String>,
    finished_at: Option<u64>,
    wallets: HashMap<String, MintWalletSnapshot>,
    logs: VecDeque<MintEvent>,
    summary: Option<serde_json::Value>,
    error: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MintWalletSnapshot {
    address: String,
    status: Option<String>,
    tx_hash: Option<String>,
    detail: Option<String>,
    error: Option<String>,
    updated_at: u64,
}

impl MintRunSnapshot {
    pub fn record(&mut self, event: &MintEvent) {
        self.revision += 1;
        if event.chain.is_some() {
            self.chain.clone_from(&event.chain);
        }
        if let Some(phase) = &event.phase {
            self.stage.clone_from(phase);
            self.phase_label.clone_from(&event.phase_label);
        }
        if let Some(message) = &event.message {
            self.message = Some(message.clone());
            if event.phase.is_none() {
                let lower = message.to_ascii_lowercase();
                let stage =
                    if lower.contains("waiting for phase") || lower.contains("until phase open") {
                        Some("wait")
                    } else if lower.contains("phase open")
                        || lower.contains("send ok")
                        || lower.contains("sent t+")
                    {
                        Some("fire")
                    } else if lower.contains("done:") {
                        Some("done")
                    } else if lower.contains("confirmed") {
                        Some("confirm")
                    } else {
                        None
                    };
                if let Some(stage) = stage {
                    self.stage = stage.into();
                    self.phase_label = Some(message.clone());
                }
            }
        }
        if event.phase.is_some() || event.message.is_some() {
            if self.logs.len() == MINT_LOG_LIMIT {
                self.logs.pop_front();
            }
            self.logs.push_back(event.clone());
        }
        if let Some(address) = &event.address {
            let wallet = self
                .wallets
                .entry(address.to_ascii_lowercase())
                .or_default();
            wallet.address.clone_from(address);
            if event.status.is_some() {
                wallet.status.clone_from(&event.status);
            }
            if event.tx_hash.is_some() {
                wallet.tx_hash.clone_from(&event.tx_hash);
            }
            if event.detail.is_some() {
                wallet.detail.clone_from(&event.detail);
            }
            if event.error.is_some() {
                wallet.error.clone_from(&event.error);
            }
            wallet.updated_at = now_unix();
        }
    }
}

pub struct MintSnapshotGuard<'a> {
    state: &'a AppState,
    run_id: u64,
}

impl<'a> MintSnapshotGuard<'a> {
    pub fn start(
        state: &'a AppState,
        busy: &MintBusyGuard,
        label: RunLabel,
        chain: Option<String>,
    ) -> Self {
        let run_id = busy.run_id();
        let mut snapshots = state.mint_snapshots.lock();
        if snapshots.len() == MINT_SNAPSHOT_LIMIT {
            snapshots.pop_front();
        }
        snapshots.push_back(MintRunSnapshot {
            run_id,
            running: true,
            cancellable: state.run_state.load(Ordering::SeqCst) == run_state::RUNNING_CANCELLABLE,
            revision: 0,
            label: label.clone(),
            chain,
            stage: "prep".into(),
            phase_label: None,
            message: None,
            finished_at: None,
            wallets: HashMap::new(),
            logs: VecDeque::new(),
            summary: None,
            error: None,
        });
        *state.run_label.lock() = Some(label);
        Self { state, run_id }
    }

    pub fn finish<T: serde::Serialize>(&self, result: &Result<T, String>) {
        self.finish_with(match result {
            Ok(summary) => serde_json::to_value(summary).map_err(|err| err.to_string()),
            Err(err) => Err(err.clone()),
        });
    }

    fn finish_with(&self, result: Result<serde_json::Value, String>) {
        let mut snapshots = self.state.mint_snapshots.lock();
        let Some(snapshot) = snapshots
            .back_mut()
            .filter(|s| s.run_id == self.run_id && s.running)
        else {
            return;
        };
        snapshot.running = false;
        snapshot.cancellable = false;
        snapshot.finished_at = Some(now_unix());
        let (stage, label) = match result {
            Ok(summary) => {
                snapshot.summary = Some(summary);
                ("done", None)
            }
            Err(error) => {
                let error = sanitize_log_text(&error);
                snapshot.error = Some(error.clone());
                snapshot.message = Some(error.clone());
                ("error", Some(error))
            }
        };
        snapshot.stage = stage.into();
        snapshot.phase_label = label;
    }
}

impl Drop for MintSnapshotGuard<'_> {
    fn drop(&mut self) {
        self.finish_with(Err("Mint run interrupted".into()));
        *self.state.run_label.lock() = None;
    }
}

#[cfg(test)]
mod mint_snapshot_tests {
    use super::*;

    #[test]
    fn snapshots_keep_latest_wallet_fields_and_bound_recent_logs_and_runs() {
        let state = AppState::new(Arc::new(crate::host::NullHost), std::env::temp_dir());
        for _ in 0..=MINT_SNAPSHOT_LIMIT {
            let busy = MintBusyGuard::try_acquire(&state.run_state, &state.run_id).unwrap();
            let _run = MintSnapshotGuard::start(&state, &busy, RunLabel::default(), None);
            let mut snapshots = state.mint_snapshots.lock();
            let snapshot = snapshots.back_mut().unwrap();
            snapshot.record(&MintEvent::chain(8453));
            assert_eq!(snapshot.chain.as_deref(), Some("8453"));
            assert!(snapshot.logs.is_empty());
            for i in 0..=MINT_LOG_LIMIT {
                snapshot.record(&MintEvent::message(i.to_string()));
            }
            let mut event = MintEvent::phase("fire", "Sending");
            snapshot.record(&event);
            event.phase = None;
            event.phase_label = None;
            event.address = Some("0xAB".into());
            event.status = Some("SENT".into());
            event.tx_hash = Some("0x123".into());
            snapshot.record(&event);
            event.address = Some("0xab".into());
            event.status = Some("CONFIRMED".into());
            event.tx_hash = None;
            snapshot.record(&event);
            assert_eq!(snapshot.stage, "fire");
            assert_eq!(snapshot.wallets.len(), 1);
            assert_eq!(snapshot.wallets["0xab"].tx_hash.as_deref(), Some("0x123"));
            assert_eq!(
                snapshot.wallets["0xab"].status.as_deref(),
                Some("CONFIRMED")
            );
            assert_eq!(snapshot.logs.len(), MINT_LOG_LIMIT);
            assert_eq!(snapshot.logs[0].message.as_deref(), Some("2"));
        }
        let snapshots = state.mint_snapshots.lock();
        assert_eq!(snapshots.len(), MINT_SNAPSHOT_LIMIT);
        assert_eq!(snapshots[0].run_id, 2);
        assert!(!snapshots[0].running);
        assert!(snapshots[0].finished_at.is_some());
    }
}

/// RAII guard for the money-path busy state.
///
/// Releases the run slot on drop (including panic unwind) so the UI cannot
/// stick "busy forever".
pub struct MintBusyGuard {
    state: Arc<AtomicU8>,
    /// Identifies *this* run so a late `cancel_mint` cannot abort the next one.
    run_id: u64,
}

impl MintBusyGuard {
    /// Claim the run slot in one `compare_exchange`, publishing "running" and
    /// "cancellable?" together so no observer can see a half-built state.
    fn acquire(
        state: &Arc<AtomicU8>,
        run_id_src: &Arc<AtomicU64>,
        cancellable: bool,
    ) -> Result<Self, String> {
        let want = if cancellable {
            run_state::RUNNING_CANCELLABLE
        } else {
            run_state::RUNNING
        };
        state
            .compare_exchange(run_state::IDLE, want, Ordering::SeqCst, Ordering::SeqCst)
            .map_err(|_| String::from(minter_core::mint_busy_message()))?;
        // Bump only after winning the slot: the new id marks this run, and any
        // cancel request carrying an older id is stale and must be ignored.
        let run_id = run_id_src.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Self {
            state: Arc::clone(state),
            run_id,
        })
    }

    /// Acquire for a path that does **not** poll the cancel token, so Stop can
    /// tell the operator the truth instead of claiming it cancelled the run.
    pub fn try_acquire(state: &Arc<AtomicU8>, run_id_src: &Arc<AtomicU64>) -> Result<Self, String> {
        Self::acquire(state, run_id_src, false)
    }

    /// Acquire for a path that honors the cancel token.
    pub fn try_acquire_cancellable(
        state: &Arc<AtomicU8>,
        run_id_src: &Arc<AtomicU64>,
    ) -> Result<Self, String> {
        Self::acquire(state, run_id_src, true)
    }

    pub fn run_id(&self) -> u64 {
        self.run_id
    }
}

impl Drop for MintBusyGuard {
    fn drop(&mut self) {
        self.state.store(run_state::IDLE, Ordering::SeqCst);
    }
}

/// Max simultaneous network/probe commands (see [`AppState::net_limit`]).
pub const MAX_CONCURRENT_NET_CMDS: usize = 4;

/// Final outcome of an OS buy confirmation, kept short-term so the UI can
/// poll it after the broadcast reply already returned (the receipt wait no
/// longer blocks the HTTP request that fired the buy).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OsBuyResult {
    pub token_id: u64,
    pub chain: String,
    pub tx_hash: String,
    pub ok: bool,
    pub message: String,
    /// Unix milliseconds — the UI matches it against the row's send timestamp.
    pub at: u64,
}

/// How long confirmed buy results stay pollable, and the cap on retained rows.
const OS_BUY_RESULT_TTL_MS: u64 = 10 * 60 * 1000;
const MAX_OS_BUY_RESULTS: usize = 50;

pub fn push_os_buy_result(state: &AppState, r: OsBuyResult) {
    let mut kept = state.os_buy_results.lock();
    let now = r.at;
    kept.retain(|e| now.saturating_sub(e.at) < OS_BUY_RESULT_TTL_MS);
    kept.push(r);
    let len = kept.len();
    if len > MAX_OS_BUY_RESULTS {
        kept.drain(0..len - MAX_OS_BUY_RESULTS);
    }
}

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Live picker/upload tokens retained.
///
/// Upstream this is 64 and overflow calls `map.clear()`. That is survivable on
/// the desktop, where one `pick_files` call registers the whole batch at once.
/// Over HTTP every upload is a separate request, so clear-on-overflow would
/// silently invalidate tokens the operator had just been handed. Evict the
/// oldest instead, and keep more of them.
pub const MAX_PICKED_FILES: usize = 256;

/// One registry entry: a path plus who owns the file behind it.
#[derive(Debug, Clone)]
pub struct PickedEntry {
    pub path: PathBuf,
    /// True when this process wrote the file into `upload_dir` (an HTTP
    /// upload). Only upload-owned files may ever be unlinked — by eviction,
    /// failed-request cleanup or `lock_vault`. Entries registered through
    /// [`register_picked_file`] reference operator files the server did not
    /// create (any path on disk in the desktop flow): they are only ever
    /// *forgotten*, never deleted.
    pub upload_owned: bool,
}

/// token → entry, bounded, oldest evicted first.
#[derive(Default)]
pub struct PickedFiles {
    map: HashMap<String, PickedEntry>,
    order: VecDeque<String>,
}

impl PickedFiles {
    /// Insert and report the entries evicted by the bound, so the caller
    /// can apply the origin rule (unlink upload-owned, forget the rest).
    fn insert(&mut self, token: String, entry: PickedEntry) -> Vec<PickedEntry> {
        let mut evicted = Vec::new();
        while self.order.len() >= MAX_PICKED_FILES {
            if let Some(old) = self.order.pop_front() {
                if let Some(e) = self.map.remove(&old) {
                    evicted.push(e);
                }
            }
        }
        self.order.push_back(token.clone());
        self.map.insert(token, entry);
        evicted
    }

    /// Drop one token; `remove` is O(order) but only runs on cleanup paths.
    fn remove(&mut self, token: &str) -> Option<PickedEntry> {
        self.order.retain(|t| t != token);
        self.map.remove(token)
    }

    pub fn get(&self, token: &str) -> Option<PathBuf> {
        self.map.get(token).map(|e| e.path.clone())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Forget every token and report the entries, so the caller can unlink
    /// the upload-owned files. Called on `lock_vault`.
    pub fn drain(&mut self) -> Vec<PickedEntry> {
        self.order.clear();
        self.map.drain().map(|(_, e)| e).collect()
    }
}

/// Progress of the (detached) calendar WL scan, so the UI can poll it
/// without holding the HTTP request that started the scan open — a phone
/// switching networks mid-scan used to kill the scan with the connection.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarScanState {
    pub running: bool,
    /// Human line: "slug (i/N)".
    pub label: String,
    pub wallets_done: usize,
    pub wallets_total: usize,
    /// Set when the whole pass aborted with an error.
    pub last_error: Option<String>,
    /// Unix seconds of the last completed pass (0 = none).
    pub last_finished_at: u64,
}

pub struct AppState {
    /// Transport-specific behaviour: events, confirmations, beep, reveal-folder.
    pub host: Arc<dyn Host>,
    pub session: Mutex<Session>,
    pub copy_mint: Mutex<crate::copy_mint::Monitor>,
    /// A per-run flag so a delayed Stop cannot signal a later mint.
    pub mint_cancel: Mutex<Option<(u64, Arc<AtomicBool>)>>,
    /// Money-path run state: IDLE / RUNNING / RUNNING_CANCELLABLE as one atomic,
    /// so "busy" and "stoppable" are always observed together.
    pub run_state: Arc<AtomicU8>,
    /// Monotonic run counter. `cancel_mint` captures it and only cancels while
    /// it still matches, so a late Stop cannot abort the *next* run.
    pub run_id: Arc<AtomicU64>,
    /// What the live run *is*, for a client that did not start it.
    ///
    /// A browser can be reloaded, or replaced, while a mint is in flight; a
    /// Tauri window never could. The page that comes back has no memory of the
    /// run, so the server has to be able to say which task is going — otherwise
    /// the UI shows the task as idle and offers no way to stop it.
    ///
    /// Only meaningful while `run_state` is not IDLE. It is never cleared on a
    /// panic path, and does not need to be: `mint_status` reads it only when a
    /// run is actually in flight.
    pub run_label: Arc<Mutex<Option<RunLabel>>>,
    pub mint_snapshots: Mutex<VecDeque<MintRunSnapshot>>,
    /// Shared across reporter for one-shot first confirm per run.
    pub mint_first_confirm: Arc<AtomicBool>,
    /// Cancel token for batch wallet operations (WL check, …).
    pub batch_cancel: minter_core::batch::BatchCancel,
    /// Last UI activity (unix seconds). The idle-lock timer reads this;
    /// see `crate::idle::spawn_idle_lock_watchdog`.
    pub last_activity: Arc<AtomicU64>,
    /// token → path for files the operator uploaded.
    ///
    /// `read_text_file` resolves tokens through this map instead of trusting a
    /// path from the client, so the frontend can only read files it actually
    /// sent us.
    pub picked_files: Arc<Mutex<PickedFiles>>,
    /// Counter for file-token uniqueness. Deliberately separate from `run_id`,
    /// which `cancel_mint` compares against and must only move per money-path run.
    pub token_seq: Arc<AtomicU64>,
    /// Serializes UI state-file saves (tasks / wallet_meta / runs_history) so
    /// two debounced writes cannot interleave.
    pub save_lock: Arc<Mutex<()>>,
    /// Caps concurrent network/probe commands.
    ///
    /// Only the money paths took the busy guard, so the frontend could launch
    /// unlimited probes/auth calls, each fanning out across every wallet —
    /// exhausting sockets and, worst operationally, tripping an OpenSea rate
    /// limit right before a drop.
    pub net_limit: Arc<tokio::sync::Semaphore>,
    /// Serializes batch wallet runs (WL check), so the single shared
    /// `batch_cancel` token always belongs to exactly one run.
    pub batch_limit: Arc<tokio::sync::Semaphore>,
    /// Serializes OS buys and keeps them OUT of `net_limit`. The live feed
    /// (listings/sales/offers polls) used to occupy every net slot during an
    /// OpenSea latency spike, and a buy click then failed instantly with
    /// "Too many network checks" — the money path must never compete with
    /// telemetry for permits.
    pub buy_limit: Arc<tokio::sync::Semaphore>,
    /// Recent OS buy confirmations (receipt waited for in a detached task).
    pub os_buy_results: Arc<Mutex<Vec<OsBuyResult>>>,
    /// Cached `RpcClient` per chain, so each buy does not rebuild a TLS pool.
    /// Safety: the session's RPC URLs only change via `save_settings`, which
    /// clears the cache.
    pub rpc_cache: Arc<Mutex<HashMap<String, Arc<minter_core::rpc::RpcClient>>>>,
    /// Where uploaded key lists land. Wiped on startup and on `lock_vault`.
    pub upload_dir: PathBuf,
    /// Progress of the detached calendar WL scan (UI polls `calendar_scan_status`).
    pub calendar_scan: Arc<Mutex<CalendarScanState>>,
    /// MARKET page context: SQLite history + the sync daemon's current
    /// books. Shared by MARKET and OS BUY (same collection, §3).
    pub market: crate::market_sync::MarketCtx,
}

impl AppState {
    pub fn arm_mint_cancel(&self, run_id: u64) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        *self.mint_cancel.lock() = Some((run_id, cancel.clone()));
        cancel
    }

    pub fn new(host: Arc<dyn Host>, upload_dir: PathBuf) -> Self {
        Self {
            host,
            session: Mutex::new(Session::default_paths()),
            copy_mint: Mutex::new(crate::copy_mint::Monitor::default()),
            mint_cancel: Mutex::new(None),
            run_state: Arc::new(AtomicU8::new(run_state::IDLE)),
            run_id: Arc::new(AtomicU64::new(0)),
            run_label: Arc::new(Mutex::new(None)),
            mint_snapshots: Mutex::new(VecDeque::new()),
            mint_first_confirm: Arc::new(AtomicBool::new(false)),
            batch_cancel: minter_core::batch::BatchCancel::new(),
            last_activity: Arc::new(AtomicU64::new(now_unix())),
            picked_files: Arc::new(Mutex::new(PickedFiles::default())),
            token_seq: Arc::new(AtomicU64::new(0)),
            save_lock: Arc::new(Mutex::new(())),
            net_limit: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_NET_CMDS)),
            batch_limit: Arc::new(tokio::sync::Semaphore::new(1)),
            buy_limit: Arc::new(tokio::sync::Semaphore::new(1)),
            os_buy_results: Arc::new(Mutex::new(Vec::new())),
            rpc_cache: Arc::new(Mutex::new(HashMap::new())),
            upload_dir,
            calendar_scan: Arc::new(Mutex::new(CalendarScanState::default())),
            market: crate::market_sync::MarketCtx::new(),
        }
    }

    /// True while any money path holds the run slot.
    pub fn mint_running(&self) -> bool {
        self.run_state.load(Ordering::SeqCst) != run_state::IDLE
    }

    /// True while the detached calendar WL scan is in flight. The scan runs
    /// on a Session clone carrying private keys, so `lock_vault` and the
    /// idle watchdog must refuse to lock while it is alive — the same
    /// invariant `mint_running` guards for mint runs.
    pub fn calendar_scan_running(&self) -> bool {
        self.calendar_scan.lock().running
    }

    /// Mark UI activity for the idle-lock watchdog.
    pub fn touch_activity(&self) {
        self.last_activity.store(now_unix(), Ordering::SeqCst);
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Record an operator-picked path (the desktop flow) and return the opaque
/// token the UI passes to `read_text_file` / `import_file`. Bounded, oldest
/// evicted first. Eviction only forgets the token — the file is the
/// operator's, wherever it lives, and is never ours to delete.
///
/// No callers on the server build (uploads use [`register_upload_file`]);
/// kept as the desktop-flow half of the origin-tagged registry.
#[allow(dead_code)]
pub fn register_picked_file(state: &AppState, path: &Path) -> String {
    let token = format!(
        "f{}-{}",
        now_unix(),
        state.token_seq.fetch_add(1, Ordering::SeqCst)
    );
    let _evicted = state.picked_files.lock().insert(
        token.clone(),
        PickedEntry {
            path: path.to_path_buf(),
            upload_owned: false,
        },
    );
    token
}

/// Register a file **this process wrote to `upload_dir`** (an HTTP upload).
///
/// Same bounded registry as [`register_picked_file`], but the entry is
/// upload-owned: eviction from the registry also unlinks the file, because
/// uploaded key lists are cleartext private keys on disk and a token
/// invalidated by the bound must not leave its copy behind to accumulate
/// (audit B2). Evicted *non-upload* entries are only forgotten — never
/// deleted (origin rule, see [`PickedEntry`]).
pub fn register_upload_file(state: &AppState, path: &Path) -> String {
    let token = format!(
        "f{}-{}",
        now_unix(),
        state.token_seq.fetch_add(1, Ordering::SeqCst)
    );
    let evicted = state.picked_files.lock().insert(
        token.clone(),
        PickedEntry {
            path: path.to_path_buf(),
            upload_owned: true,
        },
    );
    for stale in evicted {
        if stale.upload_owned {
            let _ = std::fs::remove_file(stale.path);
        }
    }
    token
}

/// Undo one upload registration — the inverse of [`register_upload_file`].
///
/// Used when the request that wrote a file fails after having registered it:
/// the token must not survive as a dangling registration pointing at a
/// deleted file (it would surface as a confusing IO error instead of
/// "Unknown file token"). Upload-owned files are unlinked here; a non-upload
/// entry under the same token (impossible in practice — tokens are unique
/// per process) would be left untouched.
pub fn forget_upload_file(state: &AppState, token: &str) {
    if let Some(entry) = state.picked_files.lock().remove(token) {
        if entry.upload_owned {
            let _ = std::fs::remove_file(entry.path);
        }
    }
}

/// Acquire a network-command slot, or fail with an operator-readable message.
pub async fn net_slot(state: &AppState) -> Result<tokio::sync::SemaphorePermit<'_>, String> {
    state.net_limit.try_acquire().map_err(|_| {
        String::from("Too many network checks running — wait for the current ones to finish")
    })
}

/// Acquire the OS buy slot, waiting briefly. Buys are serialized (one broadcast
/// at a time) but never queue behind feed polls: this permit is separate from
/// `net_limit` precisely so a busy listings scan cannot reject a buy click.
pub async fn buy_slot(state: &AppState) -> Result<tokio::sync::OwnedSemaphorePermit, String> {
    match tokio::time::timeout(
        std::time::Duration::from_secs(8),
        state.buy_limit.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(String::from(
            "A buy is already in flight — wait for its broadcast",
        )),
    }
}

/// Per-chain cached RPC client for buys (TLS pool reuse instead of a fresh
/// handshake per purchase). `save_settings` invalidates via `clear_rpc_cache`.
pub fn cached_rpc(
    state: &AppState,
    chain: &str,
    urls: Vec<String>,
) -> Arc<minter_core::rpc::RpcClient> {
    let key = chain.trim().to_ascii_lowercase();
    let mut cache = state.rpc_cache.lock();
    if let Some(rpc) = cache.get(&key) {
        return rpc.clone();
    }
    let rpc = Arc::new(minter_core::rpc::RpcClient::new(urls));
    cache.insert(key, rpc.clone());
    rpc
}

/// Drop cached RPC clients (call when the operator saves new endpoints).
pub fn clear_rpc_cache(state: &AppState) {
    state.rpc_cache.lock().clear();
}

/// Shared test fixture: an AppState with a null host and a temp dir. Lives
/// at module level so other crates' test modules can construct commands
/// against a real (temp) state without the private `tests` module.
#[cfg(test)]
pub(crate) fn test_state() -> AppState {
    AppState::new(Arc::new(crate::host::NullHost), std::env::temp_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_guard_is_mutually_exclusive_and_releases_on_drop() {
        let st = Arc::new(AtomicU8::new(run_state::IDLE));
        let id = Arc::new(AtomicU64::new(0));

        let g = match MintBusyGuard::try_acquire(&st, &id) {
            Ok(g) => g,
            Err(e) => panic!("try_acquire failed: {e}"),
        };
        assert!(MintBusyGuard::try_acquire(&st, &id).is_err());
        assert!(MintBusyGuard::try_acquire_cancellable(&st, &id).is_err());
        drop(g);
        assert_eq!(st.load(Ordering::SeqCst), run_state::IDLE);
        // Slot is reusable after release.
        assert!(MintBusyGuard::try_acquire(&st, &id).is_ok());
    }

    #[test]
    fn busy_guard_publishes_running_and_cancellable_together() {
        let st = Arc::new(AtomicU8::new(run_state::IDLE));
        let id = Arc::new(AtomicU64::new(0));

        // Non-cancellable path: Stop must be able to tell the operator the truth.
        let g = match MintBusyGuard::try_acquire(&st, &id) {
            Ok(g) => g,
            Err(e) => panic!("try_acquire failed: {e}"),
        };
        assert_eq!(st.load(Ordering::SeqCst), run_state::RUNNING);
        drop(g);

        // Cancellable path: never observable as "running but not cancellable".
        let g = match MintBusyGuard::try_acquire_cancellable(&st, &id) {
            Ok(g) => g,
            Err(e) => panic!("try_acquire_cancellable failed: {e}"),
        };
        assert_eq!(st.load(Ordering::SeqCst), run_state::RUNNING_CANCELLABLE);
        drop(g);
    }

    #[test]
    fn run_ids_are_unique_and_monotonic() {
        let st = Arc::new(AtomicU8::new(run_state::IDLE));
        let id = Arc::new(AtomicU64::new(0));

        let a = match MintBusyGuard::try_acquire_cancellable(&st, &id) {
            Ok(a) => a,
            Err(e) => panic!("try_acquire_cancellable failed: {e}"),
        };
        let first = a.run_id();
        drop(a);
        let b = match MintBusyGuard::try_acquire_cancellable(&st, &id) {
            Ok(b) => b,
            Err(e) => panic!("try_acquire_cancellable failed: {e}"),
        };
        // A Stop captured for run A must not match run B.
        assert!(b.run_id() > first, "run id must advance per run");
    }

    #[test]
    fn busy_flag_clears_after_panic_unwind() {
        let st = Arc::new(AtomicU8::new(run_state::IDLE));
        let id = Arc::new(AtomicU64::new(0));
        let st2 = Arc::clone(&st);
        let id2 = Arc::clone(&id);
        let res = std::panic::catch_unwind(move || {
            let _g = match MintBusyGuard::try_acquire(&st2, &id2) {
                Ok(g) => g,
                Err(e) => panic!("try_acquire failed: {e}"),
            };
            panic!("boom");
        });
        assert!(res.is_err());
        assert_eq!(
            st.load(Ordering::SeqCst),
            run_state::IDLE,
            "guard must release the slot on unwind, not stick 'busy forever'"
        );
    }

    #[test]
    fn picked_file_tokens_are_unique_and_resolve() {
        let state = test_state();
        let t1 = register_picked_file(&state, Path::new("a.txt"));
        let t2 = register_picked_file(&state, Path::new("b.txt"));
        assert_ne!(t1, t2);
        let map = state.picked_files.lock();
        assert_eq!(map.get(&t1).unwrap(), Path::new("a.txt"));
        assert_eq!(map.get(&t2).unwrap(), Path::new("b.txt"));
    }

    #[test]
    fn picked_file_registry_is_bounded() {
        let state = test_state();
        for i in 0..(MAX_PICKED_FILES * 3) {
            register_picked_file(&state, Path::new(&format!("f{i}.txt")));
        }
        assert!(
            state.picked_files.lock().len() <= MAX_PICKED_FILES,
            "registry must not grow without bound"
        );
    }

    #[test]
    fn picked_file_eviction_is_oldest_first_not_clear_all() {
        // Upstream clears the whole map on overflow, which over HTTP would
        // invalidate a token the operator had just been handed.
        let state = test_state();
        let mut tokens = Vec::new();
        for i in 0..(MAX_PICKED_FILES + 10) {
            tokens.push(register_picked_file(
                &state,
                Path::new(&format!("f{i}.txt")),
            ));
        }
        let map = state.picked_files.lock();
        assert!(map.get(&tokens[0]).is_none(), "oldest must be evicted");
        assert!(
            map.get(tokens.last().unwrap()).is_some(),
            "the token just issued must still resolve"
        );
        assert!(
            map.get(&tokens[20]).is_some(),
            "only the overflow amount may be dropped, not the whole map"
        );
    }

    #[test]
    fn batch_limit_serializes_runs() {
        let state = test_state();
        let a = state.batch_limit.try_acquire().unwrap();
        // A second WL run must be refused while the first holds the slot, so
        // `batch_cancel.reset()` cannot revive a just-cancelled run.
        assert!(state.batch_limit.try_acquire().is_err());
        drop(a);
        assert!(state.batch_limit.try_acquire().is_ok());
    }

    #[test]
    fn os_buy_results_are_capped_and_ttl_pruned() {
        let state = test_state();
        let mk = |i: u64, at: u64| OsBuyResult {
            token_id: i,
            chain: "robinhood".into(),
            tx_hash: format!("0x{i:x}"),
            ok: true,
            message: "bought".into(),
            at,
        };
        for i in 0..60u64 {
            push_os_buy_result(&state, mk(i, 1_000_000 + i));
        }
        {
            let kept = state.os_buy_results.lock();
            assert_eq!(kept.len(), MAX_OS_BUY_RESULTS, "cap must hold");
            assert!(
                kept.iter().all(|e| e.token_id >= 10),
                "oldest overflow entries must be evicted first"
            );
        }
        // A result arriving 11 minutes later prunes everything stale.
        push_os_buy_result(&state, mk(999, 1_000_060 + 11 * 60 * 1000));
        let kept = state.os_buy_results.lock();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].token_id, 999);
    }

    #[test]
    fn net_limit_caps_concurrent_probes() {
        let state = test_state();
        let held: Vec<_> = (0..MAX_CONCURRENT_NET_CMDS)
            .map(|_| state.net_limit.try_acquire().unwrap())
            .collect();
        assert!(
            state.net_limit.try_acquire().is_err(),
            "must cap at {MAX_CONCURRENT_NET_CMDS}"
        );
        drop(held);
        assert!(state.net_limit.try_acquire().is_ok());
    }
}
