use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

use alloy_primitives::{Address, U256, address};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;

const NFT: Address = address!("1111111111111111111111111111111111111111");
const IMPL: Address = address!("2222222222222222222222222222222222222222");
const WALLET: Address = address!("3333333333333333333333333333333333333333");
const NOW: u64 = 1_800_000_000;

/// Contract mocked by signature: unknown calls revert.
#[derive(Default)]
struct Mock {
    code: HashMap<Address, Vec<u8>>,
    calls: HashMap<(Address, String), String>,
    storage: Option<Address>,
}

fn words(values: &[U256]) -> String {
    let mut out = String::from("0x");
    for v in values {
        out.push_str(&hex::encode(v.to_be_bytes::<32>()));
    }
    out
}

fn num(v: u64) -> U256 {
    U256::from(v)
}

fn addr_word(a: Address) -> U256 {
    U256::from_be_slice(a.as_slice())
}

impl Mock {
    fn with_code(mut self, at: Address, signatures: &[&str]) -> Self {
        let mut code = vec![0x60, 0x80];
        for s in signatures {
            code.push(0x63);
            code.extend_from_slice(&function_selector(s));
        }
        self.code.insert(at, code);
        self
    }

    fn on(mut self, to: Address, sig: &str, args: &[String], reply: String) -> Self {
        let data = build_calldata(sig, args).unwrap();
        self.calls.insert((to, data.to_string()), reply);
        self
    }

    /// Accept any call with this selector (used for the mint dry run).
    fn accepts(mut self, to: Address, sig: &str) -> Self {
        let selector = format!("0x{}", hex::encode(function_selector(sig)));
        self.calls.insert((to, selector), "0x".into());
        self
    }
}

impl ChainReader for Mock {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        match method {
            "eth_getCode" => {
                let at: Address = serde_json::from_value(params[0].clone())?;
                Ok(json!(format!(
                    "0x{}",
                    hex::encode(self.code.get(&at).cloned().unwrap_or_default())
                )))
            }
            "eth_getStorageAt" => Ok(json!(words(&[self
                .storage
                .map(addr_word)
                .unwrap_or_default()]))),
            "eth_call" => {
                let to: Address = serde_json::from_value(params[0]["to"].clone())?;
                let data = params[0]["data"].as_str().unwrap().to_string();
                self.calls
                    .get(&(to, data.clone()))
                    .or_else(|| self.calls.get(&(to, data[..10].to_string())))
                    .map(|r| json!(r))
                    .ok_or_else(|| anyhow!("execution reverted"))
            }
            _ => Err(anyhow!("unexpected method {method}")),
        }
    }
}

fn opts(quantity: u64) -> DetectOptions {
    DetectOptions {
        quantity,
        now: NOW,
        from: Some(WALLET),
    }
}

const WEI_001: u64 = 10_000_000_000_000_000;

#[tokio::test]
async fn generic_priced_public_mint() {
    let mock = Mock::default()
        .with_code(
            NFT,
            &[
                "publicMint(uint256)",
                "mint(address,uint256)",
                "ownerMint(address,uint256)",
                "mintPrice()",
                "maxPerWallet()",
                "publicSaleActive()",
                "whitelistMint(uint256,bytes32[])",
                "whitelistPrice()",
            ],
        )
        .on(NFT, "mintPrice()", &[], words(&[num(WEI_001)]))
        .on(NFT, "maxPerWallet()", &[], words(&[num(5)]))
        .on(NFT, "publicSaleActive()", &[], words(&[num(1)]))
        .on(NFT, "whitelistPrice()", &[], words(&[num(WEI_001 / 2)]))
        .accepts(NFT, "publicMint(uint256)");
    let r = detect(&mock, NFT, &[], opts(3)).await.unwrap();

    assert_eq!(r.kind, "generic");
    let s = &r.stages[0];
    assert_eq!((s.name.as_str(), s.status.as_str()), ("public", "live"));
    assert_eq!(s.price_eth.as_deref(), Some("0.01"));
    assert_eq!(s.per_wallet_limit, Some(5));
    let p = s.plan.as_ref().unwrap();
    assert_eq!(p.function, "publicMint(uint256)");
    assert_eq!(p.params, ["3"]);
    assert_eq!(p.value_eth, "0.03");
    assert_eq!(p.check, "ok");
    assert_eq!(r.other_functions, ["mint(address,uint256)"]);
    let wl = &r.stages[1];
    assert!(wl.allowlist && wl.plan.is_none());
    assert_eq!(wl.price_eth.as_deref(), Some("0.005"));
}

#[tokio::test]
async fn generic_switches_to_the_candidate_that_passes_the_dry_run() {
    let mock = Mock::default()
        .with_code(NFT, &["publicMint(uint256)", "mint(address,uint256)"])
        .accepts(NFT, "mint(address,uint256)");
    let r = detect(&mock, NFT, &[], opts(2)).await.unwrap();
    let p = r.stages[0].plan.as_ref().unwrap();
    assert_eq!(p.function, "mint(address,uint256)");
    assert_eq!(p.params, [WALLET_PLACEHOLDER, "2"]);
    assert_eq!(p.check, "ok");
    assert!(r.warnings.iter().any(|w| w.contains("no price getter")));
    assert_eq!(r.other_functions, ["publicMint(uint256)"]);
}

#[tokio::test]
async fn generic_paused_upcoming_and_unpriced() {
    let paused = Mock::default()
        .with_code(NFT, &["mint(uint256)", "price()", "paused()"])
        .on(NFT, "price()", &[], words(&[num(WEI_001)]))
        .on(NFT, "paused()", &[], words(&[num(1)]));
    let r = detect(&paused, NFT, &[], opts(1)).await.unwrap();
    assert_eq!(r.stages[0].status, "paused");
    assert!(
        r.stages[0]
            .plan
            .as_ref()
            .unwrap()
            .check
            .starts_with("reverted")
    );

    let later = Mock::default()
        .with_code(NFT, &["mint(uint256)", "publicSaleStartTime()"])
        .on(NFT, "publicSaleStartTime()", &[], words(&[num(NOW + 60)]));
    let r = detect(&later, NFT, &[], opts(1)).await.unwrap();
    assert_eq!(r.stages[0].status, "upcoming");
    assert_eq!(r.stages[0].start_time, Some(NOW + 60));
    assert!(r.stages[0].price_eth.is_none());
    assert!(r.stages[0].note.contains("price not found"));
}

#[tokio::test]
async fn proxy_functions_and_explorer_abi_names_are_found() {
    let mut mock = Mock::default()
        .with_code(NFT, &[])
        .with_code(IMPL, &["mintMyToken(uint256)", "adminMint(uint256)"])
        .accepts(NFT, "mintMyToken(uint256)");
    mock.storage = Some(IMPL);
    let abi = [
        "adminMint(uint256)".to_string(),
        "mintMyToken(uint256)".to_string(),
    ];
    let r = detect(&mock, NFT, &abi, opts(1)).await.unwrap();
    assert_eq!(
        r.implementation.as_deref(),
        Some(IMPL.to_checksum(None).as_str())
    );
    assert_eq!(
        r.stages[0].plan.as_ref().unwrap().function,
        "mintMyToken(uint256)"
    );
    assert!(r.other_functions.is_empty());
}

#[tokio::test]
async fn nothing_to_mint_and_bad_targets() {
    let token = Mock::default().with_code(NFT, &["transfer(address,uint256)"]);
    let r = detect(&token, NFT, &[], opts(1)).await.unwrap();
    assert_eq!(r.kind, "unknown");
    assert!(r.stages.is_empty() && !r.warnings.is_empty());

    assert!(detect(&Mock::default(), NFT, &[], opts(1)).await.is_err());
    assert!(detect(&token, SEADROP, &[], opts(1)).await.is_err());
}

fn condition(start: u64, limit: U256, merkle: bool, price: u64, currency: Address) -> String {
    words(&[
        num(32),
        num(start),
        num(100),
        num(1),
        limit,
        num(merkle as u64),
        num(price),
        addr_word(currency),
        num(256),
        num(0),
    ])
}

#[tokio::test]
async fn thirdweb_1155_phases() {
    let id = |v: u64| v.to_string();
    let mock = Mock::default()
        .with_code(NFT, &[CLAIM_1155, "nextTokenIdToMint()"])
        .on(NFT, "nextTokenIdToMint()", &[], words(&[num(1)]))
        .on(
            NFT,
            "claimCondition(uint256)",
            &[id(0)],
            words(&[num(4), num(3)]),
        )
        .on(
            NFT,
            "getClaimConditionById(uint256,uint256)",
            &[id(0), id(4)],
            condition(NOW - 100, U256::ZERO, true, 0, NATIVE_TOKEN),
        )
        .on(
            NFT,
            "getClaimConditionById(uint256,uint256)",
            &[id(0), id(5)],
            condition(NOW - 10, num(2), false, WEI_001, NATIVE_TOKEN),
        )
        .on(
            NFT,
            "getClaimConditionById(uint256,uint256)",
            &[id(0), id(6)],
            condition(NOW + 500, U256::MAX, false, 5, IMPL),
        )
        .accepts(NFT, CLAIM_1155);
    let r = detect(&mock, NFT, &[], opts(2)).await.unwrap();
    assert_eq!(r.kind, "thirdweb-erc1155");
    let status: Vec<&str> = r.stages.iter().map(|s| s.status.as_str()).collect();
    assert_eq!(status, ["ended", "live", "upcoming"]);
    assert!(r.stages[0].plan.is_none() && r.stages[0].allowlist);
    let p = r.stages[1].plan.as_ref().unwrap();
    assert_eq!(p.function, CLAIM_1155);
    assert_eq!(
        &p.params[..4],
        [WALLET_PLACEHOLDER, "0", "2", &format!("{NATIVE_TOKEN:?}")]
    );
    assert_eq!(p.value_eth, "0.02");
    assert_eq!(p.check, "ok");
    assert_eq!(r.stages[2].currency, Some(IMPL.to_checksum(None)));
    assert!(r.stages[2].plan.is_none() && r.stages[2].price_eth.is_none());
}

#[tokio::test]
async fn seadrop_gated_stages_and_restricted_fee_recipient() {
    let arg = [format!("{NFT:?}")];
    let mock = Mock::default()
        .with_code(NFT, &["mintSeaDrop(address,uint256)"])
        .on(
            SEADROP,
            "getPublicDrop(address)",
            &arg,
            words(&[
                num(WEI_001),
                num(NOW + 100),
                num(NOW + 200),
                num(2),
                num(1000),
                num(1),
            ]),
        )
        .on(
            SEADROP,
            "getAllowListMerkleRoot(address)",
            &arg,
            words(&[num(7)]),
        )
        .on(
            SEADROP,
            "getSigners(address)",
            &arg,
            words(&[num(32), num(0)]),
        );
    let r = detect(&mock, NFT, &[], opts(1)).await.unwrap();
    assert_eq!(r.kind, "seadrop");
    assert_eq!(r.stages[0].status, "upcoming");
    // Restricted and nothing allowed: no call can succeed.
    assert!(r.stages[0].plan.is_none());
    assert_eq!(r.stages[1].name, "allowlist");
    assert_eq!(r.stages.len(), 2);
}

#[tokio::test]
async fn detect_best_prefers_the_mintable_contract() {
    let mock = Mock::default()
        .with_code(IMPL, &["transfer(address,uint256)"])
        .with_code(NFT, &["mint(uint256)"])
        .accepts(NFT, "mint(uint256)");
    let r = detect_best(&mock, "base", &[WALLET, IMPL, NFT], opts(1), false)
        .await
        .unwrap();
    assert_eq!(r.contract, NFT.to_checksum(None));
    assert!(r.other_contracts.is_empty());
}

#[test]
fn url_parsing() {
    assert_eq!(
        opensea_slug("https://opensea.io/collection/cool-cats/overview").as_deref(),
        Some("cool-cats")
    );
    assert_eq!(opensea_slug("https://example.com/collection/x"), None);
    let reply = json!({ "data": { "collectionBySlug": { "contracts": [
        { "contractAddress": format!("{NFT:?}"), "chain": { "identifier": "matic" } },
        { "contractAddress": format!("{IMPL:?}"), "chain": { "identifier": "base" } },
    ] } } });
    assert_eq!(slug_contracts(&reply, "polygon"), [NFT]);
    assert!(slug_contracts(&reply, "ethereum").is_empty());
    for bad in [
        "http://localhost:8080/",
        "http://mint.localhost./",
        "http://127.0.0.1/",
        "http://192.168.1.1/",
        "http://169.254.169.254/",
        "http://100.64.0.1/",
        "http://224.0.0.1/",
        "http://[::1]/",
        "http://[::ffff:192.168.1.1]/",
        "http://[fc00::1]/",
        "http://[fe80::1]/",
        "http://[ff02::1]/",
        "file:///etc/passwd",
    ] {
        assert!(
            !is_public_web_url(&reqwest::Url::parse(bad).unwrap()),
            "{bad}"
        );
    }
    let page = format!(
        r#"<a href="x">{SEADROP:?}</a> const x="{IMPL:?}"; {{contractAddress:"{NFT:?}"}} 0x{}"#,
        "a".repeat(64)
    );
    assert_eq!(rank_addresses(scan_addresses(&page)), [NFT, IMPL]);
    let html = r#"<script src="/a.js"></script><script src="https://cdn.other/b.js"></script>"#;
    let base = reqwest::Url::parse("https://mint.example/x").unwrap();
    assert_eq!(script_sources(html, &base), [base.join("/a.js").unwrap()]);
}

#[tokio::test]
async fn address_inside_url_needs_no_fetch() {
    let url = format!("https://mint.example/{NFT:?}");
    assert_eq!(candidates_from_url(&url).await.unwrap(), [NFT]);
    assert!(candidates_from_url("http://10.0.0.1/").await.is_err());
}

struct MockDns(Vec<SocketAddr>);

impl Resolve for MockDns {
    fn resolve(&self, _: Name) -> Resolving {
        let addrs: Addrs = Box::new(self.0.clone().into_iter());
        Box::pin(std::future::ready(Ok(addrs)))
    }
}

#[tokio::test]
async fn mint_site_dns_requires_nonempty_public_answers() {
    let name = || "mint.example".parse::<Name>().unwrap();
    let public = [
        "8.8.8.8:0".parse().unwrap(),
        "[2606:4700::1]:0".parse().unwrap(),
    ];
    let resolved = PublicDns(MockDns(public.to_vec())).resolve(name()).await;
    assert_eq!(resolved.ok().unwrap().collect::<Vec<_>>(), public);

    for (answers, kind) in [
        (vec![], io::ErrorKind::NotFound),
        (
            vec!["127.0.0.1:0".parse().unwrap()],
            io::ErrorKind::PermissionDenied,
        ),
        (
            vec![public[0], "[::ffff:10.0.0.1]:0".parse().unwrap()],
            io::ErrorKind::PermissionDenied,
        ),
    ] {
        let err = PublicDns(MockDns(answers))
            .resolve(name())
            .await
            .err()
            .unwrap();
        assert_eq!(err.downcast_ref::<io::Error>().unwrap().kind(), kind);
    }
}

fn assert_private_dns_error(err: anyhow::Error) {
    assert!(
        err.chain().any(|e| e
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied
                && e.to_string() == "mint site DNS returned a non-public address")),
        "{err:#}"
    );
}

#[tokio::test]
async fn mint_site_client_rejects_private_dns_answers() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = mint_site_client(MockDns(vec![listener.local_addr().unwrap()]))
        .build()
        .unwrap();
    let url = reqwest::Url::parse("http://mint.example/").unwrap();
    assert!(is_public_web_url(&url));
    tokio::select! {
        result = fetch_text(&client, url) => assert_private_dns_error(result.unwrap_err()),
        _ = listener.accept() => panic!("mint site client connected to the private address"),
    }
}

#[tokio::test]
async fn mint_site_client_checks_dns_and_literals_after_redirects() {
    for dns_error in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        let location = if dns_error {
            "http://redirect.example/".to_owned()
        } else {
            format!("http://{target_addr}/")
        };
        // Only the first hop is overridden so the test can serve a local redirect.
        let client = mint_site_client(MockDns(vec![target_addr]))
            .resolve("mint.example", addr)
            .build()
            .unwrap();
        let server = async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        };
        let url = reqwest::Url::parse("http://mint.example/").unwrap();
        let (err, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::select! {
                result = async { tokio::join!(fetch_text(&client, url), server) } => result,
                _ = target.accept() => panic!("mint site client connected to the private redirect"),
            }
        })
        .await
        .unwrap();
        let err = err.unwrap_err();
        if dns_error {
            assert_private_dns_error(err);
        } else {
            assert!(
                err.chain()
                    .any(|e| e.to_string()
                        == "mint site redirect must target a public http(s) address"),
                "{err:#}"
            );
        }
    }
}

// ─── Recorded mainnet data ──────────────────────────────────────────────────

/// Replays `tests/fixtures/autodetect/*.json`.
struct Replay(Vec<(String, Value, Value)>);

impl ChainReader for Replay {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let (_, _, reply) = self
            .0
            .iter()
            .find(|(m, p, _)| m == method && *p == params)
            .ok_or_else(|| anyhow!("not recorded: {method} {params}"))?;
        match reply.get("error").and_then(Value::as_str) {
            Some(e) => Err(anyhow!("{e}")),
            None => Ok(reply["result"].clone()),
        }
    }
}

struct Recorder {
    rpc: RpcClient,
    log: Mutex<Vec<(String, Value, Value)>>,
}

impl ChainReader for Recorder {
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let out = self.rpc.call(method, params.clone()).await;
        let reply = match &out {
            Ok(v) => json!({ "result": v }),
            Err(e) => json!({ "error": e.to_string() }),
        };
        self.log
            .lock()
            .unwrap()
            .push((method.to_string(), params, reply));
        out
    }
}

/// Re-record a fixture (read-only calls):
/// `AUTODETECT_RECORD=name,rpc_url,contract cargo test record_fixture -- --ignored`
#[tokio::test]
#[ignore]
async fn record_fixture() {
    let spec = std::env::var("AUTODETECT_RECORD").unwrap();
    let [name, url, nft] = spec.split(',').collect::<Vec<_>>()[..] else {
        panic!("name,rpc_url,contract");
    };
    let rec = Recorder {
        rpc: RpcClient::new(vec![url.to_string()]),
        log: Mutex::default(),
    };
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    let options = DetectOptions {
        quantity: 1,
        now,
        from: None,
    };
    let report = detect(&rec, nft.parse().unwrap(), &[], options)
        .await
        .unwrap();
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    let fixture = json!({ "contract": nft, "now": now, "calls": *rec.log.lock().unwrap() });
    std::fs::write(
        format!(
            "{}/tests/fixtures/autodetect/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        ),
        serde_json::to_string_pretty(&fixture).unwrap(),
    )
    .unwrap();
}

async fn replay(fixture: &str) -> DetectReport {
    let f: Value = serde_json::from_str(fixture).unwrap();
    let calls = serde_json::from_value(f["calls"].clone()).unwrap();
    let options = DetectOptions {
        quantity: 1,
        now: f["now"].as_u64().unwrap(),
        from: None,
    };
    let nft = f["contract"].as_str().unwrap().parse().unwrap();
    detect(&Replay(calls), nft, &[], options).await.unwrap()
}

const SEADROP_LIVE: &str = include_str!("../tests/fixtures/autodetect/seadrop_live.json");
const SEADROP_UPCOMING: &str = include_str!("../tests/fixtures/autodetect/seadrop_upcoming.json");
const THIRDWEB_721: &str = include_str!("../tests/fixtures/autodetect/thirdweb_erc721.json");
const THIRDWEB_20: &str = include_str!("../tests/fixtures/autodetect/thirdweb_erc20.json");

#[tokio::test]
async fn recorded_seadrop_live_public_drop() {
    let r = replay(SEADROP_LIVE).await;
    assert_eq!(r.kind, "seadrop");
    let public = &r.stages[0];
    assert_eq!(public.status, "live");
    assert_eq!(public.price_eth.as_deref(), Some("0.0015"));
    assert_eq!(public.per_wallet_limit, Some(149));
    let p = public.plan.as_ref().unwrap();
    assert_eq!(p.target, SEADROP.to_checksum(None));
    assert_eq!(p.value_wei, "1500000000000000");
    assert_eq!(p.check, "ok");
    assert_eq!(r.stages[1].name, "signed");
}

#[tokio::test]
async fn recorded_seadrop_upcoming_public_drop() {
    let r = replay(SEADROP_UPCOMING).await;
    let public = &r.stages[0];
    assert_eq!(public.status, "upcoming");
    assert_eq!(public.start_time, Some(1_798_489_800));
    assert_eq!(public.price_eth.as_deref(), Some("0.0025"));
    assert_eq!(public.plan.as_ref().unwrap().check, "not checked");
}

#[tokio::test]
async fn recorded_thirdweb_erc721_claim() {
    let r = replay(THIRDWEB_721).await;
    assert_eq!(r.kind, "thirdweb-erc721");
    assert!(r.implementation.is_some());
    let s = &r.stages[0];
    assert_eq!(
        (s.status.as_str(), s.price_eth.as_deref()),
        ("live", Some("0.2"))
    );
    let p = s.plan.as_ref().unwrap();
    assert_eq!(p.function, CLAIM_721);
    assert_eq!(p.params[0], WALLET_PLACEHOLDER);
    assert_eq!(p.check, "ok");
}

#[tokio::test]
async fn recorded_thirdweb_token_drop_is_rejected() {
    let r = replay(THIRDWEB_20).await;
    assert!(r.stages.is_empty());
    assert!(r.warnings[0].contains("ERC-20"));
}
