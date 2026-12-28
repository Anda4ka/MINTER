use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use minter_core::copy_mint::{Candidate, Config};
use minter_core::rpc::RpcClient;
use serde::Serialize;
use serde_json::json;

use crate::state::{now_unix, AppState, MintBusyGuard, RunLabel};

const CONTEXT_DEPTH: u64 = 2;
const MAX_BLOCKS_PER_POLL: u64 = 8;
const HISTORY_SIZE: usize = 50;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    at: u64,
    source_tx: String,
    contract: String,
    dry_run: bool,
    quantity: u32,
    status: &'static str,
    results: Vec<WalletResult>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WalletResult {
    address: String,
    status: String,
    tx_hash: Option<String>,
    gas_used: Option<u64>,
}

#[derive(Default)]
struct Budget {
    seen: HashSet<String>,
    per_wallet: Vec<u32>,
    used: u32,
    last: Option<Instant>,
}

impl Budget {
    fn eligible(
        &self,
        cfg: &Config,
        hash: &str,
        quantity: u32,
        now: Instant,
        present: impl Fn(usize) -> bool,
    ) -> Vec<usize> {
        if self.seen.contains(hash)
            || self
                .last
                .is_some_and(|last| now.duration_since(last).as_secs() < cfg.cooldown_sec)
        {
            return vec![];
        }
        self.per_wallet
            .iter()
            .enumerate()
            .filter_map(|(i, &used)| {
                (present(i) && used + quantity <= cfg.per_wallet_cap).then_some(i)
            })
            .take(((cfg.total_cap - self.used) / quantity) as usize)
            .collect()
    }

    fn reserve(&mut self, hash: String, quantity: u32, wallets: &[usize], now: Instant) {
        self.seen.insert(hash);
        self.last = Some(now);
        self.used += quantity * wallets.len() as u32;
        for &i in wallets {
            self.per_wallet[i] += quantity;
        }
    }
}

struct Run {
    id: u64,
    next_block: Option<u64>,
    budget: Budget,
}

#[derive(Default)]
pub struct Monitor {
    config: Option<Config>,
    next_id: u64,
    run: Option<Run>,
    used: u32,
    in_flight: bool,
    issue: Option<&'static str>,
    events: VecDeque<Event>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    config: Config,
    running: bool,
    in_flight: bool,
    issue: Option<&'static str>,
    used: u32,
    events: VecDeque<Event>,
}

fn path(state: &AppState) -> PathBuf {
    state
        .session
        .lock()
        .config_path()
        .with_file_name("copy_mint.json")
}

impl Monitor {
    fn load(&mut self, path: PathBuf) -> Result<&Config, String> {
        if self.config.is_none() {
            let cfg = match std::fs::read(path) {
                Ok(data) => {
                    let mut cfg: Config =
                        serde_json::from_slice(&data).map_err(|e| e.to_string())?;
                    cfg.validate().map_err(|e| e.to_string())?;
                    cfg
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
                Err(e) => return Err(e.to_string()),
            };
            self.config = Some(cfg);
        }
        Ok(self.config.as_ref().unwrap())
    }

    fn status(&self) -> Status {
        Status {
            config: self.config.clone().unwrap_or_default(),
            running: self.run.is_some(),
            in_flight: self.in_flight,
            issue: self.issue,
            used: self.used,
            events: self.events.clone(),
        }
    }

    fn record(&mut self, event: Event) {
        eprintln!(
            "copy-mint dry_run={} source={} contract={} quantity={} status={} results={:?}",
            event.dry_run,
            event.source_tx,
            event.contract,
            event.quantity,
            event.status,
            event.results
        );
        if self.events.len() == HISTORY_SIZE {
            self.events.pop_back();
        }
        self.events.push_front(event);
    }
}

pub fn status(state: &AppState) -> Result<Status, String> {
    let path = path(state);
    let mut monitor = state.copy_mint.lock();
    monitor.load(path)?;
    Ok(monitor.status())
}

pub fn save(state: &AppState, mut cfg: Config) -> Result<Status, String> {
    cfg.validate().map_err(|e| e.to_string())?;
    let path = path(state);
    let mut monitor = state.copy_mint.lock();
    if monitor.run.is_some() || monitor.in_flight {
        return Err("Stop copy mint and wait for any active attempt before editing".into());
    }
    crate::statefiles::save_json_file(&path, &cfg)?;
    monitor.config = Some(cfg);
    monitor.issue = None;
    monitor.used = 0;
    Ok(monitor.status())
}

pub fn start(state: &AppState, confirm: &str) -> Result<Status, String> {
    let session = state.session.lock();
    if !session.is_unlocked() {
        return Err("Unlock the vault first".into());
    }
    let mut monitor = state.copy_mint.lock();
    if monitor.run.is_some() || monitor.in_flight {
        return Err("Copy mint is already active".into());
    }
    let cfg = monitor.load(session.config_path().with_file_name("copy_mint.json"))?;
    if cfg.watch.is_empty() || cfg.wallets.is_empty() {
        return Err("Add watched addresses and select local wallets".into());
    }
    if cfg
        .wallets
        .iter()
        .any(|a| !session.signers.iter().any(|s| s.address() == *a))
    {
        return Err("All selected wallets must be in the unlocked vault".into());
    }
    if cfg
        .watch
        .iter()
        .any(|a| session.signers.iter().any(|s| s.address() == *a))
    {
        return Err("Watched addresses must be external to the vault".into());
    }
    if !cfg.dry_run && cfg.allow.is_empty() {
        return Err("Live copy mint requires a contract allowlist".into());
    }
    if !cfg.dry_run && !minter_core::live_confirm_word_ok(confirm) {
        return Err("copy.liveConfirmRequired".into());
    }
    let per_wallet = vec![0; cfg.wallets.len()];
    monitor.next_id += 1;
    monitor.used = 0;
    monitor.run = Some(Run {
        id: monitor.next_id,
        next_block: None,
        budget: Budget {
            per_wallet,
            ..Budget::default()
        },
    });
    monitor.issue = Some("starting");
    Ok(monitor.status())
}

pub fn stop(state: &AppState) -> Status {
    let mut monitor = state.copy_mint.lock();
    monitor.run = None;
    monitor.issue = None;
    monitor.status()
}

pub fn on_vault_lock(state: &AppState) {
    let mut monitor = state.copy_mint.lock();
    if monitor.run.take().is_some() {
        monitor.issue = Some("locked");
    }
}

pub fn spawn(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            let snapshot = {
                let monitor = state.copy_mint.lock();
                monitor
                    .run
                    .as_ref()
                    .zip(monitor.config.as_ref())
                    .map(|(run, cfg)| (run.id, run.next_block, cfg.clone()))
            };
            let Some((id, next, cfg)) = snapshot else {
                continue;
            };
            let rpc = {
                let session = state.session.lock();
                if !session.is_unlocked() {
                    let mut monitor = state.copy_mint.lock();
                    if monitor.run.as_ref().is_some_and(|r| r.id == id) {
                        monitor.run = None;
                        monitor.issue = Some("locked");
                    }
                    continue;
                }
                let urls = minter_core::api::collect_rpc_urls_for_chain(
                    &session.env,
                    Some(&cfg.chain),
                    &[],
                );
                crate::state::cached_rpc(&state, &cfg.chain, urls)
            };
            let result = poll(&state, &rpc, &cfg, id, next).await;
            if result == Ok(true) {
                timer.reset_immediately();
            }
            let issue = result.err();
            let mut monitor = state.copy_mint.lock();
            if monitor.run.as_ref().is_some_and(|r| r.id == id) {
                monitor.issue = issue;
            }
        }
    });
}

async fn poll(
    state: &AppState,
    rpc: &RpcClient,
    cfg: &Config,
    id: u64,
    next: Option<u64>,
) -> Result<bool, &'static str> {
    if rpc.chain_id().await.map_err(|_| "rpcError")?
        != cfg.chain_id().map_err(|_| "chainMismatch")?
    {
        return Err("chainMismatch");
    }
    let tip = rpc.block_number().await.map_err(|_| "rpcError")?;
    let Some(next) = next else {
        advance(state, id, tip.saturating_add(1));
        return Ok(false);
    };
    let confirmed = tip.saturating_sub(CONTEXT_DEPTH);
    let last = confirmed.min(next.saturating_add(MAX_BLOCKS_PER_POLL - 1));
    for number in next..=last {
        if state
            .copy_mint
            .lock()
            .run
            .as_ref()
            .is_none_or(|r| r.id != id)
        {
            return Ok(false);
        }
        let tag = format!("0x{number:x}");
        let block = rpc
            .call("eth_getBlockByNumber", json!([tag, true]))
            .await
            .map_err(|_| "rpcError")?;
        if block["number"].as_str() != Some(&tag) {
            return Err("rpcError");
        }
        let hash = block["hash"].as_str().ok_or("rpcError")?;
        for tx in block["transactions"].as_array().ok_or("rpcError")? {
            let Some(candidate) = Candidate::from_transaction(tx, cfg) else {
                continue;
            };
            let receipt = rpc
                .call("eth_getTransactionReceipt", json!([candidate.hash]))
                .await
                .map_err(|_| "rpcError")?;
            if receipt.is_null() || receipt["blockHash"].as_str() != Some(hash) {
                return Err("rpcError");
            }
            if candidate.confirms_mint(&receipt, hash) {
                attempt(state, rpc, cfg, id, candidate).await;
            }
        }
        advance(state, id, number.saturating_add(1));
    }
    Ok(last < confirmed)
}

fn advance(state: &AppState, id: u64, next: u64) {
    if let Some(run) = state.copy_mint.lock().run.as_mut().filter(|r| r.id == id) {
        run.next_block = Some(next);
    }
}

async fn attempt(state: &AppState, rpc: &RpcClient, cfg: &Config, id: u64, candidate: Candidate) {
    let mut event = Event {
        at: now_unix(),
        source_tx: format!("{:?}", candidate.hash),
        contract: format!("{:?}", candidate.contract),
        dry_run: cfg.dry_run,
        quantity: candidate.quantity,
        status: "completed",
        results: vec![],
    };
    let (session, wallets, busy) = {
        let session = state.session.lock();
        let mut monitor = state.copy_mint.lock();
        let Some(run) = monitor.run.as_mut().filter(|r| r.id == id) else {
            return;
        };
        if !session.is_unlocked() {
            monitor.run = None;
            monitor.issue = Some("locked");
            return;
        }
        let present = |i: usize| {
            cfg.wallets
                .get(i)
                .is_some_and(|a| session.signers.iter().any(|s| s.address() == *a))
        };
        if !(0..cfg.wallets.len()).any(present) {
            monitor.run = None;
            monitor.issue = Some("walletsRemoved");
            return;
        }
        let now = Instant::now();
        let wallets = run
            .budget
            .eligible(cfg, &event.source_tx, candidate.quantity, now, present);
        if wallets.is_empty() {
            return;
        }
        let Ok(busy) = MintBusyGuard::try_acquire(&state.run_state, &state.run_id) else {
            event.status = "busy";
            monitor.record(event);
            return;
        };
        run.budget
            .reserve(event.source_tx.clone(), candidate.quantity, &wallets, now);
        let used = run.budget.used;
        if used == cfg.total_cap
            || run
                .budget
                .per_wallet
                .iter()
                .enumerate()
                .all(|(i, &n)| !present(i) || n == cfg.per_wallet_cap)
        {
            monitor.run = None;
            monitor.issue = Some("limitReached");
        }
        monitor.used = used;
        monitor.in_flight = true;
        (session.clone(), wallets, busy)
    };
    *state.run_label.lock() = Some(RunLabel {
        task_name: Some("Copy Mint".into()),
        dry_run: cfg.dry_run,
        started_at: event.at,
        ..RunLabel::default()
    });
    let run_id = format!("copy-mint-{}-{}", event.at, busy.run_id());
    match minter_core::copy_mint::execute(&session, rpc, cfg, &candidate, &wallets, &run_id).await {
        Ok(rows) => {
            event.results = rows
                .into_iter()
                .map(|r| WalletResult {
                    address: r.address,
                    status: r.status,
                    tx_hash: r.tx_hash,
                    gas_used: r.gas_used,
                })
                .collect();
        }
        Err(_) => event.status = "attemptFailed",
    }
    *state.run_label.lock() = None;
    drop(session);
    drop(busy);
    let mut monitor = state.copy_mint.lock();
    monitor.in_flight = false;
    monitor.record(event);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, routing::post, Json, Router};
    use serde_json::Value;

    const WATCH: &str = "0x1111111111111111111111111111111111111111";
    const TARGET: &str = "0x2222222222222222222222222222222222222222";
    const TX: &str = "0x3333333333333333333333333333333333333333333333333333333333333333";
    const BLOCK: &str = "0x4444444444444444444444444444444444444444444444444444444444444444";

    fn fixture_tx() -> Value {
        json!({
            "hash": TX, "from": WATCH, "to": TARGET, "value": "0x0",
            "input": format!("0x40c10f19{:0>64}{:064x}", &WATCH[2..], 1)
        })
    }

    fn fixture_receipt() -> Value {
        json!({
            "transactionHash": TX, "blockHash": BLOCK, "status": "0x1",
            "logs": [{
                "address": TARGET,
                "topics": [
                    "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef",
                    format!("0x{:064x}", 0),
                    format!("0x{:0>64}", &WATCH[2..]),
                    format!("0x{:064x}", 7)
                ],
                "data": "0x"
            }]
        })
    }

    #[test]
    fn only_allowed_public_mints_with_successful_matching_receipts() {
        let mut cfg = Config {
            watch: vec![WATCH.parse().unwrap()],
            ..Config::default()
        };
        assert!(cfg.dry_run);
        let tx = fixture_tx();
        let candidate = Candidate::from_transaction(&tx, &cfg).unwrap();
        let mut receipt = fixture_receipt();
        assert!(candidate.confirms_mint(&receipt, BLOCK));
        receipt["status"] = json!("0x0");
        assert!(!candidate.confirms_mint(&receipt, BLOCK));
        receipt["status"] = json!("0x1");
        receipt["logs"][0]["address"] = json!(WATCH);
        assert!(!candidate.confirms_mint(&receipt, BLOCK));

        let mut untrusted = tx.clone();
        untrusted["from"] = json!(TARGET);
        assert!(Candidate::from_transaction(&untrusted, &cfg).is_none());
        untrusted = tx.clone();
        untrusted["value"] = json!("0x1");
        assert!(Candidate::from_transaction(&untrusted, &cfg).is_none());
        untrusted = tx.clone();
        untrusted["input"] = json!(format!("0x40c10f19{:0>64}{:064x}", &TARGET[2..], 1));
        assert!(Candidate::from_transaction(&untrusted, &cfg).is_none());
        untrusted["input"] = json!(format!("0xa0712d68{:064x}", 2));
        assert!(Candidate::from_transaction(&untrusted, &cfg).is_none());
        untrusted["input"] = json!(format!("0x095ea7b3{:0>64}{:064x}", &WATCH[2..], 1));
        assert!(Candidate::from_transaction(&untrusted, &cfg).is_none());

        cfg.dry_run = false;
        assert!(Candidate::from_transaction(&tx, &cfg).is_none());
        cfg.allow.push(TARGET.parse().unwrap());
        assert!(Candidate::from_transaction(&tx, &cfg).is_some());
        cfg.deny.push(TARGET.parse().unwrap());
        assert!(Candidate::from_transaction(&tx, &cfg).is_none());
    }

    #[test]
    fn reservation_counts_nfts_and_dedupes_even_if_execution_fails() {
        let cfg = Config {
            per_wallet_cap: 2,
            total_cap: 3,
            ..Config::default()
        };
        let mut budget = Budget {
            per_wallet: vec![0, 0],
            ..Budget::default()
        };
        let t0 = Instant::now();
        let all = |_| true;
        let wallets = budget.eligible(&cfg, TX, 2, t0, all);
        assert_eq!(wallets, [0]);
        budget.reserve(TX.into(), 2, &wallets, t0);
        assert!(budget.eligible(&cfg, "next", 1, t0, all).is_empty());
        let t1 = t0 + Duration::from_secs(cfg.cooldown_sec);
        assert!(budget.eligible(&cfg, TX, 1, t1, all).is_empty());
        assert_eq!(budget.eligible(&cfg, "next", 1, t1, all), [1]);
        assert!(budget.eligible(&cfg, "next", 2, t1, all).is_empty());
        // An absent wallet must not take the last slot of the total limit.
        assert_eq!(budget.eligible(&cfg, "next", 1, t1, |i| i == 1), [1]);
        budget.used = 0;
        budget.per_wallet = vec![0, 0];
        let cfg = Config {
            total_cap: 1,
            ..cfg
        };
        assert_eq!(budget.eligible(&cfg, "next", 1, t1, |i| i == 1), [1]);
    }

    async fn mock_rpc(
        State(calls): State<Arc<parking_lot::Mutex<Vec<Value>>>>,
        Json(req): Json<Value>,
    ) -> Json<Value> {
        calls.lock().push(req.clone());
        let result = match req["method"].as_str().unwrap() {
            "eth_chainId" => json!("0x1"),
            "eth_blockNumber" => json!("0x12"),
            "eth_getBlockByNumber" => {
                assert_eq!(req["params"], json!(["0x10", true]));
                json!({ "number": "0x10", "hash": BLOCK, "transactions": [fixture_tx()] })
            }
            "eth_getTransactionReceipt" => fixture_receipt(),
            "eth_getCode" => json!("0x6000"),
            "eth_estimateGas" => json!("0x12345"),
            other => panic!("unexpected RPC method: {other}"),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
    }

    #[tokio::test]
    async fn polls_mock_chain_and_dry_runs_exact_adapted_call_without_sending() {
        use crate::http::dispatch::dispatch;
        let dir = std::env::temp_dir().join(format!(
            "minter-copy-mint-{}-{}",
            std::process::id(),
            crate::state::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(AppState::new(Arc::new(crate::host::NullHost), dir.clone()));
        let wallet = {
            let mut session = minter_core::api::Session::with_paths(
                dir.join("vault"),
                dir.join("config"),
                dir.join("env"),
            );
            session.unlock("test").unwrap();
            let signer: minter_core::Signer = "01".repeat(32).parse().unwrap();
            let address = format!("{:?}", signer.address());
            session.signers.push(signer);
            *state.session.lock() = session;
            address
        };
        let v = dispatch(
            state.clone(),
            "copy_mint_save",
            json!({
                "input": { "watch": [WATCH], "wallets": [&wallet] }
            }),
        )
        .await
        .unwrap();
        assert_eq!(v["config"]["dryRun"], true);
        assert!(path(&state).exists());
        let mut restarted = Monitor::default();
        let persisted = restarted.load(path(&state)).unwrap();
        assert_eq!(persisted.watch.len(), 1);
        assert_eq!(format!("{:?}", persisted.watch[0]), WATCH);
        assert!(persisted.dry_run);
        assert!(restarted.run.is_none());
        let v = dispatch(state.clone(), "copy_mint_start", json!({}))
            .await
            .unwrap();
        assert_eq!(v["running"], true);

        let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc = RpcClient::new(vec![format!("http://{}", listener.local_addr().unwrap())]);
        let app = Router::new()
            .route("/", post(mock_rpc))
            .with_state(calls.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let cfg = state.copy_mint.lock().config.clone().unwrap();
        poll(&state, &rpc, &cfg, 1, None).await.unwrap();
        assert_eq!(
            state.copy_mint.lock().run.as_ref().unwrap().next_block,
            Some(0x13)
        );
        assert_eq!(calls.lock().len(), 2);
        poll(&state, &rpc, &cfg, 1, Some(0x10)).await.unwrap();

        let v = dispatch(state.clone(), "copy_mint_status", json!({}))
            .await
            .unwrap();
        assert_eq!(v["used"], 1);
        assert_eq!(v["running"], false);
        assert_eq!(v["events"][0]["sourceTx"], TX);
        assert_eq!(v["events"][0]["results"][0]["address"], wallet);
        assert_eq!(v["events"][0]["results"][0]["gasUsed"], 0x12345);
        assert!(v["events"][0]["results"][0]["txHash"].is_null());

        let calls = calls.lock();
        assert!(!calls
            .iter()
            .any(|req| req["method"] == "eth_sendRawTransaction"));
        let estimate = calls
            .iter()
            .find(|req| req["method"] == "eth_estimateGas")
            .unwrap();
        assert_eq!(estimate["params"][0]["from"], wallet);
        assert_eq!(estimate["params"][0]["to"], TARGET);
        assert_eq!(
            estimate["params"][0]["data"],
            format!("0x40c10f19{:0>64}{:064x}", &wallet[2..], 1)
        );
        server.abort();
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn lagging_rpc(
        State(calls): State<Arc<parking_lot::Mutex<Vec<Value>>>>,
        Json(req): Json<Value>,
    ) -> Json<Value> {
        calls.lock().push(req.clone());
        let result = match req["method"].as_str().unwrap() {
            "eth_chainId" => json!("0x1"),
            // Confirmed tip is block 120.
            "eth_blockNumber" => json!("0x7a"),
            "eth_getBlockByNumber" => {
                let number = req["params"][0].clone();
                let txs = if number == "0x65" {
                    vec![fixture_tx()]
                } else {
                    vec![]
                };
                json!({ "number": number, "hash": BLOCK, "transactions": txs })
            }
            "eth_getTransactionReceipt" => fixture_receipt(),
            "eth_getCode" => json!("0x6000"),
            "eth_estimateGas" => json!("0x12345"),
            other => panic!("unexpected RPC method: {other}"),
        };
        Json(json!({"jsonrpc": "2.0", "id": req["id"], "result": result}))
    }

    struct Harness {
        state: AppState,
        cfg: Config,
        rpc: RpcClient,
        calls: Arc<parking_lot::Mutex<Vec<Value>>>,
        server: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        async fn start(name: &str, per_wallet_cap: u32) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "minter-copy-mint-{name}-{}-{}",
                std::process::id(),
                crate::state::now_unix_ms()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let state = AppState::new(Arc::new(crate::host::NullHost), dir.clone());
            let cfg = {
                let mut session = state.session.lock();
                *session = minter_core::api::Session::with_paths(
                    dir.join("vault"),
                    dir.join("config"),
                    dir.join("env"),
                );
                session.unlock("test").unwrap();
                for key in ["01", "02"] {
                    let signer: minter_core::Signer = key.repeat(32).parse().unwrap();
                    session.signers.push(signer);
                }
                Config {
                    watch: vec![WATCH.parse().unwrap()],
                    wallets: session.signers.iter().map(|s| s.address()).collect(),
                    per_wallet_cap,
                    ..Config::default()
                }
            };
            state.copy_mint.lock().config = Some(cfg.clone());
            super::start(&state, "").unwrap();
            let calls = Arc::new(parking_lot::Mutex::new(Vec::new()));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let rpc = RpcClient::new(vec![format!("http://{}", listener.local_addr().unwrap())]);
            let app = Router::new()
                .route("/", post(lagging_rpc))
                .with_state(calls.clone());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                state,
                cfg,
                rpc,
                calls,
                server,
            }
        }

        async fn poll(&self, next: u64) -> Result<bool, &'static str> {
            poll(&self.state, &self.rpc, &self.cfg, 1, Some(next)).await
        }

        fn next_block(&self) -> u64 {
            let monitor = self.state.copy_mint.lock();
            monitor.run.as_ref().unwrap().next_block.unwrap()
        }

        fn params(&self, method: &str) -> Vec<Value> {
            self.calls
                .lock()
                .iter()
                .filter(|req| req["method"] == method)
                .map(|req| req["params"][0].clone())
                .collect()
        }

        fn remove_wallet(&self, index: usize) {
            let removed = self.cfg.wallets[index];
            self.state
                .session
                .lock()
                .signers
                .retain(|s| s.address() != removed);
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.server.abort();
            let dir = path(&self.state);
            let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        }
    }

    #[tokio::test]
    async fn lag_is_read_in_batches_from_the_cursor_without_skipping_blocks() {
        let h = Harness::start("lag", 2).await;
        assert_eq!(h.poll(101).await, Ok(true));
        assert_eq!(h.next_block(), 109);
        assert_eq!(h.params("eth_getBlockByNumber").len(), 8);
        assert_eq!(h.poll(109).await, Ok(true));
        assert_eq!(h.poll(117).await, Ok(false));
        assert_eq!(h.next_block(), 121);
        let expected: Vec<Value> = (101..=120).map(|n| json!(format!("0x{n:x}"))).collect();
        assert_eq!(h.params("eth_getBlockByNumber"), expected);
        let status = status(&h.state).unwrap();
        assert_eq!(status.events.len(), 1);
        assert_eq!(status.events[0].results.len(), 2);
    }

    #[tokio::test]
    async fn removed_wallet_is_skipped_without_spending_its_budget() {
        let h = Harness::start("removed", 1).await;
        h.remove_wallet(0);
        h.poll(101).await.unwrap();
        let remaining = format!("{:?}", h.cfg.wallets[1]);
        let status = status(&h.state).unwrap();
        assert_eq!(status.used, 1);
        assert_eq!(status.events[0].status, "completed");
        assert_eq!(status.events[0].results.len(), 1);
        assert_eq!(status.events[0].results[0].address, remaining);
        assert_eq!(status.events[0].results[0].gas_used, Some(0x12345));
        // Every wallet still in the vault is at its cap.
        assert!(!status.running);
        assert_eq!(status.issue, Some("limitReached"));
        let estimates = h.params("eth_estimateGas");
        assert_eq!(estimates.len(), 1);
        assert_eq!(estimates[0]["from"], remaining);
        assert!(h.params("eth_sendRawTransaction").is_empty());
    }

    #[tokio::test]
    async fn removing_every_wallet_stops_the_monitor_without_spending_budget() {
        let h = Harness::start("all-removed", 1).await;
        h.remove_wallet(0);
        h.remove_wallet(1);
        h.poll(101).await.unwrap();
        let status = status(&h.state).unwrap();
        assert!(!status.running);
        assert_eq!(status.issue, Some("walletsRemoved"));
        assert_eq!(status.used, 0);
        assert!(status.events.is_empty());
        assert!(h.params("eth_estimateGas").is_empty());
    }

    #[test]
    fn stored_live_config_needs_explicit_rearm_and_vault_lock_stops_it() {
        let dir =
            std::env::temp_dir().join(format!("minter-copy-mint-live-{}", std::process::id()));
        let state = AppState::new(Arc::new(crate::host::NullHost), dir.clone());
        let cfg = {
            let mut session = state.session.lock();
            *session = minter_core::api::Session::with_paths(
                dir.join("vault"),
                dir.join("config"),
                dir.join("env"),
            );
            session.unlock("test").unwrap();
            let signer: minter_core::Signer = "01".repeat(32).parse().unwrap();
            let cfg = Config {
                dry_run: false,
                watch: vec![WATCH.parse().unwrap()],
                wallets: vec![signer.address()],
                allow: vec![TARGET.parse().unwrap()],
                ..Config::default()
            };
            session.signers.push(signer);
            cfg
        };
        state.copy_mint.lock().config = Some(cfg);
        assert!(!status(&state).unwrap().running);
        assert!(start(&state, "").is_err());
        assert_eq!(
            start(&state, "wrong").err().as_deref(),
            Some("copy.liveConfirmRequired")
        );
        assert!(start(&state, "LIVE").unwrap().running);
        state.session.lock().lock();
        on_vault_lock(&state);
        assert!(!status(&state).unwrap().running);
        assert_eq!(status(&state).unwrap().issue, Some("locked"));
        assert!(start(&state, "LIVE").is_err());
    }
}
