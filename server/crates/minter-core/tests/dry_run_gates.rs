//! Dry-run gate tests (MNTD port): `dry_run=true` must stop before the
//! signature/broadcast — the mock RPC server never sees
//! `eth_sendRawTransaction` — while `dry_run=false` must actually reach it
//! (prompt §19 coverage rule: a "did not send" test alone is not enough; a
//! positive LIVE path against a mock is required alongside).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::consensus::{Transaction, TxEnvelope};
use alloy::eips::eip2718::Decodable2718;
use alloy_primitives::bytes::Bytes;
use alloy_primitives::{Address, U256};
use serde_json::json;

use minter_core::Session;
use minter_core::rpc::RpcClient;
use minter_core::strategy::wiring::ExecutionEngine;
use minter_core::types::{GasMode, GasParams, WalletStatus};

type RpcLogic = Arc<dyn Fn(&str, &serde_json::Value) -> serde_json::Value + Send + Sync>;

/// Method-dispatching local JSON-RPC mock (the `spawn_mock` pattern from
/// `rpc.rs` tests, extended with method routing and a send log).
async fn spawn_rpc_mock(logic: RpcLogic) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let logic = logic.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    match tokio::time::timeout(Duration::from_millis(250), sock.read(&mut chunk))
                        .await
                    {
                        Ok(Ok(0)) | Err(_) => break,
                        Ok(Ok(n)) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.ends_with(b"}") {
                                break;
                            }
                        }
                        Ok(Err(_)) => return,
                    }
                }
                let body = String::from_utf8_lossy(&buf).to_string();
                let json_part = body
                    .split_once("\r\n\r\n")
                    .map(|(_, b)| b)
                    .unwrap_or(&body)
                    .to_string();
                let req: serde_json::Value = serde_json::from_str(&json_part).unwrap_or_default();
                let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let resp = logic(method, &req);
                let out = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    resp.to_string().len(),
                    resp
                );
                let _ = sock.write_all(out.as_bytes()).await;
                let _ = sock.flush().await;
            });
        }
    });
    format!("http://{addr}")
}

fn test_signers() -> Vec<minter_core::types::Signer> {
    (1u8..=2)
        .map(|seed| {
            let key = alloy_primitives::B256::from([seed; 32]);
            alloy::signers::local::LocalSigner::from_bytes(&key).expect("test signer")
        })
        .collect()
}

fn raw_config(dry_run: bool) -> minter_core::raw_mint::RawMintConfig {
    minter_core::raw_mint::RawMintConfig {
        contract: Address::from([7u8; 20]),
        function: "mint(uint256)".into(),
        params: vec!["1".into()],
        value: U256::ZERO,
        gas: GasParams {
            mode: GasMode::Auto,
            max_fee: None,
            priority_fee: None,
            base_fee_multiplier: 2.0,
            gas_multiplier: 1.2,
        },
        dry_run,
        use_flashbots: false,
        flashbots: Default::default(),
        gas_limit: Some(200_000),
        wallet_params: Default::default(),
    }
}

fn base_logic(sends: Arc<Mutex<Vec<Bytes>>>) -> RpcLogic {
    Arc::new(move |method, req| {
        use serde_json::json;
        match method {
            "eth_chainId" => json!({"jsonrpc":"2.0","id":1,"result":"0x1"}),
            // No reward field below. The fallback must ask this network for a tip.
            "eth_maxPriorityFeePerGas" => json!({"jsonrpc":"2.0","id":1,"result":"0x59682f00"}),
            "eth_feeHistory" => json!({
                "jsonrpc":"2.0","id":1,
                "result": {"baseFeePerGas": ["0x2540be400"]}
            }),
            "eth_getBalance" => {
                json!({"jsonrpc":"2.0","id":1,"result":"0x3635c9adc5dea00000"})
            }
            "eth_getTransactionCount" => json!({"jsonrpc":"2.0","id":1,"result":"0x0"}),
            "eth_estimateGas" => {
                json!({"jsonrpc":"2.0","id":1,"result": format!("0x{:x}", 120_000u64)})
            }
            "eth_sendRawTransaction" => {
                let raw_hex = req["params"][0].as_str().unwrap_or("0x");
                let raw = hex::decode(raw_hex.trim_start_matches("0x")).unwrap_or_default();
                if !raw.is_empty() {
                    sends.lock().unwrap().push(Bytes::from(raw));
                }
                json!({"jsonrpc":"2.0","id":1,"result":"0x2222222222222222222222222222222222222222222222222222222222222222"})
            }
            "eth_getTransactionReceipt" => json!({"jsonrpc":"2.0","id":1,"result": {
                "status": "0x1", "gasUsed": "0x186a0", "blockNumber": "0x2a"
            }}),
            _ => json!({"jsonrpc":"2.0","id":1,"result":null}),
        }
    })
}

/// `dry_run=true`: full prepare (auth-free raw flow: wallets, fees, calldata,
/// gas estimate) then a hard stop — zero `eth_sendRawTransaction` on the wire.
#[tokio::test]
async fn raw_mint_dry_run_preparation_stops_before_broadcast() {
    let sends: Arc<Mutex<Vec<Bytes>>> = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_rpc_mock(base_logic(sends.clone())).await;
    let rpc = RpcClient::new(vec![url])
        .for_verified_chain(1)
        .await
        .unwrap();
    let signers = test_signers();

    let results = minter_core::raw_mint::run_raw_mint(
        &signers, &rpc, 1, &raw_config(true), &minter_core::progress::NullReporter,
    )
    .await;

    assert_eq!(results.len(), 2, "every wallet gets a dry result");
    assert!(
        results.iter().all(|r| r.status == WalletStatus::DryRunOk),
        "all wallets must report DRY_RUN_OK, got {:?}",
        results.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert!(
        results.iter().all(|r| r.tx_hash.is_none()),
        "a dry run never produces a tx hash"
    );
    assert!(
        sends.lock().unwrap().is_empty(),
        "dry_run=true must not reach eth_sendRawTransaction"
    );
}

/// `dry_run=false` (LIVE): the same command must reach the mock's
/// `eth_sendRawTransaction` and confirm via the receipt — proving the dry-run
/// branch is a real gate, not a broken pipeline.
#[tokio::test]
async fn raw_mint_live_path_reaches_broadcast_and_confirms() {
    let sends: Arc<Mutex<Vec<Bytes>>> = Arc::new(Mutex::new(Vec::new()));
    let url = spawn_rpc_mock(base_logic(sends.clone())).await;
    let rpc = RpcClient::new(vec![url])
        .for_verified_chain(1)
        .await
        .unwrap();
    let signers = test_signers();

    let results = minter_core::raw_mint::run_raw_mint(
        &signers, &rpc, 1, &raw_config(false), &minter_core::progress::NullReporter,
    )
    .await;

    assert_eq!(results.len(), 2);
    assert_eq!(
        sends.lock().unwrap().len(),
        2,
        "LIVE path broadcasts one tx per wallet"
    );
    assert!(
        results.iter().all(|r| r.status == WalletStatus::Confirmed),
        "receipt-based confirmation expected, got {:?}",
        results.iter().map(|r| r.status).collect::<Vec<_>>()
    );
    assert!(results.iter().all(|r| r.tx_hash.is_some()));
}

fn bsc_session(urls: &[String]) -> Session {
    let mut session = Session::new("/dev/null/keys.vault", "/dev/null/.env");
    session.env.clear();
    session.env.insert("RPC_URLS_BSC".into(), urls.join(","));
    session
}

async fn detection_rpc(chain_response: serde_json::Value) -> (String, Arc<Mutex<Vec<String>>>) {
    let methods = Arc::new(Mutex::new(Vec::new()));
    let log = methods.clone();
    let url = spawn_rpc_mock(Arc::new(move |method, req| {
        log.lock().unwrap().push(method.to_string());
        let response = match method {
            "eth_chainId" => chain_response.clone(),
            "eth_getCode" => json!({"result":"0x608063a0712d68"}),
            "eth_getStorageAt" => json!({"result":"0x"}),
            "eth_call" => json!({"result":"0x"}),
            _ => json!({"error":{"code":-32601,"message":"not implemented"}}),
        };
        let mut response = response;
        response["jsonrpc"] = json!("2.0");
        response["id"] = req["id"].clone();
        response
    }))
    .await;
    (url, methods)
}

#[tokio::test]
async fn raw_detection_never_reads_from_unverified_endpoints() {
    let contract = format!("{:?}", raw_config(true).contract);
    for unverified_chain in [
        json!({"result":"0x1"}),
        json!({"error":{"code":-32603,"message":"chainId unavailable"}}),
    ] {
        let (primary, primary_methods) = detection_rpc(unverified_chain).await;
        let (fallback, fallback_methods) = detection_rpc(json!({"result":"0x38"})).await;
        let report = bsc_session(&[primary, fallback])
            .detect_raw_mint("bsc", &contract, "", 1)
            .await
            .unwrap();
        assert!(
            report
                .stages
                .iter()
                .any(|stage| { stage.plan.as_ref().is_some_and(|plan| plan.check == "ok") })
        );
        assert_eq!(*primary_methods.lock().unwrap(), ["eth_chainId"]);
        let methods = fallback_methods.lock().unwrap();
        assert!(methods.iter().any(|m| m == "eth_getCode"));
        assert!(methods.iter().any(|m| m == "eth_call"));
    }
}

#[tokio::test]
async fn raw_detection_fails_closed_without_an_rpc_on_the_selected_chain() {
    let (url, methods) = detection_rpc(json!({"result":"0x1"})).await;
    let error = bsc_session(&[url])
        .detect_raw_mint("bsc", &format!("{:?}", raw_config(true).contract), "", 1)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("expected chainId 56"));
    assert_eq!(*methods.lock().unwrap(), ["eth_chainId"]);
}

#[tokio::test]
async fn both_raw_mint_engines_use_the_verified_chain_for_eip1559_signing() {
    for engine in [ExecutionEngine::Legacy, ExecutionEngine::Strategy] {
        let sends = Arc::new(Mutex::new(Vec::new()));
        let chain_checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let checks = chain_checks.clone();
        let logic = base_logic(sends.clone());
        let url = spawn_rpc_mock(Arc::new(move |method, req| {
            if method == "eth_chainId" {
                let previous = checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let chain = if engine == ExecutionEngine::Legacy && previous > 0 {
                    "0x1"
                } else {
                    "0x38"
                };
                json!({"jsonrpc":"2.0","id":req["id"],"result":chain})
            } else {
                logic(method, req)
            }
        }))
        .await;
        let (unverified, unverified_methods) = detection_rpc(json!({"result":"0x1"})).await;
        let mut session = bsc_session(&[unverified, url]);
        session.signers = test_signers();
        session.settings.strategy_execution.engine = engine;
        let contract = format!("{:?}", raw_config(false).contract);
        let rows = session
            .raw_mint(
                "bsc",
                &contract,
                "mint(uint256)",
                vec!["1".into()],
                "0",
                false,
                "LIVE",
                None,
                false,
                None,
                None,
                None,
                Some(200_000),
                Default::default(),
                &minter_core::progress::NullReporter,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(*unverified_methods.lock().unwrap(), ["eth_chainId"]);
        let sent = sends.lock().unwrap();
        assert_eq!(sent.len(), 2, "{engine:?}: {rows:?}");
        for raw in sent.iter() {
            let envelope = TxEnvelope::decode_2718(&mut raw.as_ref()).unwrap();
            assert!(matches!(envelope, TxEnvelope::Eip1559(_)));
            assert_eq!(envelope.chain_id(), Some(56));
        }
        if engine == ExecutionEngine::Legacy {
            assert_eq!(chain_checks.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }
}
