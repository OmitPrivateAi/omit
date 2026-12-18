//! Token checking, spending and signing. No network access here, so it is unit-testable.

use crate::db::{Db, DbError};
use omit_core::tokens::{blind_sign, change_mask, change_shape, decompose, denom_value, verify, SecretKeySet, Token};
use omit_core::{hex_encode, keccak256, ApiError};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The `omit` object a spender attaches to a chat request.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpendEnvelope {
    pub tokens: Vec<Token>,
    pub change: ChangeReq,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeReq {
    pub epoch: u64,
    /// Hex blinded messages in the order of `change_shape(paid, top)`.
    pub blinded: Vec<String>,
}

/// A verified spend, ready to be marked and settled.
#[derive(Debug, Clone)]
pub struct SpendPlan {
    pub spend_id: [u8; 32],
    pub paid: u64,
    pub change_epoch: u64,
    pub change_hash: [u8; 32],
    pub blinded: Vec<Vec<u8>>,
    pub serials: Vec<(u64, u8, [u8; 32])>,
}

pub struct Engine {
    pub keys: BTreeMap<u64, SecretKeySet>,
    /// A key set signs and is accepted for this many epochs, starting with its own.
    pub valid_epochs: u64,
    pub max_spend_tokens: usize,
    pub top: u8,
    pub modulus_len: usize,
    pub db: Db,
}

fn internal() -> ApiError {
    ApiError::new(500, "internal", "internal error")
}

pub fn bad_token() -> ApiError {
    ApiError::new(402, "bad_token", "a token is not valid")
}

impl Engine {
    pub fn new(keys: BTreeMap<u64, SecretKeySet>, valid_epochs: u64, max_spend_tokens: usize, db: Db) -> Result<Self, String> {
        let first = keys.values().next().ok_or("no key sets loaded")?;
        let top = first.top();
        let modulus_len = first.public.keys[0].components().n().len();
        for (e, set) in &keys {
            if set.epoch != *e || set.top() != top {
                return Err("key sets must agree on epoch numbering and denomination count".into());
            }
            if set.public.keys.iter().any(|k| k.components().n().len() != modulus_len) {
                return Err("all keys must have the same modulus size".into());
            }
        }
        Ok(Self { keys, valid_epochs: valid_epochs.max(1), max_spend_tokens, top, modulus_len, db })
    }

    /// Tokens of `epoch` are accepted while the chain is in `epoch ..= epoch + valid_epochs - 1`.
    pub fn epoch_valid(&self, epoch: u64, current: u64) -> bool {
        epoch <= current && current - epoch < self.valid_epochs && self.keys.contains_key(&epoch)
    }

    pub fn oldest_valid(&self, current: u64) -> u64 {
        current.saturating_sub(self.valid_epochs - 1)
    }

    /// Checks count, duplicates, epoch and signature of every token. With `current = None` the
    /// validity window is skipped (used when re-fetching change for a spend already made).
    pub fn verify_tokens(&self, tokens: &[Token], current: Option<u64>) -> Result<(u64, Vec<(u64, u8, [u8; 32])>, [u8; 32]), ApiError> {
        if tokens.is_empty() || tokens.len() > self.max_spend_tokens {
            return Err(ApiError::new(400, "invalid_tokens", "wrong number of tokens"));
        }
        let mut serials: Vec<(u64, u8, [u8; 32])> = tokens.iter().map(|t| (t.e, t.d, t.s)).collect();
        serials.sort();
        if serials.windows(2).any(|w| w[0] == w[1]) {
            return Err(ApiError::new(400, "invalid_tokens", "duplicate token"));
        }
        let mut paid = 0u64;
        for t in tokens {
            if t.d > self.top || t.g.len() != self.modulus_len {
                return Err(bad_token());
            }
            let set = self.keys.get(&t.e).ok_or_else(bad_token)?;
            if let Some(cur) = current {
                if !self.epoch_valid(t.e, cur) {
                    return Err(ApiError::new(402, "token_expired", "a token's key epoch is not valid"));
                }
            }
            if !verify(&set.public.keys[t.d as usize], t) {
                return Err(bad_token());
            }
            paid += denom_value(t.d);
        }
        let mut buf = b"omit-spend-v1".to_vec();
        for (e, d, s) in &serials {
            buf.extend_from_slice(&e.to_be_bytes());
            buf.push(*d);
            buf.extend_from_slice(s);
        }
        Ok((paid, serials, keccak256(&buf)))
    }

    fn check_change(&self, change: &ChangeReq, paid: u64) -> Result<(Vec<Vec<u8>>, [u8; 32]), ApiError> {
        let bad = || ApiError::new(400, "invalid_change", "change request has the wrong shape");
        if change.blinded.len() != change_shape(paid, self.top).len() {
            return Err(bad());
        }
        let mut blinded = Vec::with_capacity(change.blinded.len());
        let mut all = Vec::new();
        for b in &change.blinded {
            let m = omit_core::hex_decode(b).map_err(|_| bad())?;
            if m.len() != self.modulus_len {
                return Err(bad());
            }
            all.extend_from_slice(&m);
            blinded.push(m);
        }
        let mut h = change.epoch.to_be_bytes().to_vec();
        h.extend_from_slice(&keccak256(&all));
        Ok((blinded, keccak256(&h)))
    }

    /// Full check of a spend before anything is written. `max_cost` is the most the request
    /// can cost; the tokens must cover it and must not overpay by a whole top token or more.
    pub fn check_spend(&self, env: &SpendEnvelope, current: u64, max_cost: u64) -> Result<SpendPlan, ApiError> {
        let (paid, serials, spend_id) = self.verify_tokens(&env.tokens, Some(current))?;
        if paid < max_cost {
            return Err(ApiError::new(402, "insufficient_tokens", format!("this request needs {max_cost} credits")));
        }
        if paid - max_cost >= denom_value(self.top) {
            return Err(ApiError::new(400, "overpaid", "tokens exceed the request cost by a whole top token"));
        }
        if env.change.epoch != current || !self.keys.contains_key(&current) {
            return Err(ApiError::new(409, "stale_epoch", "change must be requested for the current epoch"));
        }
        let (blinded, change_hash) = self.check_change(&env.change, paid)?;
        Ok(SpendPlan { spend_id, paid, change_epoch: current, change_hash, blinded, serials })
    }

    /// Marks the tokens spent. After this returns Ok the spend must be settled.
    pub fn begin(&self, plan: &SpendPlan) -> Result<(), ApiError> {
        match self.db.begin_spend(&plan.spend_id, &plan.serials, &plan.change_hash, plan.paid, plan.change_epoch) {
            Ok(()) => Ok(()),
            Err(DbError::Conflict) => Err(ApiError::new(402, "token_spent", "a token was already spent")),
            Err(DbError::Other) => Err(internal()),
        }
    }

    fn sign_slots(&self, epoch: u64, shape: &[u8], mask: &[bool], blinded: &[Vec<u8>]) -> Result<Vec<Value>, ApiError> {
        let set = self.keys.get(&epoch).ok_or_else(internal)?;
        Ok(shape
            .iter()
            .zip(mask)
            .zip(blinded)
            .map(|((d, signed), m)| {
                if !*signed {
                    return Value::Null;
                }
                // A blinded value outside the key's range cannot be signed; that slot is void.
                blind_sign(&set.keys[*d as usize], m).map(|s| json!(hex_encode(&s))).unwrap_or(Value::Null)
            })
            .collect())
    }

    /// Signs exactly `paid - cost` credits of change and stores the result. Returns the JSON
    /// that goes back to the spender. If the spend was already settled, returns what was stored.
    pub fn settle(&self, plan: &SpendPlan, cost: u64) -> Result<Vec<u8>, ApiError> {
        let charged = cost.min(plan.paid);
        let change = plan.paid - charged;
        let shape = change_shape(plan.paid, self.top);
        let mask = change_mask(change, plan.paid, self.top);
        let sigs = self.sign_slots(plan.change_epoch, &shape, &mask, &plan.blinded)?;
        let blob = serde_json::to_vec(&json!({"charged": charged, "paid": plan.paid, "epoch": plan.change_epoch, "change": sigs}))
            .map_err(|_| internal())?;
        match self.db.finish_spend(&plan.spend_id, &blob) {
            Ok(true) => Ok(blob),
            Ok(false) => self.db.get_spend(&plan.spend_id).ok().flatten().and_then(|r| r.result).ok_or_else(internal),
            Err(_) => Err(internal()),
        }
    }

    /// Redeems an order whose `Bought` event has been found on-chain. `blinded` is
    /// (denomination, blinded message) in canonical order for `credits`.
    /// Idempotent: the same blinded set gets the stored signatures again; any other set is refused.
    pub fn redeem(&self, order_id: &[u8; 32], epoch: u64, credits: u64, blinded: &[(u8, Vec<u8>)], current: u64) -> Result<Vec<u8>, ApiError> {
        let req_hash = redeem_hash(blinded);
        if let Some(stored) = self.stored_redeem(order_id, &req_hash)? {
            return Ok(stored);
        }
        if !self.epoch_valid(epoch, current) {
            return Err(ApiError::new(410, "epoch_expired", "the key epoch of this order is no longer valid"));
        }
        let shape = decompose(credits, self.top);
        if blinded.len() != shape.len() || blinded.iter().zip(&shape).any(|((d, m), want)| d != want || m.len() != self.modulus_len) {
            return Err(ApiError::new(400, "invalid_blinded", "blinded messages do not match the credits of this order"));
        }
        let set = self.keys.get(&epoch).ok_or_else(internal)?;
        let mut sigs = Vec::with_capacity(blinded.len());
        for (d, m) in blinded {
            let s = blind_sign(&set.keys[*d as usize], m)
                .map_err(|_| ApiError::new(400, "invalid_blinded", "a blinded message cannot be signed"))?;
            sigs.push(json!(hex_encode(&s)));
        }
        let blob = serde_json::to_vec(&json!({"epoch": epoch, "signatures": sigs})).map_err(|_| internal())?;
        // Recorded before anything is returned: a crash after this line leaves the order
        // redeemed and the signatures re-fetchable; a crash before it leaves the order open.
        match self.db.insert_order(order_id, &req_hash, epoch, &blob) {
            Ok(()) => Ok(blob),
            Err(DbError::Conflict) => self
                .stored_redeem(order_id, &req_hash)?
                .ok_or_else(|| ApiError::new(409, "order_redeemed", "this order was already redeemed")),
            Err(DbError::Other) => Err(internal()),
        }
    }

    /// Ok(Some) = same request seen before, Ok(None) = order not redeemed, Err = redeemed with
    /// a different blinded set.
    pub fn stored_redeem(&self, order_id: &[u8; 32], req_hash: &[u8; 32]) -> Result<Option<Vec<u8>>, ApiError> {
        match self.db.get_order(order_id).map_err(|_| internal())? {
            None => Ok(None),
            Some((h, _, sigs)) if h == *req_hash => Ok(Some(sigs)),
            Some(_) => Err(ApiError::new(409, "order_redeemed", "this order was already redeemed")),
        }
    }

    /// Re-fetch of change for a spend that was already marked: returns the stored result, or a
    /// full refund if the spend was interrupted before it was settled.
    /// `in_flight` tells whether the spend is still being served right now.
    pub fn recover(&self, env: &SpendEnvelope, in_flight: impl Fn(&[u8; 32]) -> bool) -> Result<Vec<u8>, ApiError> {
        let (paid, serials, spend_id) = self.verify_tokens(&env.tokens, None)?;
        let row = self
            .db
            .get_spend(&spend_id)
            .map_err(|_| internal())?
            .ok_or_else(|| ApiError::new(404, "spend_not_found", "no spend is recorded for these tokens"))?;
        let (blinded, change_hash) = self.check_change(&env.change, paid)?;
        if change_hash != row.change_hash || env.change.epoch != row.epoch || paid != row.paid {
            return Err(ApiError::new(409, "change_mismatch", "change request differs from the original spend"));
        }
        if let Some(result) = row.result {
            return Ok(result);
        }
        if in_flight(&spend_id) {
            return Err(ApiError::new(409, "in_progress", "this spend is still being served"));
        }
        let plan = SpendPlan { spend_id, paid, change_epoch: row.epoch, change_hash, blinded, serials };
        self.settle(&plan, 0)
    }
}

pub fn redeem_hash(blinded: &[(u8, Vec<u8>)]) -> [u8; 32] {
    let mut buf = Vec::new();
    for (d, m) in blinded {
        buf.push(*d);
        buf.extend_from_slice(m);
    }
    keccak256(&buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use omit_core::tokens::{blind_new, finalize, Pending, PublicKeySet};
    use std::sync::OnceLock;

    const TOP: u8 = 3;

    // RSA key generation is slow; share key files across tests.
    fn key_json(epoch: u64) -> String {
        static KEYS: OnceLock<Vec<String>> = OnceLock::new();
        KEYS.get_or_init(|| (0..5).map(|e| SecretKeySet::generate(e, TOP as usize + 1, 2048).unwrap().to_json().unwrap()).collect())
            [epoch as usize]
            .clone()
    }

    fn engine(epochs: &[u64]) -> Engine {
        let keys = epochs.iter().map(|e| (*e, SecretKeySet::from_json(&key_json(*e)).unwrap())).collect();
        Engine::new(keys, 3, 16, Db::open(":memory:").unwrap()).unwrap()
    }

    fn pubs(e: &Engine, epoch: u64) -> PublicKeySet {
        e.keys[&epoch].public.clone()
    }

    /// Mints tokens directly with the engine's keys (what a redeem does).
    fn mint(e: &Engine, epoch: u64, denoms: &[u8]) -> Vec<Token> {
        let pk = pubs(e, epoch);
        denoms
            .iter()
            .map(|d| {
                let p = blind_new(&pk.keys[*d as usize], epoch, *d).unwrap();
                let s = blind_sign(&e.keys[&epoch].keys[*d as usize], &p.m).unwrap();
                finalize(&pk.keys[*d as usize], &p, &s).unwrap()
            })
            .collect()
    }

    fn change_for(e: &Engine, epoch: u64, paid: u64) -> (Vec<Pending>, ChangeReq) {
        let pk = pubs(e, epoch);
        let pend: Vec<Pending> = change_shape(paid, TOP).iter().map(|d| blind_new(&pk.keys[*d as usize], epoch, *d).unwrap()).collect();
        let req = ChangeReq { epoch, blinded: pend.iter().map(|p| hex_encode(&p.m)).collect() };
        (pend, req)
    }

    fn unblind(e: &Engine, pend: &[Pending], blob: &[u8]) -> (u64, Vec<Token>) {
        let v: Value = serde_json::from_slice(blob).unwrap();
        let pk = pubs(e, v["epoch"].as_u64().unwrap());
        let mut out = Vec::new();
        for (p, s) in pend.iter().zip(v["change"].as_array().unwrap()) {
            if let Some(s) = s.as_str() {
                out.push(finalize(&pk.keys[p.d as usize], p, &omit_core::hex_decode(s).unwrap()).unwrap());
            }
        }
        (v["charged"].as_u64().unwrap(), out)
    }

    fn total(t: &[Token]) -> u64 {
        t.iter().map(Token::value).sum()
    }

    #[test]
    fn spend_and_change() {
        let e = engine(&[0]);
        let tokens = mint(&e, 0, &[3, 1, 0]); // 11 credits
        let (pend, change) = change_for(&e, 0, 11);
        let env = SpendEnvelope { tokens, change };
        let plan = e.check_spend(&env, 0, 9).unwrap();
        assert_eq!(plan.paid, 11);
        e.begin(&plan).unwrap();
        let blob = e.settle(&plan, 4).unwrap();
        let (charged, back) = unblind(&e, &pend, &blob);
        assert_eq!(charged, 4);
        assert_eq!(total(&back), 7);
        // Change tokens are real tokens: they can be spent in turn.
        let (_, change2) = change_for(&e, 0, 7);
        let plan2 = e.check_spend(&SpendEnvelope { tokens: back, change: change2 }, 0, 7).unwrap();
        e.begin(&plan2).unwrap();
        // Settling twice never signs a second, different result.
        assert_eq!(e.settle(&plan, 0).unwrap(), blob);
    }

    #[test]
    fn double_spend_refused() {
        let e = engine(&[0]);
        let tokens = mint(&e, 0, &[2, 2]);
        let (_, change) = change_for(&e, 0, 8);
        let env = SpendEnvelope { tokens: tokens.clone(), change };
        let plan = e.check_spend(&env, 0, 8).unwrap();
        e.begin(&plan).unwrap();
        assert_eq!(e.begin(&plan).unwrap_err().code, "token_spent");
        // One spent token mixed with a fresh one: refused, and the fresh one stays spendable.
        let fresh = mint(&e, 0, &[2]);
        let (_, c2) = change_for(&e, 0, 8);
        let mixed = SpendEnvelope { tokens: vec![tokens[0].clone(), fresh[0].clone()], change: c2 };
        let p2 = e.check_spend(&mixed, 0, 8).unwrap();
        assert_eq!(e.begin(&p2).unwrap_err().code, "token_spent");
        let (_, c3) = change_for(&e, 0, 4);
        let p3 = e.check_spend(&SpendEnvelope { tokens: fresh, change: c3 }, 0, 4).unwrap();
        e.begin(&p3).unwrap();
        // The same token twice in one request.
        let (_, c4) = change_for(&e, 0, 8);
        let dup = SpendEnvelope { tokens: vec![tokens[1].clone(), tokens[1].clone()], change: c4 };
        assert_eq!(e.check_spend(&dup, 0, 8).unwrap_err().code, "invalid_tokens");
    }

    #[test]
    fn concurrent_spends_one_wins() {
        let e = std::sync::Arc::new(engine(&[0]));
        let tokens = mint(&e, 0, &[1]);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let e = e.clone();
            let tokens = tokens.clone();
            handles.push(std::thread::spawn(move || {
                let (_, change) = change_for(&e, 0, 2);
                let plan = e.check_spend(&SpendEnvelope { tokens, change }, 0, 2).unwrap();
                e.begin(&plan).is_ok()
            }));
        }
        let wins = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(wins, 1);
    }

    #[test]
    fn wrong_key_refused() {
        let e = engine(&[0, 1]);
        // Signed by a key the gateway does not have.
        let rogue = SecretKeySet::generate(0, TOP as usize + 1, 2048).unwrap();
        let p = blind_new(&rogue.public.keys[1], 0, 1).unwrap();
        let s = blind_sign(&rogue.keys[1], &p.m).unwrap();
        let forged = finalize(&rogue.public.keys[1], &p, &s).unwrap();
        let (_, change) = change_for(&e, 0, 2);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: vec![forged], change }, 0, 2).unwrap_err().code, "bad_token");
        // A real token relabelled to a bigger denomination or another epoch.
        let real = mint(&e, 0, &[1]).remove(0);
        let mut bigger = real.clone();
        bigger.d = 3;
        let (_, change) = change_for(&e, 0, 8);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: vec![bigger], change }, 0, 8).unwrap_err().code, "bad_token");
        let mut other_epoch = real.clone();
        other_epoch.e = 1;
        let (_, change) = change_for(&e, 1, 2);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: vec![other_epoch], change }, 1, 2).unwrap_err().code, "bad_token");
        let mut unknown_epoch = real;
        unknown_epoch.e = 9;
        let (_, change) = change_for(&e, 0, 2);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: vec![unknown_epoch], change }, 0, 2).unwrap_err().code, "bad_token");
    }

    #[test]
    fn epoch_expiry() {
        let e = engine(&[0, 1, 2, 3]);
        assert!(e.epoch_valid(0, 0) && e.epoch_valid(0, 2));
        assert!(!e.epoch_valid(0, 3));
        assert!(!e.epoch_valid(1, 0), "a future epoch is not valid yet");
        assert_eq!(e.oldest_valid(3), 1);
        let tokens = mint(&e, 0, &[1]);
        // Still good in epoch 2; change comes back under the epoch 2 keys.
        let (pend, change) = change_for(&e, 2, 2);
        let plan = e.check_spend(&SpendEnvelope { tokens: tokens.clone(), change }, 2, 1).unwrap();
        assert_eq!(plan.change_epoch, 2);
        e.begin(&plan).unwrap();
        let (_, back) = unblind(&e, &pend, &e.settle(&plan, 1).unwrap());
        assert_eq!((back.len(), back[0].e, back[0].value()), (1, 2, 1));
        // Expired in epoch 3.
        let other = mint(&e, 0, &[1]);
        let (_, change) = change_for(&e, 3, 2);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: other.clone(), change }, 3, 1).unwrap_err().code, "token_expired");
        // Change for anything but the current epoch is refused.
        let (_, change) = change_for(&e, 0, 2);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: other, change }, 1, 1).unwrap_err().code, "stale_epoch");
    }

    #[test]
    fn payment_bounds() {
        let e = engine(&[0]);
        let tokens = mint(&e, 0, &[3, 3, 0]); // 17
        let (_, change) = change_for(&e, 0, 17);
        let env = SpendEnvelope { tokens, change };
        assert_eq!(e.check_spend(&env, 0, 18).unwrap_err().code, "insufficient_tokens");
        assert_eq!(e.check_spend(&env, 0, 9).unwrap_err().code, "overpaid");
        assert!(e.check_spend(&env, 0, 10).is_ok());
        // Wrong number of change slots.
        let tokens = mint(&e, 0, &[1]);
        let (_, mut change) = change_for(&e, 0, 2);
        change.blinded.pop();
        assert_eq!(e.check_spend(&SpendEnvelope { tokens, change }, 0, 2).unwrap_err().code, "invalid_change");
        // Too many tokens.
        let many = mint(&e, 0, &[0; 17]);
        let (_, change) = change_for(&e, 0, 17);
        assert_eq!(e.check_spend(&SpendEnvelope { tokens: many, change }, 0, 17).unwrap_err().code, "invalid_tokens");
    }

    #[test]
    fn upstream_failure_refunds_everything() {
        let e = engine(&[0]);
        let tokens = mint(&e, 0, &[3, 3, 2]); // 20
        let (pend, change) = change_for(&e, 0, 20);
        let plan = e.check_spend(&SpendEnvelope { tokens, change }, 0, 20).unwrap();
        e.begin(&plan).unwrap();
        let (charged, back) = unblind(&e, &pend, &e.settle(&plan, 0).unwrap());
        assert_eq!((charged, total(&back)), (0, 20));
        // A reported cost above what was paid is capped.
        let tokens = mint(&e, 0, &[2]);
        let (pend, change) = change_for(&e, 0, 4);
        let plan = e.check_spend(&SpendEnvelope { tokens, change }, 0, 4).unwrap();
        e.begin(&plan).unwrap();
        let (charged, back) = unblind(&e, &pend, &e.settle(&plan, 99).unwrap());
        assert_eq!((charged, back.len()), (4, 0));
    }

    #[test]
    fn recovery_after_interruption() {
        let e = engine(&[0]);
        let tokens = mint(&e, 0, &[3]);
        let (pend, change) = change_for(&e, 0, 8);
        let env = SpendEnvelope { tokens, change };
        // Never spent: nothing to recover.
        assert_eq!(e.recover(&env, |_| false).unwrap_err().code, "spend_not_found");
        let plan = e.check_spend(&env, 0, 8).unwrap();
        e.begin(&plan).unwrap();
        // Still being served: no refund yet.
        assert_eq!(e.recover(&env, |_| true).unwrap_err().code, "in_progress");
        // A different change set cannot claim it.
        let (_, other_change) = change_for(&e, 0, 8);
        let thief = SpendEnvelope { tokens: env.tokens.clone(), change: other_change };
        assert_eq!(e.recover(&thief, |_| false).unwrap_err().code, "change_mismatch");
        // Gateway died before settling: the owner gets everything back, once.
        let blob = e.recover(&env, |_| false).unwrap();
        let (charged, back) = unblind(&e, &pend, &blob);
        assert_eq!((charged, total(&back)), (0, 8));
        assert_eq!(e.recover(&env, |_| false).unwrap(), blob);
        // A settled spend returns its stored result, not a refund.
        let tokens = mint(&e, 0, &[3]);
        let (_, change) = change_for(&e, 0, 8);
        let env2 = SpendEnvelope { tokens, change };
        let plan2 = e.check_spend(&env2, 0, 8).unwrap();
        e.begin(&plan2).unwrap();
        let settled = e.settle(&plan2, 5).unwrap();
        assert_eq!(e.recover(&env2, |_| false).unwrap(), settled);
    }

    #[test]
    fn redeem_once_and_idempotent() {
        let e = engine(&[0, 1]);
        let pk = pubs(&e, 0);
        let credits = 13u64; // 1 + 4 + 8
        let mk = || -> (Vec<Pending>, Vec<(u8, Vec<u8>)>) {
            let pend: Vec<Pending> = decompose(credits, TOP).iter().map(|d| blind_new(&pk.keys[*d as usize], 0, *d).unwrap()).collect();
            let b = pend.iter().map(|p| (p.d, p.m.clone())).collect();
            (pend, b)
        };
        let order = [7u8; 32];
        let (pend, set_a) = mk();
        let first = e.redeem(&order, 0, credits, &set_a, 0).unwrap();
        let v: Value = serde_json::from_slice(&first).unwrap();
        let mut sum = 0;
        for (p, s) in pend.iter().zip(v["signatures"].as_array().unwrap()) {
            sum += finalize(&pk.keys[p.d as usize], p, &omit_core::hex_decode(s.as_str().unwrap()).unwrap()).unwrap().value();
        }
        assert_eq!(sum, credits);
        // Lost response: the same request gets the same signatures.
        assert_eq!(e.redeem(&order, 0, credits, &set_a, 0).unwrap(), first);
        // A second, different set is refused.
        let (_, set_b) = mk();
        assert_eq!(e.redeem(&order, 0, credits, &set_b, 0).unwrap_err().code, "order_redeemed");
        // Wrong amount or wrong denominations.
        let other = [8u8; 32];
        assert_eq!(e.redeem(&other, 0, credits + 1, &set_b, 0).unwrap_err().code, "invalid_blinded");
        let mut wrong = set_b.clone();
        wrong[0].0 = 1;
        assert_eq!(e.redeem(&other, 0, credits, &wrong, 0).unwrap_err().code, "invalid_blinded");
        // Order from an epoch whose key has expired.
        assert_eq!(e.redeem(&other, 0, credits, &set_b, 3).unwrap_err().code, "epoch_expired");
        assert!(e.db.get_order(&other).unwrap().is_none());
    }
}
