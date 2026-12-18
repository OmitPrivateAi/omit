use omit_client::api::{self, CallError, Net};
use omit_client::serve::{self, Local, Rewriter};
use omit_client::wallet::{Order, Resting, Wallet};
use omit_core::chain::{buy_calldata, size_multiplier, Bought, Rpc, EPOCH_SECS, WEEK_SECS};
use omit_core::tokens::{Pending, CREDIT_USD, TOP_DENOM, VALID_EPOCHS};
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
  omit wallet orders                                        list open orders
  omit wallet drop --order <0x..>                           remove an open order that will not be paid
  omit wallet balance                                       show credits
  omit wallet recover                                       fetch change of interrupted requests, swap tokens the
                                                            gateway saw in requests it refused
  omit serve                                                local OpenAI-compatible endpoint

Common flags:
  --dir <path>             data directory (default ~/.omit, or $OMIT_DIR)
  --passphrase-file <f>    read the wallet passphrase from a file (or set $OMIT_PASSPHRASE)
  --socks <host:port>      Tor SOCKS5 address (default 127.0.0.1:9050)
  --no-tor                 connect directly. The gateway and the RPC node then see your IP address.
  --insecure-transport     accept a plain http:// gateway or RPC address that is neither an onion
                           service nor this machine. Anyone on the way can then read and change the traffic.
redeem:
  --delay-min <s> --delay-max <s>   random wait after the deposit is seen (default 120..900)
  --delay <s>                       fixed wait (0 = none)
  --rest-min <s> --rest-max <s>     random time new credits rest before they can be spent (default 600..3600)
  --rest <s>                        fixed rest (0 = none)
  --timeout <s>                     how long to wait for the deposit (default 3600)
drop:
  --force                  drop the order even if it is paid on-chain or the chain cannot be read
recover:
  --accept-overcharge      store the change of a request the gateway charged too much for
serve:
  --listen <addr>          default 127.0.0.1:8787
  --local-key <key>        require `Authorization: Bearer <key>` on the local endpoint (or $OMIT_LOCAL_KEY)
  --rewriter-url <url> --rewriter-model <name>   rewrite the user messages with a local model
  --rewriter-fail-open     if the rewriter fails, send the original text instead of refusing
";

const SWITCHES: &[&str] = &["no-tor", "rewriter-fail-open", "help", "insecure-transport", "force", "accept-overcharge"];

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
    /// Gateway and RPC addresses must be https, an onion service or this machine. Over plain
    /// http a Tor exit node could read prompts and order secrets and forge chain answers.
    fn gateway(&self) -> Result<String> {
        let url = self.need("gateway", "OMIT_GATEWAY", &self.settings.gateway)?.trim_end_matches('/').to_string();
        api::check_transport(&url, "gateway", self.args.has("insecure-transport"))?;
        Ok(url)
    }
    fn rpc_url(&self) -> Result<String> {
        let url = self.need("rpc", "OMIT_RPC", &self.settings.rpc)?;
        api::check_transport(&url, "RPC", self.args.has("insecure-transport"))?;
        Ok(url)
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
    let args = Args::parse(std::env::args().skip(1), SWITCHES);
    let pos: Vec<&str> = args.positional.iter().map(String::as_str).collect();
    if args.has("help") || pos.is_empty() {
        print!("{USAGE}");
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let res = rt.block_on(async {
        let ctx = Ctx::new(Args::parse(std::env::args().skip(1), SWITCHES))?;
        match pos.as_slice() {
            ["init"] => init(ctx),
            ["wallet", "buy"] => buy(ctx).await,
            ["wallet", "redeem"] => redeem(ctx).await,
            ["wallet", "orders"] => orders(ctx),
            ["wallet", "drop"] => drop_order(ctx).await,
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

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn size_name(size: u8) -> &'static str {
    SIZES.iter().find(|s| s.1 == size).map(|s| s.0).unwrap_or("?")
}

/// Unix time after which an order of key epoch `epoch` can no longer be redeemed: the end of
/// the last epoch in which that key set is valid.
fn redeem_deadline(genesis: u64, epoch: u64) -> u64 {
    genesis + (epoch + VALID_EPOCHS) * EPOCH_SECS
}

async fn buy(ctx: Ctx) -> Result<()> {
    let name = ctx.args.get("size").ok_or_else(|| Error("--size small|medium|large is required".into()))?;
    let (_, size, eth, wei) = *SIZES.iter().find(|s| s.0 == name).ok_or_else(|| Error("--size must be small, medium or large".into()))?;
    let contract = ctx.contract()?;
    let gateway = ctx.gateway()?;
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
    let epoch = rpc.current_epoch(&contract).await.map_err(chain)?;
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
    // Purchases are final, so before anyone is told to pay: is there a gateway that can redeem
    // this order, with a key set for this epoch that matches the hash on-chain?
    let info = api::fetch_keys(&net.client(120)?, &gateway)
        .await
        .map_err(|e| Error(format!("cannot read the gateway's keys ({e}): an order paid now might not be redeemable. No order was created.")))?;
    api::verify_keys(&rpc, &contract, &info).await.map_err(|e| Error(format!("{e} No order was created.")))?;
    if !info.sets.contains_key(&epoch) {
        return Err(Error(format!(
            "the gateway has no key set for the current key epoch {epoch}: an order paid now could not be redeemed. No order was created."
        )));
    }
    let min = rate * mult;
    println!("This week's rate, read from the contract:\n");
    println!("  rate     : week {week}, {rate} top tokens (1 USD of usage each) per 0.01 ETH");
    println!("  you get  : {} for {eth} ETH", gets(rate));
    println!("  week ends: in {}d {}h {}m", left / 86_400, left % 86_400 / 3600, left % 3600 / 60);
    println!(
        "  redeem by: within {} days (key epoch {epoch}); an order not redeemed by then is lost\n",
        redeem_deadline(genesis, epoch).saturating_sub(now) / 86_400
    );
    if left <= 3600 {
        println!("WARNING: this week ends in {} minutes. An order is credited at the rate of the week its", left.div_ceil(60));
        println!("payment is mined in, which is next week (week {}) if the payment is mined after the week ends.", week + 1);
        match next_rate {
            0 => println!("Week {} has no rate posted yet: a payment mined then reverts (it costs gas only) until one is posted.\n", week + 1),
            r if r < rate => println!("Week {}'s rate is {r}, which is below the minimum in this payment: a payment mined then reverts (it costs gas only).\n", week + 1),
            r => println!("Week {}'s rate is {r}: you would get {}.\n", week + 1, gets(r)),
        }
    }
    let epoch_left = (genesis + (epoch + 1) * EPOCH_SECS).saturating_sub(now);
    if epoch_left <= 3600 {
        println!("WARNING: key epoch {epoch} ends in {} minutes. A payment mined after that belongs to epoch {}", epoch_left.div_ceil(60), epoch + 1);
        println!("and reverts (it costs gas only) if that epoch's key hash is not posted yet.\n");
    }
    let mut secret = [0u8; 32];
    rand::fill(&mut secret);
    let id = order_id(&secret);
    let mut w = ctx.wallet()?;
    w.data.orders.push(Order { secret, size, from_block, redeemed: false, blinds: vec![] });
    w.save()?;
    println!("Order saved in the wallet. Pay it from any Ethereum wallet:\n");
    println!("  contract : {contract}");
    println!("  function : buy(bytes32 orderId, uint32 minTopTokens)");
    println!("  orderId  : {}", hex0x(&id));
    println!("  minimum  : {min} top tokens (the payment reverts if it would buy less than shown above)");
    println!("  value    : {eth} ETH ({wei} wei), exactly");
    println!("  calldata : {}", hex0x(&buy_calldata(&id, min)));
    println!("\n  example  : cast send {contract} \"buy(bytes32,uint32)\" {} {min} --value {eth}ether\n", hex0x(&id));
    println!("The paying address is public on-chain. It is linked to this deposit, not to your requests.");
    println!("The amount is fixed by the contract when the payment is mined and is public in its Bought event.");
    println!("Purchases are final. Then run: omit wallet redeem");
    Ok(())
}

/// A fixed number of seconds from `--<name>`, or a random one from `--<name>-min ..= --<name>-max`.
fn wait_range(ctx: &Ctx, name: &str, default_min: u64, default_max: u64) -> Result<(u64, u64)> {
    let (min, max) = match ctx.args.get(name) {
        Some(_) => {
            let d = ctx.secs(name, 0)?;
            (d, d)
        }
        None => (ctx.secs(&format!("{name}-min"), default_min)?, ctx.secs(&format!("{name}-max"), default_max)?),
    };
    if max < min {
        return omit_core::err(format!("--{name}-max is below --{name}-min"));
    }
    Ok((min, max))
}

fn pick(range: (u64, u64)) -> u64 {
    if range.1 == 0 {
        0
    } else {
        rand::random_range(range.0..=range.1)
    }
}

struct RedeemRun {
    gateway: String,
    contract: String,
    net: Net,
    genesis: u64,
    delay: (u64, u64),
    rest: (u64, u64),
    timeout: u64,
    poll: u64,
    started: std::time::Instant,
}

async fn redeem(ctx: Ctx) -> Result<()> {
    let run = {
        let net = ctx.net();
        let contract = ctx.contract()?;
        RedeemRun {
            gateway: ctx.gateway()?,
            genesis: 0,
            delay: wait_range(&ctx, "delay", 120, 900)?,
            rest: wait_range(&ctx, "rest", 600, 3600)?,
            timeout: ctx.secs("timeout", 3600)?,
            poll: ctx.secs("poll", 15)?.max(1),
            started: std::time::Instant::now(),
            net,
            contract,
        }
    };
    let mut w = ctx.wallet()?;
    // A redeemed order is of no further use and its secret ties the wallet to a deposit.
    let before = w.data.orders.len();
    w.data.orders.retain(|o| !o.redeemed);
    if w.data.orders.len() != before {
        w.save()?;
    }
    if w.data.orders.is_empty() {
        println!("no open orders");
        return Ok(());
    }
    let rpc = ctx.rpc(&run.net)?;
    let run = RedeemRun { genesis: rpc.genesis(&run.contract).await?, ..run };
    let mut done = 0usize;
    let mut failed: Vec<String> = Vec::new();
    let mut announced = false;
    loop {
        // One pass over every open order: the paid ones are redeemed, the others are skipped,
        // so an order that was never paid cannot stand in the way of one that was.
        let secrets: Vec<[u8; 32]> = w.data.orders.iter().map(|o| o.secret).collect();
        let mut unpaid = 0usize;
        failed.clear();
        for secret in secrets {
            let Some(order) = w.data.orders.iter().find(|o| o.secret == secret).cloned() else { continue };
            let id = order_id(&secret);
            let bought = match rpc.ordered(&run.contract, &id).await.unwrap_or(false) {
                true => rpc.find_bought(&run.contract, &id, order.from_block, rpc.block_number().await?, 50_000).await?,
                false => None,
            };
            let Some(bought) = bought else {
                unpaid += 1;
                continue;
            };
            match redeem_one(&ctx, &run, &mut w, &order, &bought).await {
                Ok(()) => done += 1,
                Err(e) => {
                    println!("order {}: {e}", &hex0x(&id)[..12]);
                    failed.push(e.to_string());
                }
            }
        }
        if unpaid == 0 {
            break;
        }
        if done > 0 || !failed.is_empty() {
            println!("{unpaid} open order(s) have no deposit yet. Pay them and run redeem again, or remove them with `omit wallet drop`.");
            break;
        }
        if run.started.elapsed().as_secs() >= run.timeout {
            return omit_core::err("deposit not seen before the timeout; run redeem again later (`omit wallet orders` lists open orders)");
        }
        if !announced {
            println!("waiting for the deposit of {unpaid} open order(s)");
            announced = true;
        }
        tokio::time::sleep(Duration::from_secs(run.poll)).await;
    }
    println!("balance: {} credits", w.data.balance());
    let resting = w.data.resting_balance();
    if resting > 0 {
        println!("resting: {resting} credits (see `omit wallet balance`)");
    }
    match failed.first() {
        Some(e) => Err(Error(format!("{} order(s) could not be redeemed now ({e}); run redeem again later", failed.len()))),
        None => Ok(()),
    }
}

/// Redeems one paid order whose `Bought` event has been found.
async fn redeem_one(ctx: &Ctx, run: &RedeemRun, w: &mut Wallet, order: &Order, bought: &Bought) -> Result<()> {
    let id = order_id(&order.secret);
    let deadline = redeem_deadline(run.genesis, bought.epoch);
    let days = deadline.saturating_sub(unix_now()) / 86_400;
    println!("order {}: deposit seen in key epoch {}; it must be redeemed within {days} days (before unix time {deadline})", &hex0x(&id)[..12], bought.epoch);
    let wait = pick(run.delay);
    if wait > 0 {
        println!("waiting {wait} s so the redeem is not timed to the deposit");
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    let info = api::fetch_keys(&run.net.client(120)?, &run.gateway).await?;
    api::verify_keys(&ctx.rpc(&run.net)?, &run.contract, &info).await?;
    let set = info.sets.get(&bought.epoch).ok_or_else(|| Error("the gateway has no valid key set for this order's epoch".into()))?;
    // The amount is the one in the contract's event. The gateway is not asked.
    let credits = bought.credits(TOP_DENOM);
    // The blinded set is kept across retries so a lost answer can be fetched again. It is only
    // good for the event it was built for: if the event is another one now (a reorg moved the
    // payment to another week or epoch, or an earlier chain answer was wrong), a stale set
    // would be refused for ever, or signed under keys it was not blinded for. Build a new one.
    let fits = |b: &[Pending]| b.len() as u64 == bought.top_tokens as u64 && b.iter().all(|p| p.e == bought.epoch);
    let slot = w.data.orders.iter().position(|o| o.secret == order.secret).ok_or_else(|| Error("order is gone from the wallet".into()))?;
    if !fits(&w.data.orders[slot].blinds) {
        w.data.orders[slot].blinds = api::build_redeem(set, credits)?;
        w.save()?;
    }
    let blinds = w.data.orders[slot].blinds.clone();
    let body = api::redeem_body(&order.secret, &blinds);
    let resp = loop {
        match api::post_json(&run.net.client(600)?, &format!("{}/redeem", run.gateway), &body).await {
            Ok(v) => break v,
            Err(e) if matches!(e.code(), "order_not_confirmed" | "busy") || matches!(e, CallError::Net(_)) => {
                if run.started.elapsed().as_secs() >= run.timeout {
                    return Err(Error(e.to_string()));
                }
                tokio::time::sleep(Duration::from_secs(run.poll)).await;
            }
            Err(e) => return Err(Error(e.to_string())),
        }
    };
    let tokens = api::finish_redeem(set, &blinds, &resp)?;
    let got: u64 = tokens.iter().map(|t| t.value()).sum();
    if got != credits {
        return omit_core::err("redeem returned the wrong amount");
    }
    // New credits rest for a random time before they can be spent, so the first request of a
    // fresh wallet does not follow its redeem within minutes.
    let rest = pick(run.rest);
    match rest {
        0 => w.data.tokens.extend(tokens),
        _ => w.data.resting.push(Resting { until: unix_now() + rest, tokens }),
    }
    // The order goes, secret and all: kept, it would prove which deposit funded this wallet.
    w.data.orders.remove(slot);
    w.save()?;
    println!("redeemed {credits} credits ({} tokens of 1 USD at the rate of week {}, key epoch {})", bought.top_tokens, bought.week, bought.epoch);
    if rest > 0 {
        println!("they can be spent in about {} minutes (a wait between redeeming and spending protects you; --rest changes it)", rest.div_ceil(60));
    }
    Ok(())
}

fn orders(ctx: Ctx) -> Result<()> {
    let w = ctx.wallet_read_only()?;
    let open: Vec<&Order> = w.data.orders.iter().filter(|o| !o.redeemed).collect();
    if open.is_empty() {
        println!("no open orders");
        return Ok(());
    }
    println!("open orders (pay, then `omit wallet redeem`; remove one with `omit wallet drop --order <id>`):");
    for o in open {
        let state = if o.blinds.is_empty() { "not redeemed yet" } else { "redeem started" };
        println!("  {}  {:<6}  created at block {}  {state}", hex0x(&order_id(&o.secret)), size_name(o.size), o.from_block);
    }
    Ok(())
}

async fn drop_order(ctx: Ctx) -> Result<()> {
    let want = ctx.args.get("order").ok_or_else(|| Error("--order <id or its first characters> is required".into()))?.to_ascii_lowercase();
    let force = ctx.args.has("force");
    let mut w = ctx.wallet()?;
    let hits: Vec<usize> = (0..w.data.orders.len()).filter(|i| !w.data.orders[*i].redeemed && hex0x(&order_id(&w.data.orders[*i].secret)).starts_with(&want)).collect();
    let [slot] = hits[..] else {
        return omit_core::err(if hits.is_empty() { "no open order matches --order" } else { "--order matches more than one open order; give more characters" });
    };
    let id = order_id(&w.data.orders[slot].secret);
    if !force {
        // A paid order is money: dropping it throws the deposit away.
        let paid = ctx.rpc(&ctx.net())?.ordered(&ctx.contract()?, &id).await.map_err(|e| {
            Error(format!("cannot check on-chain whether this order is paid ({e}); nothing was dropped (use --force to drop it anyway)"))
        })?;
        if paid {
            return omit_core::err("this order is paid on-chain; run `omit wallet redeem`. Dropping it would lose the deposit (use --force to drop it anyway).");
        }
    }
    w.data.orders.remove(slot);
    w.save()?;
    println!("dropped order {}. Do not pay it: without its secret a payment cannot be redeemed.", hex0x(&id));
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
    let now = unix_now();
    for r in &w.data.resting {
        let v: u64 = r.tokens.iter().map(|t| t.value()).sum();
        println!("resting: {v} credits, spendable in about {} minutes", r.until.saturating_sub(now).div_ceil(60));
    }
    let shown = w.data.shown_balance();
    if shown > 0 {
        println!("awaiting swap: {shown} credits the gateway saw in a request it refused (run `omit wallet recover`)");
    }
    let pending: u64 = w.data.spends.iter().flat_map(|s| &s.tokens).map(|t| t.value()).sum();
    if pending > 0 {
        println!("in flight: {pending} credits in {} requests (run `omit wallet recover`)", w.data.spends.len());
    }
    let open = w.data.orders.iter().filter(|o| !o.redeemed).count();
    if open > 0 {
        println!("open orders: {open} (run `omit wallet redeem` after paying; `omit wallet orders` lists them)");
    }
    if !w.data.quarantine.is_empty() {
        println!("set aside: {} tokens the gateway reported as spent or expired", w.data.quarantine.len());
    }
    Ok(())
}

async fn recover(ctx: Ctx) -> Result<()> {
    let net = ctx.net();
    let gateway = ctx.gateway()?;
    let view = serve::load_view(&net, &gateway, &ctx.rpc_url()?, &ctx.contract()?).await?;
    let wallet = tokio::sync::Mutex::new(ctx.wallet()?);
    let (settled, unspent, pending) = serve::recover_all(&net, &gateway, &wallet, &view, ctx.args.has("accept-overcharge")).await;
    println!("recovered: {settled} settled, {unspent} returned unspent, {pending} still pending");
    let w = wallet.lock().await;
    if w.data.shown_balance() > 0 {
        println!("awaiting swap: {} credits (the gateway did not swap them now; run recover again later)", w.data.shown_balance());
    }
    println!("balance: {} credits", w.data.balance());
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
    let local_key = ctx.args.get_or_env("local-key", "OMIT_LOCAL_KEY");
    let wallet = tokio::sync::Mutex::new(ctx.wallet()?);
    // Key sets and the price table are both checked against the contract here; a table the
    // issuer did not commit on-chain is refused.
    let view = serve::load_view(&net, &gateway, &rpc_url, &contract).await?;
    if !listen.starts_with("127.0.0.1:") && !listen.starts_with("localhost:") && !listen.starts_with("[::1]:") {
        eprintln!("warning: --listen {listen} is not a loopback address; anyone who can reach it can spend your credits");
    }
    if local_key.is_none() {
        eprintln!("omit: note: any program of any user on this machine can spend through the local endpoint; set --local-key to require a key");
    }
    eprintln!("omit: price table {} matches the hash posted on-chain", hex0x(&omit_core::chat::price_table_hash(&view.prices)));
    let (settled, unspent, pending) = serve::recover_all(&net, &gateway, &wallet, &view, false).await;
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
        rewriter,
        rewrites: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        local_key,
    });
    // Keep the chain view fresh. The client knows when the key epoch and the rate week end, so
    // it reloads right after each boundary and not just every ten minutes: a request built on
    // an old epoch would be refused after the gateway had seen its tokens.
    let bg = local.clone();
    tokio::spawn(async move {
        loop {
            let left = bg.view.read().await.secs_left().unwrap_or(600);
            tokio::time::sleep(Duration::from_secs((left + 2).clamp(5, 600))).await;
            if let Ok(v) = serve::load_view(&bg.net, &bg.gateway, &bg.rpc_url, &bg.contract).await {
                *bg.view.write().await = Arc::new(v);
            }
            let view = bg.view.read().await.clone();
            serve::wash_shown(&bg.net, &bg.gateway, &bg.wallet, &view).await;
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
