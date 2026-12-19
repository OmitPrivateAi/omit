//! Minimal Ethereum JSON-RPC reader for the OmitCredits contract (eth_call, eth_getLogs,
//! eth_blockNumber, eth_chainId). No signing, no transactions.

use crate::{err, hex0x, hex_decode, keccak256, Error, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

/// Builds a new HTTP client. Through Tor each new client gets its own circuit, so a retry
/// leaves through a different exit node.
pub type ClientFactory = Arc<dyn Fn() -> Result<reqwest::Client> + Send + Sync>;

#[derive(Clone)]
pub struct Rpc {
    client: reqwest::Client,
    url: String,
    fresh: Option<ClientFactory>,
}

/// Attempts per RPC call. Public nodes rate-limit busy Tor exits, so a refused call is tried
/// again after a short wait, on a new circuit when a client factory is set.
const RPC_ATTEMPTS: u32 = 4;

/// Failures worth another attempt: the request did not reach the node or got no answer, the
/// node said it is overloaded (HTTP 429, 5xx) or rate-limited (JSON-RPC -32005, 429). Anything
/// else (a revert, a bad parameter) would fail again the same way.
fn retryable(status: Option<u16>, rpc_code: Option<i64>) -> bool {
    match (status, rpc_code) {
        (_, Some(code)) => code == -32005 || code == 429,
        (Some(s), None) => s == 429 || s >= 500,
        (None, None) => true,
    }
}

/// Rate weeks are 7 days, counted from the contract's `genesis` (`OmitCredits.WEEK_LENGTH`).
pub const WEEK_SECS: u64 = 7 * 24 * 3600;
/// Key epochs are 30 days, counted from the same `genesis` (`OmitCredits.EPOCH_LENGTH`).
pub const EPOCH_SECS: u64 = 30 * 24 * 3600;
/// `OmitCredits.MAX_RATE`: the most top tokens a SMALL deposit can buy.
pub const MAX_RATE: u32 = 160;

/// How many SMALL deposits a size code is worth (`OmitCredits.multiplierOf`).
pub fn size_multiplier(size: u8) -> Option<u32> {
    match size {
        1 => Some(1),
        2 => Some(5),
        3 => Some(25),
        _ => None,
    }
}

/// A `Bought` event. `top_tokens` is the number of top tokens (1 USD each) the order redeems
/// for: it is fixed by the contract (the week's posted rate times the size multiplier) and is
/// the only source of an order's credit amount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bought {
    pub size: u8,
    pub epoch: u64,
    pub top_tokens: u32,
    pub week: u64,
    pub block: u64,
}

impl Bought {
    /// Credits of this order: `top_tokens` top tokens of 2^`top` credits each.
    pub fn credits(&self, top: u8) -> u64 {
        (self.top_tokens as u64) << top
    }
}

pub fn selector(sig: &str) -> [u8; 4] {
    keccak256(sig.as_bytes())[..4].try_into().expect("4 bytes")
}

pub fn bought_topic() -> [u8; 32] {
    keccak256(b"Bought(bytes32,uint8,uint256,uint32,uint256)")
}

fn u64_word(n: u64) -> [u8; 32] {
    let mut w = [0u8; 32];
    w[24..].copy_from_slice(&n.to_be_bytes());
    w
}

fn word_u64(w: &[u8]) -> Result<u64> {
    if w.len() != 32 || w[..24].iter().any(|b| *b != 0) {
        return err("value does not fit u64");
    }
    Ok(u64::from_be_bytes(w[24..].try_into().expect("8 bytes")))
}

fn parse_qty(v: &Value) -> Result<u64> {
    let s = v.as_str().ok_or_else(|| Error("rpc: expected hex quantity".into()))?;
    u64::from_str_radix(s.trim_start_matches("0x"), 16).map_err(|_| Error("rpc: bad quantity".into()))
}

/// Decodes one `Bought` log of `contract` for `order_id`. Nothing the node says is taken on
/// trust: the emitting address, the event signature, the order id and the internal consistency
/// of the values are all rechecked, and a log marked as removed by a reorg is refused.
pub fn parse_bought(log: &Value, contract: &str, order_id: &[u8; 32]) -> Result<Bought> {
    let bad = || Error("rpc eth_getLogs: malformed log".into());
    let address = hex_decode(log.get("address").and_then(Value::as_str).ok_or_else(bad)?)?;
    if address.len() != 20 || address != hex_decode(contract)? {
        return Err(bad());
    }
    if log.get("removed").and_then(Value::as_bool) == Some(true) {
        return Err(bad());
    }
    let topics = log.get("topics").and_then(Value::as_array).ok_or_else(bad)?;
    if topics.len() != 3 {
        return Err(bad());
    }
    let t = |i: usize| -> Result<Vec<u8>> { hex_decode(topics.get(i).and_then(Value::as_str).ok_or_else(bad)?) };
    if t(0)? != bought_topic() || t(1)? != order_id {
        return Err(bad());
    }
    let epoch = word_u64(&t(2)?)?;
    // data = size (uint8), topTokens (uint32), week (uint256), one 32-byte word each.
    let data = hex_decode(log.get("data").and_then(Value::as_str).ok_or_else(bad)?)?;
    if data.len() != 96 {
        return Err(bad());
    }
    let size = word_u64(&data[..32])?;
    let top_tokens = word_u64(&data[32..64])?;
    let week = word_u64(&data[64..])?;
    let mult = u8::try_from(size).ok().and_then(size_multiplier).ok_or_else(bad)? as u64;
    // The contract emits rate x multiplier with 1 <= rate <= MAX_RATE.
    if top_tokens == 0 || top_tokens % mult != 0 || top_tokens / mult > MAX_RATE as u64 {
        return Err(bad());
    }
    let block = parse_qty(log.get("blockNumber").ok_or_else(bad)?)?;
    Ok(Bought { size: size as u8, epoch, top_tokens: top_tokens as u32, week, block })
}

/// Calldata for `buy(bytes32 orderId, uint32 minTopTokens)`.
pub fn buy_calldata(order_id: &[u8; 32], min_top_tokens: u32) -> Vec<u8> {
    [&selector("buy(bytes32,uint32)")[..], order_id, &u64_word(min_top_tokens as u64)].concat()
}

impl Rpc {
    pub fn new(client: reqwest::Client, url: impl Into<String>) -> Self {
        Self { client, url: url.into(), fresh: None }
    }

    /// Retries use a new client from `fresh` (a new Tor circuit) instead of the first one.
    pub fn with_fresh_clients(mut self, fresh: ClientFactory) -> Self {
        self.fresh = Some(fresh);
        self
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut client = self.client.clone();
        let mut attempt = 1;
        loop {
            match self.call_once(&client, method, &body).await {
                Ok(v) => return Ok(v),
                Err((e, again)) if !again || attempt >= RPC_ATTEMPTS => return Err(e),
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
                    if let Some(fresh) = &self.fresh {
                        client = fresh()?;
                    }
                    attempt += 1;
                }
            }
        }
    }

    /// One attempt. The error says whether another attempt could succeed.
    async fn call_once(&self, client: &reqwest::Client, method: &str, body: &Value) -> std::result::Result<Value, (Error, bool)> {
        // Errors carry the method name only: RPC URLs can embed provider keys.
        let fail = |what: &str, again: bool| (Error(format!("rpc {method}: {what}")), again);
        let resp = client.post(&self.url).json(body).send().await.map_err(|_| fail("request failed", retryable(None, None)))?;
        let status = resp.status().as_u16();
        let v: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return Err(fail("bad response", retryable(Some(status), None))),
        };
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            let code = e.get("code").and_then(Value::as_i64).unwrap_or(0);
            return Err(fail(&format!("error code {code}"), retryable(Some(status), Some(code))));
        }
        v.get("result").cloned().ok_or_else(|| fail("no result", false))
    }

    pub async fn block_number(&self) -> Result<u64> {
        parse_qty(&self.call("eth_blockNumber", json!([])).await?)
    }

    pub async fn chain_id(&self) -> Result<u64> {
        parse_qty(&self.call("eth_chainId", json!([])).await?)
    }

    async fn eth_call(&self, to: &str, data: &[u8]) -> Result<Vec<u8>> {
        let v = self.call("eth_call", json!([{"to": to, "data": hex0x(data)}, "latest"])).await?;
        hex_decode(v.as_str().ok_or_else(|| Error("rpc eth_call: not a string".into()))?)
    }

    pub async fn current_epoch(&self, contract: &str) -> Result<u64> {
        word_u64(&self.eth_call(contract, &selector("currentEpoch()")).await?)
    }

    /// Current rate week (`currentWeek()`), by the timestamp of the latest block.
    pub async fn current_week(&self, contract: &str) -> Result<u64> {
        word_u64(&self.eth_call(contract, &selector("currentWeek()")).await?)
    }

    /// Top tokens a SMALL deposit buys in `week` (`weekRate(week)`; zero if no rate is posted).
    pub async fn week_rate(&self, contract: &str, week: u64) -> Result<u32> {
        let data = [&selector("weekRate(uint256)")[..], &u64_word(week)].concat();
        let rate = word_u64(&self.eth_call(contract, &data).await?)?;
        if rate > MAX_RATE as u64 {
            return err("rpc weekRate: value out of range");
        }
        Ok(rate as u32)
    }

    /// Hash of the model price table committed for `week` (`weekPrices(week)`; zero if none).
    pub async fn week_prices(&self, contract: &str, week: u64) -> Result<[u8; 32]> {
        let data = [&selector("weekPrices(uint256)")[..], &u64_word(week)].concat();
        self.eth_call(contract, &data).await?.try_into().map_err(|_| Error("rpc weekPrices: bad length".into()))
    }

    /// Start of week 0 and epoch 0 (`genesis()`), unix seconds.
    pub async fn genesis(&self, contract: &str) -> Result<u64> {
        word_u64(&self.eth_call(contract, &selector("genesis()")).await?)
    }

    /// Timestamp of the latest block, unix seconds.
    pub async fn latest_timestamp(&self) -> Result<u64> {
        let b = self.call("eth_getBlockByNumber", json!(["latest", false])).await?;
        parse_qty(b.get("timestamp").ok_or_else(|| Error("rpc eth_getBlockByNumber: no timestamp".into()))?)
    }

    /// Number of the latest finalized block (the `finalized` block tag).
    pub async fn finalized_block_number(&self) -> Result<u64> {
        let b = self.call("eth_getBlockByNumber", json!(["finalized", false])).await?;
        parse_qty(b.get("number").ok_or_else(|| Error("rpc eth_getBlockByNumber: no finalized block".into()))?)
    }

    /// keccak256 key set hash posted for `epoch` (zero if none).
    pub async fn epoch_key(&self, contract: &str, epoch: u64) -> Result<[u8; 32]> {
        let data = [&selector("epochKey(uint256)")[..], &u64_word(epoch)].concat();
        self.eth_call(contract, &data).await?.try_into().map_err(|_| Error("rpc epochKey: bad length".into()))
    }

    pub async fn ordered(&self, contract: &str, order_id: &[u8; 32]) -> Result<bool> {
        let data = [&selector("ordered(bytes32)")[..], order_id].concat();
        let out = self.eth_call(contract, &data).await?;
        Ok(out.len() == 32 && out[31] == 1)
    }

    /// Finds the `Bought` event for `order_id` in blocks `from..=to`, scanning newest first in
    /// windows of `chunk` blocks (0 = one query for the whole range).
    pub async fn find_bought(&self, contract: &str, order_id: &[u8; 32], from: u64, to: u64, chunk: u64) -> Result<Option<Bought>> {
        if to < from {
            return Ok(None);
        }
        let mut hi = to;
        loop {
            let lo = if chunk == 0 { from } else { hi.saturating_sub(chunk - 1).max(from) };
            let filter = json!([{
                "address": contract,
                "fromBlock": format!("0x{lo:x}"),
                "toBlock": format!("0x{hi:x}"),
                "topics": [hex0x(&bought_topic()), hex0x(order_id)],
            }]);
            let logs = self.call("eth_getLogs", filter).await?;
            if let Some(log) = logs.as_array().and_then(|a| a.first()) {
                return parse_bought(log, contract, order_id).map(Some);
            }
            if lo == from {
                return Ok(None);
            }
            hi = lo - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hex_encode;

    #[test]
    fn selectors_and_topic() {
        // Values checked against `cast sig` / `cast keccak`.
        assert_eq!(hex_encode(&selector("buy(bytes32,uint32)")), include_str!("../sel_buy.txt"));
        assert_eq!(hex_encode(&bought_topic()), include_str!("../topic_bought.txt"));
        let data = buy_calldata(&[7u8; 32], 350);
        assert_eq!(data.len(), 68);
        assert_eq!(word_u64(&data[36..]).unwrap(), 350);
    }

    const CONTRACT: &str = "0x00000000000000000000000000000000000c0de5";

    fn parse_bought(log: &Value, order_id: &[u8; 32]) -> Result<Bought> {
        super::parse_bought(log, CONTRACT, order_id)
    }

    fn log(order: &[u8; 32], epoch: u64, size: u64, top: u64, week: u64) -> Value {
        let data = [u64_word(size), u64_word(top), u64_word(week)].concat();
        json!({
            "address": CONTRACT.to_uppercase().replace("0X", "0x"),
            "topics": [hex0x(&bought_topic()), hex0x(order), hex0x(&u64_word(epoch))],
            "data": hex0x(&data),
            "blockNumber": "0x2a",
        })
    }

    #[test]
    fn bought_log_decoding() {
        let id = [9u8; 32];
        let b = parse_bought(&log(&id, 3, 2, 70, 11), &id).unwrap();
        assert_eq!(b, Bought { size: 2, epoch: 3, top_tokens: 70, week: 11, block: 42 });
        assert_eq!(b.credits(20), 73_400_320);
        assert_eq!(parse_bought(&log(&id, 0, 1, 14, 0), &id).unwrap().credits(20), 14_680_064);
        assert_eq!(parse_bought(&log(&id, 0, 3, 4000, 0), &id).unwrap().credits(20), 4000 << 20);
        // Another order's log, an unknown size, amounts the contract can never emit.
        assert!(parse_bought(&log(&id, 0, 1, 14, 0), &[8u8; 32]).is_err());
        assert!(parse_bought(&log(&id, 0, 0, 14, 0), &id).is_err());
        assert!(parse_bought(&log(&id, 0, 4, 14, 0), &id).is_err());
        assert!(parse_bought(&log(&id, 0, 1, 0, 0), &id).is_err());
        assert!(parse_bought(&log(&id, 0, 2, 71, 0), &id).is_err(), "medium is always a multiple of 5");
        assert!(parse_bought(&log(&id, 0, 1, 161, 0), &id).is_err(), "above MAX_RATE");
        assert!(parse_bought(&log(&id, 0, 3, 4025, 0), &id).is_err());
        // The event of the first contract version (one data word) is not accepted.
        let mut old = log(&id, 0, 1, 14, 0);
        old["data"] = json!(hex0x(&u64_word(1)));
        assert!(parse_bought(&old, &id).is_err());
        let mut wrong_topic = log(&id, 0, 1, 14, 0);
        wrong_topic["topics"][0] = json!(hex0x(&keccak256(b"Bought(bytes32,uint8,uint256)")));
        assert!(parse_bought(&wrong_topic, &id).is_err());
        // A log of another contract, a log without an address, a log removed by a reorg.
        let mut elsewhere = log(&id, 0, 1, 14, 0);
        elsewhere["address"] = json!("0x00000000000000000000000000000000000c0de6");
        assert!(parse_bought(&elsewhere, &id).is_err());
        elsewhere.as_object_mut().unwrap().remove("address");
        assert!(parse_bought(&elsewhere, &id).is_err());
        let mut removed = log(&id, 0, 1, 14, 0);
        removed["removed"] = json!(true);
        assert!(parse_bought(&removed, &id).is_err());
        removed["removed"] = json!(false);
        assert!(parse_bought(&removed, &id).is_ok());
    }

    #[test]
    fn multipliers_match_the_deposit_sizes() {
        assert_eq!([1u8, 2, 3].map(|s| size_multiplier(s).unwrap()), [1, 5, 25]);
        assert!(size_multiplier(0).is_none() && size_multiplier(4).is_none());
        assert!(MAX_RATE as usize * 25 <= crate::tokens::MAX_REDEEM_MESSAGES);
    }

    #[test]
    fn only_rate_limits_and_lost_requests_are_retried() {
        assert!(retryable(None, None));
        assert!(retryable(Some(429), None));
        assert!(retryable(Some(503), None));
        assert!(!retryable(Some(200), None));
        assert!(!retryable(Some(404), None));
        assert!(retryable(Some(200), Some(-32005)));
        assert!(retryable(Some(429), Some(429)));
        assert!(!retryable(Some(200), Some(-32000)));
        assert!(!retryable(Some(200), Some(3)));
    }

    #[test]
    fn words() {
        assert_eq!(word_u64(&u64_word(123_456)).unwrap(), 123_456);
        assert!(word_u64(&[1u8; 32]).is_err());
    }
}
