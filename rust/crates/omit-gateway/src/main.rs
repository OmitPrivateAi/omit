use omit_core::chain::{size_multiplier, Rpc, MAX_RATE, WEEK_SECS};
use omit_core::tokens::{SecretKeySet, DENOMS, MAX_SPEND_TOKENS, TOP_DENOM, VALID_EPOCHS};
use omit_core::{hex0x, Args};
use omit_gateway::config::{key_path, load_keys, write_private, Config};
use omit_gateway::db::Db;
use omit_gateway::engine::Engine;
use omit_gateway::server::Gateway;

const USAGE: &str = "omit-gateway <command>

  run     --config <file>                      serve (needs OMIT_ENGY_API_KEY in the environment)
  keygen  --key-dir <dir> --epoch <n>          create the key set for an epoch, print its hash
          [--denoms 21] [--bits 2048]
  keyhash --key-dir <dir> --epoch <n>          print the hash to post with OmitCredits.postKey
  rate    --usd-per-eth <price>                work out next week's rate and print the postRate command
          --config <file>                      (reads the chain, sends nothing; the price table hash that
                                               goes into the post is taken from this config's models)
          [--rpc <url>] [--contract <0x..>]    in place of the config's values
          [--prices-hash <0x..>]               a given price table hash; --config is then not needed
          [--week <n>]                         a given week in place of the next one
";

fn main() {
    let args = Args::parse(std::env::args().skip(1), &[]);
    let res = match args.positional.first().map(String::as_str) {
        Some("run") => run(&args),
        Some("keygen") => keygen(&args),
        Some("keyhash") => keyhash(&args),
        Some("rate") => rate(&args),
        _ => {
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    };
    if let Err(e) = res {
        eprintln!("omit-gateway: {e}");
        std::process::exit(1);
    }
}

fn epoch_arg(args: &Args) -> Result<(String, u64), String> {
    let dir = args.get_or_env("key-dir", "OMIT_KEY_DIR").ok_or("--key-dir is required")?;
    let epoch = args.get("epoch").ok_or("--epoch is required")?.parse().map_err(|_| "--epoch must be a number")?;
    Ok((dir, epoch))
}

fn keygen(args: &Args) -> Result<(), String> {
    let (dir, epoch) = epoch_arg(args)?;
    let denoms: usize = args.get("denoms").map(str::parse).transpose().map_err(|_| "--denoms must be a number")?.unwrap_or(DENOMS);
    let bits: usize = args.get("bits").map(str::parse).transpose().map_err(|_| "--bits must be a number")?.unwrap_or(2048);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let set = SecretKeySet::generate(epoch, denoms, bits).map_err(|e| e.to_string())?;
    let path = key_path(&dir, epoch);
    write_private(&path, set.to_json().map_err(|e| e.to_string())?.as_bytes()).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!("epoch {epoch}: {denoms} keys of {bits} bits written to {}", path.display());
    println!("key hash: {}", hex0x(&set.public.hash()));
    println!("post it with: OmitCredits.postKey({epoch}, {})", hex0x(&set.public.hash()));
    Ok(())
}

fn keyhash(args: &Args) -> Result<(), String> {
    let (dir, epoch) = epoch_arg(args)?;
    let text = std::fs::read_to_string(key_path(&dir, epoch)).map_err(|e| e.to_string())?;
    let set = SecretKeySet::from_json(&text).map_err(|e| e.to_string())?;
    println!("{}", hex0x(&set.public.hash()));
    Ok(())
}

fn run(args: &Args) -> Result<(), String> {
    let path = args.get_or_env("config", "OMIT_CONFIG").ok_or("--config is required")?;
    let cfg = Config::load(&path)?;
    let key = Config::upstream_key()?;
    let keys = load_keys(&cfg.key_dir)?;
    let db = Db::open(&cfg.db_path).map_err(|_| "cannot open database")?;
    let engine = Engine::new(keys, VALID_EPOCHS, MAX_SPEND_TOKENS, db)?;
    // The contract counts orders in top tokens of 2^20 credits (1 USD). A key set of another
    // size would give that unit another value.
    if engine.top != TOP_DENOM {
        return Err(format!("key sets must have {DENOMS} denominations (top token 2^{TOP_DENOM} credits)"));
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listen = cfg.listen.clone();
        let gw = Gateway::new(cfg, engine, key).await?;
        gw.check_upstream_models().await;
        gw.spawn_background();
        let listener = tokio::net::TcpListener::bind(&listen).await.map_err(|e| format!("cannot listen on {listen}: {e}"))?;
        eprintln!(
            "omit-gateway: listening on {listen}, chain {}, confirmations {}, {} models (price table {}), {} key epochs",
            gw.chain_id,
            gw.depth,
            gw.cfg.models.len(),
            hex0x(&gw.cfg.price_table_hash()),
            gw.engine.keys.len()
        );
        let served = axum::serve(listener, gw.router()).with_graceful_shutdown(shutdown()).await.map_err(|e| e.to_string());
        // Let requests in flight settle: a spend cut off here would be refunded although served.
        gw.drain().await;
        served
    })
}

/// `floor(0.01 x price)`: the whole top tokens (1 USD each) a SMALL deposit of 0.01 ETH is
/// worth at `price` USD per ETH. Only the whole dollars of the price can matter. Returns an
/// error for anything the contract would refuse.
fn rate_from_price(price: &str) -> Result<u32, String> {
    let bad = || "--usd-per-eth must be a plain positive number such as 1432 or 1432.50".to_string();
    let (int, frac) = price.split_once('.').unwrap_or((price, "0"));
    let digits = |s: &str| !s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || !digits(frac) {
        return Err(bad());
    }
    let rate = int.parse::<u64>().map_err(|_| bad())? / 100;
    if rate == 0 {
        return Err("an ETH price below 100 USD gives a rate of 0, which the contract refuses".into());
    }
    if rate > MAX_RATE as u64 {
        return Err(format!("this price gives a rate of {rate}; the contract accepts at most {MAX_RATE} (ETH at {} USD). Check the number.", MAX_RATE * 100));
    }
    Ok(rate as u32)
}

fn duration_text(secs: u64) -> String {
    format!("{}d {}h {}m", secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60)
}

/// Ops helper for the weekly routine. Reads the chain; sends no transaction and holds no key.
fn rate(args: &Args) -> Result<(), String> {
    let price = args.get("usd-per-eth").ok_or("--usd-per-eth <price> is required")?;
    let rate = rate_from_price(price)?;
    let cfg = args.get_or_env("config", "OMIT_CONFIG").map(|path| Config::load(&path)).transpose()?;
    let from_cfg = |f: fn(&Config) -> String| cfg.as_ref().map(f);
    let missing = "give --config <file>, or --rpc <url>, --contract <0x..> and --prices-hash <0x..>";
    let rpc_url = args.get_or_env("rpc", "OMIT_RPC_URL").or_else(|| from_cfg(|c| c.rpc_url.clone())).ok_or(missing)?;
    let contract = args.get_or_env("contract", "OMIT_CONTRACT").or_else(|| from_cfg(|c| c.contract.clone())).ok_or(missing)?;
    // The weekly post also commits the hash of the price table the gateway will serve.
    let prices = match (args.get("prices-hash"), &cfg) {
        (Some(h), _) => omit_core::hex_decode_32(h).map_err(|_| "--prices-hash must be 32 bytes of hex")?,
        (None, Some(c)) => c.price_table_hash(),
        (None, None) => return Err(missing.into()),
    };
    if prices == [0u8; 32] {
        return Err("the price table hash must not be zero".into());
    }
    if omit_core::hex_decode(&contract).map(|a| a.len()).ok() != Some(20) {
        return Err("contract must be a 20-byte hex address".into());
    }
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(30)).build().map_err(|_| "cannot build http client")?;
        let rpc = Rpc::new(http, rpc_url);
        let e = |e: omit_core::Error| e.to_string();
        let genesis = rpc.genesis(&contract).await.map_err(e)?;
        let now = rpc.latest_timestamp().await.map_err(e)?;
        let current = rpc.current_week(&contract).await.map_err(e)?;
        let current_rate = rpc.week_rate(&contract, current).await.map_err(e)?;
        let current_prices = rpc.week_prices(&contract, current).await.map_err(e)?;
        let week = match args.get("week") {
            Some(w) => w.parse::<u64>().map_err(|_| "--week must be a number")?,
            None => current + 1,
        };
        if week < current {
            return Err(format!("week {week} is in the past (the current week is {current}); the contract refuses it"));
        }
        let posted = rpc.week_rate(&contract, week).await.map_err(e)?;
        let ends = genesis + (current + 1) * WEEK_SECS;
        let starts = genesis + week * WEEK_SECS;

        println!("ETH reference price : {price} USD");
        println!("rate                : {rate} top tokens (1 USD each) per 0.01 ETH = floor(0.01 x price)");
        for (name, eth, size) in [("small", "0.01", 1u8), ("medium", "0.05", 2), ("large", "0.25", 3)] {
            let n = rate * size_multiplier(size).expect("sizes 1 to 3");
            println!("  {name:<6} {eth} ETH -> {n} tokens = {n} USD of usage ({} credits)", (n as u64) << TOP_DENOM);
        }
        println!("current week        : {current} (ends in {}, at unix time {ends})", duration_text(ends.saturating_sub(now)));
        match current_rate {
            0 => println!("current week's rate : NOT POSTED. Buying is paused until a rate for week {current} is posted."),
            r => println!("current week's rate : {r}"),
        }
        if week > current {
            println!("target week         : {week} (starts in {}, at unix time {starts})", duration_text(starts.saturating_sub(now)));
        } else {
            println!("target week         : {week} (the running week)");
        }
        println!("price table hash    : {}", hex0x(&prices));
        if posted != 0 {
            println!("\nWeek {week} already has the rate {posted} on-chain. Rates are write-once: nothing to post.");
            return Ok(());
        }
        if current_rate != 0 && (rate as u64 * 4 > current_rate as u64 * 5 || (rate as u64) * 5 < current_rate as u64 * 4) {
            println!("\nWARNING: {rate} differs from the current rate {current_rate} by more than 20%. A posted rate cannot be changed. Check the price.");
        }
        if current_rate != 0 && week != current && prices != current_prices {
            println!("\nNOTE: this price table differs from the one committed for the running week. Clients accept only the");
            println!("table committed for the week they are in: start the gateway with the new table when week {week} starts.");
        }
        println!("\nRun this with the issuer key (add --rpc-url and your signer: --account, --ledger or --interactive):\n");
        println!("cast send {contract} \"postRate(uint256,uint32,bytes32)\" {week} {rate} {}", hex0x(&prices));
        println!("\nThen check: cast call {contract} \"weekRate(uint256)(uint32)\" {week}   (must print {rate})");
        println!("       and: cast call {contract} \"weekPrices(uint256)(bytes32)\" {week}   (must print the hash above)");
        if current_rate == 0 && week != current {
            println!("\nThe running week {current} has no rate. To reopen buying now, run this command again with --week {current}.");
        }
        Ok(())
    })
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_is_floor_of_one_percent_of_the_price() {
        assert_eq!(rate_from_price("1400").unwrap(), 14);
        assert_eq!(rate_from_price("1430.92").unwrap(), 14);
        assert_eq!(rate_from_price("1499.999999").unwrap(), 14);
        assert_eq!(rate_from_price("1500").unwrap(), 15);
        assert_eq!(rate_from_price("100").unwrap(), 1);
        assert_eq!(rate_from_price("16099.99").unwrap(), 160);
        assert!(rate_from_price("99.99").is_err());
        assert!(rate_from_price("16100").is_err());
        for bad in ["", "abc", "-1400", "1,400", "1400.", ".5", "1e3", "1400 ", "$1400", "14000000000000000000000"] {
            assert!(rate_from_price(bad).is_err(), "{bad:?} must be refused");
        }
    }
}
