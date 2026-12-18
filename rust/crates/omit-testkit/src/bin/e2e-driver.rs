//! Adversarial end-to-end checks against a running gateway (local anvil + mock upstream).
//! Usage: e2e-driver new-secret | run --gateway <url> --rpc <url> --contract <addr> --mock <url> --secret <hex>

use omit_client::api::{self, CallError, Net};
use omit_client::wallet::PendingSpend;
use omit_core::chain::Rpc;
use omit_core::chat::{cost, estimate_tokens, sanitize, ModelPrice, MAX_OUTPUT_TOKENS};
use omit_core::tokens::{blind_new, blind_sign, finalize, SecretKeySet, Token, MAX_SPEND_TOKENS};
use omit_core::{hex0x, hex_decode_32, hex_encode, order_id, Args};
use serde_json::{json, Value};

fn pass(name: &str) {
    println!("  PASS  {name}");
}

fn check(cond: bool, name: &str) {
    if !cond {
        println!("  FAIL  {name}");
        std::process::exit(1);
    }
    pass(name);
}

fn code_of<T>(r: &Result<T, CallError>) -> String {
    match r {
        Ok(_) => "ok".into(),
        Err(e) => e.code().to_string(),
    }
}

fn total(t: &[Token]) -> u64 {
    t.iter().map(Token::value).sum()
}

struct Env {
    http: reqwest::Client,
    gateway: String,
    mock: String,
    info: api::GatewayInfo,
    epoch: u64,
    prices: std::collections::BTreeMap<String, ModelPrice>,
}

impl Env {
    fn chat_body(&self, model: &str, max_tokens: u64, stream: bool) -> Value {
        json!({
            "model": model, "max_tokens": max_tokens, "stream": stream,
            "user": "alice-identifying-user-id", "metadata": {"session": "abc123"}, "store": true,
            "provider": {"zdr": false, "order": ["somewhere-else"]},
            "messages": [{"role": "user", "name": "alice", "content": "Say hello."}],
        })
    }
    fn need(&self, body: &Value) -> u64 {
        let san = sanitize(body, MAX_OUTPUT_TOKENS, false).expect("sanitize");
        san.max_cost(&self.prices[&san.model])
    }
    fn spend_for(&self, wallet: &mut Vec<Token>, body: &Value) -> PendingSpend {
        let need = self.need(body);
        let tokens = api::select_tokens(wallet, need, MAX_SPEND_TOKENS, |_| true).expect("enough tokens");
        api::build_spend(&self.info.sets[&self.epoch], tokens, need).expect("spend")
    }
    async fn post_chat(&self, body: &Value, spend: Option<&PendingSpend>) -> Result<Value, CallError> {
        let mut b = body.clone();
        if let Some(s) = spend {
            b["omit"] = api::envelope(s);
        }
        api::post_json(&self.http, &format!("{}/v1/chat/completions", self.gateway), &b).await
    }
    fn change(&self, spend: &PendingSpend, omit: &Value) -> (u64, Vec<Token>) {
        api::apply_change(&self.info.sets[&self.epoch], spend, omit, spend.need).expect("valid change, charged no more than the request maximum")
    }
    async fn last_upstream(&self) -> Value {
        api::get_json(&self.http, &format!("{}/_last", self.mock)).await.expect("mock state")
    }
}

#[tokio::main]
async fn main() {
    let args = Args::parse(std::env::args().skip(1), &[]);
    if args.positional.first().map(String::as_str) == Some("new-secret") {
        let mut s = [0u8; 32];
        rand::fill(&mut s);
        println!("{} {}", hex_encode(&s), hex0x(&order_id(&s)));
        return;
    }
    let get = |k: &str| args.get(k).unwrap_or_else(|| panic!("--{k} is required")).to_string();
    let (gateway, rpc_url, contract, mock) = (get("gateway"), get("rpc"), get("contract"), get("mock"));
    let secret = hex_decode_32(&get("secret")).expect("secret hex");
    let net = Net { socks: None };
    let http = net.client(60).unwrap();
    let rpc = Rpc::new(net.client(60).unwrap(), rpc_url);

    println!("keys");
    let info = api::fetch_keys(&http, &gateway).await.expect("/keys");
    check(api::verify_keys(&rpc, &contract, &info).await.is_ok(), "key set hash matches OmitCredits.epochKey on-chain");
    let epoch = rpc.current_epoch(&contract).await.expect("epoch");
    let mut tampered = info.clone();
    {
        let set = tampered.sets.get_mut(&epoch).unwrap();
        set.ders.swap(0, 1);
        set.keys.swap(0, 1);
    }
    check(api::verify_keys(&rpc, &contract, &tampered).await.is_err(), "a key set that differs from the on-chain hash is rejected");
    let (prices, _) = api::fetch_models(&http, &gateway).await.expect("/v1/models");
    check(api::verify_prices(&rpc, &contract, &prices).await.is_ok(), "price table hash matches OmitCredits.weekPrices on-chain");
    let mut raised = prices.clone();
    raised.get_mut("mock-model").unwrap().output_per_1k += 1;
    check(api::verify_prices(&rpc, &contract, &raised).await.is_err(), "a price table that differs from the on-chain hash is rejected (one price raised by one credit)");
    let env = Env { http: http.clone(), gateway: gateway.clone(), mock, info: info.clone(), epoch, prices };
    let set = &info.sets[&epoch];
    // Credits come from the Bought event on-chain, not from the gateway.
    let head = rpc.block_number().await.expect("height");
    let bought = rpc.find_bought(&contract, &order_id(&secret), 0, head, 0).await.expect("logs").expect("Bought event of the test order");
    let week = rpc.current_week(&contract).await.expect("week");
    let rate = rpc.week_rate(&contract, week).await.expect("rate");
    check(bought.size == 1 && bought.week == week && bought.top_tokens == rate && rate > 0, "Bought event carries the week and rate x 1 top tokens for a small order");
    let keys_doc = api::get_json(&http, &format!("{gateway}/keys")).await.expect("/keys");
    check(keys_doc.get("credits").is_none(), "the gateway publishes no credit table of its own");
    let credits = bought.credits(omit_core::tokens::TOP_DENOM);
    let redeem_url = format!("{gateway}/redeem");

    println!("redeem");
    let mut unknown = [0u8; 32];
    rand::fill(&mut unknown);
    let blinds_x = api::build_redeem(set, credits).unwrap();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&unknown, &blinds_x)).await;
    check(code_of(&r) == "order_not_found", "unknown order refused (order_not_found)");
    let mut wrong_shape = blinds_x.clone();
    wrong_shape.pop();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &wrong_shape)).await;
    check(code_of(&r) == "invalid_blinded", "wrong number of blinded messages refused");
    // A paid small order asking for the credits of a medium one.
    let greedy = api::build_redeem(set, 5 * credits).unwrap();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &greedy)).await;
    check(code_of(&r) == "invalid_blinded", "small order cannot redeem medium credits");
    let one_more = api::build_redeem(set, credits + (1 << omit_core::tokens::TOP_DENOM)).unwrap();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &one_more)).await;
    check(code_of(&r) == "invalid_blinded", "one top token more than the on-chain amount refused");
    // Small denominations are never part of an order.
    let mut odd = api::build_redeem(set, credits).unwrap();
    odd[0] = omit_core::tokens::blind_new(set.key(3).unwrap(), set.epoch, 3).unwrap();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &odd)).await;
    check(code_of(&r) == "invalid_blinded", "a redeem with a non-top denomination refused");
    // Messages that cannot be signed (wrong length) are turned away before any chain call or
    // redeem slot: with a made-up secret the answer would be order_not_found if the chain had
    // been asked.
    let mut short = api::build_redeem(set, credits).unwrap();
    short[0].m.pop();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&unknown, &short)).await;
    check(code_of(&r) == "invalid_blinded", "blinded message of the wrong length refused before the chain is asked");

    let blinds_a = api::build_redeem(set, credits).unwrap();
    let first = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &blinds_a)).await.expect("redeem");
    let mut wallet = api::finish_redeem(set, &blinds_a, &first).expect("signatures verify");
    check(total(&wallet) == credits, "deposit redeemed for blind-signed tokens worth the full credit amount");
    let again = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &blinds_a)).await.expect("idempotent redeem");
    check(again == first, "same secret and same blinded set: same signatures again (lost-response retry)");
    let blinds_b = api::build_redeem(set, credits).unwrap();
    let r = api::post_json(&http, &redeem_url, &api::redeem_body(&secret, &blinds_b)).await;
    check(code_of(&r) == "order_redeemed", "order redeemed twice with a new blinded set refused (order_redeemed)");

    println!("spend");
    let price = env.prices["mock-model"];
    let body = env.chat_body("mock-model", 64, false);
    let spend1 = env.spend_for(&mut wallet, &body);
    let paid1 = total(&spend1.tokens);
    let before = env.last_upstream().await["count"].as_u64().unwrap();
    let mut resp = env.post_chat(&body, Some(&spend1)).await.expect("chat");
    let omit1 = resp.as_object_mut().unwrap().remove("omit").unwrap();
    check(resp["choices"][0]["message"]["content"] == "Hello from the mock upstream.", "chat completion returned");
    let (charged, change1) = env.change(&spend1, &omit1);
    check(charged == cost(&price, 11, 7), "charged exactly the metered usage (11 in, 7 out)");
    check(total(&change1) == paid1 - charged, "change received and verified: paid minus cost");
    let seen = env.last_upstream().await;
    check(seen["count"].as_u64().unwrap() == before + 1, "upstream called once");
    let fwd = &seen["body"];
    check(fwd["provider"] == json!({"zdr": true}), "forwarded with provider.zdr = true (client value overridden)");
    check(
        ["user", "metadata", "store", "omit"].iter().all(|k| fwd.get(*k).is_none()) && fwd["messages"][0].get("name").is_none(),
        "user, metadata, store, message name and tokens are not forwarded",
    );
    check(seen["authorization"] == "Bearer test-upstream-key", "upstream key attached by the gateway");
    check(!seen["headers"].as_array().unwrap().iter().any(|h| h.as_str().unwrap().starts_with("x-")), "no extra headers forwarded");

    let r = env.post_chat(&body, Some(&spend1)).await;
    check(code_of(&r) == "token_spent", "double spend refused (token_spent)");
    check(env.last_upstream().await["count"].as_u64().unwrap() == before + 1, "refused spend never reached upstream");

    // Recovery of an already settled spend returns the stored change, nothing new.
    let rec = api::post_json(&http, &format!("{gateway}/v1/change"), &json!({"omit": api::envelope(&spend1)})).await.expect("recover");
    check(rec == omit1, "change re-fetch is idempotent (same stored result)");
    wallet.extend(change1);

    // One spent token plus one fresh token: refused, and the fresh one must stay spendable.
    wallet.sort_by_key(Token::value);
    let fresh = wallet.remove(0);
    let spent_one = spend1.tokens.iter().max_by_key(|t| t.value()).unwrap().clone();
    let mixed_tokens = vec![spent_one, fresh.clone()];
    let mixed_need = fresh.value() + 1;
    let big = env.chat_body("mock-model", 64, false);
    assert!(env.need(&big) >= mixed_need, "test setup: request must need more than the fresh token");
    let mixed = api::build_spend(set, mixed_tokens, env.need(&big)).unwrap();
    let r = env.post_chat(&big, Some(&mixed)).await;
    check(code_of(&r) == "token_spent", "spent token mixed with a fresh one refused");
    let cheap = env.chat_body("mock-cheap", 1, false);
    let solo = api::build_spend(set, vec![fresh], env.need(&cheap)).unwrap();
    let mut resp = env.post_chat(&cheap, Some(&solo)).await.expect("fresh token still spendable");
    let (c, ch) = env.change(&solo, &resp.as_object_mut().unwrap().remove("omit").unwrap());
    check(c == 1 && total(&ch) == total(&solo.tokens) - 1, "the fresh token was not burned by the refused request");
    wallet.extend(ch);

    println!("wrong key");
    let rogue = SecretKeySet::generate(epoch, 2, 2048).unwrap();
    let p = blind_new(&rogue.public.keys[1], epoch, 1).unwrap();
    let forged = finalize(&rogue.public.keys[1], &p, &blind_sign(&rogue.keys[1], &p.m).unwrap()).unwrap();
    let forged_spend = api::build_spend(set, vec![forged], env.need(&cheap)).unwrap();
    let r = env.post_chat(&cheap, Some(&forged_spend)).await;
    check(code_of(&r) == "bad_token", "token signed by a key that is not the epoch key refused (bad_token)");
    // A genuine token relabelled as a larger denomination.
    let mut relabel = wallet.iter().min_by_key(|t| t.value()).unwrap().clone();
    relabel.d += 1;
    let relabel_spend = api::build_spend(set, vec![relabel], env.need(&cheap)).unwrap();
    let r = env.post_chat(&cheap, Some(&relabel_spend)).await;
    check(code_of(&r) == "bad_token", "token relabelled to a larger denomination refused");

    println!("refusals that must not burn tokens");
    let r = env.post_chat(&cheap, None).await;
    check(code_of(&r) == "payment_required", "request without tokens refused");
    let other = env.chat_body("not-on-the-list", 1, false);
    let sp = api::build_spend(set, vec![wallet.iter().min_by_key(|t| t.value()).unwrap().clone()], 1).unwrap();
    let r = env.post_chat(&other, Some(&sp)).await;
    check(code_of(&r) == "model_not_allowed", "model not on the allowed list refused");
    let r = api::post_json(&http, &format!("{gateway}/v1/change"), &json!({"omit": api::envelope(&sp)})).await;
    check(code_of(&r) == "spend_not_found", "the refused request did not mark its token spent");
    let too_big = env.chat_body("mock-model", MAX_OUTPUT_TOKENS + 1, false);
    let r = env.post_chat(&too_big, Some(&sp)).await;
    check(code_of(&r) == "invalid_request", "max_tokens above the limit refused");

    println!("upstream failure");
    let fail = env.chat_body("mock-fail", 64, false);
    let sf = env.spend_for(&mut wallet, &fail);
    match env.post_chat(&fail, Some(&sf)).await {
        Err(CallError::Api { status, code, mut body }) => {
            check(status == 502 && code == "upstream_error", "upstream failure reported as upstream_error");
            check(!body.to_string().contains("secret internal detail"), "upstream error text is not passed on");
            let (c, ch) = env.change(&sf, &body.as_object_mut().unwrap().remove("omit").unwrap());
            check(c == 0 && total(&ch) == total(&sf.tokens), "full refund as change when upstream fails");
            wallet.extend(ch);
        }
        _ => check(false, "upstream failure reported as upstream_error"),
    }

    println!("streaming");
    let sbody = env.chat_body("mock-model", 64, true);
    let ss = env.spend_for(&mut wallet, &sbody);
    let mut b = sbody.clone();
    b["omit"] = api::envelope(&ss);
    let text = http.post(format!("{gateway}/v1/chat/completions")).json(&b).send().await.unwrap().text().await.unwrap();
    let lines: Vec<&str> = text.lines().collect();
    let mut content = String::new();
    let mut omit = Value::Null;
    for (i, l) in lines.iter().enumerate() {
        if *l == "event: omit.change" {
            omit = serde_json::from_str(lines[i + 1].strip_prefix("data: ").unwrap()).unwrap();
        } else if let Some(d) = l.strip_prefix("data: ").filter(|d| *d != "[DONE]") {
            if i > 0 && lines[i - 1] == "event: omit.change" {
                continue;
            }
            let ev: Value = serde_json::from_str(d).unwrap();
            content.push_str(ev["choices"][0]["delta"]["content"].as_str().unwrap_or(""));
        }
    }
    check(content == "Hello from mock", "stream passed through chunk by chunk");
    let change_at = lines.iter().position(|l| *l == "event: omit.change");
    let done_at = lines.iter().position(|l| *l == "data: [DONE]");
    check(change_at.is_some() && done_at.is_some() && change_at < done_at, "omit.change event arrives before [DONE]");
    let (c, ch) = env.change(&ss, &omit);
    check(c == cost(&price, 11, 7) && total(&ch) == total(&ss.tokens) - c, "stream charged by usage, change verified");
    check(env.last_upstream().await["body"]["stream_options"] == json!({"include_usage": true}), "gateway asks upstream for usage on streams");
    wallet.extend(ch);
    let mut spent = 2 * cost(&price, 11, 7) + 1;

    println!("swap (tokens in, fresh tokens of the same value out)");
    let calls = env.last_upstream().await["count"].as_u64().unwrap();
    wallet.sort_by_key(Token::value);
    let old: Vec<Token> = wallet.drain(..3).collect();
    let swap = api::build_spend(set, old.clone(), 0).unwrap();
    let swap_url = format!("{gateway}/v1/swap");
    let swap_body = json!({"omit": api::envelope(&swap)});
    let omit = api::post_json(&http, &swap_url, &swap_body).await.expect("swap");
    let (c, fresh_tokens) = env.change(&swap, &omit);
    check(c == 0 && total(&fresh_tokens) == total(&old), "swap returns the full value and charges nothing");
    check(!fresh_tokens.iter().any(|t| old.iter().any(|o| o.s == t.s)), "swapped tokens have new serials");
    check(env.last_upstream().await["count"].as_u64().unwrap() == calls, "a swap never reaches upstream");
    let r = api::post_json(&http, &swap_url, &swap_body).await;
    check(code_of(&r) == "token_spent", "the tokens handed in are spent: swapping them again is refused");
    let rec = api::post_json(&http, &format!("{gateway}/v1/change"), &swap_body).await.expect("recover swap");
    check(rec == omit, "a lost swap answer can be fetched again at /v1/change");
    let mut fresh_tokens = fresh_tokens;
    let again = api::build_spend(set, vec![fresh_tokens.remove(0)], env.need(&cheap)).unwrap();
    let mut resp = env.post_chat(&cheap, Some(&again)).await.expect("spend a swapped token");
    let (c, ch) = env.change(&again, &resp.as_object_mut().unwrap().remove("omit").unwrap());
    check(c == 1, "a swapped token is spendable like any other");
    spent += c;
    wallet.extend(ch);
    wallet.extend(fresh_tokens);

    println!("provider accepted the request, then failed (never a free ride)");
    let gprice = env.prices["mock-garbage"];
    let garbage = env.chat_body("mock-garbage", 64, false);
    let input_bound = sanitize(&garbage, MAX_OUTPUT_TOKENS, false).unwrap().input_bound;
    let sg = env.spend_for(&mut wallet, &garbage);
    match env.post_chat(&garbage, Some(&sg)).await {
        Err(CallError::Api { status, code, mut body }) => {
            check(status == 502 && code == "upstream_error", "unreadable provider answer reported as upstream_error");
            let (c, ch) = env.change(&sg, &body.as_object_mut().unwrap().remove("omit").unwrap());
            let want = cost(&gprice, estimate_tokens(input_bound), 0);
            check(c == want && c > 0, "provider answered 200 then garbage: the input estimate is charged, not zero");
            check(total(&ch) == total(&sg.tokens) - c, "the rest comes back as change");
            spent += c;
            wallet.extend(ch);
        }
        _ => check(false, "unreadable provider answer reported as upstream_error"),
    }
    // A streaming request whose sender hangs up before the provider's first byte.
    let slow = env.chat_body("mock-slow", 64, true);
    let ssl = env.spend_for(&mut wallet, &slow);
    let mut b = slow.clone();
    b["omit"] = api::envelope(&ssl);
    let impatient = reqwest::Client::builder().timeout(std::time::Duration::from_millis(200)).build().unwrap();
    let gone = impatient.post(format!("{gateway}/v1/chat/completions")).json(&b).send().await;
    check(gone.is_err(), "client hangs up before the stream starts");
    let mut settled = Err(CallError::Net("not asked".into()));
    for _ in 0..40 {
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        settled = api::post_json(&http, &format!("{gateway}/v1/change"), &json!({"omit": api::envelope(&ssl)})).await;
        if code_of(&settled) != "in_progress" {
            break;
        }
    }
    let (c, ch) = env.change(&ssl, &settled.expect("change of the abandoned stream"));
    check(c == cost(&env.prices["mock-slow"], 11, 7), "abandoned before any byte arrived: still billed by real usage, not refunded in full");
    spent += c;
    wallet.extend(ch);

    check(total(&wallet) == credits - spent, "final balance = credits minus everything that was charged");
    println!("driver: all checks passed");
}
