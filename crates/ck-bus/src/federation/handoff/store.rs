//! Durable send retry bytes, sender epoch and receive dedupe. Store only metadata
//! about quarantined frames, never the rejected ciphertext.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortexkit_bus_naming::federation::BoxId;
use rand_core::{OsRng, RngCore as _, TryRngCore as _};
use rusqlite::{params, Connection, OptionalExtension as _, Transaction};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

// Retain receipt identities beyond every hand-off stream's seven-day max age.
const RECEIPT_RETENTION_SECS: i64 = 8 * 24 * 60 * 60;

pub(super) struct Store {
    db: Connection,
    epoch: u64,
}

/// The number that a start of this module puts on the messages it sends, besides their own
/// count. It is made up anew at every start: a file that came back from a backup, or that a
/// second computer got a copy of, looks to itself like the newest one. If its epoch went on,
/// its counts would be given out a second time, and other computers drop such messages as
/// repeats.
pub(crate) fn new_epoch() -> u64 {
    let mut random = OsRng.unwrap_err();
    loop {
        let epoch = random.next_u64();
        // Zero isn't a valid epoch on the wire.
        if epoch != 0 {
            return epoch;
        }
    }
}

/// The one owner of the store in a running mover. Each commit waits for the disk, so the
/// calls run on a blocking thread: the mover drives all its lanes in one task, and none of
/// them could go on while that task waited. Calls run one at a time, in the order they were
/// made. One that has begun runs to its end, even when its caller is dropped.
pub(super) struct Journal(Arc<Mutex<Store>>);

impl Journal {
    pub(super) fn new(store: Store) -> Self {
        Self(Arc::new(Mutex::new(store)))
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        call: impl FnOnce(&mut Store) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let mut store = self.0.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || call(&mut store))
            .await
            .unwrap_or_else(|error| Err(rusqlite::Error::ToSqlConversionFailure(Box::new(error))))
    }
}

#[derive(Clone)]
pub(super) struct Source {
    pub(super) sequence: u64,
    hash: [u8; 32],
}

impl Source {
    pub(super) fn new(sequence: u64, subject: &str, id: Option<&str>) -> Self {
        let mut hash = Sha256::new();
        hash.update((subject.len() as u64).to_be_bytes());
        hash.update(subject.as_bytes());
        hash.update([u8::from(id.is_some())]);
        if let Some(id) = id {
            hash.update(id.as_bytes());
        }
        Self {
            sequence,
            hash: hash.finalize().into(),
        }
    }
}

impl Store {
    /// `epoch` is the one of this start of the module, from [`new_epoch`].
    pub(super) fn open(path: &Path, epoch: u64) -> rusqlite::Result<Self> {
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA synchronous = FULL;
             CREATE TABLE IF NOT EXISTS sender_epoch (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1), epoch BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS sent (
                 peer TEXT PRIMARY KEY, sequence BLOB NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS sealed (
                 source BLOB NOT NULL, hash BLOB NOT NULL, blob BLOB NOT NULL,
                 PRIMARY KEY(source, hash)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS received (
                 peer TEXT NOT NULL, epoch BLOB NOT NULL, sequence BLOB NOT NULL,
                 stored_at INTEGER NOT NULL, PRIMARY KEY(peer, epoch, sequence)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS received_by_age ON received(stored_at);
             CREATE TABLE IF NOT EXISTS receive_watermarks (
                 peer TEXT NOT NULL, epoch BLOB NOT NULL, sequence BLOB NOT NULL,
                 PRIMARY KEY(peer, epoch)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS quarantined (
                 source BLOB NOT NULL, hash BLOB NOT NULL, subject TEXT NOT NULL,
                 origin TEXT, reason TEXT NOT NULL, size INTEGER NOT NULL, digest BLOB NOT NULL,
                 PRIMARY KEY(source, hash)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS inbox_prefix (
                 singleton INTEGER PRIMARY KEY CHECK (singleton = 1), finished BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS inbox_acked (
                 sequence BLOB PRIMARY KEY, stream TEXT NOT NULL, cut BLOB
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS hub_purge_cuts (
                 stream TEXT PRIMARY KEY, cut BLOB NOT NULL
             ) WITHOUT ROWID;",
        )?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let saved: Option<[u8; 8]> = tx
            .query_row(
                "SELECT epoch FROM sender_epoch WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if saved.map(u64::from_be_bytes) != Some(epoch) {
            tx.execute(
                "INSERT INTO sender_epoch VALUES (1, ?)
                 ON CONFLICT(singleton) DO UPDATE SET epoch = excluded.epoch",
                [epoch.to_be_bytes()],
            )?;
            // The rows stay, because they also name the computers for which sealed messages
            // may still wait. A sealed message keeps the epoch and the number inside it.
            tx.execute("UPDATE sent SET sequence = ?", [0_u64.to_be_bytes()])?;
        }
        tx.commit()?;
        Ok(Self { db, epoch })
    }

    pub(super) fn epoch(&self) -> u64 {
        self.epoch
    }

    pub(super) fn initialize_inbox_prefix(&self, floor: u64) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO inbox_prefix VALUES (1, ?)",
            [floor.to_be_bytes()],
        )?;
        Ok(())
    }

    pub(super) fn purge_cut(&self, stream: &str) -> rusqlite::Result<u64> {
        Ok(self
            .db
            .query_row(
                "SELECT cut FROM hub_purge_cuts WHERE stream = ?",
                [stream],
                |row| row.get(0).map(u64::from_be_bytes),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Advance only through a contiguous prefix of journaled ACKs. An ACK that
    /// wasn't journaled or a deferred frame leaves a gap; the cut waits there until
    /// [`Self::pass_expired_gaps`] finds the missing frame gone. An ACK
    /// from a source no longer attached can fill a local gap but cannot set a hub cut.
    pub(super) fn confirm_purge_receipt(
        &mut self,
        local_sequence: u64,
        source: &str,
        verified_cut: Option<u64>,
        active: impl Fn(&str) -> bool,
    ) -> rusqlite::Result<Vec<(String, u64)>> {
        let tx = self.db.transaction()?;
        let finished = inbox_prefix(&tx)?;
        if local_sequence <= finished {
            return Ok(Vec::new());
        }
        tx.execute(
            "INSERT OR IGNORE INTO inbox_acked VALUES (?, ?, ?)",
            params![
                local_sequence.to_be_bytes(),
                source,
                verified_cut.map(u64::to_be_bytes)
            ],
        )?;
        let advanced = if finished.checked_add(1) == Some(local_sequence) {
            advance_inbox_prefix(&tx, finished, active)?
        } else {
            Vec::new()
        };
        tx.commit()?;
        Ok(advanced)
    }

    /// `first_held` is the oldest sequence that the local inbox stream still holds. Frames
    /// below it are gone from the stream, so no ACK can close a gap down there any more, and
    /// the prefix goes on above it. A gap at or after `first_held` stays a gap.
    pub(super) fn pass_expired_gaps(
        &mut self,
        first_held: u64,
        active: impl Fn(&str) -> bool,
    ) -> rusqlite::Result<Vec<(String, u64)>> {
        let gone = first_held.saturating_sub(1);
        let tx = self.db.transaction()?;
        if gone <= inbox_prefix(&tx)? {
            return Ok(Vec::new());
        }
        let advanced = advance_inbox_prefix(&tx, gone, active)?;
        tx.commit()?;
        Ok(advanced)
    }

    pub(super) fn sealed(&self, source: &Source) -> rusqlite::Result<Option<Vec<u8>>> {
        self.db
            .query_row(
                "SELECT blob FROM sealed WHERE source = ? AND hash = ?",
                params![source.sequence.to_be_bytes(), source.hash],
                |row| row.get(0),
            )
            .optional()
    }

    pub(super) fn next(&self, peer: &BoxId) -> rusqlite::Result<u64> {
        let value: Option<[u8; 8]> = self
            .db
            .query_row(
                "SELECT sequence FROM sent WHERE peer = ?",
                [peer.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(u64::from_be_bytes)
            .unwrap_or_default()
            .checked_add(1)
            .ok_or(rusqlite::Error::InvalidQuery)
    }

    pub(super) fn recipients(&self) -> rusqlite::Result<Vec<BoxId>> {
        let mut statement = self.db.prepare("SELECT peer FROM sent")?;
        let rows = statement.query_map([], |row| {
            BoxId::parse(&row.get::<_, String>(0)?).map_err(|_| rusqlite::Error::InvalidQuery)
        })?;
        rows.collect()
    }

    pub(super) fn save_seal(
        &mut self,
        source: &Source,
        peer: &BoxId,
        sequence: u64,
        blob: &[u8],
    ) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO sealed VALUES (?, ?, ?)",
            params![source.sequence.to_be_bytes(), source.hash, blob],
        )?;
        tx.execute("INSERT INTO sent VALUES (?, ?) ON CONFLICT(peer) DO UPDATE SET sequence = excluded.sequence",
            params![peer.as_str(), sequence.to_be_bytes()])?;
        tx.commit()
    }

    pub(super) fn forget_seal(&self, source: &Source) -> rusqlite::Result<()> {
        self.db.execute(
            "DELETE FROM sealed WHERE source = ? AND hash = ?",
            params![source.sequence.to_be_bytes(), source.hash],
        )?;
        Ok(())
    }

    pub(super) fn seen(&self, peer: &BoxId, epoch: u64, sequence: u64) -> rusqlite::Result<bool> {
        self.db
            .query_row(
                "SELECT 1 FROM received WHERE peer = ? AND epoch = ? AND sequence = ?",
                params![peer.as_str(), epoch.to_be_bytes(), sequence.to_be_bytes()],
                |_| Ok(()),
            )
            .optional()
            .map(|v| v.is_some())
    }

    pub(super) fn received(
        &mut self,
        peer: &BoxId,
        epoch: u64,
        sequence: u64,
    ) -> rusqlite::Result<Option<u64>> {
        let tx = self.db.transaction()?;
        let high: Option<[u8; 8]> = tx
            .query_row(
                "SELECT sequence FROM receive_watermarks WHERE peer = ? AND epoch = ?",
                params![peer.as_str(), epoch.to_be_bytes()],
                |row| row.get(0),
            )
            .optional()?;
        let expected = high
            .map(u64::from_be_bytes)
            .unwrap_or_default()
            .checked_add(1);
        tx.execute(
            "INSERT INTO received VALUES (?, ?, ?, ?)",
            params![
                peer.as_str(),
                epoch.to_be_bytes(),
                sequence.to_be_bytes(),
                unix_secs()
            ],
        )?;
        // Keep the high-water mark only for gap reports, even after quiet periods
        // have aged all receipts out of the dedupe set.
        tx.execute(
            "INSERT INTO receive_watermarks VALUES (?, ?, ?)
             ON CONFLICT(peer, epoch) DO UPDATE SET sequence = excluded.sequence
             WHERE receive_watermarks.sequence < excluded.sequence",
            params![peer.as_str(), epoch.to_be_bytes(), sequence.to_be_bytes()],
        )?;
        tx.commit()?;
        Ok(expected.filter(|expected| sequence > *expected))
    }

    pub(super) fn prune(&mut self, now: i64) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "DELETE FROM received WHERE stored_at < ?",
            [now.saturating_sub(RECEIPT_RETENTION_SECS)],
        )?;
        // Every start of a sender brings a new epoch, so marks of old ones would pile up. One
        // without receipts goes when the sender has another epoch in use. A sender that was
        // only quiet keeps its mark, or its next message would be reported as a gap.
        tx.execute(
            "DELETE FROM receive_watermarks AS mark
             WHERE EXISTS (SELECT 1 FROM received WHERE peer = mark.peer)
               AND NOT EXISTS (
                   SELECT 1 FROM received WHERE peer = mark.peer AND epoch = mark.epoch
               )",
            [],
        )?;
        tx.commit()
    }

    /// The clock was set forward by `seconds`, to `now`. Receipts are pruned by their age,
    /// so those from before get the new clock's time: otherwise they would all look old at
    /// once, and a repeated message would count as new.
    pub(super) fn clock_set_forward(&self, seconds: i64, now: i64) -> rusqlite::Result<()> {
        self.db.execute(
            "UPDATE received SET stored_at = min(stored_at + ?, ?)",
            params![seconds, now],
        )?;
        Ok(())
    }

    pub(super) fn quarantine(
        &self,
        source: &Source,
        subject: &str,
        origin: Option<&BoxId>,
        reason: &str,
        blob: &[u8],
    ) -> rusqlite::Result<bool> {
        let digest: [u8; 32] = Sha256::digest(blob).into();
        let size = i64::try_from(blob.len())
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
        Ok(self.db.execute(
            "INSERT OR IGNORE INTO quarantined VALUES (?, ?, ?, ?, ?, ?, ?)",
            params![
                source.sequence.to_be_bytes(),
                source.hash,
                subject,
                origin.map(BoxId::as_str),
                reason,
                size,
                digest
            ],
        )? == 1)
    }

    pub(super) fn quarantined(&self, source: &Source) -> rusqlite::Result<bool> {
        self.db
            .query_row(
                "SELECT 1 FROM quarantined WHERE source = ? AND hash = ?",
                params![source.sequence.to_be_bytes(), source.hash],
                |_| Ok(()),
            )
            .optional()
            .map(|v| v.is_some())
    }
}

fn inbox_prefix(tx: &Transaction<'_>) -> rusqlite::Result<u64> {
    tx.query_row(
        "SELECT finished FROM inbox_prefix WHERE singleton = 1",
        [],
        |row| row.get(0).map(u64::from_be_bytes),
    )
}

/// Moves the prefix to `finished` and on through the ACKs that follow it without a gap.
/// Returns the hub cuts which that raised.
fn advance_inbox_prefix(
    tx: &Transaction<'_>,
    mut finished: u64,
    active: impl Fn(&str) -> bool,
) -> rusqlite::Result<Vec<(String, u64)>> {
    let mut advanced = std::collections::BTreeMap::new();
    {
        let mut statement =
            tx.prepare_cached("SELECT sequence, stream, cut FROM inbox_acked ORDER BY sequence")?;
        let mut pending = statement.query([])?;
        while let Some(row) = pending.next()? {
            let local = u64::from_be_bytes(row.get(0)?);
            if local > finished {
                if finished.checked_add(1) != Some(local) {
                    break;
                }
                finished = local;
            }
            let stream: String = row.get(1)?;
            if let Some(cut) = row
                .get::<_, Option<[u8; 8]>>(2)?
                .filter(|_| active(&stream))
            {
                let changed = tx.execute(
                    "INSERT INTO hub_purge_cuts VALUES (?, ?) ON CONFLICT(stream)
                     DO UPDATE SET cut = excluded.cut WHERE excluded.cut > hub_purge_cuts.cut",
                    params![stream, cut],
                )?;
                if changed != 0 {
                    advanced.insert(stream, u64::from_be_bytes(cut));
                }
            }
        }
    }
    tx.execute(
        "DELETE FROM inbox_acked WHERE sequence <= ?",
        [finished.to_be_bytes()],
    )?;
    tx.execute(
        "UPDATE inbox_prefix SET finished = ? WHERE singleton = 1",
        [finished.to_be_bytes()],
    )?;
    Ok(advanced.into_iter().collect())
}

/// Notices that somebody set the clock, by comparing it with the time since the computer
/// started.
pub(super) struct ClockWatch {
    unix: i64,
    uptime: Duration,
}

impl ClockWatch {
    pub(super) fn new(unix: i64, uptime: Duration) -> Self {
        Self { unix, uptime }
    }

    /// By how many seconds the clock was set forward since the last look. Small steps, as a
    /// time server makes them, don't count, nor does setting it back: then a receipt only
    /// stays longer.
    pub(super) fn set_forward(&mut self, unix: i64, uptime: Duration) -> Option<i64> {
        let passed = uptime.saturating_sub(self.uptime).as_secs() as i64;
        let forward = unix.saturating_sub(self.unix).saturating_sub(passed);
        *self = Self { unix, uptime };
        (forward > 60).then_some(forward)
    }
}

pub(super) fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
