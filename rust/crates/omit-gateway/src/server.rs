//! HTTP surface of the gateway.
//!
//! Logging policy: nothing per request. No prompts, responses, token serials, order ids or
//! addresses are ever written anywhere but the SQLite tables described in `db.rs`. The only
//! output is start-up lines and a periodic line of counters.

use crate::config::{Config, SecretString};
use crate::engine::{Engine, SpendEnvelope, SpendPlan};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use omit_core::chain::Rpc;
use omit_core::chat::{cost, estimate_tokens, sanitize, ModelPrice, Sanitized, MAX_OUTPUT_TOKENS};
use omit_core::chain::MAX_RATE;
use omit_core::tokens::{CREDIT_USD, MAX_REDEEM_MESSAGES};
use omit_core::{hex0x, hex_decode, hex_encode, order_id, ApiError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

const NO_EPOCH: u64 = u64::MAX;
/// Largest non-streamed upstream response we accept.
const MAX_UPSTREAM_BODY: usize = 8 << 20;
/// Body limit of `/redeem`: room for `MAX_REDEEM_MESSAGES` blinded messages (about 530 bytes
/// each as JSON), which covers the largest order the contract can emit.
const REDEEM_BODY_LIMIT: usize = 3 << 20;
/// Longest single SSE line we accept from upstream.
const MAX_SSE_LINE: usize = 1 << 20;

#[derive(Default)]
pub struct Counters {
    pub redeem_ok: AtomicU64,
    pub redeem_refused: AtomicU64,
    pub chat_ok: AtomicU64,
    pub chat_refused: AtomicU64,
    pub upstream_failed: AtomicU64,
    pub recovered: AtomicU64,
    pub credits_issued: AtomicU64,
    pub credits_charged: AtomicU64,
}

impl Counters {
    fn line(&self) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "redeem_ok={} redeem_refused={} chat_ok={} chat_refused={} upstream_failed={} recovered={} credits_issued={} credits_charged={}",
            g(&self.redeem_ok),
            g(&self.redeem_refused),
            g(&self.chat_ok),
            g(&self.chat_refused),
            g(&self.upstream_failed),
            g(&self.recovered),
            g(&self.credits_issued),
            g(&self.credits_charged)
        )
    }
}

fn bump(a: &AtomicU64) {
    a.fetch_add(1, Ordering::Relaxed);
}

pub struct Gateway {
    pub cfg: Config,
    pub engine: Engine,
    pub rpc: Rpc,
    pub http: reqwest::Client,
    upstream_key: SecretString,
    pub confirmations: u64,
    pub chain_id: u64,
    epoch: AtomicU64,
    in_flight: Mutex<HashSet<[u8; 32]>>,
    pub counters: Counters,
    redeem_sem: Semaphore,
    chat_sem: Arc<Semaphore>,
}

/// Marks a spend as being served; removed when dropped, also if the serving task dies.
struct InFlight {
    gw: Arc<Gateway>,
    id: [u8; 32],
}

impl InFlight {
    fn enter(gw: &Arc<Gateway>, id: [u8; 32]) -> Option<Self> {
        let fresh = gw.in_flight.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
        fresh.then(|| InFlight { gw: gw.clone(), id })
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.gw.in_flight.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.id);
    }
}

fn internal() -> ApiError {
    ApiError::new(500, "internal", "internal error")
}

fn json_response(status: u16, v: &Value) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(v.to_string()))
        .expect("static response parts")
}

fn err_response(e: &ApiError) -> Response {
    json_response(e.status, &e.body())
}

fn blob_response(blob: &[u8]) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(blob.to_vec()))
        .expect("static response parts")
}

impl Gateway {
    pub async fn new(cfg: Config, engine: Engine, upstream_key: SecretString) -> Result<Arc<Self>, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(cfg.upstream_timeout_secs))
            .build()
            .map_err(|_| "cannot build http client")?;
        let rpc_http = reqwest::Client::builder().timeout(Duration::from_secs(30)).build().map_err(|_| "cannot build http client")?;
        let rpc = Rpc::new(rpc_http, cfg.rpc_url.clone());
        let chain_id = rpc.chain_id().await.map_err(|e| e.to_string())?;
        let confirmations = cfg.confirmations.unwrap_or(if chain_id == 31337 { 0 } else { 12 });
        // Refuse to run with a key set that differs from the hash posted on-chain: clients
        // would reject its tokens.
        for (epoch, set) in &engine.keys {
            let posted = rpc.epoch_key(&cfg.contract, *epoch).await.map_err(|e| e.to_string())?;
            if posted == [0u8; 32] {
                eprintln!("omit-gateway: key hash for epoch {epoch} is not posted on-chain yet");
            } else if posted != set.public.hash() {
                return Err(format!("key set for epoch {epoch} does not match the hash posted on-chain"));
            }
        }
        let gw = Arc::new(Gateway {
            redeem_sem: Semaphore::new(cfg.redeem_concurrency.max(1)),
            chat_sem: Arc::new(Semaphore::new(cfg.chat_concurrency.max(1))),
            cfg,
            engine,
            rpc,
            http,
            upstream_key,
            confirmations,
            chain_id,
            epoch: AtomicU64::new(NO_EPOCH),
            in_flight: Mutex::new(HashSet::new()),
            counters: Counters::default(),
        });
        gw.refresh_epoch().await.map_err(|e| e.to_string())?;
        Ok(gw)
    }

    /// Start-up check of the configured model list against the provider's `GET /v1/models`.
    /// Warnings only: the gateway serves either way. The key goes in the Authorization header
    /// and nothing of the response or of an error is printed except model ids.
    pub async fn check_upstream_models(&self) {
        let url = format!("{}/models", self.cfg.upstream_url);
        let fetch = async {
            let resp = self.http.get(&url).bearer_auth(self.upstream_key.expose()).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            resp.json::<Value>().await.ok()
        };
        let listed = match tokio::time::timeout(Duration::from_secs(20), fetch).await {
            Ok(Some(v)) => upstream_model_ids(&v),
            _ => None,
        };
        let Some(listed) = listed else {
            eprintln!("omit-gateway: warning: could not read the provider's /v1/models; the configured model list was not checked");
            return;
        };
        let (missing, extra) = compare_models(self.cfg.models.keys().map(String::as_str), &listed);
        for id in &missing {
            eprintln!("omit-gateway: warning: configured model \"{id}\" is not listed by the provider's /v1/models; requests for it will fail and be refunded");
        }
        if missing.is_empty() {
            eprintln!("omit-gateway: all {} configured models are listed by the provider", self.cfg.models.len());
        }
        if !extra.is_empty() {
            eprintln!("omit-gateway: note: the provider lists {} models that are not offered here: {}", extra.len(), extra.join(", "));
        }
    }

    /// Reads the current epoch from the contract; prunes expired rows when it advances.
    pub async fn refresh_epoch(&self) -> omit_core::Result<u64> {
        let now = self.rpc.current_epoch(&self.cfg.contract).await?;
        let before = self.epoch.swap(now, Ordering::SeqCst);
        if before != now {
            let _ = self.engine.db.prune(self.engine.oldest_valid(now));
        }
        Ok(now)
    }

    fn current_epoch(&self) -> Result<u64, ApiError> {
        match self.epoch.load(Ordering::SeqCst) {
            NO_EPOCH => Err(ApiError::new(503, "unavailable", "chain state not available")),
            e => Ok(e),
        }
    }

    fn is_in_flight(&self, id: &[u8; 32]) -> bool {
        self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
    }

    /// Background upkeep: epoch refresh every 15 s, counters once a minute when they changed.
    pub fn spawn_background(self: &Arc<Self>) {
        let gw = self.clone();
        tokio::spawn(async move {
            let mut last = String::new();
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let _ = gw.refresh_epoch().await;
                tick += 1;
                if tick % 4 == 0 {
                    let line = gw.counters.line();
                    if line != last {
                        eprintln!("omit-gateway: {line}");
                        last = line;
                    }
                }
            }
        });
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/keys", get(keys))
            .route("/v1/models", get(models))
            .route("/redeem", post(redeem).layer(DefaultBodyLimit::max(self.cfg.max_body_bytes.max(REDEEM_BODY_LIMIT))))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/change", post(change))
            .layer(DefaultBodyLimit::max(self.cfg.max_body_bytes))
            .with_state(self.clone())
    }
}

/// Model ids in an OpenAI-style model list (`{"data": [{"id": ...}, ...]}`). Ids that are not
/// short plain names are dropped, so nothing odd from the provider reaches the log.
pub fn upstream_model_ids(v: &Value) -> Option<Vec<String>> {
    let plain = |s: &&str| !s.is_empty() && s.len() <= 96 && s.chars().all(|c| c.is_ascii_alphanumeric() || "-._:/".contains(c));
    Some(v.get("data")?.as_array()?.iter().filter_map(|m| m.get("id")?.as_str()).filter(plain).map(str::to_string).collect())
}

/// (configured models the provider does not list, provider models that are not configured).
pub fn compare_models<'a>(configured: impl Iterator<Item = &'a str>, listed: &[String]) -> (Vec<String>, Vec<String>) {
    let cfg: Vec<&str> = configured.collect();
    let missing = cfg.iter().filter(|id| !listed.iter().any(|l| l == *id)).map(|s| s.to_string()).collect();
    let mut extra: Vec<String> = listed.iter().filter(|l| !cfg.contains(&l.as_str())).cloned().collect();
    extra.sort();
    extra.dedup();
    (missing, extra)
}

async fn keys(State(gw): State<Arc<Gateway>>) -> Response {
    let current = match gw.current_epoch() {
        Ok(e) => e,
        Err(e) => return err_response(&e),
    };
    let oldest = gw.engine.oldest_valid(current);
    let epochs: Vec<Value> = gw
        .engine
        .keys
        .iter()
        .filter(|(e, _)| **e >= oldest && **e <= current)
        .map(|(e, set)| {
            json!({
                "epoch": e,
                "key_hash": hex0x(&set.public.hash()),
                "keys": set.public.ders.iter().map(|d| hex_encode(d)).collect::<Vec<_>>(),
            })
        })
        .collect();
    json_response(
        200,
        &json!({
            "scheme": "RSABSSA-SHA384-PSS-Randomized",
            "contract": gw.cfg.contract,
            "chain_id": gw.chain_id,
            "current_epoch": current,
            "valid_epochs": gw.engine.valid_epochs,
            "top_denom": gw.engine.top,
            "max_spend_tokens": gw.engine.max_spend_tokens,
            // Informational: what an order is worth is fixed by the contract (the Bought event),
            // never by this gateway.
            "credits_per_top_token": 1u64 << gw.engine.top,
            "epochs": epochs,
        }),
    )
}

async fn models(State(gw): State<Arc<Gateway>>) -> Response {
    let data: Vec<Value> = gw
        .cfg
        .models
        .iter()
        .map(|(id, p)| json!({"id": id, "object": "model", "owned_by": "omit", "omit": {"input_per_1k": p.input_per_1k, "output_per_1k": p.output_per_1k}}))
        .collect();
    json_response(
        200,
        &json!({"object": "list", "data": data, "omit": {"credit_usd": CREDIT_USD, "max_output_tokens": MAX_OUTPUT_TOKENS}}),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RedeemReq {
    secret: String,
    blinded: Vec<BlindedIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BlindedIn {
    d: u8,
    m: String,
}

async fn redeem(State(gw): State<Arc<Gateway>>, body: Bytes) -> Response {
    match redeem_inner(&gw, &body).await {
        Ok(blob) => blob_response(&blob),
        Err(e) => {
            bump(&gw.counters.redeem_refused);
            err_response(&e)
        }
    }
}

async fn redeem_inner(gw: &Arc<Gateway>, body: &[u8]) -> Result<Vec<u8>, ApiError> {
    let bad = |m: &str| ApiError::new(400, "invalid_request", m);
    let req: RedeemReq = serde_json::from_slice(body).map_err(|_| bad("malformed redeem request"))?;
    let secret: [u8; 32] = omit_core::hex_decode_32(&req.secret).map_err(|_| bad("secret must be 32 bytes of hex"))?;
    // Cheap shape check before any signing or chain access: an order is always a whole number
    // of top tokens, at most what the contract can emit for a large order.
    let top = gw.engine.top;
    let n = req.blinded.len();
    if n == 0 || n > (25 * MAX_RATE as usize).min(MAX_REDEEM_MESSAGES) || req.blinded.iter().any(|b| b.d != top) {
        return Err(ApiError::new(400, "invalid_blinded", "blinded messages do not match any order"));
    }
    let mut blinded = Vec::with_capacity(req.blinded.len());
    for b in &req.blinded {
        blinded.push((b.d, hex_decode(&b.m).map_err(|_| bad("blinded message must be hex"))?));
    }
    let id = order_id(&secret);
    // Lost-response retry: answered from storage, no chain access needed.
    if let Some(stored) = gw.engine.stored_redeem(&id, &crate::engine::redeem_hash(&blinded))? {
        return Ok(stored);
    }
    // No queue: when all redeem slots are busy the caller is told to retry, so waiting
    // requests cannot pile up in memory.
    let _permit = gw.redeem_sem.try_acquire().map_err(|_| ApiError::new(503, "busy", "gateway is at capacity"))?;
    let chain = |_e: omit_core::Error| ApiError::new(503, "unavailable", "chain state not available");
    let contract = &gw.cfg.contract;
    if !gw.rpc.ordered(contract, &id).await.map_err(chain)? {
        return Err(ApiError::new(404, "order_not_found", "no deposit found for this secret"));
    }
    let head = gw.rpc.block_number().await.map_err(chain)?;
    let confirmed_to = head.checked_sub(gw.confirmations);
    let found = match confirmed_to {
        Some(to) => gw.rpc.find_bought(contract, &id, gw.cfg.deploy_block, to, gw.cfg.log_chunk_blocks).await.map_err(chain)?,
        None => None,
    };
    let bought = found.ok_or_else(|| ApiError::new(425, "order_not_confirmed", "deposit found but not confirmed yet"))?;
    // The amount comes from the contract's event and from nowhere else: the week's posted rate
    // times the size multiplier, in top tokens. Every buyer of that size in that week gets the same.
    let credits = bought.credits(top);
    if n as u64 != bought.top_tokens as u64 {
        return Err(ApiError::new(400, "invalid_blinded", "blinded messages do not match the credits of this order"));
    }
    let current = gw.refresh_epoch().await.map_err(chain)?;
    let gw2 = gw.clone();
    let blob = tokio::task::spawn_blocking(move || gw2.engine.redeem(&id, bought.epoch, credits, &blinded, current))
        .await
        .map_err(|_| internal())??;
    bump(&gw.counters.redeem_ok);
    gw.counters.credits_issued.fetch_add(credits, Ordering::Relaxed);
    Ok(blob)
}

fn take_envelope(v: &mut Value) -> Result<SpendEnvelope, ApiError> {
    let raw = v
        .as_object_mut()
        .and_then(|o| o.remove("omit"))
        .ok_or_else(|| ApiError::new(402, "payment_required", "request carries no credit tokens"))?;
    serde_json::from_value(raw).map_err(|_| ApiError::new(400, "invalid_tokens", "malformed token envelope"))
}

async fn change(State(gw): State<Arc<Gateway>>, body: Bytes) -> Response {
    let res: Result<Vec<u8>, ApiError> = async {
        let mut v: Value = serde_json::from_slice(&body).map_err(|_| ApiError::new(400, "invalid_request", "body must be JSON"))?;
        let env = take_envelope(&mut v)?;
        let gw2 = gw.clone();
        tokio::task::spawn_blocking(move || gw2.engine.recover(&env, |id| gw2.is_in_flight(id))).await.map_err(|_| internal())?
    }
    .await;
    match res {
        Ok(blob) => {
            bump(&gw.counters.recovered);
            blob_response(&blob)
        }
        Err(e) => err_response(&e),
    }
}

/// What the serving task hands back to the HTTP handler first.
enum First {
    Json(u16, Value),
    Stream(mpsc::Receiver<Result<Bytes, Infallible>>),
}

async fn chat(State(gw): State<Arc<Gateway>>, body: Bytes) -> Response {
    match chat_inner(&gw, &body).await {
        Ok(r) => r,
        Err(e) => {
            bump(&gw.counters.chat_refused);
            err_response(&e)
        }
    }
}

async fn chat_inner(gw: &Arc<Gateway>, body: &[u8]) -> Result<Response, ApiError> {
    let mut v: Value = serde_json::from_slice(body).map_err(|_| ApiError::new(400, "invalid_request", "body must be JSON"))?;
    let env = take_envelope(&mut v)?;
    let san = sanitize(&v, MAX_OUTPUT_TOKENS, false)?;
    let price = *gw.cfg.models.get(&san.model).ok_or_else(|| ApiError::new(400, "model_not_allowed", "this model is not offered"))?;
    let max_cost = san.max_cost(&price);
    let current = gw.current_epoch()?;
    let permit = gw.chat_sem.clone().try_acquire_owned().map_err(|_| ApiError::new(503, "busy", "gateway is at capacity"))?;
    let gw2 = gw.clone();
    // Verify, then mark the tokens spent, before any upstream work.
    let (plan, guard) = tokio::task::spawn_blocking(move || -> Result<(SpendPlan, InFlight), ApiError> {
        let plan = gw2.engine.check_spend(&env, current, max_cost)?;
        let guard = InFlight::enter(&gw2, plan.spend_id).ok_or_else(|| ApiError::new(402, "token_spent", "a token was already spent"))?;
        gw2.engine.begin(&plan)?;
        Ok((plan, guard))
    })
    .await
    .map_err(|_| internal())??;
    // From here the spend is settled by a detached task, so a client that disconnects cannot
    // cancel the accounting. Whatever happens, the change stays re-fetchable at /v1/change.
    let (first_tx, first_rx) = oneshot::channel();
    tokio::spawn(serve_spend(gw.clone(), plan, san, price, guard, permit, first_tx));
    match first_rx.await {
        Ok(First::Json(status, v)) => Ok(json_response(status, &v)),
        Ok(First::Stream(rx)) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)))
            .expect("static response parts")),
        Err(_) => Err(internal()),
    }
}

async fn settle(gw: &Arc<Gateway>, plan: &SpendPlan, cost: u64) -> Value {
    let gw2 = gw.clone();
    let plan2 = plan.clone();
    let blob = tokio::task::spawn_blocking(move || gw2.engine.settle(&plan2, cost)).await.ok().and_then(|r| r.ok());
    match blob.and_then(|b| serde_json::from_slice::<Value>(&b).ok()) {
        Some(v) => {
            gw.counters.credits_charged.fetch_add(v["charged"].as_u64().unwrap_or(0), Ordering::Relaxed);
            v
        }
        // Signing or storage failed: the spend stays open and is refundable at /v1/change.
        None => Value::Null,
    }
}

fn usage_cost(price: &ModelPrice, usage: &Value) -> Option<u64> {
    let p = usage.get("prompt_tokens")?.as_u64()?;
    let c = usage.get("completion_tokens")?.as_u64()?;
    Some(cost(price, p, c))
}

fn str_len(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_str).map(|s| s.len() as u64).unwrap_or(0)
}

/// Bytes of generated text in a completion message or a stream delta.
fn output_bytes(part: &Value) -> u64 {
    let tools = part.get("tool_calls").map(|t| t.to_string().len() as u64).unwrap_or(0);
    str_len(part.get("content")) + str_len(part.get("reasoning_content")) + str_len(part.get("reasoning")) + tools
}

async fn serve_spend(
    gw: Arc<Gateway>,
    plan: SpendPlan,
    san: Sanitized,
    price: ModelPrice,
    _guard: InFlight,
    _permit: OwnedSemaphorePermit,
    first: oneshot::Sender<First>,
) {
    let max_cost = san.max_cost(&price);
    let mut body = san.body.clone();
    // Zero data retention is not optional: Engy then routes only to workers that keep nothing.
    body.insert("provider".into(), json!({"zdr": true}));
    if san.stream {
        body.insert("stream_options".into(), json!({"include_usage": true}));
    }
    let url = format!("{}/chat/completions", gw.cfg.upstream_url);
    let sent = gw.http.post(&url).bearer_auth(gw.upstream_key.expose()).json(&body).send().await;
    let mut resp = match sent {
        Ok(r) if r.status().is_success() => r,
        // Upstream refused or was unreachable: nothing was served, refund everything. The
        // upstream status and body are not passed on.
        _ => {
            bump(&gw.counters.upstream_failed);
            let omit = settle(&gw, &plan, 0).await;
            let mut v = ApiError::new(502, "upstream_error", "the model provider could not serve this request").body();
            v["omit"] = omit;
            let _ = first.send(First::Json(502, v));
            return;
        }
    };
    let estimate = |out_bytes: u64| cost(&price, estimate_tokens(san.input_bound), estimate_tokens(out_bytes));

    if !san.stream {
        let mut buf = Vec::new();
        let mut ok = true;
        loop {
            match resp.chunk().await {
                Ok(Some(c)) if buf.len() + c.len() <= MAX_UPSTREAM_BODY => buf.extend_from_slice(&c),
                Ok(None) => break,
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        let parsed = if ok { serde_json::from_slice::<Value>(&buf).ok().filter(Value::is_object) } else { None };
        let Some(mut v) = parsed else {
            bump(&gw.counters.upstream_failed);
            let omit = settle(&gw, &plan, 0).await;
            let mut e = ApiError::new(502, "upstream_error", "the model provider could not serve this request").body();
            e["omit"] = omit;
            let _ = first.send(First::Json(502, e));
            return;
        };
        let charged = v.get("usage").and_then(|u| usage_cost(&price, u)).unwrap_or_else(|| {
            let out: u64 = v.get("choices").and_then(Value::as_array).map(|c| c.iter().map(|x| output_bytes(&x["message"])).sum()).unwrap_or(0);
            estimate(out)
        });
        v["omit"] = settle(&gw, &plan, charged.min(max_cost)).await;
        bump(&gw.counters.chat_ok);
        let _ = first.send(First::Json(200, v));
        return;
    }

    // Streaming: lines are passed through as they arrive; upstream's [DONE] is held back until
    // the change is signed, then sent after one `event: omit.change`.
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);
    if first.send(First::Stream(rx)).is_err() {
        // Client already gone; nothing was generated for it. Refund.
        settle(&gw, &plan, 0).await;
        return;
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut usage: Option<u64> = None;
    let mut out_bytes = 0u64;
    let mut client_gone = false;
    'read: loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            _ => break,
        };
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = buf.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line);
            if let Some(payload) = text.trim_end().strip_prefix("data:").map(str::trim) {
                if payload == "[DONE]" {
                    break 'read;
                }
                if let Ok(ev) = serde_json::from_str::<Value>(payload) {
                    if let Some(c) = ev.get("usage").and_then(|u| usage_cost(&price, u)) {
                        usage = Some(c);
                    }
                    if let Some(choices) = ev.get("choices").and_then(Value::as_array) {
                        out_bytes += choices.iter().map(|c| output_bytes(&c["delta"])).sum::<u64>();
                    }
                }
            }
            // If the client leaves, keep reading upstream to the end: the request is billed by
            // its real usage either way, and the change waits at /v1/change.
            if !client_gone && tx.send(Ok(Bytes::from(line))).await.is_err() {
                client_gone = true;
            }
        }
        if buf.len() > MAX_SSE_LINE {
            break;
        }
    }
    drop(resp);
    // No usage from upstream (it cut the stream or does not report usage): bill what was
    // produced, by a byte estimate; nothing produced means nothing billed.
    let charged = match usage {
        Some(c) => c,
        None if out_bytes == 0 => 0,
        None => estimate(out_bytes),
    };
    if usage.is_none() && out_bytes == 0 {
        bump(&gw.counters.upstream_failed);
    } else {
        bump(&gw.counters.chat_ok);
    }
    let omit = settle(&gw, &plan, charged.min(max_cost)).await;
    if !client_gone {
        let tail = format!("\nevent: omit.change\ndata: {omit}\n\ndata: [DONE]\n\n");
        let _ = tx.send(Ok(Bytes::from(tail))).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_list_comparison() {
        let v = json!({"object": "list", "data": [
            {"id": "glm-5.3"}, {"id": "deepseek-v4.1-flash-1017"}, {"id": "MiniMax-H3"}, {"id": "kimi-k3"},
            {"id": "bad id\nwith newline"}, {"name": "no id"}
        ]});
        let listed = upstream_model_ids(&v).unwrap();
        assert_eq!(listed, vec!["glm-5.3", "deepseek-v4.1-flash-1017", "MiniMax-H3", "kimi-k3"]);
        // The typo the first example config carried is reported as missing.
        let (missing, extra) = compare_models(["glm-5.3", "deepseek-v4.1-flash1017", "kimi-k3"].into_iter(), &listed);
        assert_eq!(missing, vec!["deepseek-v4.1-flash1017"]);
        assert_eq!(extra, vec!["MiniMax-H3", "deepseek-v4.1-flash-1017"]);
        let (missing, extra) = compare_models(["glm-5.3"].into_iter(), &["glm-5.3".to_string()]);
        assert!(missing.is_empty() && extra.is_empty());
        assert!(upstream_model_ids(&json!({"error": "nope"})).is_none());
        assert!(upstream_model_ids(&json!({"data": "x"})).is_none());
    }

    #[test]
    fn redeem_body_limit_fits_the_largest_order() {
        // {"d":20,"m":"<512 hex>"}, per message, plus the secret and the JSON frame.
        let per_message = r#"{"d":20,"m":""},"#.len() + 512;
        assert!(MAX_REDEEM_MESSAGES * per_message + 256 < REDEEM_BODY_LIMIT);
        assert!(25 * MAX_RATE as usize <= MAX_REDEEM_MESSAGES);
    }
}
