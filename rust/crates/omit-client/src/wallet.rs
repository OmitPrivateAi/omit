//! The client's wallet file: orders (deposit secrets), credit tokens and spends in flight.
//!
//! Encrypted at rest. Format: magic "OMITW1\n", 16-byte salt, 12-byte nonce, then
//! ChaCha20-Poly1305 over the JSON state. The key is Argon2id(passphrase, salt) with 64 MiB of
//! memory and 3 passes. Every save uses a fresh random nonce and replaces the file atomically
//! (temp file, fsync, rename), mode 0600.

use argon2::{Algorithm, Argon2, Params, Version};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::ChaCha20Poly1305;
use omit_core::tokens::{Pending, Token};
use omit_core::{err, Error, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const MAGIC: &[u8] = b"OMITW1\n";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Order {
    #[serde(with = "omit_core::hex32")]
    pub secret: [u8; 32],
    /// 1 small, 2 medium, 3 large.
    pub size: u8,
    /// Chain height when the order was created; log scans start here.
    pub from_block: u64,
    pub redeemed: bool,
    /// Blinded messages already prepared for this order. Kept until the signatures are stored,
    /// so a retry sends the same set and the gateway answers it again.
    #[serde(default)]
    pub blinds: Vec<Pending>,
}

/// Tokens sent to the gateway whose change has not been stored yet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingSpend {
    pub tokens: Vec<Token>,
    pub change_epoch: u64,
    pub change: Vec<Pending>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct WalletData {
    #[serde(default)]
    pub orders: Vec<Order>,
    #[serde(default)]
    pub tokens: Vec<Token>,
    #[serde(default)]
    pub spends: Vec<PendingSpend>,
    /// Tokens the gateway reported as already spent in a request it refused; kept for
    /// inspection, never counted or spent.
    #[serde(default)]
    pub quarantine: Vec<Token>,
}

impl WalletData {
    pub fn balance(&self) -> u64 {
        self.tokens.iter().map(Token::value).sum()
    }
}

pub struct Wallet {
    path: PathBuf,
    key: [u8; 32],
    salt: [u8; 16],
    pub data: WalletData,
    /// Exclusive lock held for the life of a writable wallet; None when opened read-only.
    lock: Option<std::fs::File>,
}

fn derive(passphrase: &str, salt: &[u8; 16]) -> Result<[u8; 32]> {
    let params = Params::new(64 * 1024, 3, 1, Some(32)).map_err(|_| Error("argon2 parameters".into()))?;
    let mut key = [0u8; 32];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase.as_bytes(), salt, &mut key)
        .map_err(|_| Error("key derivation failed".into()))?;
    Ok(key)
}

impl Wallet {
    /// Opens the wallet at `path` for writing, creating an empty one if there is none. Only one
    /// process may hold a wallet open for writing: two writers would overwrite each other's
    /// tokens.
    pub fn open(path: &Path, passphrase: &str) -> Result<Self> {
        let lock_path = path.with_extension("lock");
        let lock = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
            .map_err(|e| Error(format!("cannot open wallet lock: {e}")))?;
        if lock.try_lock().is_err() {
            return err("the wallet is in use by another omit process (stop `omit serve`, then retry)");
        }
        if !path.exists() {
            if passphrase.is_empty() {
                return err("empty passphrase");
            }
            let mut salt = [0u8; 16];
            rand::fill(&mut salt);
            let w = Wallet { path: path.to_path_buf(), key: derive(passphrase, &salt)?, salt, data: WalletData::default(), lock: Some(lock) };
            w.save()?;
            return Ok(w);
        }
        let mut w = Self::open_read_only(path, passphrase)?;
        w.lock = Some(lock);
        Ok(w)
    }

    /// Opens an existing wallet without taking the lock; `save` is refused.
    pub fn open_read_only(path: &Path, passphrase: &str) -> Result<Self> {
        if passphrase.is_empty() {
            return err("empty passphrase");
        }
        if !path.exists() {
            return err("no wallet yet; start with `omit wallet buy`");
        }
        let raw = std::fs::read(path).map_err(|e| Error(format!("cannot read wallet: {e}")))?;
        if raw.len() < MAGIC.len() + 28 || &raw[..MAGIC.len()] != MAGIC {
            return err("not an Omit wallet file");
        }
        let salt: [u8; 16] = raw[MAGIC.len()..MAGIC.len() + 16].try_into().expect("16 bytes");
        let nonce: [u8; 12] = raw[MAGIC.len() + 16..MAGIC.len() + 28].try_into().expect("12 bytes");
        let key = derive(passphrase, &salt)?;
        let plain = ChaCha20Poly1305::new(&key.into())
            .decrypt(&nonce.into(), &raw[MAGIC.len() + 28..])
            .map_err(|_| Error("wrong passphrase or damaged wallet".into()))?;
        let data = serde_json::from_slice(&plain).map_err(|_| Error("wallet contents unreadable".into()))?;
        Ok(Wallet { path: path.to_path_buf(), key, salt, data, lock: None })
    }

    pub fn save(&self) -> Result<()> {
        if self.lock.is_none() {
            return err("wallet was opened read-only");
        }
        let plain = serde_json::to_vec(&self.data).map_err(|e| Error(e.to_string()))?;
        let mut nonce = [0u8; 12];
        rand::fill(&mut nonce);
        let ct = ChaCha20Poly1305::new(&self.key.into())
            .encrypt(&nonce.into(), plain.as_slice())
            .map_err(|_| Error("encryption failed".into()))?;
        let tmp = self.path.with_extension("tmp");
        let io = |e: std::io::Error| Error(format!("cannot write wallet: {e}"));
        let _ = std::fs::remove_file(&tmp);
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp).map_err(io)?;
        f.write_all(MAGIC).map_err(io)?;
        f.write_all(&self.salt).map_err(io)?;
        f.write_all(&nonce).map_err(io)?;
        f.write_all(&ct).map_err(io)?;
        f.sync_all().map_err(io)?;
        std::fs::rename(&tmp, &self.path).map_err(io)?;
        if let Some(dir) = self.path.parent() {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn wallet_round_trip_encrypted() {
        let dir = std::env::temp_dir().join(format!("omit-wallet-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wallet.omit");
        let secret = [0xabu8; 32];
        {
            let mut w = Wallet::open(&path, "correct horse").unwrap();
            w.data.orders.push(Order { secret, size: 2, from_block: 5, redeemed: false, blinds: vec![] });
            w.data.tokens.push(Token { e: 1, d: 3, s: [7; 32], r: [8; 32], g: vec![9; 256] });
            w.save().unwrap();
        }
        let raw = std::fs::read(&path).unwrap();
        // Nothing of the state is readable in the file.
        assert!(!raw.windows(8).any(|w| w == b"\"orders\""));
        assert!(!raw.windows(32).any(|w| w == secret));
        assert!(!String::from_utf8_lossy(&raw).contains(&omit_core::hex_encode(&secret)));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let w = Wallet::open(&path, "correct horse").unwrap();
        assert_eq!(w.data.orders[0].secret, secret);
        assert_eq!(w.data.balance(), 8);
        drop(w);
        assert!(Wallet::open(&path, "wrong").is_err());
        // Tampering is detected.
        let mut bad = raw.clone();
        let n = bad.len() - 1;
        bad[n] ^= 1;
        std::fs::write(&path, &bad).unwrap();
        assert!(Wallet::open(&path, "correct horse").is_err());
        // A second writer is refused while the first holds the wallet; readers are not.
        std::fs::write(&path, &raw).unwrap();
        {
            let held = Wallet::open(&path, "correct horse").unwrap();
            assert!(Wallet::open(&path, "correct horse").is_err());
            let ro = Wallet::open_read_only(&path, "correct horse").unwrap();
            assert_eq!(ro.data.balance(), 8);
            assert!(ro.save().is_err());
            drop(held);
        }
        // Two saves never reuse a nonce.
        std::fs::write(&path, &raw).unwrap();
        let w = Wallet::open(&path, "correct horse").unwrap();
        w.save().unwrap();
        let again = std::fs::read(&path).unwrap();
        assert_ne!(raw[MAGIC.len() + 16..MAGIC.len() + 28], again[MAGIC.len() + 16..MAGIC.len() + 28]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
