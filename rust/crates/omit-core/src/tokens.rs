//! Credit tokens: RSA blind signatures (RFC 9474, RSABSSA-SHA384-PSS-Randomized) over random
//! serials, in power-of-two denominations. One RSA key per denomination; the ordered list of
//! keys for an epoch is the "key set" whose hash is posted on-chain.

use crate::{err, hex_encode, keccak256, Error, Result};
use blind_rsa_signatures::{
    BlindMessage, BlindSignature, BlindingResult, KeyPairSha384PSSRandomized, MessageRandomizer,
    PublicKeySha384PSSRandomized, Secret, SecretKeySha384PSSRandomized, Signature,
};
use serde::{Deserialize, Serialize};

pub type Pk = PublicKeySha384PSSRandomized;
pub type Sk = SecretKeySha384PSSRandomized;

/// Number of denominations in a production key set: 2^0 .. 2^20 credits.
pub const DENOMS: usize = 21;
/// Index of the top denomination of a production key set. The top token is the unit the
/// contract counts in: `Bought.topTokens` top tokens are `topTokens << TOP_DENOM` credits.
pub const TOP_DENOM: u8 = (DENOMS - 1) as u8;
/// Hard cap on key set size accepted by a client.
pub const MAX_DENOMS: usize = 32;
/// One credit is 2^-20 US dollars of metered usage, so the top token (2^20 credits) is worth
/// exactly one dollar and every deposit size is a whole number of top tokens.
pub const CREDIT_USD: f64 = 1.0 / 1_048_576.0;
/// A key set signs and is accepted for this many epochs, counting its own (3 x 30 days).
/// Protocol constant: the client does not take it from the gateway.
pub const VALID_EPOCHS: u64 = 3;
/// Most tokens one request may carry. Protocol constant.
pub const MAX_SPEND_TOKENS: usize = 64;
/// Most blinded messages one redeem may carry. The largest order the contract can emit is
/// 25 x MAX_RATE = 4000 top tokens.
pub const MAX_REDEEM_MESSAGES: usize = 4096;

const TOKEN_DOMAIN: &[u8] = b"omit-credit-v1:";
const KEYSET_DOMAIN: &[u8] = b"omit-keyset-v1";

pub fn denom_value(denom: u8) -> u64 {
    1u64 << denom
}

/// Canonical split of `amount` into denominations where `top` is the largest denomination
/// index: the set bits of `amount mod 2^top` in ascending order, then `amount / 2^top` tokens
/// of the top denomination.
pub fn decompose(amount: u64, top: u8) -> Vec<u8> {
    let mut out = Vec::new();
    for d in 0..top {
        if amount >> d & 1 == 1 {
            out.push(d);
        }
    }
    for _ in 0..(amount >> top) {
        out.push(top);
    }
    out
}

/// The blinded messages a spender must attach so that any change in `0..=paid` can be signed:
/// one per denomination below the top, then `paid / 2^top` of the top denomination.
pub fn change_shape(paid: u64, top: u8) -> Vec<u8> {
    let mut out: Vec<u8> = (0..top).collect();
    for _ in 0..(paid >> top) {
        out.push(top);
    }
    out
}

/// Which slots of `change_shape(paid, top)` get signed to return exactly `change`.
pub fn change_mask(change: u64, paid: u64, top: u8) -> Vec<bool> {
    debug_assert!(change <= paid);
    let mut out: Vec<bool> = (0..top).map(|d| change >> d & 1 == 1).collect();
    let tops = change >> top;
    for i in 0..(paid >> top) {
        out.push(i < tops);
    }
    out
}

/// A spendable credit token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    /// Epoch of the key set that signed it.
    pub e: u64,
    /// Denomination index; the token is worth 2^d credits.
    pub d: u8,
    /// Random serial chosen by the client.
    #[serde(with = "crate::hex32")]
    pub s: [u8; 32],
    /// RFC 9474 message randomizer.
    #[serde(with = "crate::hex32")]
    pub r: [u8; 32],
    /// Signature.
    #[serde(with = "crate::hexv")]
    pub g: Vec<u8>,
}

impl Token {
    pub fn value(&self) -> u64 {
        denom_value(self.d)
    }
}

/// Client-side state for one blinded message, kept until the signature comes back.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Pending {
    pub e: u64,
    pub d: u8,
    #[serde(with = "crate::hex32")]
    pub s: [u8; 32],
    #[serde(with = "crate::hex32")]
    pub r: [u8; 32],
    /// Blinded message sent to the gateway.
    #[serde(with = "crate::hexv")]
    pub m: Vec<u8>,
    /// Blinding inverse; never leaves the client.
    #[serde(with = "crate::hexv")]
    pub k: Vec<u8>,
}

/// The signed message binds the token to its epoch and denomination as well as to its serial,
/// so a signature can never count for another epoch or value, whatever keys are loaded.
fn token_message(epoch: u64, denom: u8, serial: &[u8; 32]) -> Vec<u8> {
    [TOKEN_DOMAIN, &epoch.to_be_bytes()[..], &[denom], serial].concat()
}

fn crypto<T>(r: std::result::Result<T, blind_rsa_signatures::Error>, what: &str) -> Result<T> {
    r.map_err(|e| Error(format!("{what}: {e}")))
}

/// Picks a fresh random serial and blinds it for the given key.
pub fn blind_new(pk: &Pk, epoch: u64, denom: u8) -> Result<Pending> {
    let mut serial = [0u8; 32];
    rand::fill(&mut serial);
    let res = crypto(pk.blind(&mut rand::rng(), token_message(epoch, denom, &serial)), "blind")?;
    let r = res.msg_randomizer.ok_or_else(|| Error("no randomizer".into()))?;
    Ok(Pending { e: epoch, d: denom, s: serial, r: r.0, m: res.blind_message.0, k: res.secret.0 })
}

/// Gateway side: sign one blinded message.
pub fn blind_sign(sk: &Sk, blinded: &[u8]) -> Result<Vec<u8>> {
    Ok(crypto(sk.blind_sign(blinded), "blind_sign")?.0)
}

/// Unblinds and verifies; fails if the gateway returned a bad signature.
pub fn finalize(pk: &Pk, p: &Pending, blind_sig: &[u8]) -> Result<Token> {
    let res = BlindingResult {
        blind_message: BlindMessage(p.m.clone()),
        secret: Secret(p.k.clone()),
        msg_randomizer: Some(MessageRandomizer(p.r)),
    };
    let sig = crypto(pk.finalize(&BlindSignature(blind_sig.to_vec()), &res, token_message(p.e, p.d, &p.s)), "finalize")?;
    Ok(Token { e: p.e, d: p.d, s: p.s, r: p.r, g: sig.0 })
}

pub fn verify(pk: &Pk, t: &Token) -> bool {
    pk.verify(&Signature(t.g.clone()), Some(MessageRandomizer(t.r)), token_message(t.e, t.d, &t.s)).is_ok()
}

/// keccak256 over a domain tag, the key count and each key as `u16be(len) || DER`, where DER is
/// the key's SubjectPublicKeyInfo (rsaEncryption) encoding, in ascending denomination order.
/// This is the value posted with `OmitCredits.postKey(epoch, hash)`.
pub fn keyset_hash(ders: &[Vec<u8>]) -> [u8; 32] {
    let mut buf = KEYSET_DOMAIN.to_vec();
    buf.push(ders.len() as u8);
    for d in ders {
        buf.extend_from_slice(&(d.len() as u16).to_be_bytes());
        buf.extend_from_slice(d);
    }
    keccak256(&buf)
}

/// Public keys of one epoch, index = denomination.
#[derive(Clone)]
pub struct PublicKeySet {
    pub epoch: u64,
    pub keys: Vec<Pk>,
    pub ders: Vec<Vec<u8>>,
}

impl PublicKeySet {
    pub fn from_ders(epoch: u64, ders: Vec<Vec<u8>>) -> Result<Self> {
        if ders.len() < 2 || ders.len() > MAX_DENOMS {
            return err("key set size out of range");
        }
        let mut keys = Vec::new();
        for d in &ders {
            let pk = crypto(Pk::from_der(d), "public key")?;
            // Reject non-canonical encodings so the hashed bytes are the only form of the key.
            if crypto(pk.to_der(), "public key")? != *d {
                return err("public key is not canonical DER");
            }
            keys.push(pk);
        }
        Ok(Self { epoch, keys, ders })
    }
    pub fn top(&self) -> u8 {
        (self.keys.len() - 1) as u8
    }
    pub fn hash(&self) -> [u8; 32] {
        keyset_hash(&self.ders)
    }
    pub fn key(&self, denom: u8) -> Result<&Pk> {
        self.keys.get(denom as usize).ok_or_else(|| Error("no such denomination".into()))
    }
}

/// Secret keys of one epoch. Stored as JSON with hex PKCS#8 DER, file mode 0600.
pub struct SecretKeySet {
    pub epoch: u64,
    pub keys: Vec<Sk>,
    pub public: PublicKeySet,
}

#[derive(Serialize, Deserialize)]
struct SecretKeyFile {
    epoch: u64,
    keys: Vec<String>,
}

impl SecretKeySet {
    pub fn generate(epoch: u64, denoms: usize, bits: usize) -> Result<Self> {
        let mut keys = Vec::new();
        for _ in 0..denoms {
            keys.push(crypto(KeyPairSha384PSSRandomized::generate(&mut rand::rng(), bits), "keygen")?.sk);
        }
        Self::from_keys(epoch, keys)
    }
    fn from_keys(epoch: u64, keys: Vec<Sk>) -> Result<Self> {
        let mut ders = Vec::new();
        for k in &keys {
            ders.push(crypto(crypto(k.public_key(), "public key")?.to_der(), "public key")?);
        }
        // One key per denomination: a key used twice would let one signature count for two values.
        let mut sorted: Vec<&Vec<u8>> = ders.iter().collect();
        sorted.sort();
        if sorted.windows(2).any(|w| w[0] == w[1]) {
            return err("key set holds the same key twice");
        }
        Ok(Self { epoch, public: PublicKeySet::from_ders(epoch, ders)?, keys })
    }
    pub fn to_json(&self) -> Result<String> {
        let mut keys = Vec::new();
        for k in &self.keys {
            keys.push(hex_encode(&crypto(k.to_der(), "secret key")?));
        }
        serde_json::to_string(&SecretKeyFile { epoch: self.epoch, keys }).map_err(|e| Error(e.to_string()))
    }
    pub fn from_json(s: &str) -> Result<Self> {
        let f: SecretKeyFile = serde_json::from_str(s).map_err(|_| Error("bad key file".into()))?;
        let mut keys = Vec::new();
        for k in &f.keys {
            keys.push(crypto(Sk::from_der(&crate::hex_decode(k)?), "secret key")?);
        }
        Self::from_keys(f.epoch, keys)
    }
    pub fn top(&self) -> u8 {
        self.public.top()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn small_set(epoch: u64) -> SecretKeySet {
        SecretKeySet::generate(epoch, 3, 2048).unwrap()
    }

    #[test]
    fn blind_sign_unblind_verify() {
        let set = small_set(0);
        let pk = &set.public.keys[1];
        let p = blind_new(pk, 0, 1).unwrap();
        let bs = blind_sign(&set.keys[1], &p.m).unwrap();
        let t = finalize(pk, &p, &bs).unwrap();
        assert!(verify(pk, &t));
        assert_eq!(t.value(), 2);
        // The signer never saw the serial or the final signature.
        assert_ne!(p.m, t.g);
        assert!(!p.m.windows(32).any(|w| w == t.s));
    }

    #[test]
    fn wrong_key_and_tampering_fail() {
        let set = small_set(0);
        let p = blind_new(&set.public.keys[0], 0, 0).unwrap();
        // Signed by the denomination 1 key: finalize must reject it.
        // (Signing itself can already fail: the blinded value may be out of range for that key.)
        if let Ok(bad) = blind_sign(&set.keys[1], &p.m) {
            assert!(finalize(&set.public.keys[0], &p, &bad).is_err());
        }
        let good = blind_sign(&set.keys[0], &p.m).unwrap();
        let t = finalize(&set.public.keys[0], &p, &good).unwrap();
        // A token for denomination 0 does not verify as a larger one.
        assert!(!verify(&set.public.keys[1], &t));
        let mut t2 = t.clone();
        t2.s[0] ^= 1;
        assert!(!verify(&set.public.keys[0], &t2));
        let mut t3 = t.clone();
        t3.r[0] ^= 1;
        assert!(!verify(&set.public.keys[0], &t3));
        let other = small_set(0);
        assert!(!verify(&other.public.keys[0], &t));
        // Epoch and denomination are part of the signed message: relabelling breaks the
        // signature even under the very same key.
        let mut t4 = t.clone();
        t4.e = 1;
        assert!(!verify(&set.public.keys[0], &t4));
        let mut t5 = t.clone();
        t5.d = 1;
        assert!(!verify(&set.public.keys[0], &t5));
    }

    #[test]
    fn a_key_set_with_a_repeated_key_is_refused() {
        let set = small_set(0);
        let mut f: SecretKeyFile = serde_json::from_str(&set.to_json().unwrap()).unwrap();
        f.keys[2] = f.keys[0].clone();
        assert!(SecretKeySet::from_json(&serde_json::to_string(&f).unwrap()).is_err());
    }

    #[test]
    fn pending_survives_serialisation() {
        let set = small_set(4);
        let p = blind_new(&set.public.keys[2], 4, 2).unwrap();
        let p2: Pending = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        let bs = blind_sign(&set.keys[2], &p2.m).unwrap();
        let t = finalize(&set.public.keys[2], &p2, &bs).unwrap();
        let t2: Token = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(t, t2);
        assert!(verify(&set.public.keys[2], &t2));
    }

    #[test]
    fn key_file_round_trip_and_hash() {
        let set = small_set(7);
        let again = SecretKeySet::from_json(&set.to_json().unwrap()).unwrap();
        assert_eq!(again.epoch, 7);
        assert_eq!(again.public.hash(), set.public.hash());
        let pubs = PublicKeySet::from_ders(7, set.public.ders.clone()).unwrap();
        assert_eq!(pubs.hash(), set.public.hash());
        // Order matters: swapping two keys changes the hash.
        let mut swapped = set.public.ders.clone();
        swapped.swap(0, 1);
        assert_ne!(keyset_hash(&swapped), set.public.hash());
        // Trailing garbage is not accepted as the same key.
        let mut junk = set.public.ders.clone();
        junk[0].push(0);
        assert!(PublicKeySet::from_ders(7, junk).is_err());
    }

    #[test]
    fn decompose_is_exact() {
        let top = 20u8;
        for amount in [0u64, 1, 2, 3, 1_048_575, 1_048_576, 14_000_000, 70_000_000, 350_000_000] {
            let parts = decompose(amount, top);
            assert_eq!(parts.iter().map(|d| denom_value(*d)).sum::<u64>(), amount);
            assert!(parts.iter().all(|d| *d <= top));
        }
        assert_eq!(decompose(14_000_000, 20).iter().filter(|d| **d == 20).count(), 13);
        assert_eq!(decompose(350_000_000, 20).len(), 333 + (350_000_000u64 % 1_048_576).count_ones() as usize);
        assert_eq!(decompose(5, 2), vec![0, 2]);
        assert_eq!(decompose(13, 2), vec![0, 2, 2, 2]);
    }

    #[test]
    fn change_arithmetic() {
        let top = 3u8;
        for paid in 0u64..40 {
            let shape = change_shape(paid, top);
            assert_eq!(shape.len() as u64, top as u64 + paid / 8);
            for change in 0..=paid {
                let mask = change_mask(change, paid, top);
                assert_eq!(mask.len(), shape.len());
                let total: u64 = shape.iter().zip(&mask).filter(|(_, m)| **m).map(|(d, _)| denom_value(*d)).sum();
                assert_eq!(total, change, "paid {paid} change {change}");
                // The signed slots are exactly the canonical decomposition.
                let mut signed: Vec<u8> = shape.iter().zip(&mask).filter(|(_, m)| **m).map(|(d, _)| *d).collect();
                signed.sort();
                assert_eq!(signed, decompose(change, top));
            }
        }
    }
}
