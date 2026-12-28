use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy::consensus::{Transaction, TxEnvelope};
use alloy::eips::Decodable2718;
use alloy_primitives::Address;
use minter_core::api::collect_rpc_urls_for_chain;
use minter_core::{Session, Signer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinSet;

const RECIPIENTS: [&str; 2] = [
    "0x0000000000000000000000000000000000000001",
    "0x0000000000000000000000000000000000000002",
];
const CONTRACT: &str = "0x0000000000000000000000000000000000000003";

#[derive(Default)]
struct MockRpc {
    broadcasts: Mutex<Vec<(Address, u64)>>,
    balances: AtomicUsize,
    receipts: AtomicUsize,
    first_disperse_receipt: Notify,
    raw_mint_balance: Notify,
}

impl MockRpc {
    async fn handle(&self, stream: TcpStream) {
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
        let mut body = vec![0; content_length];
        stream.read_exact(&mut body).await.unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        let result = match request["method"].as_str().unwrap() {
            "eth_chainId" => json!("0x1"),
            "eth_feeHistory" => json!({
                "baseFeePerGas": ["0x3b9aca00"], "reward": [["0x3b9aca00"]]
            }),
            "eth_getBalance" => {
                if self.balances.fetch_add(1, Ordering::Relaxed) == 1 {
                    self.raw_mint_balance.notify_one();
                }
                json!("0xde0b6b3a7640000")
            }
            "eth_estimateGas" => json!("0x5208"),
            "eth_getTransactionCount" => {
                assert_eq!(request["params"][1], "pending");
                // Model a lagging RPC: even after a send, it returns the original nonce.
                json!("0x7")
            }
            "eth_sendRawTransaction" => {
                let raw = request["params"][0].as_str().unwrap();
                let bytes = hex::decode(raw.strip_prefix("0x").unwrap()).unwrap();
                let tx = TxEnvelope::decode_2718(&mut bytes.as_slice()).unwrap();
                assert_eq!(tx.chain_id(), Some(1));
                self.broadcasts
                    .lock()
                    .unwrap()
                    .push((tx.to().unwrap(), tx.nonce()));
                json!(tx.hash())
            }
            "eth_getTransactionReceipt" => {
                if self.receipts.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.first_disperse_receipt.notify_one();
                    self.raw_mint_balance.notified().await;
                }
                json!({"status": "0x1", "gasUsed": "0x5208", "blockNumber": "0x1234"})
            }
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
}

#[tokio::test]
async fn concurrent_raw_mint_and_disperse_use_distinct_nonces_with_stale_pending_rpc() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let rpc = Arc::new(MockRpc::default());
    let mut server = JoinSet::new();
    let handler = rpc.clone();
    server.spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (stream, _) = accepted.unwrap();
                    let handler = handler.clone();
                    connections.spawn(async move { handler.handle(stream).await });
                }
                Some(result) = connections.join_next() => result.unwrap(),
            }
        }
    });

    let mut session = Session::with_paths("", "", "");
    session.env.clear();
    session.env.insert("RPC_URLS_ETHEREUM".into(), url.clone());
    assert_eq!(
        collect_rpc_urls_for_chain(&session.env, Some("ethereum"), &[]),
        [url]
    );
    let signer = Signer::random();
    let from = format!("{:?}", signer.address());
    session.signers = [signer].into();
    let raw_mint_session = session.clone();
    let disperse_session = session.clone();

    let (disperse, mint) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            disperse_session.disperse(
                "ethereum",
                &from,
                RECIPIENTS.map(str::to_owned).to_vec(),
                "0.001",
                false,
            ),
            async {
                rpc.first_disperse_receipt.notified().await;
                raw_mint_session
                    .raw_mint("ethereum", CONTRACT, "mint()", vec![], "0", false, None)
                    .await
            },
        )
    })
    .await
    .expect("concurrent operations did not finish");

    let disperse = disperse.unwrap();
    let mint = mint.unwrap();
    assert_eq!(disperse.len(), 2);
    assert_eq!(mint.len(), 1);
    assert!(
        disperse
            .iter()
            .chain(&mint)
            .all(|row| row.status == "CONFIRMED"),
        "Disperse: {disperse:?}; Raw Mint: {mint:?}"
    );
    assert_eq!(
        *rpc.broadcasts.lock().unwrap(),
        [
            (RECIPIENTS[0].parse().unwrap(), 7),
            (RECIPIENTS[1].parse().unwrap(), 8),
            (CONTRACT.parse().unwrap(), 9),
        ]
    );
}
