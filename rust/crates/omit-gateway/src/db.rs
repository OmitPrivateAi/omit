//! Gateway storage: one SQLite file.
//!
//! Why SQLite and not an append-only file: a spend must mark several serials and a spend record
//! in one all-or-nothing step, with uniqueness enforced by the store itself. SQLite gives that
//! as a transaction with primary keys, fsynced (synchronous=FULL), with no index to rebuild at
//! start. Tables are WITHOUT ROWID so rows are kept in key order (random bytes), not in
//! insertion order, and no table has a timestamp column.
//!
//! The `meta` table holds two numbers that only ever go up: the highest epoch the gateway has
//! adopted, and the floor below which rows have been pruned. Whatever a chain node reports
//! later, nothing of an epoch below the floor is accepted again, so pruning can never make a
//! spent token or a redeemed order good again.

use rusqlite::{params, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

pub struct Db {
    conn: Mutex<Connection>,
    /// Copy of the stored floor, so the hot path does not query for it.
    floor: AtomicU64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DbError {
    /// A unique key already exists (token already spent, order already redeemed).
    Conflict,
    Other,
}

impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(ErrorCode::ConstraintViolation) => DbError::Conflict,
            _ => DbError::Other,
        }
    }
}

/// A stored spend: `result` is None while the upstream call is running (or was interrupted).
#[derive(Debug, PartialEq, Eq)]
pub struct SpendRow {
    pub change_hash: [u8; 32],
    pub paid: u64,
    pub epoch: u64,
    pub result: Option<Vec<u8>>,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS orders(
  order_id BLOB PRIMARY KEY, req_hash BLOB NOT NULL, epoch INTEGER NOT NULL, sigs BLOB NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS spent(
  epoch INTEGER NOT NULL, denom INTEGER NOT NULL, serial BLOB NOT NULL, PRIMARY KEY(epoch, denom, serial)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS spends(
  spend_id BLOB PRIMARY KEY, change_hash BLOB NOT NULL, paid INTEGER NOT NULL, epoch INTEGER NOT NULL, result BLOB
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v INTEGER NOT NULL) WITHOUT ROWID;
";

const META_EPOCH: &str = "epoch";
const META_FLOOR: &str = "floor";

fn meta(c: &Connection, k: &str) -> Result<Option<u64>, DbError> {
    Ok(c.query_row("SELECT v FROM meta WHERE k = ?1", params![k], |r| r.get::<_, i64>(0)).optional()?.map(|v| v as u64))
}

/// Raises a meta value to at least `v` and returns what is stored afterwards. Never lowers it.
fn raise_meta(c: &Connection, k: &str, v: u64) -> Result<u64, DbError> {
    c.execute("INSERT INTO meta(k, v) VALUES (?1, ?2) ON CONFLICT(k) DO UPDATE SET v = MAX(v, excluded.v)", params![k, v as i64])?;
    Ok(meta(c, k)?.unwrap_or(v))
}

impl Db {
    pub fn open(path: &str) -> Result<Self, DbError> {
        let conn = if path == ":memory:" { Connection::open_in_memory()? } else { Connection::open(path)? };
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "secure_delete", "ON")?;
        conn.execute_batch(SCHEMA)?;
        let floor = meta(&conn, META_FLOOR)?.unwrap_or(0);
        Ok(Self { conn: Mutex::new(conn), floor: AtomicU64::new(floor) })
    }

    /// Highest epoch ever adopted (None on a new database).
    pub fn epoch(&self) -> Result<Option<u64>, DbError> {
        meta(&self.lock(), META_EPOCH)
    }

    /// Records `epoch` as adopted. The stored value never decreases; returns the stored value.
    pub fn advance_epoch(&self, epoch: u64) -> Result<u64, DbError> {
        raise_meta(&self.lock(), META_EPOCH, epoch)
    }

    /// Epochs below this were pruned (or declared expired) and are never accepted again.
    pub fn floor(&self) -> u64 {
        self.floor.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Stored redemption for an order: (request hash, epoch, signatures blob).
    pub fn get_order(&self, order_id: &[u8; 32]) -> Result<Option<([u8; 32], u64, Vec<u8>)>, DbError> {
        let c = self.lock();
        let row = c
            .query_row("SELECT req_hash, epoch, sigs FROM orders WHERE order_id = ?1", params![order_id], |r| {
                Ok((r.get::<_, [u8; 32]>(0)?, r.get::<_, i64>(1)? as u64, r.get::<_, Vec<u8>>(2)?))
            })
            .optional()?;
        Ok(row)
    }

    /// Marks an order redeemed and stores its signatures. `Conflict` if it already was.
    pub fn insert_order(&self, order_id: &[u8; 32], req_hash: &[u8; 32], epoch: u64, sigs: &[u8]) -> Result<(), DbError> {
        let c = self.lock();
        c.execute(
            "INSERT INTO orders(order_id, req_hash, epoch, sigs) VALUES (?1, ?2, ?3, ?4)",
            params![order_id, req_hash, epoch as i64, sigs],
        )?;
        Ok(())
    }

    /// Marks every serial spent and opens the spend record, all or nothing.
    /// `Conflict` means at least one serial was already spent; nothing is written then.
    pub fn begin_spend(
        &self,
        spend_id: &[u8; 32],
        serials: &[(u64, u8, [u8; 32])],
        change_hash: &[u8; 32],
        paid: u64,
        epoch: u64,
    ) -> Result<(), DbError> {
        let mut c = self.lock();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut ins = tx.prepare_cached("INSERT INTO spent(epoch, denom, serial) VALUES (?1, ?2, ?3)")?;
            for (e, d, s) in serials {
                ins.execute(params![*e as i64, *d as i64, s])?;
            }
            tx.execute(
                "INSERT INTO spends(spend_id, change_hash, paid, epoch, result) VALUES (?1, ?2, ?3, ?4, NULL)",
                params![spend_id, change_hash, paid as i64, epoch as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stores the settlement of a spend. Returns false if it was already settled (the stored
    /// result then stays as it is).
    pub fn finish_spend(&self, spend_id: &[u8; 32], result: &[u8]) -> Result<bool, DbError> {
        let c = self.lock();
        let n = c.execute("UPDATE spends SET result = ?2 WHERE spend_id = ?1 AND result IS NULL", params![spend_id, result])?;
        Ok(n == 1)
    }

    pub fn get_spend(&self, spend_id: &[u8; 32]) -> Result<Option<SpendRow>, DbError> {
        let c = self.lock();
        let row = c
            .query_row("SELECT change_hash, paid, epoch, result FROM spends WHERE spend_id = ?1", params![spend_id], |r| {
                Ok(SpendRow {
                    change_hash: r.get(0)?,
                    paid: r.get::<_, i64>(1)? as u64,
                    epoch: r.get::<_, i64>(2)? as u64,
                    result: r.get(3)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Declares every epoch below `oldest_valid` expired for good and drops rows that can no
    /// longer matter. The floor is raised first, in the same transaction, and never goes down:
    /// tokens and orders below it are refused from then on whatever epoch is reported later.
    /// Rows are kept one epoch longer than the floor needs, as a second line of defence.
    pub fn prune(&self, oldest_valid: u64) -> Result<usize, DbError> {
        let mut c = self.lock();
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let floor = raise_meta(&tx, META_FLOOR, oldest_valid)?;
        let e = floor.saturating_sub(1) as i64;
        let mut n = tx.execute("DELETE FROM spent WHERE epoch < ?1", params![e])?;
        n += tx.execute("DELETE FROM spends WHERE epoch < ?1", params![e])?;
        n += tx.execute("DELETE FROM orders WHERE epoch < ?1", params![e])?;
        tx.commit()?;
        self.floor.store(floor, Ordering::SeqCst);
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_double_spend_is_atomic() {
        let db = Db::open(":memory:").unwrap();
        let a = (0u64, 1u8, [1u8; 32]);
        let b = (0u64, 1u8, [2u8; 32]);
        let c = (0u64, 1u8, [3u8; 32]);
        db.begin_spend(&[9; 32], &[a, b], &[0; 32], 4, 0).unwrap();
        // Same serials again, under a different spend id.
        assert_eq!(db.begin_spend(&[8; 32], &[a], &[0; 32], 2, 0), Err(DbError::Conflict));
        // One fresh and one spent: refused, and the fresh one must stay unspent.
        assert_eq!(db.begin_spend(&[7; 32], &[c, b], &[0; 32], 4, 0), Err(DbError::Conflict));
        assert!(db.get_spend(&[7; 32]).unwrap().is_none());
        db.begin_spend(&[6; 32], &[c], &[0; 32], 2, 0).unwrap();
        // The same serial under another denomination or epoch is a different token.
        db.begin_spend(&[5; 32], &[(0, 2, [1; 32]), (1, 1, [1; 32])], &[0; 32], 6, 0).unwrap();
        // A duplicate inside one spend is refused too.
        assert_eq!(db.begin_spend(&[4; 32], &[(0, 3, [4; 32]), (0, 3, [4; 32])], &[0; 32], 16, 0), Err(DbError::Conflict));
    }

    #[test]
    fn spend_settles_once() {
        let db = Db::open(":memory:").unwrap();
        db.begin_spend(&[1; 32], &[(0, 0, [1; 32])], &[5; 32], 1, 0).unwrap();
        let row = db.get_spend(&[1; 32]).unwrap().unwrap();
        assert_eq!(row, SpendRow { change_hash: [5; 32], paid: 1, epoch: 0, result: None });
        assert!(db.finish_spend(&[1; 32], b"first").unwrap());
        assert!(!db.finish_spend(&[1; 32], b"second").unwrap());
        assert_eq!(db.get_spend(&[1; 32]).unwrap().unwrap().result.unwrap(), b"first");
        assert!(!db.finish_spend(&[2; 32], b"x").unwrap());
    }

    #[test]
    fn order_redeems_once() {
        let db = Db::open(":memory:").unwrap();
        assert!(db.get_order(&[1; 32]).unwrap().is_none());
        db.insert_order(&[1; 32], &[2; 32], 3, b"sigs").unwrap();
        assert_eq!(db.insert_order(&[1; 32], &[9; 32], 3, b"other"), Err(DbError::Conflict));
        assert_eq!(db.get_order(&[1; 32]).unwrap().unwrap(), ([2; 32], 3, b"sigs".to_vec()));
    }

    #[test]
    fn prune_drops_only_expired_epochs() {
        let db = Db::open(":memory:").unwrap();
        db.begin_spend(&[1; 32], &[(0, 0, [1; 32])], &[0; 32], 1, 0).unwrap();
        db.begin_spend(&[2; 32], &[(3, 0, [1; 32])], &[0; 32], 1, 3).unwrap();
        db.insert_order(&[1; 32], &[0; 32], 0, b"").unwrap();
        db.insert_order(&[2; 32], &[0; 32], 3, b"").unwrap();
        // Rows of the epoch just below the floor are kept one epoch longer.
        assert_eq!(db.prune(1).unwrap(), 0);
        assert_eq!(db.floor(), 1);
        assert_eq!(db.prune(2).unwrap(), 3);
        assert!(db.get_spend(&[1; 32]).unwrap().is_none());
        assert!(db.get_spend(&[2; 32]).unwrap().is_some());
        assert!(db.get_order(&[2; 32]).unwrap().is_some());
        assert_eq!(db.begin_spend(&[3; 32], &[(3, 0, [1; 32])], &[0; 32], 1, 3), Err(DbError::Conflict));
    }

    #[test]
    fn epoch_and_floor_only_go_up() {
        let db = Db::open(":memory:").unwrap();
        assert_eq!(db.epoch().unwrap(), None);
        assert_eq!(db.advance_epoch(4).unwrap(), 4);
        assert_eq!(db.advance_epoch(2).unwrap(), 4, "a lower epoch is not stored");
        assert_eq!(db.epoch().unwrap(), Some(4));
        assert_eq!(db.floor(), 0);
        db.prune(3).unwrap();
        db.prune(1).unwrap();
        assert_eq!(db.floor(), 3, "the floor never goes down");
    }

    #[test]
    fn survives_reopen() {
        let dir = std::env::temp_dir().join(format!("omit-db-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.sqlite");
        let p = path.to_str().unwrap();
        {
            let db = Db::open(p).unwrap();
            db.begin_spend(&[1; 32], &[(0, 0, [1; 32])], &[0; 32], 1, 0).unwrap();
            db.advance_epoch(1).unwrap();
            db.prune(1).unwrap();
        }
        let db = Db::open(p).unwrap();
        assert_eq!((db.epoch().unwrap(), db.floor()), (Some(1), 1));
        assert_eq!(db.begin_spend(&[2; 32], &[(0, 0, [1; 32])], &[0; 32], 1, 0), Err(DbError::Conflict));
        // The interrupted spend is still open, so its owner can claim a refund.
        assert!(db.get_spend(&[1; 32]).unwrap().unwrap().result.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
