//! `omit serve`: a local OpenAI-compatible endpoint. Applications talk to 127.0.0.1; this
//! process pays the gateway with tokens, collects change and hides everything it can.

use crate::api::{self, api_error, CallError, GatewayInfo, Net};
use crate::wallet::{PendingSpend, Wallet};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use omit_core::chain::Rpc;
use omit_core::chat::{canonicalize_system, sanitize, ModelPrice, MAX_OUTPUT_TOKENS};
use omit_core::tokens::{MAX_SPEND_TOKENS, VALID_EPOCHS};
use omit_core::{ApiError, Error, Result};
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

/// Chain view shared by requests: verified key sets and the on-chain current epoch.
pub struct View {
    pub info: GatewayInfo,
    pub current_epoch: u64,
}

pub struct Local {
    pub gateway: String,
    pub contract: String,
    pub rpc_url: String,
    pub net: Net,
    pub wallet: Mutex<Wallet>,
    pub view: RwLock<Arc<View>>,
    pub prices: BTreeMap<String, ModelPrice>,
    pub models_json: Value,
    pub rewriter: Option<Rewriter>,
}

/// Fetches /keys, verifies every key set against the contract and reads the current epoch
/// from the chain (not from the gateway).
pub async fn load_view(net: &Net, gateway: &str, rpc_url: &str, contract: &str) -> Result<View> {
    let http = net.client(60)?;
    let info = api::fetch_keys(&http, gateway).await?;
    let rpc = Rpc::new(net.client(60)?, rpc_url);
    api::verify_keys(&rpc, contract, &info).await?;
    let current_epoch = rpc.current_epoch(contract).await?;
    if !info.sets.contains_key(&current_epoch) {
        return omit_core::err("gateway has no key set for the current epoch");
    }
    Ok(View { info, current_epoch })
}

/// Outcome of trying to close a pending spend.
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    /// Change stored; this many credits were charged.
    Settled(u64),
    /// The gateway never recorded the spend; tokens are back in the wallet.
    Unspent,
    /// Could not be resolved now; still pending.
    Pending,
}

fn same_spend(a: &PendingSpend, b: &PendingSpend) -> bool {
    a.tokens.first().map(|t| t.s) == b.tokens.first().map(|t| t.s)
}

/// Stores the change of `spend` and removes it from the pending list.
pub async fn close_spend(wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend, omit: &Value) -> Result<u64> {
    let set = view.info.sets.get(&spend.change_epoch).ok_or_else(|| Error("no key set for the change epoch".into()))?;
    let (charged, tokens) = api::apply_change(set, spend, omit)?;
    let mut w = wallet.lock().await;
    w.data.spends.retain(|s| !same_spend(s, spend));
    w.data.tokens.extend(tokens);
    w.save()?;
    Ok(charged)
}

/// Asks the gateway for the change of a spend whose answer never arrived.
pub async fn recover_spend(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View, spend: &PendingSpend) -> Recovery {
    let Ok(http) = net.client(120) else { return Recovery::Pending };
    match api::post_json(&http, &format!("{gateway}/v1/change"), &json!({"omit": api::envelope(spend)})).await {
        Ok(omit) => close_spend(wallet, view, spend, &omit).await.map(Recovery::Settled).unwrap_or(Recovery::Pending),
        Err(e) if e.code() == "spend_not_found" => {
            let mut w = wallet.lock().await;
            w.data.spends.retain(|s| !same_spend(s, spend));
            w.data.tokens.extend(spend.tokens.iter().cloned());
            match w.save() {
                Ok(()) => Recovery::Unspent,
                Err(_) => Recovery::Pending,
            }
        }
        Err(_) => Recovery::Pending,
    }
}

/// Recovers every pending spend in the wallet. Returns (settled, unspent, still pending).
pub async fn recover_all(net: &Net, gateway: &str, wallet: &Mutex<Wallet>, view: &View) -> (usize, usize, usize) {
    let spends = wallet.lock().await.data.spends.clone();
    let mut n = (0, 0, 0);
    for s in &spends {
        match recover_spend(net, gateway, wallet, view, s).await {
            Recovery::Settled(_) => n.0 += 1,
            Recovery::Unspent => n.1 += 1,
            Recovery::Pending => n.2 += 1,
        }
    }
    n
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

async fn models(State(l): State<Arc<Local>>) -> Response {
    json_response(200, &l.models_json)
}

fn is_loopback_url(url: &str) -> bool {
    ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|p| {
        url.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
    })
}

/// Rewrites `text` with the local model. Never goes through Tor and never leaves the machine:
/// the rewriter URL must be a loopback address.
pub async fn rewrite(rw: &Rewriter, text: &str) -> Result<String> {
    if !is_loopback_url(&rw.url) {
        return omit_core::err("rewriter URL must be on this machine (127.0.0.1 or localhost)");
    }
    let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(120)).build().map_err(|_| Error("http client".into()))?;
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

/// Applies the rewriter to the last user message, if it is plain text.
async fn rewrite_last_user(rw: &Rewriter, req: &mut Value) -> Result<()> {
    let Some(msgs) = req.get_mut("messages").and_then(Value::as_array_mut) else { return Ok(()) };
    let Some(last) = msgs.iter_mut().rev().find(|m| m["role"] == "user") else { return Ok(()) };
    let Some(text) = last["content"].as_str().map(str::to_string) else { return Ok(()) };
    match rewrite(rw, &text).await {
        Ok(new) => {
            last["content"] = json!(new);
            Ok(())
        }
        Err(_) if rw.fail_open => Ok(()),
        Err(e) => Err(e),
    }
}

/// Guards against web pages driving the local endpoint: a browser cannot send
/// `Content-Type: application/json` cross-origin without a preflight (which gets no CORS
/// approval here), and a rebinding attack arrives with a foreign Host header.
fn local_caller_ok(headers: &HeaderMap) -> bool {
    let ct = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    let name = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    ct.to_ascii_lowercase().starts_with("application/json") && matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

async fn chat(State(l): State<Arc<Local>>, headers: HeaderMap, body: Bytes) -> Response {
    if !local_caller_ok(&headers) {
        return local_error(403, "forbidden", "requests must be JSON and addressed to 127.0.0.1 or localhost");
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
        if rewrite_last_user(rw, &mut v).await.is_err() {
            return local_error(502, "rewriter_failed", "the local rewriter failed; nothing was sent");
        }
        san = match sanitize(&v, MAX_OUTPUT_TOKENS, true) {
            Ok(s) => s,
            Err(e) => return json_response(e.status, &e.body()),
        };
    }
    let Some(price) = l.prices.get(&san.model).copied() else {
        return local_error(400, "model_not_allowed", "this model is not offered by the gateway");
    };
    let need = san.max_cost(&price);

    // One retry if the epoch rolled over between our view and the gateway's.
    for attempt in 0..2 {
        let view = l.view.read().await.clone();
        let Some(set) = view.info.sets.get(&view.current_epoch) else {
            return local_error(503, "unavailable", "no key set for the current epoch");
        };
        // Take tokens out of the wallet and record the spend before anything is sent, so a
        // crash at any later point leaves a recoverable record.
        let spend = {
            let mut w = l.wallet.lock().await;
            let usable = |t: &omit_core::tokens::Token| t.e <= view.current_epoch && view.current_epoch - t.e < VALID_EPOCHS;
            let Some(tokens) = api::select_tokens(&mut w.data.tokens, need, MAX_SPEND_TOKENS, usable) else {
                return local_error(402, "insufficient_credits", "not enough credits in the wallet for this request");
            };
            let spend = match api::build_spend(set, tokens) {
                Ok(s) => s,
                Err(_) => return local_error(500, "internal", "could not prepare the payment"),
            };
            w.data.spends.push(spend.clone());
            if w.save().is_err() {
                return local_error(500, "internal", "could not save the wallet");
            }
            spend
        };
        let mut out = san.body.clone();
        out.insert("omit".into(), api::envelope(&spend));
        let Ok(http) = l.net.client(900) else { return local_error(500, "internal", "http client") };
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
                return local_error(502, "bad_change", "the gateway returned invalid change; run `omit wallet recover`");
            }
            return json_response(status, &v);
        }
        // Refused without change: find out whether the tokens were taken.
        let failure = api_error(status, v);
        let outcome = recover_spend(&l.net, &l.gateway, &l.wallet, &view, &spend).await;
        if outcome == Recovery::Unspent && failure.code() == "token_spent" {
            // The gateway says one of these was spent before, yet has no record of this spend:
            // the tokens are unusable. Set them aside instead of retrying them forever.
            let mut w = l.wallet.lock().await;
            w.data.tokens.retain(|t| !spend.tokens.iter().any(|s| s.s == t.s));
            w.data.quarantine.extend(spend.tokens.iter().cloned());
            let _ = w.save();
        }
        if failure.code() == "stale_epoch" && attempt == 0 {
            if let Ok(fresh) = load_view(&l.net, &l.gateway, &l.rpc_url, &l.contract).await {
                *l.view.write().await = Arc::new(fresh);
                continue;
            }
        }
        if let CallError::Api { status, body, .. } = failure {
            return json_response(status, &body);
        }
    }
    local_error(503, "unavailable", "the gateway and the chain disagree about the current epoch; try again")
}

fn spawn_recovery(l: Arc<Local>, spend: PendingSpend) {
    tokio::spawn(async move {
        for wait in [2u64, 10, 60, 300] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            let view = l.view.read().await.clone();
            if recover_spend(&l.net, &l.gateway, &l.wallet, &view, &spend).await != Recovery::Pending {
                return;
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

    #[test]
    fn local_endpoint_refuses_browser_style_requests() {
        let mk = |ct: &str, host: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, ct.parse().unwrap());
            h.insert(header::HOST, host.parse().unwrap());
            h
        };
        assert!(local_caller_ok(&mk("application/json", "127.0.0.1:8787")));
        assert!(local_caller_ok(&mk("application/json; charset=utf-8", "localhost:8787")));
        // What a cross-site form or fetch(no-cors) can send.
        assert!(!local_caller_ok(&mk("text/plain", "127.0.0.1:8787")));
        // DNS rebinding.
        assert!(!local_caller_ok(&mk("application/json", "evil.example:8787")));
    }

    #[test]
    fn rewriter_must_be_local() {
        assert!(is_loopback_url("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_url("http://localhost:8080"));
        assert!(is_loopback_url("http://[::1]:1234/v1"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.example/v1"));
        assert!(!is_loopback_url("https://api.example.com/v1"));
        assert!(!is_loopback_url("http://localhost.example.com"));
    }
}
