//! HTTP surface of the gateway.
//!
//! Logging policy: nothing per request. No prompts, responses, token serials, order ids or
//! addresses are ever written anywhere but the SQLite tables described in `db.rs`. The only
//! output is start-up lines, alarms about the chain view and an hourly line of counters.

use crate::config::{Config, SecretString};
use crate::engine::{Engine, SpendEnvelope, SpendPlan};
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use omit_core::chain::{Bought, Rpc, EPOCH_SECS, MAX_RATE};
use omit_core::chat::{cost, estimate_tokens, price_table_hash, sanitize, ModelPrice, Sanitized, MAX_OUTPUT_TOKENS};
use omit_core::tokens::{CREDIT_USD, MAX_REDEEM_MESSAGES};
use omit_core::{hex0x, hex_decode, hex_encode, order_id, ApiError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

const NO_EPOCH: u64 = u64::MAX;
/// Largest non-streamed upstream response we accept.
const MAX_UPSTREAM_BODY: usize = 8 << 20;
/// Body limit of `/redeem`: room for `MAX_REDEEM_MESSAGES` blinded messages (about 530 bytes
/// each as JSON), which covers the largest order the contract can emit.
const REDEEM_BODY_LIMIT: usize = 3 << 20;
/// Longest single SSE line we accept from upstream.
const MAX_SSE_LINE: usize = 1 << 20;
/// How far this host's clock and the chain's clock may differ before a reported epoch is
/// treated as wrong.
const CLOCK_SLACK_SECS: u64 = 900;
/// The epoch is read from the chain at most this often when requests ask for it.
const MIN_REFRESH_GAP: Duration = Duration::from_secs(5);
/// Refused redeem attempts allowed per order id (wrong count, unsignable messages) before the
/// order is locked until the gateway restarts. Only the holder of the secret can cause them.
const MAX_REDEEM_FAILS: u8 = 5;
/// Bound on the per-order maps kept in memory (confirmed events, failed attempts).
const MAX_ORDER_MEMORY: usize = 50_000;
/// A streamed line is offered to the client for this long before the client counts as gone.
const STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// On shutdown, requests in flight get this long to settle before the process exits.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(120);

/// How deep a deposit must be buried before it is redeemed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    /// This many blocks below the head.
    Blocks(u64),
    /// At or below the chain's `finalized` block.
    Finalized,
}

impl std::fmt::Display for Depth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Depth::Blocks(n) => write!(f, "{n}"),
            Depth::Finalized => f.write_str("finalized (the chain's finalized block)"),
        }
    }
}

#[derive(Default)]
pub struct Counters {
    pub redeem_ok: AtomicU64,
    pub redeem_refused: AtomicU64,
    pub chat_ok: AtomicU64,
    pub chat_refused: AtomicU64,
    pub upstream_failed: AtomicU64,
    pub recovered: AtomicU64,
    pub swaps: AtomicU64,
    pub epoch_alarms: AtomicU64,
    pub credits_issued: AtomicU64,
    pub credits_charged: AtomicU64,
}

impl Counters {
    fn line(&self) -> String {
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "redeem_ok={} redeem_refused={} chat_ok={} chat_refused={} upstream_failed={} recovered={} swaps={} epoch_alarms={} credits_issued={} credits_charged={}",
            g(&self.redeem_ok),
            g(&self.redeem_refused),
            g(&self.chat_ok),
            g(&self.chat_refused),
            g(&self.upstream_failed),
            g(&self.recovered),
            g(&self.swaps),
            g(&self.epoch_alarms),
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
    pub depth: Depth,
    pub chain_id: u64,
    /// Start of epoch 0, read from the contract once at start; None when the clock check is off.
    genesis: Option<u64>,
    epoch: AtomicU64,
    last_refresh: Mutex<Option<Instant>>,
    last_alarm: Mutex<Option<&'static str>>,
    /// Confirmed `Bought` events by order id, so a repeated redeem attempt costs no chain calls.
    bought: Mutex<HashMap<[u8; 32], Bought>>,
    redeem_fails: OrderFails,
    in_flight: Mutex<HashSet<[u8; 32]>>,
    pub counters: Counters,
    redeem_sem: Semaphore,
    chat_sem: Arc<Semaphore>,
}

/// Refused redeem attempts per order id, in memory. One paid order that is never redeemed
/// could otherwise be used to make the gateway do chain lookups and hold redeem slots for
/// ever with requests that are certain to be refused.
#[derive(Default)]
pub struct OrderFails(Mutex<HashMap<[u8; 32], u8>>);

impl OrderFails {
    pub fn note(&self, id: &[u8; 32]) {
        let mut fails = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if fails.len() >= MAX_ORDER_MEMORY && !fails.contains_key(id) {
            fails.clear();
        }
        let n = fails.entry(*id).or_insert(0);
        *n = n.saturating_add(1);
    }
    pub fn locked(&self, id: &[u8; 32]) -> bool {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).get(id).is_some_and(|f| *f >= MAX_REDEEM_FAILS)
    }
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
        // A node of another chain (a failover gone wrong, a test node) would report another
        // epoch and other deposits. Refuse to run on anything but the configured chain.
        if chain_id != cfg.chain_id {
            return Err(format!("the RPC node is on chain {chain_id} but the config says chain_id {}", cfg.chain_id));
        }
        let dev_chain = chain_id == 31337;
        let depth = match cfg.confirmations {
            Some(n) => Depth::Blocks(n),
            None if dev_chain => Depth::Blocks(0),
            None => Depth::Finalized,
        };
        // On a real chain the epoch is also worked out from `genesis` and this host's clock; a
        // node that reports anything else is not believed. A local test chain has its time
        // moved by hand, so there the clock is not consulted.
        let genesis = match cfg.epoch_clock_check.unwrap_or(!dev_chain) {
            true => Some(rpc.genesis(&cfg.contract).await.map_err(|e| e.to_string())?),
            false => None,
        };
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
            depth,
            chain_id,
            genesis,
            epoch: AtomicU64::new(NO_EPOCH),
            last_refresh: Mutex::new(None),
            last_alarm: Mutex::new(None),
            bought: Mutex::new(HashMap::new()),
            redeem_fails: OrderFails::default(),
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

    /// Epochs this host's clock allows right now, or None when the clock check is off.
    fn clock_epochs(&self) -> Option<(u64, u64)> {
        let genesis = self.genesis?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let at = |t: u64| t.saturating_sub(genesis) / EPOCH_SECS;
        Some((at(now.saturating_sub(CLOCK_SLACK_SECS)), at(now + CLOCK_SLACK_SECS)))
    }

    /// Reads the current epoch from the contract and hands it to the engine, which adopts it
    /// only if it does not go backwards and agrees with the clock (or rises by one at most).
    /// A refused reading is an alarm: it is counted, printed once, and the gateway keeps
    /// serving on the epoch stored in its database. Nothing is pruned on a refused reading.
    pub async fn refresh_epoch(&self) -> omit_core::Result<u64> {
        let chain = self.rpc.current_epoch(&self.cfg.contract).await?;
        *self.last_refresh.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        let mut last_alarm = self.last_alarm.lock().unwrap_or_else(|p| p.into_inner());
        match self.engine.adopt_epoch(chain, self.clock_epochs()) {
            Ok(now) => {
                *last_alarm = None;
                self.epoch.store(now, Ordering::SeqCst);
                Ok(now)
            }
            Err((why, stored)) => {
                bump(&self.counters.epoch_alarms);
                if *last_alarm != Some(why) {
                    eprintln!("omit-gateway: ALARM: {why} (reported {chain}, stored {stored:?}); check the RPC node and the clock");
                    *last_alarm = Some(why);
                }
                let kept = stored.ok_or_else(|| omit_core::Error(why.to_string()))?;
                self.epoch.store(kept, Ordering::SeqCst);
                Ok(kept)
            }
        }
    }

    /// The same, but at most once per `MIN_REFRESH_GAP`, so requests cannot make the gateway
    /// query its node as fast as they arrive.
    async fn refresh_epoch_limited(&self) -> Result<u64, ApiError> {
        let recent = self.last_refresh.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|t| t.elapsed() < MIN_REFRESH_GAP);
        if !recent {
            self.refresh_epoch().await.map_err(|_| ApiError::new(503, "unavailable", "chain state not available"))?;
        }
        self.current_epoch()
    }

    /// Compares the configured price table with the hash the issuer committed on-chain for the
    /// running week. Clients refuse a table that does not match, so a mismatch is reported.
    pub async fn price_table_status(&self) -> String {
        let own = price_table_hash(&self.cfg.models);
        let read = async {
            let week = self.rpc.current_week(&self.cfg.contract).await?;
            Ok::<_, omit_core::Error>((week, self.rpc.week_prices(&self.cfg.contract, week).await?))
        };
        match read.await {
            Err(_) => "price table: could not read the hash posted on-chain".into(),
            Ok((week, posted)) if posted == [0u8; 32] => format!("price table: no hash is posted on-chain for week {week} yet"),
            Ok((week, posted)) if posted == own => format!("price table: matches the hash posted on-chain for week {week}"),
            Ok((week, posted)) => format!(
                "WARNING: price table {} is not the one posted on-chain for week {week} ({}); clients will refuse this gateway until they match",
                hex0x(&own),
                hex0x(&posted)
            ),
        }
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

    /// Background upkeep: epoch refresh every 15 s, price table check once a minute (printed
    /// when its outcome changes), counters once an hour when they changed. The counter line is
    /// hourly so that it cannot serve as a per-request timeline.
    pub fn spawn_background(self: &Arc<Self>) {
        let gw = self.clone();
        tokio::spawn(async move {
            let mut last = String::new();
            let mut last_prices = gw.price_table_status().await;
            eprintln!("omit-gateway: {last_prices}");
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(Duration::from_secs(15)).await;
                let _ = gw.refresh_epoch().await;
                tick += 1;
                if tick % 4 == 0 {
                    let status = gw.price_table_status().await;
                    if status != last_prices {
                        eprintln!("omit-gateway: {status}");
                        last_prices = status;
                    }
                }
                if tick % 240 == 0 {
                    let line = gw.counters.line();
                    if line != last {
                        eprintln!("omit-gateway: {line}");
                        last = line;
                    }
                }
            }
        });
    }

    /// Waits until no spend is being served (or `DRAIN_TIMEOUT` passes). Called on shutdown:
    /// a spend cut off between the provider's answer and its settlement would be refunded in
    /// full although it was served.
    pub async fn drain(&self) {
        let started = Instant::now();
        while started.elapsed() < DRAIN_TIMEOUT && !self.in_flight.lock().unwrap_or_else(|p| p.into_inner()).is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn redeem_failed(&self, id: &[u8; 32]) {
        self.redeem_fails.note(id);
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/health", get(|| async { "ok" }))
            .route("/keys", get(keys))
            .route("/v1/models", get(models))
            .route("/redeem", post(redeem).layer(DefaultBodyLimit::max(self.cfg.max_body_bytes.max(REDEEM_BODY_LIMIT))))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/change", post(change))
            .route("/v1/swap", post(swap))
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
    // Every message must already have the length of a signable value: a request that cannot
    // be signed is turned away here, before it can take a redeem slot or cause a chain call.
    let hex_len = gw.engine.modulus_len * 2;
    if n == 0 || n > (25 * MAX_RATE as usize).min(MAX_REDEEM_MESSAGES) || req.blinded.iter().any(|b| b.d != top || b.m.len() != hex_len) {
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
    let mismatch = || ApiError::new(400, "invalid_blinded", "blinded messages do not match the credits of this order");
    if gw.redeem_fails.locked(&id) {
        return Err(ApiError::new(429, "too_many_attempts", "too many refused redeem attempts for this order"));
    }
    // A confirmed event is remembered, so repeating a request for a known order costs no
    // chain calls and a wrong count is refused without taking a slot.
    let known = gw.bought.lock().unwrap_or_else(|p| p.into_inner()).get(&id).cloned();
    if known.as_ref().is_some_and(|b| n as u64 != b.top_tokens as u64) {
        gw.redeem_failed(&id);
        return Err(mismatch());
    }
    // No queue: when all redeem slots are busy the caller is told to retry, so waiting
    // requests cannot pile up in memory.
    let _permit = gw.redeem_sem.try_acquire().map_err(|_| ApiError::new(503, "busy", "gateway is at capacity"))?;
    let chain = |_e: omit_core::Error| ApiError::new(503, "unavailable", "chain state not available");
    let contract = &gw.cfg.contract;
    let bought = match known {
        Some(b) => b,
        None => {
            if !gw.rpc.ordered(contract, &id).await.map_err(chain)? {
                return Err(ApiError::new(404, "order_not_found", "no deposit found for this secret"));
            }
            let confirmed_to = match gw.depth {
                Depth::Blocks(n) => gw.rpc.block_number().await.map_err(chain)?.checked_sub(n),
                Depth::Finalized => Some(gw.rpc.finalized_block_number().await.map_err(chain)?),
            };
            let found = match confirmed_to {
                Some(to) => gw.rpc.find_bought(contract, &id, gw.cfg.deploy_block, to, gw.cfg.log_chunk_blocks).await.map_err(chain)?,
                None => None,
            };
            let b = found.ok_or_else(|| ApiError::new(425, "order_not_confirmed", "deposit found but not confirmed yet"))?;
            let mut cache = gw.bought.lock().unwrap_or_else(|p| p.into_inner());
            if cache.len() >= MAX_ORDER_MEMORY {
                cache.clear();
            }
            cache.insert(id, b.clone());
            b
        }
    };
    // The amount comes from the contract's event and from nowhere else: the week's posted rate
    // times the size multiplier, in top tokens. Every buyer of that size in that week gets the same.
    let credits = bought.credits(top);
    if n as u64 != bought.top_tokens as u64 {
        gw.redeem_failed(&id);
        return Err(mismatch());
    }
    let current = gw.refresh_epoch_limited().await?;
    let gw2 = gw.clone();
    let blob = tokio::task::spawn_blocking(move || gw2.engine.redeem(&id, bought.epoch, credits, &blinded, current))
        .await
        .map_err(|_| internal())?
        .inspect_err(|e| {
            if e.code == "invalid_blinded" {
                gw.redeem_failed(&id);
            }
        })?;
    gw.bought.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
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

/// The epoch to check a request against. A request that asks for change under a later epoch
/// than the gateway knows may simply be ahead of the last refresh, so the chain is asked again
/// (rate-limited) before the request is judged.
async fn epoch_for(gw: &Arc<Gateway>, env: &SpendEnvelope) -> Result<u64, ApiError> {
    let current = gw.current_epoch()?;
    if env.change.epoch > current {
        return gw.refresh_epoch_limited().await;
    }
    Ok(current)
}

/// `POST /v1/swap`: tokens in, the same value out as fresh blind signatures. No prompt, no
/// provider call. Clients use it to replace tokens the gateway has already seen in a request
/// it refused, so those serials never appear next to another request.
async fn swap(State(gw): State<Arc<Gateway>>, body: Bytes) -> Response {
    let res: Result<Vec<u8>, ApiError> = async {
        let mut v: Value = serde_json::from_slice(&body).map_err(|_| ApiError::new(400, "invalid_request", "body must be JSON"))?;
        let env = take_envelope(&mut v)?;
        let current = epoch_for(&gw, &env).await?;
        let _permit = gw.chat_sem.clone().try_acquire_owned().map_err(|_| ApiError::new(503, "busy", "gateway is at capacity"))?;
        let gw2 = gw.clone();
        tokio::task::spawn_blocking(move || {
            let plan = gw2.engine.check_swap(&env, current)?;
            let _guard = InFlight::enter(&gw2, plan.spend_id).ok_or_else(|| ApiError::new(402, "token_spent", "a token was already spent"))?;
            gw2.engine.begin(&plan)?;
            gw2.engine.settle(&plan, 0)
        })
        .await
        .map_err(|_| internal())?
    }
    .await;
    match res {
        Ok(blob) => {
            bump(&gw.counters.swaps);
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
    let current = epoch_for(gw, &env).await?;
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
    let estimate = |out_bytes: u64| cost(&price, estimate_tokens(san.input_bound), estimate_tokens(out_bytes));
    // What a request costs once the provider has taken it but its real usage cannot be known:
    // the estimate of its input. Charging nothing there would let anyone run up the provider
    // bill for free by sending large prompts and walking away.
    let accepted_cost = estimate(0).min(max_cost);
    let url = format!("{}/chat/completions", gw.cfg.upstream_url);
    let timeout = Duration::from_secs(upstream_timeout_secs(gw.cfg.upstream_timeout_secs, san.max_tokens));
    let sent = gw.http.post(&url).timeout(timeout).bearer_auth(gw.upstream_key.expose()).json(&body).send().await;
    let mut resp = match sent {
        Ok(r) if r.status().is_success() => r,
        // Upstream refused or was unreachable: nothing was served, refund everything. A
        // timeout after the connection was made is different: the provider had the request
        // and may bill it, so the input estimate is charged. The upstream status and body are
        // not passed on.
        other => {
            bump(&gw.counters.upstream_failed);
            let charged = match &other {
                Err(e) if e.is_timeout() && !e.is_connect() => accepted_cost,
                _ => 0,
            };
            let omit = settle(&gw, &plan, charged).await;
            let mut v = ApiError::new(502, "upstream_error", "the model provider could not serve this request").body();
            v["omit"] = omit;
            let _ = first.send(First::Json(502, v));
            return;
        }
    };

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
            // The provider answered 200 and then failed, sent too much or sent something
            // unreadable. It accepted the request, so the input estimate is charged.
            bump(&gw.counters.upstream_failed);
            let omit = settle(&gw, &plan, accepted_cost).await;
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
    // A client that left before the stream started is treated like one that leaves during it:
    // the provider is generating either way, so the stream is read to the end and billed by
    // its real usage.
    let mut client_gone = first.send(First::Stream(rx)).is_err();
    let mut buf: Vec<u8> = Vec::new();
    let mut usage: Option<u64> = None;
    let mut out_bytes = 0u64;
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
            // A client that keeps the connection open but stops reading must not hold the
            // slot for ever: after a bounded wait it counts as gone too.
            if !client_gone && !matches!(tokio::time::timeout(STREAM_SEND_TIMEOUT, tx.send(Ok(Bytes::from(line)))).await, Ok(Ok(()))) {
                client_gone = true;
            }
        }
        if buf.len() > MAX_SSE_LINE {
            break;
        }
    }
    drop(resp);
    // No usage from upstream (it cut the stream or does not report usage): bill the input and
    // what was produced, by a byte estimate. The provider accepted the request, so the input
    // estimate is charged even when nothing came out.
    let charged = usage.unwrap_or_else(|| estimate(out_bytes));
    if usage.is_none() && out_bytes == 0 {
        bump(&gw.counters.upstream_failed);
    } else {
        bump(&gw.counters.chat_ok);
    }
    let omit = settle(&gw, &plan, charged.min(max_cost)).await;
    if !client_gone {
        let tail = format!("\nevent: omit.change\ndata: {omit}\n\ndata: [DONE]\n\n");
        let _ = tokio::time::timeout(STREAM_SEND_TIMEOUT, tx.send(Ok(Bytes::from(tail)))).await;
    }
}

/// Time allowed for one provider call: two minutes plus one second per five output tokens
/// asked for, and never more than the configured ceiling. A request cannot buy itself the full
/// ceiling with a small `max_tokens`.
pub fn upstream_timeout_secs(ceiling: u64, max_tokens: u64) -> u64 {
    (120 + max_tokens / 5).min(ceiling).max(1)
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
    fn refused_redeem_attempts_lock_the_order() {
        let fails = OrderFails::default();
        let (a, b) = ([1u8; 32], [2u8; 32]);
        for _ in 0..MAX_REDEEM_FAILS - 1 {
            fails.note(&a);
            assert!(!fails.locked(&a));
        }
        fails.note(&a);
        assert!(fails.locked(&a));
        assert!(!fails.locked(&b), "other orders are not affected");
    }

    #[test]
    fn upstream_timeout_follows_max_tokens() {
        assert_eq!(upstream_timeout_secs(600, 64), 132);
        assert_eq!(upstream_timeout_secs(600, 1024), 324);
        assert_eq!(upstream_timeout_secs(600, MAX_OUTPUT_TOKENS), 600);
        assert_eq!(upstream_timeout_secs(30, 64), 30);
        assert_eq!(upstream_timeout_secs(0, 64), 1);
    }

    #[test]
    fn redeem_body_limit_fits_the_largest_order() {
        // {"d":20,"m":"<512 hex>"}, per message, plus the secret and the JSON frame.
        let per_message = r#"{"d":20,"m":""},"#.len() + 512;
        assert!(MAX_REDEEM_MESSAGES * per_message + 256 < REDEEM_BODY_LIMIT);
        assert!(25 * MAX_RATE as usize <= MAX_REDEEM_MESSAGES);
    }
}
