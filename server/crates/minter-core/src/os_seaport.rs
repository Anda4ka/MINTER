//! Encode the Seaport call OpenSea returns in `fulfillment_data.transaction`.
//!
//! Docs: POST /api/v2/listings/fulfillment_data — `transaction.function` is the
//! Seaport method, `input_data` is that method's arguments, `calldata_suffix`
//! is the 4-byte OS attribution tag (does not change execution).

use alloy::sol;
use alloy::sol_types::SolCall;
use alloy_primitives::{Address, Bytes, FixedBytes, U256};
use anyhow::{Context, Result, bail};
use serde_json::Value;

sol! {
    struct AdditionalRecipient {
        uint256 amount;
        address recipient;
    }

    struct BasicOrderParameters {
        address considerationToken;
        uint256 considerationIdentifier;
        uint256 considerationAmount;
        address offerer;
        address zone;
        address offerToken;
        uint256 offerIdentifier;
        uint256 offerAmount;
        uint8 basicOrderType;
        uint256 startTime;
        uint256 endTime;
        bytes32 zoneHash;
        uint256 salt;
        bytes32 offererConduitKey;
        bytes32 fulfillerConduitKey;
        uint256 totalOriginalAdditionalRecipients;
        AdditionalRecipient[] additionalRecipients;
        bytes signature;
    }

    struct OfferItem {
        uint8 itemType;
        address token;
        uint256 identifierOrCriteria;
        uint256 startAmount;
        uint256 endAmount;
    }

    struct ConsiderationItem {
        uint8 itemType;
        address token;
        uint256 identifierOrCriteria;
        uint256 startAmount;
        uint256 endAmount;
        address recipient;
    }

    struct OrderParameters {
        address offerer;
        address zone;
        OfferItem[] offer;
        ConsiderationItem[] consideration;
        uint8 orderType;
        uint256 startTime;
        uint256 endTime;
        bytes32 zoneHash;
        uint256 salt;
        bytes32 conduitKey;
        uint256 totalOriginalConsiderationItems;
    }

    struct Order {
        OrderParameters parameters;
        bytes signature;
    }

    struct AdvancedOrder {
        OrderParameters parameters;
        uint120 numerator;
        uint120 denominator;
        bytes signature;
        bytes extraData;
    }

    struct CriteriaResolver {
        uint256 orderIndex;
        uint8 side;
        uint256 index;
        uint256 identifier;
        bytes32[] criteriaProof;
    }

    struct FulfillmentComponent {
        uint256 orderIndex;
        uint256 itemIndex;
    }

    struct Fulfillment {
        FulfillmentComponent[] offerComponents;
        FulfillmentComponent[] considerationComponents;
    }

    function fulfillBasicOrder(BasicOrderParameters parameters);
    function fulfillBasicOrder_efficient_6GL6yc(BasicOrderParameters parameters);
    function fulfillOrder(Order order, bytes32 fulfillerConduitKey);
    function fulfillAdvancedOrder(
        AdvancedOrder advancedOrder,
        CriteriaResolver[] criteriaResolvers,
        bytes32 fulfillerConduitKey,
        address recipient
    );
    function fulfillAvailableOrders(
        Order[] orders,
        FulfillmentComponent[][] offerFulfillments,
        FulfillmentComponent[][] considerationFulfillments,
        bytes32 fulfillerConduitKey,
        uint256 maximumFulfilled
    );
    function fulfillAvailableAdvancedOrders(
        AdvancedOrder[] advancedOrders,
        CriteriaResolver[] criteriaResolvers,
        FulfillmentComponent[][] offerFulfillments,
        FulfillmentComponent[][] considerationFulfillments,
        bytes32 fulfillerConduitKey,
        address recipient,
        uint256 maximumFulfilled
    );
    function matchOrders(Order[] orders, Fulfillment[] fulfillments);
    function matchAdvancedOrders(
        AdvancedOrder[] orders,
        CriteriaResolver[] criteriaResolvers,
        Fulfillment[] fulfillments,
        address recipient
    );
}

const ZERO32: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

pub fn function_name(tx: &Value) -> &str {
    tx.get("function")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .split('(')
        .next()
        .unwrap_or("")
        .trim()
}

pub fn encode_fulfill_tx(tx: &Value) -> Result<(Address, U256, Bytes)> {
    let to: Address = tx
        .get("to")
        .and_then(|v| v.as_str())
        .context("fulfill.to")?
        .parse()
        .context("fulfill.to parse")?;
    let value = parse_tx_value(tx)?;
    let input = tx.get("input_data").context("fulfill input_data")?;
    let name = function_name(tx);
    if name.is_empty() {
        bail!("fulfill: missing transaction.function");
    }
    let mut data = match name {
        "fulfillBasicOrder" => Bytes::from(
            fulfillBasicOrderCall {
                parameters: parse_basic(input)?,
            }
            .abi_encode(),
        ),
        "fulfillBasicOrder_efficient_6GL6yc" => Bytes::from(
            fulfillBasicOrder_efficient_6GL6ycCall {
                parameters: parse_basic(input)?,
            }
            .abi_encode(),
        ),
        "fulfillOrder" => Bytes::from(
            fulfillOrderCall {
                order: parse_order(input.get("order").unwrap_or(input))?,
                fulfillerConduitKey: parse_b256_opt(input.get("fulfillerConduitKey"))?,
            }
            .abi_encode(),
        ),
        "fulfillAdvancedOrder" => Bytes::from(
            fulfillAdvancedOrderCall {
                advancedOrder: parse_advanced(input.get("advancedOrder").unwrap_or(input))?,
                criteriaResolvers: parse_resolvers(input.get("criteriaResolvers"))?,
                fulfillerConduitKey: parse_b256_opt(input.get("fulfillerConduitKey"))?,
                recipient: parse_addr_opt(input.get("recipient"))?,
            }
            .abi_encode(),
        ),
        "fulfillAvailableOrders" => Bytes::from(
            fulfillAvailableOrdersCall {
                orders: parse_orders(input.get("orders"))?,
                offerFulfillments: parse_comp_grid(input.get("offerFulfillments"))?,
                considerationFulfillments: parse_comp_grid(input.get("considerationFulfillments"))?,
                fulfillerConduitKey: parse_b256_opt(input.get("fulfillerConduitKey"))?,
                maximumFulfilled: parse_u256(input.get("maximumFulfilled").unwrap_or(&Value::from(1)))?,
            }
            .abi_encode(),
        ),
        "fulfillAvailableAdvancedOrders" => Bytes::from(
            fulfillAvailableAdvancedOrdersCall {
                advancedOrders: parse_advanced_orders(
                    input
                        .get("advancedOrders")
                        .or_else(|| input.get("orders")),
                )?,
                criteriaResolvers: parse_resolvers(input.get("criteriaResolvers"))?,
                offerFulfillments: parse_comp_grid(input.get("offerFulfillments"))?,
                considerationFulfillments: parse_comp_grid(input.get("considerationFulfillments"))?,
                fulfillerConduitKey: parse_b256_opt(input.get("fulfillerConduitKey"))?,
                recipient: parse_addr_opt(input.get("recipient"))?,
                maximumFulfilled: parse_u256(input.get("maximumFulfilled").unwrap_or(&Value::from(1)))?,
            }
            .abi_encode(),
        ),
        "matchOrders" => Bytes::from(
            matchOrdersCall {
                orders: parse_orders(input.get("orders"))?,
                fulfillments: parse_fulfillments(input.get("fulfillments"))?,
            }
            .abi_encode(),
        ),
        "matchAdvancedOrders" => Bytes::from(
            matchAdvancedOrdersCall {
                orders: parse_advanced_orders(input.get("orders").or_else(|| input.get("advancedOrders")))?,
                criteriaResolvers: parse_resolvers(input.get("criteriaResolvers"))?,
                fulfillments: parse_fulfillments(input.get("fulfillments"))?,
                recipient: parse_addr_opt(input.get("recipient"))?,
            }
            .abi_encode(),
        ),
        other => bail!("unsupported Seaport function: {other}"),
    };
    if let Some(suf) = tx.get("calldata_suffix").and_then(|v| v.as_str()) {
        let extra = hex::decode(suf.trim_start_matches("0x")).unwrap_or_default();
        if !extra.is_empty() {
            let mut v = data.to_vec();
            v.extend_from_slice(&extra);
            data = Bytes::from(v);
        }
    }
    Ok((to, value, data))
}

fn parse_tx_value(tx: &Value) -> Result<U256> {
    if let Some(h) = tx.get("value_hex").and_then(|v| v.as_str()) {
        if let Ok(v) = parse_u256(&Value::String(h.to_string())) {
            return Ok(v);
        }
    }
    parse_u256(tx.get("value").unwrap_or(&Value::from("0")))
}

fn parse_u256(v: &Value) -> Result<U256> {
    if v.is_null() {
        return Ok(U256::ZERO);
    }
    if let Some(s) = v.as_str() {
        let s = s.trim();
        if s.is_empty() {
            return Ok(U256::ZERO);
        }
        if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            return U256::from_str_radix(hex, 16).context("u256 hex");
        }
        return s.parse::<U256>().context("u256 dec");
    }
    if let Some(n) = v.as_u64() {
        return Ok(U256::from(n));
    }
    if let Some(n) = v.as_i64() {
        return Ok(U256::from(n as u64));
    }
    bail!("u256: {v}")
}

fn parse_u8(v: Option<&Value>) -> Result<u8> {
    let n = parse_u256(v.unwrap_or(&Value::from(0)))?;
    u8::try_from(n).map_err(|_| anyhow::anyhow!("expected u8, got {n}"))
}

fn parse_u120(v: Option<&Value>, default: u64) -> Result<alloy_primitives::Uint<120, 2>> {
    let n = parse_u256(v.unwrap_or(&Value::from(default)))?;
    let as_u128 = u128::try_from(n).map_err(|_| anyhow::anyhow!("expected uint120, got {n}"))?;
    if as_u128 >= (1u128 << 120) {
        bail!("expected uint120, got {n}");
    }
    Ok(alloy_primitives::Uint::<120, 2>::from(as_u128))
}

fn parse_addr(s: &str) -> Result<Address> {
    s.trim().parse().with_context(|| format!("bad address {s}"))
}

fn parse_addr_opt(v: Option<&Value>) -> Result<Address> {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => parse_addr(s),
        _ => Ok(Address::ZERO),
    }
}

fn parse_b256(s: &str) -> Result<FixedBytes<32>> {
    s.trim().parse().context("bad bytes32")
}

fn parse_b256_opt(v: Option<&Value>) -> Result<FixedBytes<32>> {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => parse_b256(s),
        _ => parse_b256(ZERO32),
    }
}

fn parse_bytes(v: Option<&Value>) -> Result<Bytes> {
    let s = match v {
        Some(Value::String(s)) => s.as_str(),
        _ => "0x",
    };
    let h = s.trim().trim_start_matches("0x").trim_start_matches("0X");
    if h.is_empty() {
        return Ok(Bytes::new());
    }
    Ok(hex::decode(h).context("bytes hex")?.into())
}

fn parse_basic(input: &Value) -> Result<BasicOrderParameters> {
    let params = input.get("parameters").unwrap_or(input);
    let recips: Vec<AdditionalRecipient> = params
        .get("additionalRecipients")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|r| {
                    Some(AdditionalRecipient {
                        amount: parse_u256(r.get("amount")?).ok()?,
                        recipient: parse_addr(r.get("recipient")?.as_str()?).ok()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(BasicOrderParameters {
        considerationToken: parse_addr_opt(params.get("considerationToken"))?,
        considerationIdentifier: parse_u256(
            params
                .get("considerationIdentifier")
                .unwrap_or(&Value::from("0")),
        )?,
        considerationAmount: parse_u256(
            params
                .get("considerationAmount")
                .unwrap_or(&Value::from("0")),
        )?,
        offerer: parse_addr_opt(params.get("offerer"))?,
        zone: parse_addr_opt(params.get("zone"))?,
        offerToken: parse_addr_opt(params.get("offerToken"))?,
        offerIdentifier: parse_u256(params.get("offerIdentifier").unwrap_or(&Value::from("0")))?,
        offerAmount: parse_u256(params.get("offerAmount").unwrap_or(&Value::from("1")))?,
        basicOrderType: parse_u8(params.get("basicOrderType"))?,
        startTime: parse_u256(params.get("startTime").unwrap_or(&Value::from("0")))?,
        endTime: parse_u256(params.get("endTime").unwrap_or(&Value::from("0")))?,
        zoneHash: parse_b256_opt(params.get("zoneHash"))?,
        salt: parse_u256(params.get("salt").unwrap_or(&Value::from("0")))?,
        offererConduitKey: parse_b256_opt(params.get("offererConduitKey"))?,
        fulfillerConduitKey: parse_b256_opt(params.get("fulfillerConduitKey"))?,
        totalOriginalAdditionalRecipients: parse_u256(
            params
                .get("totalOriginalAdditionalRecipients")
                .unwrap_or(&Value::from(recips.len() as u64)),
        )?,
        additionalRecipients: recips,
        signature: parse_bytes(params.get("signature"))?,
    })
}

fn parse_offer_item(v: &Value) -> Result<OfferItem> {
    Ok(OfferItem {
        itemType: parse_u8(v.get("itemType"))?,
        token: parse_addr_opt(v.get("token"))?,
        identifierOrCriteria: parse_u256(
            v.get("identifierOrCriteria").unwrap_or(&Value::from("0")),
        )?,
        startAmount: parse_u256(v.get("startAmount").unwrap_or(&Value::from("0")))?,
        endAmount: parse_u256(v.get("endAmount").unwrap_or(&Value::from("0")))?,
    })
}

fn parse_consideration_item(v: &Value) -> Result<ConsiderationItem> {
    Ok(ConsiderationItem {
        itemType: parse_u8(v.get("itemType"))?,
        token: parse_addr_opt(v.get("token"))?,
        identifierOrCriteria: parse_u256(
            v.get("identifierOrCriteria").unwrap_or(&Value::from("0")),
        )?,
        startAmount: parse_u256(v.get("startAmount").unwrap_or(&Value::from("0")))?,
        endAmount: parse_u256(v.get("endAmount").unwrap_or(&Value::from("0")))?,
        recipient: parse_addr_opt(v.get("recipient"))?,
    })
}

fn parse_order_params(v: &Value) -> Result<OrderParameters> {
    let offer = v
        .get("offer")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_offer_item).collect::<Result<Vec<_>>>())
        .transpose()?
        .unwrap_or_default();
    let consideration = v
        .get("consideration")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .map(parse_consideration_item)
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    let orig = v
        .get("totalOriginalConsiderationItems")
        .cloned()
        .unwrap_or(Value::from(consideration.len() as u64));
    Ok(OrderParameters {
        offerer: parse_addr_opt(v.get("offerer"))?,
        zone: parse_addr_opt(v.get("zone"))?,
        offer,
        consideration,
        orderType: parse_u8(v.get("orderType"))?,
        startTime: parse_u256(v.get("startTime").unwrap_or(&Value::from("0")))?,
        endTime: parse_u256(v.get("endTime").unwrap_or(&Value::from("0")))?,
        zoneHash: parse_b256_opt(v.get("zoneHash"))?,
        salt: parse_u256(v.get("salt").unwrap_or(&Value::from("0")))?,
        conduitKey: parse_b256_opt(v.get("conduitKey").or_else(|| v.get("offererConduitKey")))?,
        totalOriginalConsiderationItems: parse_u256(&orig)?,
    })
}

fn parse_order(v: &Value) -> Result<Order> {
    let params = v.get("parameters").unwrap_or(v);
    Ok(Order {
        parameters: parse_order_params(params)?,
        signature: parse_bytes(v.get("signature"))?,
    })
}

fn parse_orders(v: Option<&Value>) -> Result<Vec<Order>> {
    v.and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_order).collect())
        .unwrap_or_else(|| Ok(Vec::new()))
}

fn parse_advanced(v: &Value) -> Result<AdvancedOrder> {
    let params = v.get("parameters").unwrap_or(v);
    Ok(AdvancedOrder {
        parameters: parse_order_params(params)?,
        numerator: parse_u120(v.get("numerator"), 1)?,
        denominator: parse_u120(v.get("denominator"), 1)?,
        signature: parse_bytes(v.get("signature"))?,
        extraData: parse_bytes(v.get("extraData"))?,
    })
}

fn parse_advanced_orders(v: Option<&Value>) -> Result<Vec<AdvancedOrder>> {
    v.and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_advanced).collect())
        .unwrap_or_else(|| Ok(Vec::new()))
}

fn parse_resolver(v: &Value) -> Result<CriteriaResolver> {
    let proofs = v
        .get("criteriaProof")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.as_str())
                .map(parse_b256)
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(CriteriaResolver {
        orderIndex: parse_u256(v.get("orderIndex").unwrap_or(&Value::from(0)))?,
        side: parse_u8(v.get("side"))?,
        index: parse_u256(v.get("index").unwrap_or(&Value::from(0)))?,
        identifier: parse_u256(v.get("identifier").unwrap_or(&Value::from(0)))?,
        criteriaProof: proofs,
    })
}

fn parse_resolvers(v: Option<&Value>) -> Result<Vec<CriteriaResolver>> {
    v.and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_resolver).collect())
        .unwrap_or_else(|| Ok(Vec::new()))
}

fn parse_comp(v: &Value) -> Result<FulfillmentComponent> {
    Ok(FulfillmentComponent {
        orderIndex: parse_u256(v.get("orderIndex").unwrap_or(&Value::from(0)))?,
        itemIndex: parse_u256(v.get("itemIndex").unwrap_or(&Value::from(0)))?,
    })
}

fn parse_comp_grid(v: Option<&Value>) -> Result<Vec<Vec<FulfillmentComponent>>> {
    let Some(rows) = v.and_then(|x| x.as_array()) else {
        return Ok(Vec::new());
    };
    rows.iter()
        .map(|row| {
            row.as_array()
                .context("fulfillment component row")?
                .iter()
                .map(parse_comp)
                .collect()
        })
        .collect()
}

fn parse_fulfillment(v: &Value) -> Result<Fulfillment> {
    let offer = v
        .get("offerComponents")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_comp).collect::<Result<Vec<_>>>())
        .transpose()?
        .unwrap_or_default();
    let cons = v
        .get("considerationComponents")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_comp).collect::<Result<Vec<_>>>())
        .transpose()?
        .unwrap_or_default();
    Ok(Fulfillment {
        offerComponents: offer,
        considerationComponents: cons,
    })
}

fn parse_fulfillments(v: Option<&Value>) -> Result<Vec<Fulfillment>> {
    v.and_then(|x| x.as_array())
        .map(|arr| arr.iter().map(parse_fulfillment).collect())
        .unwrap_or_else(|| Ok(Vec::new()))
}

/// What the operator clicked. Fulfillment calldata must bind to this NFT
/// and never spend more than the displayed listing price.
#[derive(Clone, Copy)]
pub struct FulfillBind {
    pub contract: Address,
    pub token_id: U256,
    pub chain_id: u64,
    pub max_value: U256,
    pub protocol: Option<Address>,
}

/// Dutch/dynamic listings may land cheaper. Never more than the book price.
pub fn assert_prepared_bound(
    tx: &Value,
    extra_orders: Option<&Value>,
    bind: &FulfillBind,
) -> Result<()> {
    if let Some(ch) = tx_chain_id(tx) {
        if ch != bind.chain_id {
            bail!(
                "fulfill chain {ch} != expected {} — refusing",
                bind.chain_id
            );
        }
    }
    let to: Address = tx
        .get("to")
        .and_then(|v| v.as_str())
        .context("fulfill.to")?
        .parse()
        .context("fulfill.to parse")?;
    if let Some(p) = bind.protocol {
        if !p.is_zero() && to != p {
            bail!("fulfill.to {to} != protocol {p}");
        }
    }
    let value = parse_tx_value(tx)?;
    if value > bind.max_value {
        bail!("fulfill value {value} > max {} — refusing", bind.max_value);
    }
    let nfts = offered_nfts(tx, extra_orders);
    if nfts.is_empty() {
        bail!("fulfill: no offered NFT in input_data");
    }
    let want = (bind.contract, bind.token_id);
    if !nfts.contains(&want) {
        let got = nfts
            .iter()
            .map(|(c, id)| format!("{c}#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "fulfill NFT {got} != expected {}#{} — refusing",
            bind.contract,
            bind.token_id
        );
    }
    Ok(())
}

fn tx_chain_id(tx: &Value) -> Option<u64> {
    tx.get("chain")
        .and_then(|v| v.as_u64())
        .or_else(|| tx.get("chain").and_then(|v| v.as_str())?.parse().ok())
}

pub fn offered_nfts(tx: &Value, extra_orders: Option<&Value>) -> Vec<(Address, U256)> {
    let mut out = Vec::new();
    if let Some(input) = tx.get("input_data") {
        push_basic_offer(input, &mut out);
        push_order_tree(input, &mut out);
        if let Some(arr) = input.get("criteriaResolvers").and_then(|v| v.as_array()) {
            // Criteria listings resolve the concrete token id here.
            for r in arr {
                if let (Some(id), Some(ord)) = (
                    r.get("identifier").and_then(|v| parse_u256(v).ok()),
                    r.get("orderIndex").and_then(|v| v.as_u64()).or(Some(0)),
                ) {
                    let _ = (id, ord);
                    if let Some((c, _)) = out.last().copied() {
                        if !out.iter().any(|n| n.1 == id) {
                            out.push((c, id));
                        }
                    }
                }
            }
        }
    }
    if let Some(orders) = extra_orders {
        push_order_tree(orders, &mut out);
        if let Some(arr) = orders.as_array() {
            for o in arr {
                push_order_tree(o, &mut out);
            }
        }
    }
    out
}

fn push_basic_offer(v: &Value, out: &mut Vec<(Address, U256)>) {
    let p = v.get("parameters").unwrap_or(v);
    let Some(tok) = p.get("offerToken").and_then(|x| x.as_str()) else {
        return;
    };
    let Ok(addr) = parse_addr(tok) else { return };
    let Ok(id) = parse_u256(p.get("offerIdentifier").unwrap_or(&Value::from("0"))) else {
        return;
    };
    out.push((addr, id));
}

fn push_order_tree(v: &Value, out: &mut Vec<(Address, U256)>) {
    if let Some(o) = v.get("order") {
        push_order_tree(o, out);
    }
    if let Some(o) = v.get("advancedOrder") {
        push_order_tree(o, out);
    }
    if let Some(arr) = v.get("orders").and_then(|x| x.as_array()) {
        for o in arr {
            push_order_tree(o, out);
        }
    }
    if let Some(arr) = v.get("advancedOrders").and_then(|x| x.as_array()) {
        for o in arr {
            push_order_tree(o, out);
        }
    }
    let p = v.get("parameters").unwrap_or(v);
    if let Some(offer) = p.get("offer").and_then(|x| x.as_array()) {
        for item in offer {
            let Some(tok) = item.get("token").and_then(|x| x.as_str()) else {
                continue;
            };
            let Ok(addr) = parse_addr(tok) else { continue };
            let Ok(id) =
                parse_u256(item.get("identifierOrCriteria").unwrap_or(&Value::from("0")))
            else {
                continue;
            };
            out.push((addr, id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_os_function_signature() {
        let tx = serde_json::json!({
            "function": "fulfillBasicOrder_efficient_6GL6yc((address,uint256,uint256,address,address,address,uint256,uint256,uint8,uint256,uint256,bytes32,uint256,bytes32,bytes32,uint256,(uint256,address)[],bytes))"
        });
        assert_eq!(function_name(&tx), "fulfillBasicOrder_efficient_6GL6yc");
    }

    #[test]
    fn encodes_live_basic_efficient_and_appends_suffix() {
        let tx = serde_json::from_str::<Value>(FIXTURE).unwrap()["fulfillment_data"]
            ["transaction"]
            .clone();
        let (to, value, data) = encode_fulfill_tx(&tx).expect("encode");
        assert_eq!(
            format!("{to:?}"),
            "0x0000000000000068f116a894984e2db1123eb395"
        );
        assert_eq!(value, U256::from(9_800_000_000_000_000u64));
        let sel = &data[..4];
        assert_eq!(sel, fulfillBasicOrder_efficient_6GL6ycCall::SELECTOR.as_slice());
        assert!(data.as_ref().ends_with(&[0xcd, 0xb4, 0x40, 0x11]));
        assert!(data.len() > 8);
    }

    #[test]
    fn encodes_fulfill_order_variant() {
        let tx = serde_json::json!({
            "function": "fulfillOrder((address,address,(uint8,address,uint256,uint256,uint256)[],(uint8,address,uint256,uint256,uint256,address)[],uint8,uint256,uint256,bytes32,uint256,bytes32,uint256),bytes,bytes32)",
            "to": "0x0000000000000068f116a894984e2db1123eb395",
            "value": "0",
            "input_data": {
                "order": {
                    "parameters": {
                        "offerer": "0x591a95b929c3d142af94b519d07462562c64a3b3",
                        "zone": "0x0000000000000000000000000000000000000000",
                        "offer": [{
                            "itemType": 2,
                            "token": "0xa80b65c0562d291a5e6e2b81e428c37d4f59cbf6",
                            "identifierOrCriteria": "1043",
                            "startAmount": "1",
                            "endAmount": "1"
                        }],
                        "consideration": [{
                            "itemType": 0,
                            "token": "0x0000000000000000000000000000000000000000",
                            "identifierOrCriteria": "0",
                            "startAmount": "1",
                            "endAmount": "1",
                            "recipient": "0x591a95b929c3d142af94b519d07462562c64a3b3"
                        }],
                        "orderType": 0,
                        "startTime": "1",
                        "endTime": "2",
                        "zoneHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
                        "salt": "1",
                        "conduitKey": "0x0000000000000000000000000000000000000000000000000000000000000000",
                        "totalOriginalConsiderationItems": 1
                    },
                    "signature": "0x11"
                },
                "fulfillerConduitKey": "0x0000000000000000000000000000000000000000000000000000000000000000"
            }
        });
        let (_, _, data) = encode_fulfill_tx(&tx).expect("encode fulfillOrder");
        assert_eq!(&data[..4], fulfillOrderCall::SELECTOR.as_slice());
    }

    #[test]
    fn bind_rejects_wrong_token_and_overpay() {
        let tx = serde_json::from_str::<Value>(FIXTURE).unwrap()["fulfillment_data"]
            ["transaction"]
            .clone();
        let contract: Address = "0xa80b65c0562d291a5e6e2b81e428c37d4f59cbf6"
            .parse()
            .unwrap();
        let ok = FulfillBind {
            contract,
            token_id: U256::from(1043u64),
            chain_id: 4663,
            max_value: U256::from(9_800_000_000_000_000u64),
            protocol: Some(
                "0x0000000000000068f116a894984e2db1123eb395"
                    .parse()
                    .unwrap(),
            ),
        };
        assert_prepared_bound(&tx, None, &ok).expect("bound");
        let mut cheap = ok;
        cheap.max_value = U256::from(1u64);
        assert!(assert_prepared_bound(&tx, None, &cheap)
            .unwrap_err()
            .to_string()
            .contains("max"));
        let mut wrong = ok;
        wrong.token_id = U256::from(1u64);
        assert!(assert_prepared_bound(&tx, None, &wrong)
            .unwrap_err()
            .to_string()
            .contains("NFT"));
        let mut dutch = ok;
        dutch.max_value = U256::from(20_000_000_000_000_000u64);
        assert_prepared_bound(&tx, None, &dutch).expect("cheaper than cap is ok");
    }

    const FIXTURE: &str = r#"{
      "fulfillment_data": {
        "transaction": {
          "function": "fulfillBasicOrder_efficient_6GL6yc((address,uint256,uint256,address,address,address,uint256,uint256,uint8,uint256,uint256,bytes32,uint256,bytes32,bytes32,uint256,(uint256,address)[],bytes))",
          "to": "0x0000000000000068f116a894984e2db1123eb395",
          "value": "9800000000000000",
          "value_hex": "0x22d10c4ecc8000",
          "input_data": {
            "parameters": {
              "considerationToken": "0x0000000000000000000000000000000000000000",
              "considerationIdentifier": "0",
              "considerationAmount": "9702000000000000",
              "offerer": "0x591a95b929c3d142af94b519d07462562c64a3b3",
              "zone": "0x0000000000000000000000000000000000000000",
              "offerToken": "0xa80b65c0562d291a5e6e2b81e428c37d4f59cbf6",
              "offerIdentifier": "1043",
              "offerAmount": "1",
              "basicOrderType": 0,
              "startTime": "1786992730",
              "endTime": "1787251930",
              "zoneHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
              "salt": "27855337018906766782546881864045825683096516384821792734250370754638276925150",
              "offererConduitKey": "0x61159fefdfada89302ed55f8b9e89e2d67d8258712b3a3f89aa88525877f1d5e",
              "fulfillerConduitKey": "0x61159fefdfada89302ed55f8b9e89e2d67d8258712b3a3f89aa88525877f1d5e",
              "totalOriginalAdditionalRecipients": "1",
              "additionalRecipients": [
                {"amount": "98000000000000", "recipient": "0x0000a26b00c1f0df003000390027140000faa719"}
              ],
              "signature": "0x33a902b547bce743c719dfe965194ab5e56acee8e9262cb915632caf544e69dc815ef73d21e2d98cd799ca372d0aa488da2b9877889a64cfd8a090645fd78a390000018cba53502468566c3ff67f32dbbb30c06bd1a495f09d7eb80d1373577b04dc43"
            }
          },
          "calldata_suffix": "0xcdb44011"
        }
      }
    }"#;
}
