use std::sync::{Arc, Mutex};

use alloy::consensus::{Transaction, TxEnvelope};
use alloy::eips::Decodable2718;
use alloy_primitives::Address;
use minter_core::rpc::RpcClient;
use minter_core::sweep::{SweepEthConfig, run_sweep_eth};
use minter_core::{GasParams, Session, Signer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const ZERO: &str = "0x0000000000000000000000000000000000000000";
const DESTINATION: &str = "0x0000000000000000000000000000000000000001";

struct MockRpc {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl MockRpc {
    async fn start(chain_id: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = requests.clone();
        let chain_id = chain_id.to_owned();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':') {
                        if key.eq_ignore_ascii_case("content-length") {
                            content_length = value.trim().parse().unwrap();
                        }
                    }
                }
                if content_length == 0 {
                    continue;
                }
                let mut body = vec![0; content_length];
                stream.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                received.lock().unwrap().push(request.clone());
                let result = match request["method"].as_str().unwrap() {
                    "eth_chainId" => json!(chain_id),
                    "eth_feeHistory" => json!({
                        "baseFeePerGas": ["0x3b9aca00"], "reward": [["0x3b9aca00"]]
                    }),
                    "eth_getCode" => json!("0x"),
                    "eth_getBalance" => json!("0xde0b6b3a7640000"),
                    "eth_getTransactionCount" => json!("0x7"),
                    "eth_sendRawTransaction" => json!(format!("0x{}", "11".repeat(32))),
                    "eth_getTransactionReceipt" => json!({
                        "status": "0x1", "gasUsed": "0x5208", "blockNumber": "0x1234"
                    }),
                    method => panic!("unexpected RPC method: {method}"),
                };
                let body = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.to_string().len()
                );
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }

    fn methods(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request["method"].as_str().unwrap().to_owned())
            .collect()
    }
}

impl Drop for MockRpc {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn session(rpcs: &[&MockRpc]) -> Session {
    let mut session = Session::with_paths("", "", "");
    let urls = rpcs.iter().map(|rpc| rpc.url.as_str()).collect::<Vec<_>>();
    session.env.clear();
    session
        .env
        .insert("RPC_URLS_ETHEREUM".into(), urls.join(","));
    session.signers.push(Signer::random());
    session
}

#[tokio::test]
async fn session_rejects_zero_destination_without_rpc() {
    let rpc = MockRpc::start("0x1").await;
    let session = session(&[&rpc]);
    for dry_run in [true, false] {
        let error = session
            .sweep_eth("ethereum", ZERO, dry_run, "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("zero address"));
    }
    assert!(rpc.methods().is_empty());
}

#[tokio::test]
async fn runner_rejects_zero_destination_without_rpc() {
    let mock = MockRpc::start("0x1").await;
    let rpc = RpcClient::new(vec![mock.url.clone()]);
    let signers = [Signer::random()];
    for dry_run in [true, false] {
        let config = SweepEthConfig {
            destination: Address::ZERO,
            gas: GasParams::from_env(&Default::default()),
            dry_run,
        };
        assert!(run_sweep_eth(&signers, &rpc, &config).await.is_empty());
    }
    assert!(mock.methods().is_empty());
}

#[tokio::test]
async fn session_requires_known_network_without_rpc() {
    let rpc = MockRpc::start("0x1").await;
    let session = session(&[&rpc]);
    for (chain, expected) in [("  ", "Network required"), ("unknown", "Unknown network")] {
        let error = session
            .sweep_eth(chain, DESTINATION, true, "")
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert!(rpc.methods().is_empty());
}

#[tokio::test]
async fn pin_discards_wrong_and_invalid_chain_ids() {
    let wrong = MockRpc::start("0x2105").await;
    let invalid = MockRpc::start("not-hex").await;
    let confirmed = MockRpc::start("0x1").await;
    let rpc = RpcClient::new(vec![
        wrong.url.clone(),
        invalid.url.clone(),
        confirmed.url.clone(),
    ]);
    let pinned = rpc.pin_to_chain_id(1).await.unwrap();
    assert_eq!(pinned.chain_id().await.unwrap(), 1);
    pinned.balance(&Address::ZERO).await.unwrap();
    assert_eq!(wrong.methods(), ["eth_chainId"]);
    assert_eq!(invalid.methods(), ["eth_chainId"]);
    assert_eq!(confirmed.methods(), ["eth_chainId", "eth_getBalance"]);
}

#[tokio::test]
async fn dry_run_uses_only_confirmed_rpc_and_does_not_broadcast() {
    let wrong = MockRpc::start("0x2105").await;
    let confirmed = MockRpc::start("0x1").await;
    let rows = session(&[&wrong, &confirmed])
        .sweep_eth("ethereum", DESTINATION, true, "")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "DRY_RUN_OK");
    assert_eq!(wrong.methods(), ["eth_chainId"]);
    assert_eq!(
        confirmed.methods(),
        [
            "eth_chainId",
            "eth_feeHistory",
            "eth_getCode",
            "eth_getBalance"
        ],
    );
}

#[tokio::test]
async fn live_sweep_uses_confirmed_rpc_and_signs_for_requested_chain() {
    let wrong = MockRpc::start("0x2105").await;
    let confirmed = MockRpc::start("0x1").await;
    let rows = session(&[&wrong, &confirmed])
        .sweep_eth("ethereum", DESTINATION, false, "")
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "CONFIRMED");
    assert_eq!(wrong.methods(), ["eth_chainId"]);
    assert_eq!(
        confirmed.methods(),
        [
            "eth_chainId",
            "eth_feeHistory",
            "eth_getCode",
            "eth_getBalance",
            "eth_getTransactionCount",
            "eth_sendRawTransaction",
            "eth_getTransactionReceipt",
        ],
    );
    let requests = confirmed.requests.lock().unwrap();
    let raw = requests
        .iter()
        .find(|request| request["method"] == "eth_sendRawTransaction")
        .unwrap();
    let raw = raw["params"][0]
        .as_str()
        .unwrap()
        .strip_prefix("0x")
        .unwrap();
    let bytes = hex::decode(raw).unwrap();
    let tx = TxEnvelope::decode_2718(&mut bytes.as_slice()).unwrap();
    assert_eq!(tx.chain_id(), Some(1));
    assert_eq!(tx.nonce(), 7);
    assert_eq!(tx.to(), Some(DESTINATION.parse().unwrap()));
}

#[tokio::test]
async fn sweep_fails_without_confirmed_rpc() {
    let base = MockRpc::start("0x2105").await;
    let polygon = MockRpc::start("0x89").await;
    let error = session(&[&base, &polygon])
        .sweep_eth("ethereum", DESTINATION, false, "")
        .await
        .unwrap_err()
        .to_string();
    for expected in [
        "No RPC confirmed for chain ID 1",
        "chain ID 8453",
        "chain ID 137",
    ] {
        assert!(error.contains(expected), "{error}");
    }
    assert_eq!(base.methods(), ["eth_chainId"]);
    assert_eq!(polygon.methods(), ["eth_chainId"]);
}
