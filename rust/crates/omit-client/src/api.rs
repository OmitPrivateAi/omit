//! Calls to the gateway and the token bookkeeping around them.

use crate::wallet::PendingSpend;
use omit_core::chain::Rpc;
use omit_core::chat::ModelPrice;
use omit_core::tokens::{blind_new, change_shape, decompose, finalize, Pending, PublicKeySet, Token};
use omit_core::{err, hex0x, hex_decode, hex_encode, Error, Result};
use rand::seq::SliceRandom;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// How the client reaches the gateway and the chain.
#[derive(Clone, Debug)]
pub struct Net {
    /// Tor SOCKS5 address, or None when the user opted out with --no-tor.
    pub socks: Option<String>,
}

impl Net {
    /// A fresh HTTP client. Through Tor every client gets its own random SOCKS credentials, so
    /// Tor puts it on its own circuit (stream isolation) and requests cannot be tied together
    /// by circuit. `socks5h` makes Tor resolve names, which onion addresses need.
    pub fn client(&self, timeout_secs: u64) -> Result<reqwest::Client> {
        let mut b = reqwest::Client::builder().connect_timeout(Duration::from_secs(60)).timeout(Duration::from_secs(timeout_secs));
        if let Some(addr) = &self.socks {
            let mut id = [0u8; 16];
            rand::fill(&mut id);
            let url = format!("socks5h://{}:{}@{}", hex_encode(&id[..8]), hex_encode(&id[8..]), addr);
            b = b.proxy(reqwest::Proxy::all(url).map_err(|_| Error("bad SOCKS address".into()))?);
        }
        b.build().map_err(|_| Error("cannot build http client".into()))
    }
}

/// Failure of a gateway call.
#[derive(Debug)]
pub enum CallError {
    /// No usable answer (connection, timeout, garbage).
    Net(String),
    /// The gateway answered with an error object.
    Api { status: u16, code: String, body: Value },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Net(m) => write!(f, "gateway unreachable: {m}"),
            CallError::Api { status, code, .. } => write!(f, "gateway refused: {code} (HTTP {status})"),
        }
    }
}

impl CallError {
    pub fn code(&self) -> &str {
        match self {
            CallError::Net(_) => "",
            CallError::Api { code, .. } => code,
        }
    }
}

pub fn api_error(status: u16, body: Value) -> CallError {
    let code = body["error"]["code"].as_str().unwrap_or("unknown").to_string();
    CallError::Api { status, code, body }
}

async fn read_json(resp: reqwest::Response) -> std::result::Result<Value, CallError> {
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.map_err(|_| CallError::Net("unreadable response".into()))?;
    if status == 200 {
        Ok(v)
    } else {
        Err(api_error(status, v))
    }
}

pub async fn get_json(http: &reqwest::Client, url: &str) -> std::result::Result<Value, CallError> {
    read_json(http.get(url).send().await.map_err(|_| CallError::Net("request failed".into()))?).await
}

pub async fn post_json(http: &reqwest::Client, url: &str, body: &Value) -> std::result::Result<Value, CallError> {
    read_json(http.post(url).json(body).send().await.map_err(|_| CallError::Net("request failed".into()))?).await
}

/// What the gateway publishes at /keys.
#[derive(Clone)]
pub struct GatewayInfo {
    pub top: u8,
    pub sets: BTreeMap<u64, PublicKeySet>,
}

pub async fn fetch_keys(http: &reqwest::Client, gateway: &str) -> Result<GatewayInfo> {
    let v = get_json(http, &format!("{gateway}/keys")).await.map_err(|e| Error(e.to_string()))?;
    let bad = || Error("gateway /keys response is malformed".into());
    let mut sets = BTreeMap::new();
    for e in v["epochs"].as_array().ok_or_else(bad)? {
        let epoch = e["epoch"].as_u64().ok_or_else(bad)?;
        let mut ders = Vec::new();
        for k in e["keys"].as_array().ok_or_else(bad)? {
            ders.push(hex_decode(k.as_str().ok_or_else(bad)?)?);
        }
        sets.insert(epoch, PublicKeySet::from_ders(epoch, ders)?);
    }
    let top = v["top_denom"].as_u64().ok_or_else(bad)? as u8;
    if sets.is_empty() || sets.values().any(|s| s.top() != top) {
        return Err(bad());
    }
    // Any credit amounts the gateway may publish are ignored: what an order is worth is read
    // from the contract's Bought event.
    Ok(GatewayInfo { top, sets })
}

/// Checks every key set the gateway served against the hash posted on-chain. A gateway that
/// serves a key the chain does not know could be marking this user, so that is a hard stop.
pub async fn verify_keys(rpc: &Rpc, contract: &str, info: &GatewayInfo) -> Result<()> {
    for (epoch, set) in &info.sets {
        let posted = rpc.epoch_key(contract, *epoch).await?;
        if posted != set.hash() {
            return err(format!(
                "KEY MISMATCH for epoch {epoch}: gateway serves {} but the contract has {}. Do not use this gateway.",
                hex0x(&set.hash()),
                hex0x(&posted)
            ));
        }
    }
    Ok(())
}

/// Price table and the raw /v1/models document. Limits such as the largest `max_tokens` are
/// protocol constants and are deliberately not read from the gateway.
pub async fn fetch_models(http: &reqwest::Client, gateway: &str) -> Result<(BTreeMap<String, ModelPrice>, Value)> {
    let v = get_json(http, &format!("{gateway}/v1/models")).await.map_err(|e| Error(e.to_string()))?;
    let bad = || Error("gateway /v1/models response is malformed".into());
    let mut prices = BTreeMap::new();
    for m in v["data"].as_array().ok_or_else(bad)? {
        let id = m["id"].as_str().ok_or_else(bad)?.to_string();
        let p: ModelPrice = serde_json::from_value(m["omit"].clone()).map_err(|_| bad())?;
        prices.insert(id, p);
    }
    Ok((prices, v))
}

/// Fresh blinded messages for the canonical split of `credits` (the amount in the order's
/// on-chain `Bought` event).
pub fn build_redeem(set: &PublicKeySet, credits: u64) -> Result<Vec<Pending>> {
    if set.top() != omit_core::tokens::TOP_DENOM {
        return err("the gateway's key set does not have the standard 21 denominations");
    }
    if credits == 0 || (credits >> set.top()) as usize > omit_core::tokens::MAX_REDEEM_MESSAGES {
        return err("the credit amount of this order is out of range");
    }
    decompose(credits, set.top()).iter().map(|d| blind_new(set.key(*d)?, set.epoch, *d)).collect()
}

pub fn redeem_body(secret: &[u8; 32], blinds: &[Pending]) -> Value {
    json!({
        "secret": hex_encode(secret),
        "blinded": blinds.iter().map(|p| json!({"d": p.d, "m": hex_encode(&p.m)})).collect::<Vec<_>>(),
    })
}

/// Unblinds and verifies the signatures of a redeem response.
pub fn finish_redeem(set: &PublicKeySet, blinds: &[Pending], resp: &Value) -> Result<Vec<Token>> {
    let sigs = resp["signatures"].as_array().ok_or_else(|| Error("redeem response is malformed".into()))?;
    if sigs.len() != blinds.len() || resp["epoch"].as_u64() != Some(set.epoch) {
        return err("redeem response does not match the request");
    }
    blinds
        .iter()
        .zip(sigs)
        .map(|(p, s)| finalize(set.key(p.d)?, p, &hex_decode(s.as_str().ok_or_else(|| Error("bad signature".into()))?)?))
        .collect()
}

/// Picks tokens worth at least `need` credits, in random order, and removes them from `tokens`.
/// No picked token is redundant, so the overpayment is always smaller than one picked token.
pub fn select_tokens(tokens: &mut Vec<Token>, need: u64, max_count: usize, usable: impl Fn(&Token) -> bool) -> Option<Vec<Token>> {
    let pick = |order: &[usize], tokens: &[Token]| -> Option<Vec<usize>> {
        let mut chosen = Vec::new();
        let mut sum = 0u64;
        for i in order {
            if sum >= need && !chosen.is_empty() {
                break;
            }
            chosen.push(*i);
            sum += tokens[*i].value();
        }
        if sum < need || chosen.is_empty() {
            return None;
        }
        // Drop whatever is not needed, largest first.
        chosen.sort_by_key(|i| std::cmp::Reverse(tokens[*i].value()));
        let mut kept = Vec::new();
        for i in chosen {
            let v = tokens[i].value();
            if sum - v >= need && sum - v > 0 {
                sum -= v;
            } else {
                kept.push(i);
            }
        }
        Some(kept)
    };
    let mut order: Vec<usize> = (0..tokens.len()).filter(|i| usable(&tokens[*i])).collect();
    order.shuffle(&mut rand::rng());
    let mut chosen = pick(&order, tokens)?;
    if chosen.len() > max_count {
        // Too many small tokens: fall back to largest first.
        order.sort_by_key(|i| std::cmp::Reverse(tokens[*i].value()));
        chosen = pick(&order, tokens)?;
        if chosen.len() > max_count {
            return None;
        }
    }
    chosen.sort_unstable_by(|a, b| b.cmp(a));
    let mut out: Vec<Token> = chosen.into_iter().map(|i| tokens.swap_remove(i)).collect();
    out.shuffle(&mut rand::rng());
    Some(out)
}

/// Builds the spend for `tokens`: blinded change slots under the current epoch's keys.
pub fn build_spend(set: &PublicKeySet, tokens: Vec<Token>) -> Result<PendingSpend> {
    let paid: u64 = tokens.iter().map(Token::value).sum();
    let change = change_shape(paid, set.top()).iter().map(|d| blind_new(set.key(*d)?, set.epoch, *d)).collect::<Result<Vec<_>>>()?;
    Ok(PendingSpend { tokens, change_epoch: set.epoch, change })
}

/// The `omit` object attached to a chat request.
pub fn envelope(spend: &PendingSpend) -> Value {
    json!({
        "tokens": spend.tokens,
        "change": {"epoch": spend.change_epoch, "blinded": spend.change.iter().map(|p| hex_encode(&p.m)).collect::<Vec<_>>()},
    })
}

/// Unblinds the change of a settled spend. Returns (credits charged, change tokens) and checks
/// that the gateway returned exactly what it says it owes.
pub fn apply_change(set: &PublicKeySet, spend: &PendingSpend, omit: &Value) -> Result<(u64, Vec<Token>)> {
    let bad = || Error("change from the gateway is malformed".into());
    let slots = omit["change"].as_array().ok_or_else(bad)?;
    let charged = omit["charged"].as_u64().ok_or_else(bad)?;
    if slots.len() != spend.change.len() || set.epoch != spend.change_epoch {
        return Err(bad());
    }
    let mut out = Vec::new();
    for (p, s) in spend.change.iter().zip(slots) {
        if let Some(s) = s.as_str() {
            out.push(finalize(set.key(p.d)?, p, &hex_decode(s)?)?);
        }
    }
    let paid: u64 = spend.tokens.iter().map(Token::value).sum();
    let got: u64 = out.iter().map(Token::value).sum();
    if charged > paid || got != paid - charged {
        return err(format!("gateway short-changed this spend: paid {paid}, charged {charged}, returned {got}"));
    }
    Ok((charged, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(d: u8, n: u8) -> Token {
        Token { e: 0, d, s: [n; 32], r: [0; 32], g: vec![] }
    }

    #[test]
    fn selection_covers_cost_without_redundant_tokens() {
        for round in 0..200u64 {
            let mut wallet: Vec<Token> = (0..12u8).map(|i| tok(i % 5, i)).collect();
            let total: u64 = wallet.iter().map(Token::value).sum();
            let need = 1 + round % total;
            let picked = select_tokens(&mut wallet, need, 64, |_| true).unwrap();
            let paid: u64 = picked.iter().map(Token::value).sum();
            assert!(paid >= need);
            let smallest = picked.iter().map(Token::value).min().unwrap();
            assert!(paid - need < smallest, "a picked token was redundant");
            assert_eq!(wallet.iter().map(Token::value).sum::<u64>() + paid, total);
        }
    }

    #[test]
    fn selection_limits() {
        let mut wallet = vec![tok(0, 1), tok(0, 2), tok(3, 3)];
        assert!(select_tokens(&mut wallet, 11, 64, |_| true).is_none());
        assert_eq!(wallet.len(), 3, "a failed selection takes nothing");
        // Unusable (expired) tokens are skipped.
        assert!(select_tokens(&mut wallet, 8, 64, |t| t.d != 3).is_none());
        // Count limit: 8 needs the big token when only one token may be sent.
        let picked = select_tokens(&mut wallet, 2, 1, |_| true).unwrap();
        assert_eq!((picked.len(), picked[0].d), (1, 3));
        // Zero cost still spends one token, so every request looks alike.
        let mut wallet = vec![tok(0, 1), tok(2, 2)];
        assert_eq!(select_tokens(&mut wallet, 0, 64, |_| true).unwrap().len(), 1);
    }
}
