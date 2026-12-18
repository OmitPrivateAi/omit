use omit_client::api::{self, CallError, Net};
use omit_client::serve::{self, Local, Rewriter};
use omit_client::wallet::{Order, Wallet};
use omit_core::chain::{buy_calldata, size_multiplier, Rpc, WEEK_SECS};
use omit_core::tokens::{CREDIT_USD, TOP_DENOM};
use omit_core::{hex0x, order_id, Args, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const USAGE: &str = "omit: private AI with anonymous credits

  omit init --gateway <url> --rpc <url> --contract <0x..>   save settings
  omit wallet buy --size small|medium|large                 show this week's rate, create an order, print the payment to make
  omit wallet redeem                                        turn paid orders into credit tokens
  omit wallet balance                                       show credits
  omit wallet recover                                       fetch change of interrupted requests
  omit serve                                                local OpenAI-compatible endpoint

Common flags:
  --dir <path>             data directory (default ~/.omit, or $OMIT_DIR)
  --passphrase-file <f>    read the wallet passphrase from a file (or set $OMIT_PASSPHRASE)
  --socks <host:port>      Tor SOCKS5 address (default 127.0.0.1:9050)
  --no-tor                 connect directly. The gateway and the RPC node then see your IP address.
redeem:
  --delay-min <s> --delay-max <s>   random wait after the deposit is seen (default 120..900)
  --delay <s>                       fixed wait (0 = none)
  --timeout <s>                     how long to wait for the deposit (default 3600)
serve:
  --listen <addr>          default 127.0.0.1:8787
  --rewriter-url <url> --rewriter-model <name>   rewrite the last user message with a local model
  --rewriter-fail-open     if the rewriter fails, send the original text instead of refusing
";

#[derive(Default, Serialize, Deserialize)]
struct Settings {
    gateway: Option<String>,
    rpc: Option<String>,
    contract: Option<String>,
    socks: Option<String>,
    listen: Option<String>,
    rewriter_url: Option<String>,
    rewriter_model: Option<String>,
}

struct Ctx {
    dir: PathBuf,
    args: Args,
    settings: Settings,
}

impl Ctx {
    fn new(args: Args) -> Result<Self> {
        let dir = match args.get_or_env("dir", "OMIT_DIR") {
            Some(d) => PathBuf::from(d),
            None => PathBuf::from(std::env::var("HOME").map_err(|_| Error("HOME is not set; use --dir".into()))?).join(".omit"),
        };
        if !dir.exists() {
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| Error(format!("cannot create {}: {e}", dir.display())))?;
        }
        let settings = match std::fs::read_to_string(dir.join("config.json")) {
            Ok(t) => serde_json::from_str(&t).map_err(|_| Error("config.json is malformed".into()))?,
            Err(_) => Settings::default(),
        };
        Ok(Self { dir, args, settings })
    }

    fn setting(&self, flag: &str, env: &str, saved: &Option<String>) -> Option<String> {
        self.args.get_or_env(flag, env).or_else(|| saved.clone())
    }
    fn need(&self, flag: &str, env: &str, saved: &Option<String>) -> Result<String> {
        self.setting(flag, env, saved).ok_or_else(|| Error(format!("--{flag} is not set; run `omit init` or pass it")))
    }
    fn gateway(&self) -> Result<String> {
        Ok(self.need("gateway", "OMIT_GATEWAY", &self.settings.gateway)?.trim_end_matches('/').to_string())
    }
    fn rpc_url(&self) -> Result<String> {
        self.need("rpc", "OMIT_RPC", &self.settings.rpc)
    }
    fn contract(&self) -> Result<String> {
        self.need("contract", "OMIT_CONTRACT", &self.settings.contract)
    }
    fn net(&self) -> Net {
        if self.args.has("no-tor") {
            eprintln!("warning: --no-tor: the gateway and the RPC node can see your IP address");
            return Net { socks: None };
        }
        Net { socks: Some(self.setting("socks", "OMIT_SOCKS", &self.settings.socks).unwrap_or_else(|| "127.0.0.1:9050".into())) }
    }
    fn rpc(&self, net: &Net) -> Result<Rpc> {
        Ok(Rpc::new(net.client(60)?, self.rpc_url()?))
    }

    fn passphrase(&self) -> Result<String> {
        if let Some(f) = self.args.get("passphrase-file") {
            let s = std::fs::read_to_string(f).map_err(|e| Error(format!("cannot read passphrase file: {e}")))?;
            return Ok(s.trim_end_matches(['\n', '\r']).to_string());
        }
        if let Ok(p) = std::env::var("OMIT_PASSPHRASE") {
            if !p.is_empty() {
                return Ok(p);
            }
        }
        eprint!("wallet passphrase (input is shown): ");
        std::io::stderr().flush().ok();
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).map_err(|e| Error(e.to_string()))?;
        Ok(line.trim_end_matches(['\n', '\r']).to_string())
    }
    fn wallet(&self) -> Result<Wallet> {
        Wallet::open(&self.dir.join("wallet.omit"), &self.passphrase()?)
    }
    fn wallet_read_only(&self) -> Result<Wallet> {
        Wallet::open_read_only(&self.dir.join("wallet.omit"), &self.passphrase()?)
    }
    fn secs(&self, flag: &str, default: u64) -> Result<u64> {
        match self.args.get(flag) {
            Some(v) => v.parse().map_err(|_| Error(format!("--{flag} must be a number of seconds"))),
            None => Ok(default),
        }
    }
}

fn main() {
    let args = Args::parse(std::env::args().skip(1), &["no-tor", "rewriter-fail-open", "help"]);
    let pos: Vec<&str> = args.positional.iter().map(String::as_str).collect();
    if args.has("help") || pos.is_empty() {
        print!("{USAGE}");
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let res = rt.block_on(async {
        let ctx = Ctx::new(Args::parse(std::env::args().skip(1), &["no-tor", "rewriter-fail-open", "help"]))?;
        match pos.as_slice() {
            ["init"] => init(ctx),
            ["wallet", "buy"] => buy(ctx).await,
            ["wallet", "redeem"] => redeem(ctx).await,
            ["wallet", "balance"] => balance(ctx),
            ["wallet", "recover"] => recover(ctx).await,
            ["serve"] => run_serve(ctx).await,
            _ => {
                eprint!("{USAGE}");
                std::process::exit(2);
            }
        }
    });
    if let Err(e) = res {
        eprintln!("omit: {e}");
        std::process::exit(1);
    }
}

fn init(mut ctx: Ctx) -> Result<()> {
    let s = &mut ctx.settings;
    for (flag, slot) in [
        ("gateway", &mut s.gateway),
        ("rpc", &mut s.rpc),
        ("contract", &mut s.contract),
        ("socks", &mut s.socks),
        ("listen", &mut s.listen),
        ("rewriter-url", &mut s.rewriter_url),
        ("rewriter-model", &mut s.rewriter_model),
    ] {
        if let Some(v) = ctx.args.get(flag) {
            *slot = Some(v.to_string());
        }
    }
    let path = ctx.dir.join("config.json");
    let text = serde_json::to_string_pretty(&ctx.settings).map_err(|e| Error(e.to_string()))?;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path).map_err(|e| Error(e.to_string()))?;
    f.write_all(text.as_bytes()).map_err(|e| Error(e.to_string()))?;
    println!("settings saved to {}", path.display());
    Ok(())
}

const SIZES: [(&str, u8, &str, u128); 3] = [
    ("small", 1, "0.01", 10_000_000_000_000_000),
    ("medium", 2, "0.05", 50_000_000_000_000_000),
    ("large", 3, "0.25", 250_000_000_000_000_000),
];

async fn buy(ctx: Ctx) -> Result<()> {
    let name = ctx.args.get("size").ok_or_else(|| Error("--size small|medium|large is required".into()))?;
    let (_, size, eth, wei) = *SIZES.iter().find(|s| s.0 == name).ok_or_else(|| Error("--size must be small, medium or large".into()))?;
    let contract = ctx.contract()?;
    let net = ctx.net();
    // What a deposit buys is fixed on-chain per week (OmitCredits.weekRate) and is read from the
    // chain, never from the gateway. No order is created when the rate cannot be read: paying
    // without knowing it would be paying blind, and without a rate the payment reverts anyway.
    let rpc = ctx.rpc(&net)?;
    let chain = |e: Error| Error(format!("cannot read this week's rate from the chain ({e}); no order was created"));
    let week = rpc.current_week(&contract).await.map_err(chain)?;
    let rate = rpc.week_rate(&contract, week).await.map_err(chain)?;
    let next_rate = rpc.week_rate(&contract, week + 1).await.map_err(chain)?;
    let genesis = rpc.genesis(&contract).await.map_err(chain)?;
    let now = rpc.latest_timestamp().await.map_err(chain)?;
    // The current height bounds the later log scan.
    let from_block = rpc.block_number().await.map_err(chain)?;
    let left = (genesis + (week + 1) * WEEK_SECS).saturating_sub(now);
    let mult = size_multiplier(size).expect("sizes 1 to 3");
    let gets = |r: u32| format!("{} tokens of 1 USD = {} credits", r * mult, ((r * mult) as u64) << TOP_DENOM);
    if rate == 0 {
        return Err(Error(format!(
            "no rate is posted on-chain for week {week}: buying is paused and a payment would revert. No order was created; try again later."
        )));
    }
    println!("This week's rate, read from the contract:\n");
    println!("  rate     : week {week}, {rate} top tokens (1 USD of usage each) per 0.01 ETH");
    println!("  you get  : {} for {eth} ETH", gets(rate));
    println!("  week ends: in {}d {}h {}m\n", left / 86_400, left % 86_400 / 3600, left % 3600 / 60);
    if left <= 3600 {
        println!("WARNING: this week ends in {} minutes. An order is credited at the rate of the week its", left.div_ceil(60));
        println!("payment is mined in, which is next week (week {}) if the payment is mined after the week ends.", week + 1);
        match next_rate {
            0 => println!("Week {} has no rate posted yet: a payment mined then reverts (it costs gas only) until one is posted.\n", week + 1),
            r => println!("Week {}'s rate is {r}: you would get {}.\n", week + 1, gets(r)),
        }
    }
    let mut secret = [0u8; 32];
    rand::fill(&mut secret);
    let id = order_id(&secret);
    let mut w = ctx.wallet()?;
    w.data.orders.push(Order { secret, size, from_block, redeemed: false, blinds: vec![] });
    w.save()?;
    println!("Order saved in the wallet. Pay it from any Ethereum wallet:\n");
    println!("  contract : {contract}");
    println!("  function : buy(bytes32 orderId)");
    println!("  orderId  : {}", hex0x(&id));
    println!("  value    : {eth} ETH ({wei} wei), exactly");
    println!("  calldata : {}", hex0x(&buy_calldata(&id)));
    println!("\n  example  : cast send {contract} \"buy(bytes32)\" {} --value {eth}ether\n", hex0x(&id));
    println!("The paying address is public on-chain. It is linked to this deposit, not to your requests.");
    println!("The amount is fixed by the contract when the payment is mined and is public in its Bought event.");
    println!("Purchases are final. Then run: omit wallet redeem");
    Ok(())
}

async fn redeem(ctx: Ctx) -> Result<()> {
    let gateway = ctx.gateway()?;
    let contract = ctx.contract()?;
    let net = ctx.net();
    let (dmin, dmax) = match ctx.args.get("delay") {
        Some(_) => {
            let d = ctx.secs("delay", 0)?;
            (d, d)
        }
        None => (ctx.secs("delay-min", 120)?, ctx.secs("delay-max", 900)?),
    };
    if dmax < dmin {
        return omit_core::err("--delay-max is below --delay-min");
    }
    let timeout = ctx.secs("timeout", 3600)?;
    let poll = ctx.secs("poll", 15)?.max(1);
    let mut w = ctx.wallet()?;
    let open: Vec<usize> = (0..w.data.orders.len()).filter(|i| !w.data.orders[*i].redeemed).collect();
    if open.is_empty() {
        println!("no open orders");
        return Ok(());
    }
    for i in open {
        let order = w.data.orders[i].clone();
        let id = order_id(&order.secret);
        println!("order {}: waiting for the deposit", &hex0x(&id)[..12]);
        let rpc = ctx.rpc(&net)?;
        let started = std::time::Instant::now();
        let bought = loop {
            if rpc.ordered(&contract, &id).await.unwrap_or(false) {
                let head = rpc.block_number().await?;
                if let Some(b) = rpc.find_bought(&contract, &id, order.from_block, head, 50_000).await? {
                    break b;
                }
            }
            if started.elapsed().as_secs() >= timeout {
                return omit_core::err("deposit not seen before the timeout; run redeem again later");
            }
            tokio::time::sleep(Duration::from_secs(poll)).await;
        };
        let wait = if dmax == 0 { 0 } else { rand::random_range(dmin..=dmax) };
        if wait > 0 {
            println!("deposit seen in epoch {}; waiting {wait} s so the redeem is not timed to the deposit", bought.epoch);
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        let info = api::fetch_keys(&net.client(120)?, &gateway).await?;
        api::verify_keys(&ctx.rpc(&net)?, &contract, &info).await?;
        let set = info.sets.get(&bought.epoch).ok_or_else(|| Error("the gateway has no valid key set for this order's epoch".into()))?;
        // The amount is the one in the contract's event. The gateway is not asked.
        let credits = bought.credits(TOP_DENOM);
        if w.data.orders[i].blinds.is_empty() {
            w.data.orders[i].blinds = api::build_redeem(set, credits)?;
            w.save()?;
        }
        let blinds = w.data.orders[i].blinds.clone();
        let body = api::redeem_body(&order.secret, &blinds);
        let resp = loop {
            match api::post_json(&net.client(600)?, &format!("{gateway}/redeem"), &body).await {
                Ok(v) => break v,
                Err(e) if e.code() == "order_not_confirmed" || matches!(e, CallError::Net(_)) => {
                    if started.elapsed().as_secs() >= timeout {
                        return Err(Error(format!("{e}; run redeem again later")));
                    }
                    tokio::time::sleep(Duration::from_secs(poll)).await;
                }
                Err(e) => return Err(Error(e.to_string())),
            }
        };
        let tokens = api::finish_redeem(set, &blinds, &resp)?;
        let got: u64 = tokens.iter().map(|t| t.value()).sum();
        if got != credits {
            return omit_core::err("redeem returned the wrong amount");
        }
        w.data.tokens.extend(tokens);
        w.data.orders[i].redeemed = true;
        w.data.orders[i].blinds.clear();
        w.save()?;
        println!("redeemed {credits} credits ({} tokens of 1 USD at the rate of week {}, key epoch {})", bought.top_tokens, bought.week, bought.epoch);
    }
    println!("balance: {} credits", w.data.balance());
    Ok(())
}

fn balance(ctx: Ctx) -> Result<()> {
    let w = ctx.wallet_read_only()?;
    let total = w.data.balance();
    println!("balance: {total} credits (about {:.4} USD of usage)", total as f64 * CREDIT_USD);
    let mut by_epoch: BTreeMap<u64, (usize, u64)> = BTreeMap::new();
    for t in &w.data.tokens {
        let e = by_epoch.entry(t.e).or_default();
        e.0 += 1;
        e.1 += t.value();
    }
    for (e, (n, v)) in by_epoch {
        println!("  key epoch {e}: {n} tokens, {v} credits");
    }
    let pending: u64 = w.data.spends.iter().flat_map(|s| &s.tokens).map(|t| t.value()).sum();
    if pending > 0 {
        println!("in flight: {pending} credits in {} requests (run `omit wallet recover`)", w.data.spends.len());
    }
    let open = w.data.orders.iter().filter(|o| !o.redeemed).count();
    if open > 0 {
        println!("open orders: {open} (run `omit wallet redeem` after paying)");
    }
    if !w.data.quarantine.is_empty() {
        println!("set aside: {} tokens the gateway reported as already spent", w.data.quarantine.len());
    }
    Ok(())
}

async fn recover(ctx: Ctx) -> Result<()> {
    let net = ctx.net();
    let gateway = ctx.gateway()?;
    let view = serve::load_view(&net, &gateway, &ctx.rpc_url()?, &ctx.contract()?).await?;
    let wallet = tokio::sync::Mutex::new(ctx.wallet()?);
    let (settled, unspent, pending) = serve::recover_all(&net, &gateway, &wallet, &view).await;
    println!("recovered: {settled} settled, {unspent} returned unspent, {pending} still pending");
    println!("balance: {} credits", wallet.lock().await.data.balance());
    Ok(())
}

async fn run_serve(ctx: Ctx) -> Result<()> {
    let net = ctx.net();
    let gateway = ctx.gateway()?;
    let rpc_url = ctx.rpc_url()?;
    let contract = ctx.contract()?;
    let listen = ctx.setting("listen", "OMIT_LISTEN", &ctx.settings.listen).unwrap_or_else(|| "127.0.0.1:8787".into());
    let rewriter = ctx.setting("rewriter-url", "OMIT_REWRITER_URL", &ctx.settings.rewriter_url).map(|url| Rewriter {
        url,
        model: ctx.setting("rewriter-model", "OMIT_REWRITER_MODEL", &ctx.settings.rewriter_model).unwrap_or_else(|| "default".into()),
        fail_open: ctx.args.has("rewriter-fail-open"),
    });
    let wallet = tokio::sync::Mutex::new(ctx.wallet()?);
    let view = serve::load_view(&net, &gateway, &rpc_url, &contract).await?;
    let (prices, models_json) = api::fetch_models(&net.client(120)?, &gateway).await?;
    if !listen.starts_with("127.0.0.1:") && !listen.starts_with("localhost:") && !listen.starts_with("[::1]:") {
        eprintln!("warning: --listen {listen} is not a loopback address; anyone who can reach it can spend your credits");
    }
    eprintln!("omit: price table fingerprint {} (compare with the one the operator publishes)", omit_core::chat::price_fingerprint(&prices));
    let (settled, unspent, pending) = serve::recover_all(&net, &gateway, &wallet, &view).await;
    if settled + unspent + pending > 0 {
        eprintln!("omit: interrupted requests: {settled} settled, {unspent} returned unspent, {pending} still pending");
    }
    let local = Arc::new(Local {
        gateway,
        contract,
        rpc_url,
        net,
        wallet,
        view: tokio::sync::RwLock::new(Arc::new(view)),
        prices,
        models_json,
        rewriter,
    });
    // Keep the chain view fresh so an epoch change is picked up without a failed request.
    let bg = local.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(600)).await;
            if let Ok(v) = serve::load_view(&bg.net, &bg.gateway, &bg.rpc_url, &bg.contract).await {
                *bg.view.write().await = Arc::new(v);
            }
        }
    });
    let listener = tokio::net::TcpListener::bind(&listen).await.map_err(|e| Error(format!("cannot listen on {listen}: {e}")))?;
    eprintln!("omit: keys verified on-chain; serving OpenAI-compatible API on http://{listen}/v1");
    axum::serve(listener, serve::router(local)).with_graceful_shutdown(async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    })
    .await
    .map_err(|e| Error(e.to_string()))
}
