//! Regression tests for client-side findings of the independent review of 2026-12-18 (H2, M4).
//! The gateway here is a stand-in served from this process; no network beyond loopback.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use omit_client::api::{self, apply_change, build_spend, select_tokens, GatewayInfo, Net};
use omit_client::serve::{recover_spend, wash_shown, Recovery, View};
use omit_client::wallet::Wallet;
use omit_core::tokens::{blind_sign, change_mask, change_shape, SecretKeySet, Token};
use omit_core::{hex_decode, hex_encode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex;

const TOP: u8 = 3;

struct Fake {
    set: SecretKeySet,
    /// Whether `/v1/swap` works or answers `busy`.
    swap_ok: bool,
}

fn refusal(status: u16, code: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::from_u16(status).unwrap(), Json(json!({"error": {"code": code, "message": "", "type": "omit_error"}})))
}

/// The gateway has no record of the spend: what it answers after refusing a request.
async fn change() -> (StatusCode, Json<Value>) {
    refusal(404, "spend_not_found")
}

/// Signs the full value back as change (a swap costs nothing).
async fn swap(State(f): State<Arc<Fake>>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    if !f.swap_ok {
        return refusal(503, "busy");
    }
    let paid: u64 = body["omit"]["tokens"].as_array().unwrap().iter().map(|t| 1u64 << t["d"].as_u64().unwrap()).sum();
    let shape = change_shape(paid, TOP);
    let mask = change_mask(paid, paid, TOP);
    let sigs: Vec<Value> = shape
        .iter()
        .zip(&mask)
        .zip(body["omit"]["change"]["blinded"].as_array().unwrap())
        .map(|((d, signed), m)| match signed {
            true => json!(hex_encode(&blind_sign(&f.set.keys[*d as usize], &hex_decode(m.as_str().unwrap()).unwrap()).unwrap())),
            false => Value::Null,
        })
        .collect();
    (StatusCode::OK, Json(json!({"charged": 0, "paid": paid, "epoch": 0, "change": sigs})))
}

struct Bench {
    gateway: String,
    net: Net,
    view: View,
    wallet: Mutex<Wallet>,
    dir: std::path::PathBuf,
}

async fn bench(name: &str, swap_ok: bool) -> Bench {
    let set = SecretKeySet::generate(0, TOP as usize + 1, 2048).unwrap();
    let mut sets = BTreeMap::new();
    sets.insert(0, set.public.clone());
    let view = View { info: GatewayInfo { top: TOP, sets }, current_epoch: 0, prices: BTreeMap::new(), models_json: Value::Null, expires: None };
    let app = Router::new().route("/v1/change", post(change)).route("/v1/swap", post(swap)).with_state(Arc::new(Fake { set, swap_ok }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = std::env::temp_dir().join(format!("omit-review-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wallet = Mutex::new(Wallet::open(&dir.join("wallet.omit"), "test passphrase").unwrap());
    Bench { gateway, net: Net { socks: None }, view, wallet, dir }
}

fn tok(d: u8, n: u8, round: u8) -> Token {
    let mut s = [n; 32];
    s[0] = round;
    Token { e: 0, d, s, r: [0; 32], g: vec![0; 256] }
}

/// Review H2. Tokens shown to the gateway in a request it refused used to go back into the
/// wallet and were picked again at random for later requests, so their serials linked those
/// requests to the refused one. The proof test of the review found a reused token within the
/// next three requests in about a quarter of fresh 14-token wallets. Now it must be none: the
/// tokens are held apart as a shown group and never selected.
#[tokio::test]
async fn tokens_shown_in_a_refused_request_are_never_reused() {
    let b = bench("refused", false).await;
    let mut hits = 0;
    for round in 0..40u8 {
        // A fresh wallet of 14 top tokens; the first request needs less than one of them.
        let spend = {
            let mut w = b.wallet.lock().await;
            w.data.tokens = (0..14u8).map(|i| tok(TOP, i, round)).collect();
            let picked = select_tokens(&mut w.data.tokens, 5, 64, |_| true).unwrap();
            let spend = build_spend(&b.view.info.sets[&0], picked, 5).unwrap();
            w.data.spends.push(spend.clone());
            w.save().unwrap();
            spend
        };
        // The gateway refused the request (busy, stale epoch, anything without change) after
        // reading it, and has no spend on record.
        assert_eq!(recover_spend(&b.net, &b.gateway, &b.wallet, &b.view, &spend).await, Recovery::Unspent);
        let seen: Vec<[u8; 32]> = spend.tokens.iter().map(|t| t.s).collect();
        let mut w = b.wallet.lock().await;
        assert!(w.data.spends.is_empty());
        assert!(!w.data.tokens.iter().any(|t| seen.contains(&t.s)), "a shown token is back among the spendable ones");
        assert_eq!(w.data.shown.last().unwrap().iter().map(|t| t.s).collect::<Vec<_>>(), seen);
        // Three later, unrelated requests.
        for _ in 0..3 {
            let next = select_tokens(&mut w.data.tokens, 5, 64, |_| true).unwrap();
            if next.iter().any(|t| seen.contains(&t.s)) {
                hits += 1;
            }
        }
        assert_eq!(w.data.balance() + w.data.shown_balance(), 14 * 8 - 3 * 8 + (round as u64) * 8);
    }
    assert_eq!(hits, 0, "tokens of a refused request reappeared in later requests");
    // A gateway that also refuses the swap gets nothing more: the group stays set apart.
    assert_eq!(wash_shown(&b.net, &b.gateway, &b.wallet, &b.view).await, (0, 40));
    let w = b.wallet.lock().await;
    assert_eq!(w.data.shown.len(), 40);
    assert!(w.data.spends.is_empty());
    std::fs::remove_dir_all(&b.dir).unwrap();
}

/// The other half of the H2 fix: shown tokens come back into use only as fresh tokens with new
/// serials, through the swap endpoint.
#[tokio::test]
async fn shown_tokens_are_swapped_for_fresh_ones_before_reuse() {
    let b = bench("swap", true).await;
    let shown: Vec<Token> = vec![tok(3, 1, 0), tok(3, 2, 0), tok(1, 3, 0), tok(0, 4, 0)]; // 19 credits
    let old: Vec<[u8; 32]> = shown.iter().map(|t| t.s).collect();
    {
        let mut w = b.wallet.lock().await;
        w.data.tokens = vec![tok(2, 9, 0)];
        w.data.shown.push(shown);
        w.save().unwrap();
    }
    assert_eq!(wash_shown(&b.net, &b.gateway, &b.wallet, &b.view).await, (1, 0));
    let w = b.wallet.lock().await;
    assert!(w.data.shown.is_empty() && w.data.spends.is_empty());
    assert_eq!(w.data.balance(), 4 + 19, "the full value came back");
    assert!(!w.data.tokens.iter().any(|t| old.contains(&t.s)), "the old serials are gone");
    // What came back verifies under the on-chain keys like any token.
    let set = &b.view.info.sets[&0];
    assert!(w.data.tokens.iter().filter(|t| t.s != tok(2, 9, 0).s).all(|t| omit_core::tokens::verify(&set.keys[t.d as usize], t)));
    std::fs::remove_dir_all(&b.dir).unwrap();
}

/// Review M4. The client checked that change + charged == paid but not that the charge was at
/// most the maximum cost it had worked out for the request, so a gateway could keep a whole
/// 1 USD token for a request worth a fraction of a cent.
#[test]
fn client_refuses_a_charge_above_the_request_maximum() {
    let set = SecretKeySet::generate(0, TOP as usize + 1, 2048).unwrap().public;
    // A request that can cost at most 2 credits is paid with one 8-credit token.
    let spend = build_spend(&set, vec![tok(TOP, 1, 0)], 2).unwrap();
    assert_eq!(spend.need, Some(2));
    let nulls: Vec<Value> = spend.change.iter().map(|_| Value::Null).collect();
    let kept_everything = json!({"charged": 8, "paid": 8, "epoch": 0, "change": nulls});
    let e = apply_change(&set, &spend, &kept_everything, spend.need).unwrap_err();
    assert!(e.0.starts_with(api::OVERCHARGED), "{e}");
    // The user can still choose to take what came back.
    assert_eq!(apply_change(&set, &spend, &kept_everything, None).unwrap().0, 8);
}
