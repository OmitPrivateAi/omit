//! `omit serve`: a local OpenAI-compatible endpoint. Applications talk to 127.0.0.1; this
//! process pays the gateway with tokens, collects change and hides everything it can.

use crate::api::{self, api_error, CallError, GatewayInfo, Net};
use crate::wallet::{PendingSpend, Wallet};
use omit_core::chain::{EPOCH_SECS, WEEK_SECS};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use omit_core::chain::Rpc;
use omit_core::chat::{canonicalize_system, sanitize, ModelPrice, MAX_OUTPUT_TOKENS};
use omit_core::tokens::{Token, MAX_SPEND_TOKENS, VALID_EPOCHS};
use omit_core::{keccak256, ApiError, Error, Result};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex, RwLock};

/// Instruction given to the local rewriting model. Best effort: it lowers style signals
/// (phrasing, typos, habits); it does not remove facts, names or anything else in the text.
pub const REWRITE_PROMPT: &str = "Rewrite the user's text in plain, neutral English. Keep every fact, number, name, \
piece of code and question exactly. Do not answer it, do not add anything, do not explain. Output only the rewritten text.";

#[derive(Clone, Debug, Default)]
pub struct Rewriter {
    pub url: String,
    pub model: String,
    /// Send the original text if the rewriter fails (default: refuse the request).
    pub fail_open: bool,
}

/// Chain view shared by requests: key sets and the price table, both verified against the
/// contract, and the on-chain current epoch.
pub struct View {
    pub info: GatewayInfo,
    pub current_epoch: u64,
    /// Price table whose hash the issuer committed on-chain; never the gateway's bare word.
    pub prices: BTreeMap<String, ModelPrice>,
    pub models_json: Value,
    /// When the key epoch or the rate week this view was read in ends (None: unknown, as in
    /// tests). Past that moment the view is reloaded before anything is sent.
    pub expires: Option<Instant>,
}

impl View {
    /// True once the epoch or week this view belongs to is over.
    pub fn stale(&self) -> bool {
        self.expires.is_some_and(|t| Instant::now() >= t)
    }

    /// Seconds until the view goes stale (0 if it already is).
    pub fn secs_left(&self) -> Option<u64> {
        self.expires.map(|t| t.saturating_duration_since(Instant::now()).as_secs())
    }
}

/// Most rewritten messages remembered by one `omit serve` process.
const MAX_REWRITES: usize = 4096;

pub struct Local {
    pub gateway: String,
    pub contract: String,
    pub rpc_url: String,
    pub net: Net,
    pub wallet: Mutex<Wallet>,
    pub view: RwLock<Arc<View>>,
    pub rewriter: Option<Rewriter>,
    /// keccak256 of each original user message this process has rewritten, with the rewritten
    /// text. Applications resend the whole conversation on every turn; without this map the
    /// earlier turns would go out in the user's own wording one turn late. Memory only.
    pub rewrites: Mutex<HashMap<[u8; 32], String>>,
    /// If set, callers of the local endpoint must send `Authorization: Bearer <key>`.
    pub local_key: Option<String>,
}

/// Fetches /keys and /v1/models, verifies the key sets and the price table against the
/// contract and reads the current epoch from the chain (not from the gateway). Each fetch
/// uses its own circuit.
pub async fn load_view(net: &Net, gateway: &str, rpc_url: &str, contract: &str) -> Result<View> {
    let info = api::fetch_keys(&net.client(60)?, gateway).await?;
    let rpc = Rpc::new(net.client(60)?, rpc_url);
    api::verify_keys(&rpc, contract, &info).await?;
    let current_epoch = rpc.current_epoch(contract).await?;
    if !info.sets.contains_key(&current_epoch) {
        return omit_core::err("gateway has no key set for the current epoch");
    }
    let (prices, models_json) = api::fetch_models(&net.client(60)?, gateway).await?;
    api::verify_prices(&rpc, contract, &prices).await?;
    // The client knows when the epoch and the week end (both are counted from `genesis`), so
    // it can reload on time and never offers the gateway a request built for an old epoch.
    let since = rpc.latest_timestamp().await?.saturating_sub(rpc.genesis(contract).await?);
    let left = (EPOCH_SECS - since % EPOCH_SECS).min(WEEK_SECS - since % WEEK_SECS);
    Ok(View { info, current_epoch, prices, models_json, expires: Some(Instant::now() + Duration::from_secs(left)) })
}

/// Outcome of trying to close a pending spend.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// Change stored; this many credits were charged.
    Settled(u64),
    /// The gateway never recorded the spend. Its tokens are set aside as shown, not put back
    /// among the spendable ones: the gateway has seen their serials.
    Unspent,
    /// Could not be resolved now; still pending.
    Pending,
}

fn same_spend(a: &PendingSpend, b: &PendingSpend) -> bool {
    a.tokens.first().map(|t| t.s) == b.tokens.first().map(|t| t.s)
}

/// Stores the change of `spend` and removes it from the pending list. Change that claims a
/// higher charge than the spend allowed is refused and the spend stays pending.
pub async fn close_spend(wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend, omit: &Value) -> Result<u64> {
    close_spend_with(wallet, view, spend, omit, spend.need).await
}

async fn close_spend_with(wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend, omit: &Value, max_charge: Option<u64>) -> Result<u64> {
    let set = view.info.sets.get(&spend.change_epoch).ok_or_else(|| Error("no key set for the change epoch".into()))?;
    let (charged, tokens) = api::apply_change(set, spend, omit, max_charge).inspect_err(|e| {
        if e.0.starts_with(api::OVERCHARGED) {
            eprintln!("omit: {e}. The payment is kept as pending; see `omit wallet recover --accept-overcharge`.");
        }
    })?;
    let mut w = wallet.lock().await;
    w.data.spends.retain(|s| !same_spend(s, spend));
    w.data.tokens.extend(tokens);
    w.save()?;
    Ok(charged)
}

/// Asks the gateway for the change of a spend whose answer never arrived.
pub async fn recover_spend(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend) -> Recovery {
    recover_spend_with(net, gateway, wallet, view, spend, spend.need).await
}

async fn recover_spend_with(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend, max_charge: Option<u64>) -> Recovery {
    let Ok(http) = net.client(120) else { return Recovery::Pending };
    match api::post_json(&http, &format!("{gateway}/v1/change"), &json!({"omit": api::envelope(spend)})).await {
        Ok(omit) => close_spend_with(wallet, view, spend, &omit, max_charge).await.map(Recovery::Settled).unwrap_or(Recovery::Pending),
        Err(e) if e.code() == "spend_not_found" => {
            // The tokens are still good, but they have left this machine: the gateway may have
            // written their serials down next to the request it refused. A token counts as
            // used from that moment. They wait as one group for a swap and are never mixed
            // into another request.
            let mut w = wallet.lock().await;
            w.data.spends.retain(|s| !same_spend(s, spend));
            w.data.shown.push(spend.tokens.clone());
            match w.save() {
                Ok(()) => Recovery::Unspent,
                Err(_) => Recovery::Pending,
            }
        }
        Err(_) => Recovery::Pending,
    }
}

/// Recovers every pending spend in the wallet, then swaps whatever the gateway has seen.
/// Returns (settled, unspent, still pending). With `accept_overcharge` change is stored even
/// when the gateway charged more than the request could cost.
pub async fn recover_all(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View, accept_overcharge: bool) -> (usize, usize, usize) {
    let spends = wallet.lock().await.data.spends.clone();
    let mut n = (0, 0, 0);
    for s in &spends {
        let max_charge = if accept_overcharge { None } else { s.need };
        match recover_spend_with(net, gateway, wallet, view, s, max_charge).await {
            Recovery::Settled(_) => n.0 += 1,
            Recovery::Unspent => n.1 += 1,
            Recovery::Pending => n.2 += 1,
        }
    }
    wash_shown(net, gateway, wallet, view).await;
    n
}

/// Exchanges every group of shown tokens for fresh ones through the gateway's swap endpoint
/// (tokens in, blind-signed tokens of the same value out, no prompt). The gateway learns that
/// tokens it had already seen were swapped and nothing about the tokens that come back.
/// Returns (groups swapped, groups still waiting).
pub async fn wash_shown(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View) -> (usize, usize) {
    let firsts: Vec<[u8; 32]> = wallet.lock().await.data.shown.iter().filter_map(|g| g.first().map(|t| t.s)).collect();
    let mut n = (0, 0);
    let Some(set) = view.info.sets.get(&view.current_epoch) else { return (0, firsts.len()) };
    for first in firsts {
        // The swap is recorded as a pending spend before it is sent, like any other.
        let spend = {
            let mut w = wallet.lock().await;
            let Some(group) = w.data.take_shown(&first) else { continue };
            let Ok(spend) = api::build_spend(set, group.clone(), 0) else {
                w.data.shown.push(group);
                n.1 += 1;
                continue;
            };
            w.data.spends.push(spend.clone());
            if w.save().is_err() {
                return (n.0, n.1 + 1);
            }
            spend
        };
        let sent = match net.client(120) {
            Ok(http) => api::post_json(&http, &format!("{gateway}/v1/swap"), &json!({"omit": api::envelope(&spend)})).await,
            Err(_) => Err(CallError::Net("http client".into())),
        };
        let outcome = match sent {
            Ok(omit) if close_spend(wallet, view, &spend, &omit).await.is_ok() => Recovery::Settled(0),
            Ok(_) => Recovery::Pending,
            Err(e) => {
                let outcome = recover_spend(net, gateway, wallet, view, &spend).await;
                if outcome == Recovery::Unspent && matches!(e.code(), "token_spent" | "token_expired" | "bad_token") {
                    set_aside(wallet, &spend.tokens).await;
                }
                outcome
            }
        };
        match outcome {
            Recovery::Settled(_) => n.0 += 1,
            _ => n.1 += 1,
        }
    }
    n
}

/// Moves a group of shown tokens the gateway will never take (spent before, expired) to the
/// quarantine list, so they are not offered again and again.
async fn set_aside(wallet: &Mutex<Wallet>, tokens: &[Token]) {
    let Some(first) = tokens.first() else { return };
    let mut w = wallet.lock().await;
    if let Some(group) = w.data.take_shown(&first.s) {
        w.data.quarantine.extend(group);
        let _ = w.save();
    }
}

fn json_response(status: u16, v: &Value) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(v.to_string()))
        .expect("static response parts")
}

fn local_error(status: u16, code: &'static str, msg: &str) -> Response {
    json_response(status, &ApiError::new(status, code, msg).body())
}

pub fn router(local: Arc<Local>) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(1 << 20))
        .with_state(local)
}

async fn models(State(l): State<Arc<Local>>, headers: HeaderMap) -> Response {
    if !local_host_ok(&headers) || !local_key_ok(&headers, l.local_key.as_deref()) {
        return local_error(403, "forbidden", "requests must be addressed to 127.0.0.1 or localhost and carry the local key if one is set");
    }
    json_response(200, &l.view.read().await.models_json)
}

/// Rewrites `text` with the local model. Never goes through Tor or any other proxy and never
/// leaves the machine: the rewriter URL must be a loopback address, and proxy settings from
/// the environment are ignored.
pub async fn rewrite(rw: &Rewriter, text: &str) -> Result<String> {
    if !api::is_loopback_url(&rw.url) {
        return omit_core::err("rewriter URL must be on this machine (127.0.0.1 or localhost)");
    }
    let http = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(120)).build().map_err(|_| Error("http client".into()))?;
    let body = json!({
        "model": rw.model,
        "temperature": 0,
        "stream": false,
        "messages": [{"role": "system", "content": REWRITE_PROMPT}, {"role": "user", "content": text}],
    });
    let url = format!("{}/chat/completions", rw.url.trim_end_matches('/'));
    let v = api::post_json(&http, &url, &body).await.map_err(|_| Error("rewriter request failed".into()))?;
    let out = v["choices"][0]["message"]["content"].as_str().unwrap_or("").trim().to_string();
    if out.is_empty() {
        return omit_core::err("rewriter returned nothing");
    }
    Ok(out)
}

/// Applies the rewriter to every user message that is plain text, not only to the last one:
/// the history an application resends holds the user's original wording of every earlier
/// turn. A message this process has rewritten before gets the same rewritten text again, so
/// the gateway sees one stable version of each turn. Messages missing from the map (after a
/// restart, or a conversation started elsewhere) are rewritten now.
pub async fn rewrite_users(rw: &Rewriter, known: &Mutex<HashMap<[u8; 32], String>>, req: &mut Value) -> Result<()> {
    let Some(msgs) = req.get_mut("messages").and_then(Value::as_array_mut) else { return Ok(()) };
    for m in msgs.iter_mut().filter(|m| m["role"] == "user") {
        let Some(text) = m["content"].as_str().map(str::to_string) else { continue };
        let key = keccak256(text.as_bytes());
        let seen = known.lock().await.get(&key).cloned();
        let new = match seen {
            Some(new) => new,
            None => match rewrite(rw, &text).await {
                Ok(new) => {
                    let mut map = known.lock().await;
                    if map.len() >= MAX_REWRITES {
                        map.clear();
                    }
                    map.insert(key, new.clone());
                    new
                }
                Err(_) if rw.fail_open => continue,
                Err(e) => return Err(e),
            },
        };
        m["content"] = json!(new);
    }
    Ok(())
}

/// A rebinding attack arrives with a foreign Host header; every route refuses it.
fn local_host_ok(headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let name = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    api::is_loopback_host(name)
}

/// With a local key set, only callers that present it may use the endpoint. Compared without
/// an early exit.
fn local_key_ok(headers: &HeaderMap, key: Option<&str>) -> bool {
    let Some(key) = key else { return true };
    let sent = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).unwrap_or("");
    sent.len() == key.len() && sent.bytes().zip(key.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Guards against web pages driving the local endpoint: a browser cannot send
/// `Content-Type: application/json` cross-origin without a preflight (which gets no CORS
/// approval here), and a rebinding attack arrives with a foreign Host header.
fn local_caller_ok(headers: &HeaderMap) -> bool {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    ct.to_ascii_lowercase().starts_with("application/json") && local_host_ok(headers)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The current view, reloaded first if the epoch or week it was read in is over. A request is
/// never built on a view known to be out of date: the gateway would refuse it for the wrong
/// epoch after having seen its tokens next to its prompt.
async fn fresh_view(l: &Local) -> Result<Arc<View>> {
    let view = l.view.read().await.clone();
    if !view.stale() {
        return Ok(view);
    }
    let fresh = Arc::new(load_view(&l.net, &l.gateway, &l.rpc_url, &l.contract).await?);
    *l.view.write().await = fresh.clone();
    Ok(fresh)
}

async fn chat(State(l): State<Arc<Local>>, headers: HeaderMap, body: Bytes) -> Response {
    if !local_caller_ok(&headers) {
        return local_error(403, "forbidden", "requests must be JSON and addressed to 127.0.0.1 or localhost");
    }
    if !local_key_ok(&headers, l.local_key.as_deref()) {
        return local_error(401, "unauthorized", "this endpoint needs the local key: Authorization: Bearer <key>");
    }
    let Ok(mut req) = serde_json::from_slice::<Value>(&body) else {
        return local_error(400, "invalid_request", "body must be JSON");
    };
    let wants_usage = req["stream_options"]["include_usage"].as_bool().unwrap_or(false);
    canonicalize_system(&mut req);
    // Flatten first so the rewriter sees plain text even when the app sent content parts.
    let mut san = match sanitize(&req, MAX_OUTPUT_TOKENS, true) {
        Ok(s) => s,
        Err(e) => return json_response(e.status, &e.body()),
    };
    if let Some(rw) = &l.rewriter {
        let mut v = Value::Object(san.body.clone());
        if rewrite_users(rw, &l.rewrites, &mut v).await.is_err() {
            return local_error(502, "rewriter_failed", "the local rewriter failed; nothing was sent");
        }
        san = match sanitize(&v, MAX_OUTPUT_TOKENS, true) {
            Ok(s) => s,
            Err(e) => return json_response(e.status, &e.body()),
        };
    }

    // Tokens of a request the gateway refused for the wrong epoch: the retry of that same
    // request pays with the same tokens, so they are seen next to one request only.
    let mut carry: Option<Vec<Token>> = None;
    // One retry if the epoch rolled over between our view and the gateway's.
    for attempt in 0..2 {
        let Ok(view) = fresh_view(&l).await else {
            return local_error(503, "unavailable", "the chain view is out of date and could not be reloaded; nothing was sent");
        };
        let Some(set) = view.info.sets.get(&view.current_epoch) else {
            return local_error(503, "unavailable", "no key set for the current epoch");
        };
        let Some(price) = view.prices.get(&san.model).copied() else {
            return local_error(400, "model_not_allowed", "this model is not offered by the gateway");
        };
        let need = san.max_cost(&price);
        // Take tokens out of the wallet and record the spend before anything is sent, so a
        // crash at any later point leaves a recoverable record.
        let spend = {
            let mut w = l.wallet.lock().await;
            w.data.release_rested(unix_now());
            let usable = |t: &Token| t.e <= view.current_epoch && view.current_epoch - t.e < VALID_EPOCHS;
            let carried = match carry.take() {
                Some(t) if t.iter().map(Token::value).sum::<u64>() >= need => Some(t),
                Some(t) => {
                    w.data.shown.push(t);
                    None
                }
                None => None,
            };
            let tokens = match carried.or_else(|| api::select_tokens(&mut w.data.tokens, need, MAX_SPEND_TOKENS, usable)) {
                Some(t) => t,
                None => {
                    let _ = w.save();
                    let msg = match (w.data.resting_balance(), w.data.shown_balance()) {
                        (0, 0) => "not enough credits in the wallet for this request",
                        (0, _) => "not enough spendable credits: some are waiting to be swapped (run `omit wallet recover`)",
                        _ => "not enough spendable credits: freshly redeemed credits are still resting (see `omit wallet balance`)",
                    };
                    return local_error(402, "insufficient_credits", msg);
                }
            };
            let spend = match api::build_spend(set, tokens.clone(), need) {
                Ok(s) => s,
                Err(_) => {
                    // Possibly carried tokens the gateway has seen: never back among the fresh ones.
                    w.data.shown.push(tokens);
                    let _ = w.save();
                    return local_error(500, "internal", "could not prepare the payment");
                }
            };
            w.data.spends.push(spend.clone());
            if w.save().is_err() {
                return local_error(500, "internal", "could not save the wallet");
            }
            spend
        };
        let mut out = san.body.clone();
        out.insert("omit".into(), api::envelope(&spend));
        let Ok(http) = l.net.client(900) else {
            spawn_recovery(l.clone(), spend);
            return local_error(500, "internal", "http client");
        };
        let sent = http.post(format!("{}/v1/chat/completions", l.gateway)).json(&Value::Object(out)).send().await;
        let resp = match sent {
            Ok(r) => r,
            Err(_) => {
                spawn_recovery(l.clone(), spend);
                return local_error(502, "gateway_unreachable", "could not reach the gateway; the payment will be recovered");
            }
        };
        let status = resp.status().as_u16();
        let is_sse = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
        if status == 200 && is_sse {
            return stream_through(l.clone(), view, spend, resp, wants_usage);
        }
        let Ok(mut v) = resp.json::<Value>().await else {
            spawn_recovery(l.clone(), spend);
            return local_error(502, "gateway_unreachable", "unreadable gateway response; the payment will be recovered");
        };
        // Success and upstream failure both carry the change.
        if let Some(omit) = v.as_object_mut().and_then(|o| o.remove("omit")).filter(|o| !o.is_null()) {
            if close_spend(&l.wallet, &view, &spend, &omit).await.is_err() {
                return local_error(502, "bad_change", "the gateway returned invalid change or charged more than this request could cost; run `omit wallet recover`");
            }
            return json_response(status, &v);
        }
        // Refused without change: find out whether the tokens were taken. If they were not,
        // they are now held as a shown group (see `recover_spend`).
        let failure = api_error(status, v);
        let outcome = recover_spend(&l.net, &l.gateway, &l.wallet, &view, &spend).await;
        if outcome == Recovery::Unspent {
            if failure.code() == "token_spent" {
                // The gateway says one of these was spent before, yet has no record of this
                // spend: the tokens are unusable. Set them aside instead of retrying them.
                set_aside(&l.wallet, &spend.tokens).await;
            } else if failure.code() == "stale_epoch" && attempt == 0 {
                if let Ok(fresh) = load_view(&l.net, &l.gateway, &l.rpc_url, &l.contract).await {
                    *l.view.write().await = Arc::new(fresh);
                    carry = l.wallet.lock().await.data.take_shown(&spend.tokens[0].s);
                    continue;
                }
            }
        }
        // Whatever was shown and not taken is swapped for fresh tokens before any reuse.
        spawn_wash(l.clone());
        if let CallError::Api { status, body, .. } = failure {
            return json_response(status, &body);
        }
    }
    spawn_wash(l.clone());
    local_error(503, "unavailable", "the gateway and the chain disagree about the current epoch; try again")
}

fn spawn_wash(l: Arc<Local>) {
    tokio::spawn(async move {
        let view = l.view.read().await.clone();
        wash_shown(&l.net, &l.gateway, &l.wallet, &view).await;
    });
}

fn spawn_recovery(l: Arc<Local>, spend: PendingSpend) {
    tokio::spawn(async move {
        for wait in [2u64, 10, 60, 300] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            let view = l.view.read().await.clone();
            match recover_spend(&l.net, &l.gateway, &l.wallet, &view, &spend).await {
                Recovery::Pending => continue,
                Recovery::Unspent => {
                    wash_shown(&l.net, &l.gateway, &l.wallet, &view).await;
                    return;
                }
                Recovery::Settled(_) => return,
            }
        }
    });
}

/// Streams the gateway's SSE to the application. The `omit.change` event is consumed here and
/// never shown to the application.
fn stream_through(l: Arc<Local>, view: Arc<View>, spend: PendingSpend, mut resp: reqwest::Response, wants_usage: bool) -> Response {
    let (tx, rx) = mpsc::channel::<std::result::Result<Bytes, Infallible>>(64);
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let mut next_is_change = false;
        let mut closed = false;
        let mut app_gone = false;
        'read: while let Ok(Some(chunk)) = resp.chunk().await {
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let text = String::from_utf8_lossy(&line);
                let trimmed = text.trim_end();
                if trimmed == "event: omit.change" {
                    next_is_change = true;
                    continue;
                }
                if let Some(payload) = trimmed.strip_prefix("data:").map(str::trim) {
                    if next_is_change {
                        next_is_change = false;
                        if let Ok(omit) = serde_json::from_str::<Value>(payload) {
                            closed = !omit.is_null() && close_spend(&l.wallet, &view, &spend, &omit).await.is_ok();
                        }
                        continue;
                    }
                    if !wants_usage && payload != "[DONE]" {
                        // The gateway always asks upstream for usage; hide that chunk from
                        // applications that did not ask for it.
                        if let Ok(ev) = serde_json::from_str::<Value>(payload) {
                            if ev["choices"].as_array().is_some_and(Vec::is_empty) && ev.get("usage").is_some_and(|u| !u.is_null()) {
                                continue;
                            }
                        }
                    }
                }
                // Keep reading after the application leaves: the change is still on its way.
                if !app_gone && tx.send(Ok(Bytes::from(line))).await.is_err() {
                    app_gone = true;
                }
            }
            if buf.len() > (1 << 20) {
                break 'read;
            }
        }
        drop(tx);
        if !closed {
            spawn_recovery(l, spend);
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)))
        .expect("static response parts")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), v.parse().unwrap());
        }
        h
    }

    #[test]
    fn local_endpoint_refuses_browser_style_requests() {
        let mk = |ct: &str, host: &str| headers(&[(header::CONTENT_TYPE, ct), (header::HOST, host)]);
        assert!(local_caller_ok(&mk("application/json", "127.0.0.1:8787")));
        assert!(local_caller_ok(&mk("application/json; charset=utf-8", "localhost:8787")));
        // What a cross-site form or fetch(no-cors) can send.
        assert!(!local_caller_ok(&mk("text/plain", "127.0.0.1:8787")));
        // DNS rebinding.
        assert!(!local_caller_ok(&mk("application/json", "evil.example:8787")));
        // The Host check alone guards routes without a body (GET /v1/models).
        assert!(local_host_ok(&headers(&[(header::HOST, "127.0.0.1:8787")])));
        assert!(local_host_ok(&headers(&[(header::HOST, "[::1]:8787")])));
        assert!(!local_host_ok(&headers(&[(header::HOST, "evil.example:8787")])));
        assert!(!local_host_ok(&headers(&[])));
    }

    #[test]
    fn local_key_is_checked_when_set() {
        let none = headers(&[]);
        let good = headers(&[(header::AUTHORIZATION, "Bearer s3cret")]);
        let bad = headers(&[(header::AUTHORIZATION, "Bearer s3creT")]);
        let short = headers(&[(header::AUTHORIZATION, "Bearer s3cre")]);
        assert!(local_key_ok(&none, None) && local_key_ok(&good, None));
        assert!(local_key_ok(&good, Some("s3cret")));
        assert!(!local_key_ok(&none, Some("s3cret")));
        assert!(!local_key_ok(&bad, Some("s3cret")));
        assert!(!local_key_ok(&short, Some("s3cret")));
    }

    #[tokio::test]
    async fn rewriter_must_be_local() {
        let rw = Rewriter { url: "http://localhost:80@remote.example/v1".into(), model: "m".into(), fail_open: false };
        let e = rewrite(&rw, "hello").await.unwrap_err();
        assert!(e.0.contains("must be on this machine"), "{e}");
    }
}
