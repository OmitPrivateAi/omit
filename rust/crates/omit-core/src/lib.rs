//! Shared pieces of the Omit gateway and client: encodings, credit tokens, pricing, request
//! sanitising and a minimal Ethereum JSON-RPC reader.

pub mod chain;
pub mod chat;
pub mod tokens;

use sha3::{Digest, Keccak256};
use std::fmt;

/// Plain string error for internal plumbing.
#[derive(Debug, Clone)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(Error(msg.into()))
}

/// Error returned to an HTTP caller. `code` is a stable machine-readable string. Messages are
/// fixed texts: they never echo request data, token serials or upstream output.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
}

impl ApiError {
    pub fn new(status: u16, code: &'static str, message: impl Into<String>) -> Self {
        Self { status, code, message: message.into() }
    }
    pub fn body(&self) -> serde_json::Value {
        serde_json::json!({"error": {"code": self.code, "message": self.message, "type": "omit_error"}})
    }
}

pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut h = Keccak256::new();
    h.update(data);
    h.finalize().into()
}

/// orderId for `OmitCredits.buy`: keccak256 over the 32 raw secret bytes.
/// In Solidity terms: `keccak256(abi.encode(bytes32 secret))` (same as `abi.encodePacked`).
pub fn order_id(secret: &[u8; 32]) -> [u8; 32] {
    keccak256(secret)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const T: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(T[(b >> 4) as usize] as char);
        s.push(T[(b & 15) as usize] as char);
    }
    s
}

pub fn hex0x(bytes: &[u8]) -> String {
    format!("0x{}", hex_encode(bytes))
}

/// Decodes hex with an optional 0x prefix.
pub fn hex_decode(s: &str) -> Result<Vec<u8>> {
    let s = s.strip_prefix("0x").unwrap_or(s).as_bytes();
    if s.len() % 2 != 0 {
        return err("odd hex length");
    }
    let nib = |c: u8| -> Result<u8> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            b'A'..=b'F' => Ok(c - b'A' + 10),
            _ => err("bad hex digit"),
        }
    };
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.chunks(2) {
        out.push(nib(pair[0])? << 4 | nib(pair[1])?);
    }
    Ok(out)
}

pub fn hex_decode_32(s: &str) -> Result<[u8; 32]> {
    hex_decode(s)?.try_into().map_err(|_| Error("expected 32 bytes".into()))
}

/// serde helper: `Vec<u8>` as a hex string.
pub mod hexv {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &Vec<u8>, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&super::hex_encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        super::hex_decode(&s).map_err(serde::de::Error::custom)
    }
}

/// serde helper: `[u8; 32]` as a hex string.
pub mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&super::hex_encode(v))
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        super::hex_decode_32(&s).map_err(serde::de::Error::custom)
    }
}

/// Tiny command line parser: positionals plus `--flag value` and bare `--switch`.
#[derive(Debug, Default)]
pub struct Args {
    pub positional: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

impl Args {
    /// `switches` lists flags that take no value.
    pub fn parse(argv: impl Iterator<Item = String>, switches: &[&str]) -> Self {
        let mut a = Args::default();
        let mut it = argv.peekable();
        while let Some(x) = it.next() {
            if let Some(name) = x.strip_prefix("--") {
                if let Some((k, v)) = name.split_once('=') {
                    a.flags.push((k.to_string(), Some(v.to_string())));
                } else if switches.contains(&name) {
                    a.flags.push((name.to_string(), None));
                } else {
                    a.flags.push((name.to_string(), it.next()));
                }
            } else {
                a.positional.push(x);
            }
        }
        a
    }
    pub fn get(&self, name: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(k, _)| k == name).and_then(|(_, v)| v.as_deref())
    }
    pub fn has(&self, name: &str) -> bool {
        self.flags.iter().any(|(k, _)| k == name)
    }
    /// Flag value, else environment variable, else None.
    pub fn get_or_env(&self, name: &str, env: &str) -> Option<String> {
        self.get(name).map(str::to_string).or_else(|| std::env::var(env).ok().filter(|v| !v.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        let b = [0u8, 1, 0xab, 0xff];
        assert_eq!(hex_encode(&b), "0001abff");
        assert_eq!(hex_decode("0x0001ABff").unwrap(), b);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[test]
    fn keccak_known_vector() {
        // keccak256("") is the well known empty-input digest.
        assert_eq!(
            hex_encode(&keccak256(b"")),
            "c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470"
        );
    }

    /// Parity with Solidity. The vector is asserted on the EVM side by
    /// `contracts/test/OrderIdVector.t.sol` and can be reproduced with
    /// `cast keccak 0x000102...1f`.
    #[test]
    fn order_id_matches_solidity_vector() {
        let mut secret = [0u8; 32];
        for (i, b) in secret.iter_mut().enumerate() {
            *b = i as u8;
        }
        assert_eq!(hex_encode(&order_id(&secret)), ORDER_ID_VECTOR);
    }

    pub const ORDER_ID_VECTOR: &str = include_str!("../order_id_vector.txt");

    #[test]
    fn args_parse() {
        let a = Args::parse(
            ["wallet", "buy", "--size", "small", "--no-tor", "--x=1"].iter().map(|s| s.to_string()),
            &["no-tor"],
        );
        assert_eq!(a.positional, vec!["wallet", "buy"]);
        assert_eq!(a.get("size"), Some("small"));
        assert!(a.has("no-tor"));
        assert_eq!(a.get("x"), Some("1"));
    }
}
