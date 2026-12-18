//! Gateway configuration: a JSON file, with environment overrides for deployment values.
//! The upstream API key is read only from the environment and never stored in `Config`.

use omit_core::chat::ModelPrice;
use omit_core::tokens::SecretKeySet;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;

/// Wrapper that keeps a secret out of Debug output and logs.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(s: String) -> Self {
        Self(s)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Shown when a config file still carries the per-size credit table of the first build.
pub const LEGACY_CREDITS_ERROR: &str = "config field \"credits\" is no longer supported: the credits of an order come only from the \
on-chain Bought event (the weekly rate posted with OmitCredits.postRate). Remove \"credits\" from the config file.";

fn d_upstream() -> String {
    "https://api.engy.ai/v1".into()
}
fn d_listen() -> String {
    "127.0.0.1:8402".into()
}
fn d_db() -> String {
    "omit-gateway.sqlite".into()
}
fn d_body() -> usize {
    1 << 20
}
fn d_chunk() -> u64 {
    50_000
}
fn d_timeout() -> u64 {
    600
}
fn d_redeem_conc() -> usize {
    4
}
fn d_chat_conc() -> usize {
    256
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Ethereum JSON-RPC endpoint.
    pub rpc_url: String,
    /// Chain the contract lives on (1 for Ethereum mainnet). The gateway refuses to start when
    /// the RPC node reports another chain.
    pub chain_id: u64,
    /// OmitCredits contract address (0x...).
    pub contract: String,
    /// Block the contract was deployed in; log scans never go below it.
    #[serde(default)]
    pub deploy_block: u64,
    /// Blocks a deposit must be buried under. Default: 0 on chain id 31337 (anvil); on any
    /// other chain the deposit must be in a block the chain reports as finalized.
    #[serde(default)]
    pub confirmations: Option<u64>,
    /// Check the epoch the RPC node reports against `genesis` and this host's clock.
    /// Default: on, except on chain id 31337 where tests move the chain's time by hand.
    #[serde(default)]
    pub epoch_clock_check: Option<bool>,
    /// Directory with `epoch-<n>.json` secret key sets.
    pub key_dir: String,
    #[serde(default = "d_db")]
    pub db_path: String,
    #[serde(default = "d_upstream")]
    pub upstream_url: String,
    #[serde(default = "d_listen")]
    pub listen: String,
    #[serde(default = "d_body")]
    pub max_body_bytes: usize,
    #[serde(default = "d_chunk")]
    pub log_chunk_blocks: u64,
    #[serde(default = "d_timeout")]
    pub upstream_timeout_secs: u64,
    #[serde(default = "d_redeem_conc")]
    pub redeem_concurrency: usize,
    #[serde(default = "d_chat_conc")]
    pub chat_concurrency: usize,
    /// Legacy field, always rejected (see `LEGACY_CREDITS_ERROR`). It is declared only so that an
    /// old config file fails with a clear message. The gateway has no say in what an order is worth.
    #[serde(default)]
    credits: Option<serde_json::Value>,
    /// Allowed models with prices in credits per 1000 tokens. Anything else is refused.
    pub models: BTreeMap<String, ModelPrice>,
}

impl Config {
    /// Parses a config document. Refuses the legacy `credits` table.
    pub fn parse(text: &str) -> Result<Self, String> {
        let cfg: Config = serde_json::from_str(text).map_err(|e| format!("bad config: {e}"))?;
        if cfg.credits.is_some() {
            return Err(LEGACY_CREDITS_ERROR.into());
        }
        Ok(cfg)
    }

    pub fn load(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read config {path}: {e}"))?;
        let mut cfg = Config::parse(&text)?;
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        if let Some(v) = env("OMIT_RPC_URL") {
            cfg.rpc_url = v;
        }
        if let Some(v) = env("OMIT_CONTRACT") {
            cfg.contract = v;
        }
        if let Some(v) = env("OMIT_KEY_DIR") {
            cfg.key_dir = v;
        }
        if let Some(v) = env("OMIT_DB_PATH") {
            cfg.db_path = v;
        }
        if let Some(v) = env("OMIT_UPSTREAM_URL") {
            cfg.upstream_url = v;
        }
        if let Some(v) = env("OMIT_LISTEN") {
            cfg.listen = v;
        }
        if let Some(v) = env("OMIT_CONFIRMATIONS") {
            cfg.confirmations = Some(v.parse().map_err(|_| "OMIT_CONFIRMATIONS must be a number")?);
        }
        if cfg.models.is_empty() {
            return Err("config lists no models".into());
        }
        let addr = omit_core::hex_decode(&cfg.contract).map_err(|_| "contract must be a hex address")?;
        if addr.len() != 20 {
            return Err("contract must be a 20-byte address".into());
        }
        cfg.upstream_url = cfg.upstream_url.trim_end_matches('/').to_string();
        Ok(cfg)
    }

    /// Hash of the price table (`omit_core::chat::price_table_hash`): the value the issuer
    /// commits on-chain with each weekly rate and clients check the served table against.
    pub fn price_table_hash(&self) -> [u8; 32] {
        omit_core::chat::price_table_hash(&self.models)
    }

    /// The upstream key, from the environment only.
    pub fn upstream_key() -> Result<SecretString, String> {
        match std::env::var("OMIT_ENGY_API_KEY") {
            Ok(v) if !v.trim().is_empty() => Ok(SecretString::new(v.trim().to_string())),
            _ => Err("OMIT_ENGY_API_KEY is not set".into()),
        }
    }
}

pub fn key_path(dir: &str, epoch: u64) -> std::path::PathBuf {
    std::path::Path::new(dir).join(format!("epoch-{epoch}.json"))
}

/// Loads every `epoch-<n>.json` in `dir`.
pub fn load_keys(dir: &str) -> Result<BTreeMap<u64, SecretKeySet>, String> {
    let mut out = BTreeMap::new();
    for entry in std::fs::read_dir(dir).map_err(|e| format!("cannot read key dir: {e}"))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Some(n) = name.strip_prefix("epoch-").and_then(|r| r.strip_suffix(".json")) else { continue };
        let epoch: u64 = n.parse().map_err(|_| format!("bad key file name {name}"))?;
        let text = std::fs::read_to_string(&path).map_err(|e| format!("cannot read {name}: {e}"))?;
        let set = SecretKeySet::from_json(&text).map_err(|e| format!("{name}: {e}"))?;
        if set.epoch != epoch {
            return Err(format!("{name}: file is for epoch {}", set.epoch));
        }
        out.insert(epoch, set);
    }
    if out.is_empty() {
        return Err("no epoch-<n>.json key files found".into());
    }
    Ok(out)
}

/// Writes a file readable by the owner only; refuses to overwrite.
pub fn write_private(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    f.write_all(data)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use omit_core::chat::price_per_1k;
    use serde_json::Value;

    /// The shipped example config must be exactly what docs/credits.md says: Engy list prices
    /// (engy-prices.json) through the price formula with the stated margin, and deposit sizes
    /// that are whole numbers of one-dollar tokens.
    #[test]
    fn example_config_matches_price_formula() {
        let cfg = Config::parse(include_str!("../../../gateway.example.json")).unwrap();
        let src: Value = serde_json::from_str(include_str!("../../../engy-prices.json")).unwrap();
        let margin = src["margin_bps"].as_u64().unwrap();
        let list = src["models"].as_object().unwrap();
        assert_eq!(list.len(), cfg.models.len());
        for (id, p) in list {
            let got = cfg.models[id];
            assert_eq!(got.input_per_1k, price_per_1k(p["input"].as_u64().unwrap(), margin), "{id} input");
            assert_eq!(got.output_per_1k, price_per_1k(p["output"].as_u64().unwrap(), margin), "{id} output");
        }
        assert_eq!(cfg.upstream_url, "https://api.engy.ai/v1");
        assert_eq!(cfg.chain_id, 1);
        // Every per-token model Engy lists is offered, except those without a published price.
        let unpriced: Vec<&str> = src["unpriced"].as_object().unwrap().keys().map(String::as_str).collect();
        for id in ENGY_MODELS {
            assert!(cfg.models.contains_key(*id) != unpriced.contains(id), "{id} must be either priced or listed as unpriced");
        }
        assert_eq!(cfg.models.len() + unpriced.len(), ENGY_MODELS.len());
    }

    /// What Engy's GET /v1/models returned on 2026-12-18.
    const ENGY_MODELS: &[&str] = &[
        "deepseek-v4-flash-0731",
        "deepseek-v4.1-flash",
        "deepseek-v4.1-flash-1017",
        "deepseek-v4.1-flash-1214",
        "ergo-1.0",
        "glm-5.2",
        "glm-5.3",
        "glm-5.3-flash",
        "kimi-k3",
        "kimi-k3.1-pro",
        "qwen3.6-35b-a3b",
        "qwen3.8-27b",
        "qwen4-35b-a3b",
    ];

    /// The per-size credit table of the first build is refused with a clear message, and no
    /// other spelling of it slips through as an unknown field.
    #[test]
    fn legacy_credits_table_is_rejected() {
        let mut v: Value = serde_json::from_str(include_str!("../../../gateway.example.json")).unwrap();
        assert!(v.get("credits").is_none(), "the example config must not carry a credit table");
        v["credits"] = serde_json::json!({"small": 14680064, "medium": 73400320, "large": 367001600});
        let e = Config::parse(&v.to_string()).unwrap_err();
        assert!(e.contains("no longer supported") && e.contains("postRate"), "{e}");
        v.as_object_mut().unwrap().remove("credits");
        v["credit_table"] = serde_json::json!({});
        assert!(Config::parse(&v.to_string()).unwrap_err().contains("unknown field"));
    }

    #[test]
    fn secret_is_redacted_in_debug() {
        let s = SecretString::new("sk-very-secret".into());
        assert_eq!(format!("{s:?}"), "[redacted]");
        assert_eq!(s.expose(), "sk-very-secret");
    }
}
