//! Chat request sanitising and credit pricing, shared so the client and the gateway compute
//! the same maximum cost for the same request.

use crate::ApiError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Price of one model in credits per 1000 tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPrice {
    pub input_per_1k: u64,
    pub output_per_1k: u64,
}

/// Largest `max_tokens` a request may ask for. Protocol constant, the same for every client,
/// so the value a client clamps to cannot be used to mark it.
pub const MAX_OUTPUT_TOKENS: u64 = 8192;
/// `max_tokens` used when a request does not set one.
pub const DEFAULT_MAX_TOKENS: u64 = 1024;
pub const MAX_MESSAGES: usize = 512;

/// The single system prompt every request carries. Application system prompts are dropped by
/// the client because they identify the application and often the user.
pub const CANONICAL_SYSTEM_PROMPT: &str = "You are a helpful assistant. Answer clearly and accurately.";

/// Credits for a metered request, rounded up to a whole credit.
pub fn cost(p: &ModelPrice, input_tokens: u64, output_tokens: u64) -> u64 {
    let n = (input_tokens as u128 * p.input_per_1k as u128).saturating_add(output_tokens as u128 * p.output_per_1k as u128);
    u64::try_from(n.div_ceil(1000)).unwrap_or(u64::MAX)
}

/// Price in credits per 1000 tokens from a list price in micro-USD per million tokens and a
/// margin in basis points: ceil(usd_per_1M * 2^20 / 1000 * (1 + margin)).
pub fn price_per_1k(micro_usd_per_million: u64, margin_bps: u64) -> u64 {
    let n = (micro_usd_per_million as u128 * (1u128 << 20)).saturating_mul(10_000 + margin_bps as u128);
    u64::try_from(n.div_ceil(1_000_000 * 1_000 * 10_000)).unwrap_or(u64::MAX)
}

const PRICES_DOMAIN: &str = "omit-prices-v1\n";

/// Hash of a price table: keccak256 over the domain line `omit-prices-v1` and one
/// `id:input:output` line per model in id order (byte order), each line ending in a newline.
/// The issuer commits this value on-chain with every weekly rate (`OmitCredits.weekPrices`),
/// and a client refuses a table from the gateway whose hash differs.
pub fn price_table_hash(models: &std::collections::BTreeMap<String, ModelPrice>) -> [u8; 32] {
    let mut buf = String::from(PRICES_DOMAIN);
    for (id, p) in models {
        buf.push_str(&format!("{id}:{}:{}\n", p.input_per_1k, p.output_per_1k));
    }
    crate::keccak256(buf.as_bytes())
}

/// Token estimate used only when the upstream reports no usage: one token per three bytes.
pub fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(3)
}

/// A request reduced to the fields that are forwarded.
#[derive(Debug, Clone)]
pub struct Sanitized {
    pub body: Map<String, Value>,
    pub model: String,
    pub max_tokens: u64,
    pub stream: bool,
    /// Upper bound on prompt tokens: every token is at least one byte of the forwarded JSON.
    pub input_bound: u64,
}

impl Sanitized {
    /// The most this request can cost; the spender must present at least this many credits.
    pub fn max_cost(&self, p: &ModelPrice) -> u64 {
        cost(p, self.input_bound, self.max_tokens)
    }
}

fn bad(msg: &str) -> ApiError {
    ApiError::new(400, "invalid_request", msg)
}

fn text_content(v: &Value) -> Result<Value, ApiError> {
    match v {
        Value::Null => Ok(Value::Null),
        Value::String(_) => Ok(v.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for p in parts {
                if p.get("type").and_then(Value::as_str) != Some("text") {
                    return Err(bad("only text content is supported"));
                }
                let t = p.get("text").and_then(Value::as_str).ok_or_else(|| bad("text part without text"))?;
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
            Ok(Value::String(out))
        }
        _ => Err(bad("unsupported message content")),
    }
}

/// Rebuilds a chat completion request from an allow-list of fields. Everything else (`user`,
/// `metadata`, `store`, message `name`, vendor extensions, ...) is dropped.
/// With `clamp`, an oversized `max_tokens` is lowered to `max_output`; otherwise it is refused.
pub fn sanitize(req: &Value, max_output: u64, clamp: bool) -> Result<Sanitized, ApiError> {
    let obj = req.as_object().ok_or_else(|| bad("body must be a JSON object"))?;
    let model = obj.get("model").and_then(Value::as_str).ok_or_else(|| bad("model is required"))?.to_string();
    if model.is_empty() || model.len() > 128 {
        return Err(bad("bad model name"));
    }
    let msgs = obj.get("messages").and_then(Value::as_array).ok_or_else(|| bad("messages is required"))?;
    if msgs.is_empty() || msgs.len() > MAX_MESSAGES {
        return Err(bad("messages must have between 1 and 512 entries"));
    }
    let mut messages = Vec::with_capacity(msgs.len());
    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).ok_or_else(|| bad("message without role"))?;
        if !matches!(role, "system" | "user" | "assistant" | "tool") {
            return Err(bad("unsupported message role"));
        }
        let mut out = Map::new();
        out.insert("role".into(), json!(role));
        out.insert("content".into(), text_content(m.get("content").unwrap_or(&Value::Null))?);
        if role == "assistant" {
            if let Some(tc) = m.get("tool_calls").filter(|v| v.is_array()) {
                out.insert("tool_calls".into(), tc.clone());
            }
        }
        if role == "tool" {
            if let Some(id) = m.get("tool_call_id").filter(|v| v.is_string()) {
                out.insert("tool_call_id".into(), id.clone());
            }
        }
        messages.push(Value::Object(out));
    }
    let wanted = obj
        .get("max_tokens")
        .or_else(|| obj.get("max_completion_tokens"))
        .filter(|v| !v.is_null())
        .map(|v| v.as_u64().ok_or_else(|| bad("max_tokens must be a positive integer")))
        .transpose()?
        .unwrap_or(DEFAULT_MAX_TOKENS.min(max_output));
    if wanted == 0 {
        return Err(bad("max_tokens must be a positive integer"));
    }
    let max_tokens = if wanted > max_output {
        if !clamp {
            return Err(bad("max_tokens is above the limit"));
        }
        max_output
    } else {
        wanted
    };
    let stream = match obj.get("stream") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad("stream must be a boolean")),
    };
    let mut body = Map::new();
    body.insert("model".into(), json!(model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("max_tokens".into(), json!(max_tokens));
    body.insert("stream".into(), json!(stream));
    for key in ["temperature", "top_p", "presence_penalty", "frequency_penalty"] {
        if let Some(v) = obj.get(key).filter(|v| v.is_number()) {
            body.insert(key.into(), v.clone());
        }
    }
    if let Some(v) = obj.get("stop").filter(|v| v.is_string() || v.is_array()) {
        body.insert("stop".into(), v.clone());
    }
    if let Some(v) = obj.get("tools").filter(|v| v.is_array()) {
        body.insert("tools".into(), v.clone());
    }
    if let Some(v) = obj.get("tool_choice").filter(|v| v.is_string() || v.is_object()) {
        body.insert("tool_choice".into(), v.clone());
    }
    if let Some(v) = obj.get("response_format").filter(|v| v.is_object()) {
        body.insert("response_format".into(), v.clone());
    }
    let bytes = serde_json::to_vec(&body).map_err(|_| bad("unserialisable request"))?.len() as u64;
    let input_bound = bytes + 16 * msgs.len() as u64 + 64;
    Ok(Sanitized { body, model, max_tokens, stream, input_bound })
}

/// Client side: drop every system message and put the canonical one first.
pub fn canonicalize_system(req: &mut Value) {
    if let Some(msgs) = req.get_mut("messages").and_then(Value::as_array_mut) {
        msgs.retain(|m| !matches!(m.get("role").and_then(Value::as_str), Some("system") | Some("developer")));
        msgs.insert(0, json!({"role": "system", "content": CANONICAL_SYSTEM_PROMPT}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: ModelPrice = ModelPrice { input_per_1k: 54, output_per_1k: 108 };

    #[test]
    fn cost_rounds_up() {
        assert_eq!(cost(&P, 0, 0), 0);
        assert_eq!(cost(&P, 1, 0), 1);
        assert_eq!(cost(&P, 1000, 1000), 162);
        assert_eq!(cost(&P, 11, 7), 2); // 594 + 756 = 1350 -> 2
        let huge = ModelPrice { input_per_1k: u64::MAX, output_per_1k: u64::MAX };
        assert_eq!(cost(&huge, u64::MAX, u64::MAX), u64::MAX);
    }

    #[test]
    fn price_formula() {
        // 1 USD per 1M tokens, no margin: 2^20 / 1000 = 1048.576 -> 1049 credits per 1k.
        assert_eq!(price_per_1k(1_000_000, 0), 1049);
        // 0.045 USD per 1M with the 5% margin: 0.045 * 1048.576 * 1.05 = 49.55 -> 50.
        assert_eq!(price_per_1k(45_000, 500), 50);
        assert_eq!(price_per_1k(8_250_000, 500), 9084);
        assert_eq!(price_per_1k(0, 500), 0);
        // Absurd inputs saturate, they do not wrap.
        assert_eq!(price_per_1k(u64::MAX, u64::MAX), u64::MAX);
        assert_eq!(price_per_1k(1, u64::MAX), 1_934_281_311_384);
    }

    #[test]
    fn price_table_hash_is_canonical() {
        let mut a = std::collections::BTreeMap::new();
        a.insert("m-b".to_string(), ModelPrice { input_per_1k: 2, output_per_1k: 3 });
        a.insert("m-a".to_string(), ModelPrice { input_per_1k: 54, output_per_1k: 108 });
        // Reproducible with: printf 'omit-prices-v1\nm-a:54:108\nm-b:2:3\n' | cast keccak
        assert_eq!(price_table_hash(&a), crate::keccak256(b"omit-prices-v1\nm-a:54:108\nm-b:2:3\n"));
        let mut b = a.clone();
        b.get_mut("m-b").unwrap().output_per_1k = 4;
        assert_ne!(price_table_hash(&a), price_table_hash(&b));
        b = a.clone();
        b.remove("m-b");
        assert_ne!(price_table_hash(&a), price_table_hash(&b));
    }

    #[test]
    fn sanitize_strips_identifying_fields() {
        let req = json!({
            "model": "m", "user": "alice", "metadata": {"k": "v"}, "store": true, "seed": 7,
            "temperature": 0.5, "stream": true, "max_completion_tokens": 50,
            "provider": {"zdr": false, "order": ["x"]},
            "messages": [
                {"role": "user", "name": "alice", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}
            ]
        });
        let s = sanitize(&req, 100, false).unwrap();
        let v = Value::Object(s.body.clone());
        for k in ["user", "metadata", "store", "seed", "provider", "max_completion_tokens"] {
            assert!(v.get(k).is_none(), "{k} must be dropped");
        }
        assert_eq!(v["messages"][0], json!({"role": "user", "content": "a\nb"}));
        assert_eq!(s.max_tokens, 50);
        assert!(s.stream);
        assert!(s.input_bound > serde_json::to_vec(&v).unwrap().len() as u64);
        assert_eq!(s.max_cost(&P), cost(&P, s.input_bound, 50));
    }

    #[test]
    fn sanitize_limits() {
        let base = json!({"model": "m", "messages": [{"role": "user", "content": "x"}], "max_tokens": 500});
        assert_eq!(sanitize(&base, 100, false).unwrap_err().code, "invalid_request");
        assert_eq!(sanitize(&base, 100, true).unwrap().max_tokens, 100);
        let none = json!({"model": "m", "messages": [{"role": "user", "content": "x"}]});
        assert_eq!(sanitize(&none, 8192, false).unwrap().max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(sanitize(&none, 100, false).unwrap().max_tokens, 100);
        let img = json!({"model": "m", "messages": [{"role": "user", "content": [{"type": "image_url", "image_url": {"url": "x"}}]}]});
        assert!(sanitize(&img, 100, false).is_err());
        assert!(sanitize(&json!({"model": "m", "messages": []}), 100, false).is_err());
        assert!(sanitize(&json!({"model": "m", "messages": [{"role": "root", "content": "x"}]}), 100, false).is_err());
    }

    #[test]
    fn sanitize_is_idempotent() {
        let req = json!({"model": "m", "messages": [{"role": "user", "content": "hello"}], "stop": ["a"], "top_p": 0.9});
        let a = sanitize(&req, 100, false).unwrap();
        let b = sanitize(&Value::Object(a.body.clone()), 100, false).unwrap();
        assert_eq!(a.body, b.body);
        assert_eq!(a.input_bound, b.input_bound);
    }

    #[test]
    fn system_prompt_is_replaced() {
        let mut req = json!({"messages": [
            {"role": "system", "content": "You are AcmeApp for user 42"},
            {"role": "user", "content": "hi"},
            {"role": "developer", "content": "secret"}
        ]});
        canonicalize_system(&mut req);
        let m = req["messages"].as_array().unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[0]["content"], CANONICAL_SYSTEM_PROMPT);
        assert_eq!(m[1]["content"], "hi");
    }
}
