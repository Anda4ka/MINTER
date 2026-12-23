//! Local market history: `minter.db` (SQLite, WAL) living **next to the
//! server binary**, never in the working directory.
//!
//! The DB is the source of truth for the MARKET page: OpenSea is consulted
//! only to fill gaps and to append live data. Everything here is plain
//! synchronous rusqlite behind a `Mutex` — writes are small batched
//! transactions, reads are indexed window queries, so contention with the
//! async runtime is negligible next to the network calls that feed it.
//!
//! Design rules (see the MARKET/OS BUY spec):
//! * raw events are stored **once**, normalized — no per-timeframe tables;
//! * deterministic `event_key` + UNIQUE index ⇒ re-running a backfill or a
//!   reconnect overlap inserts nothing new;
//! * `PRAGMA user_version` migrations — never require the user to delete
//!   `minter.db`;
//! * retention (>180 d) is pruned at startup and at most once per 24 h,
//!   never on the poll path.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;

use rusqlite::{params, Connection, OptionalExtension};

pub const SCHEMA_VERSION: i64 = 3;
/// Raw market data retention.
pub const RETENTION_DAYS: i64 = 180;
/// How far back we are willing to *backfill* from OpenSea (display window).
pub const BACKFILL_MAX_DAYS: i64 = 7;

/// A normalized market event as stored in `market_events`.
#[derive(Debug, Clone, Default)]
pub struct MarketEventRow {
    pub event_type: String,
    pub token_id: String,
    pub price: Option<f64>,
    pub currency: String,
    pub buyer: String,
    pub seller: String,
    pub maker: String,
    pub taker: String,
    pub tx_hash: String,
    pub order_hash: String,
    pub external_event_id: String,
    /// `buy` (listing-side execution), `sell` (accepted offer) or `` unknown.
    pub side: String,
    pub event_time: i64,
    pub received_at: i64,
    /// Deterministic dedupe identity as stored in the UNIQUE column. Read
    /// back with the row so payloads can carry it to the frontend (P0-3).
    pub event_key: String,
}

impl MarketEventRow {
    /// Deterministic dedupe key, best evidence first:
    /// 1. the exchange's own event id;
    /// 2. `type:tx:token` — one on-chain execution cannot repeat;
    /// 3. `type:collection:token:time:price:maker` — composite fallback.
    pub fn compute_event_key(&self, collection_key: &str) -> String {
        let t = self.event_type.as_str();
        if !self.external_event_id.is_empty() {
            return format!("id:{}", self.external_event_id);
        }
        if !self.tx_hash.is_empty() {
            // Side is DERIVED metadata (chain-aware heuristic) — it must not
            // be part of the identity, or a heuristic fix would re-insert
            // every historical sale as a "new" event.
            return format!("{t}:{}:{}", self.tx_hash, self.token_id);
        }
        let price = self
            .price
            .map(|p| format!("{p:.6}"))
            .unwrap_or_else(|| "x".into());
        format!(
            "{t}:{collection_key}:{}:{}:{price}:{}",
            self.token_id, self.event_time, self.maker
        )
    }
}

#[derive(Debug, Clone, Default)]
pub struct CollectionRecord {
    pub slug: String,
    pub chain: String,
    pub contract: String,
    pub name: String,
    pub image_url: String,
    pub symbol: String,
    pub supply: i64,
    pub royalty: f64,
    pub floor_price: Option<f64>,
    pub floor_symbol: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct FloorPointRow {
    pub timestamp: i64,
    pub price: f64,
    pub currency: String,
    pub source: String,
    pub quality: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ListingSnapshotRow {
    pub timestamp: i64,
    pub listed_count: i64,
    pub floor: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct OfferSnapshotRow {
    pub timestamp: i64,
    pub best_offer: Option<f64>,
    pub offer_count: i64,
    pub offer_volume: Option<f64>,
    pub currency: String,
}

/// One stream (`events`, `floor`, `stats`, `offers`, `listings`) of one
/// collection. `coverage_horizon` = "data is believed complete from here to
/// the last success" — the offline-gap repair reads it.
#[derive(Debug, Clone, Copy, Default)]
pub struct SyncStateRow {
    pub last_success_at: i64,
    pub coverage_horizon: i64,
    pub last_attempt_at: i64,
}

/// One hour bucket with any stored observation.
///
/// `marks` = successful-poll heartbeat buckets landing in this hour (15-min
/// granularity): a marked bucket is *verified* coverage even with zero
/// events. Floor points are deliberately NOT part of coverage: the floor
/// series is dense (one fetch spans 7 days) and would mask real event
/// holes — this must agree with the gap detector.
#[derive(Debug, Clone, Copy, Default)]
pub struct CoverageBucket {
    pub hour: i64,
    pub events: i64,
    pub marks: i64,
}

impl CoverageBucket {
    /// Covered = a stored market event or a verified-poll heartbeat mark.
    pub fn covered(&self) -> bool {
        self.events > 0 || self.marks > 0
    }
}

pub struct MarketDb {
    conn: Mutex<Connection>,
    path: PathBuf,
}

/// Where `minter.db` lives: next to the executable (like the Windows deploy
/// `E:\Bot\zaebalsa\minter-server.exe` + `minter.db`), overridable with
/// `MINTER_DB_PATH`, cwd fallback if the exe path is unknowable.
pub fn db_default_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MINTER_DB_PATH") {
        return PathBuf::from(p);
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("minter.db")
}

impl MarketDb {
    /// Open (creating if needed) and migrate. On corruption the file is
    /// *renamed* to `minter.db.corrupt-<ts>` — user history is never
    /// silently deleted — and a fresh DB is created in its place.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = match Connection::open(path) {
            Ok(c) => c,
            Err(e) => return Self::reopen_after_corrupt(path, e),
        };
        let db = Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        };
        match db.migrate() {
            Ok(()) => Ok(db),
            Err(e) => Self::reopen_after_corrupt(path, e),
        }
    }

    fn reopen_after_corrupt(path: &Path, e: rusqlite::Error) -> rusqlite::Result<Self> {
        let is_corrupt = matches!(
            &e,
            rusqlite::Error::SqliteFailure(err, _)
                if err.extended_code == rusqlite::ffi::SQLITE_CORRUPT
                    || err.extended_code == rusqlite::ffi::SQLITE_NOTADB
        );
        if !is_corrupt {
            return Err(e);
        }
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let backup = path.with_file_name(format!(
            "{}.corrupt-{ts}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("minter.db")
        ));
        eprintln!(
            "market db {} is corrupt — preserving as {} and starting fresh",
            path.display(),
            backup.display()
        );
        let _ = std::fs::rename(path, &backup);
        // WAL/SHM sidecars of the quarantined file are worthless now.
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
        let conn = Connection::open(path)?;
        let db = Self {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        };
        db.migrate()?;
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Locked connection handle — for repo-internal ad-hoc COUNT queries
    /// (the gap-repair progress check).
    pub fn conn_lock(&self) -> parking_lot::MutexGuard<'_, Connection> {
        self.conn.lock()
    }

    /// `PRAGMA user_version`-based migrations, idempotent.
    fn migrate(&self) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        // WAL lets readers and one writer coexist, but a second *writer* — the
        // operator running a second copy against the same file, or a `sqlite3`
        // shell — otherwise fails instantly with SQLITE_BUSY. Wait instead of
        // dropping the event: the daemon's writes are small batched
        // transactions, so a few seconds covers any realistic overlap.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if v < 2 {
            conn.execute_batch(SCHEMA_V2)?;
        }
        if v < 3 {
            conn.execute_batch(SCHEMA_V3)?;
        }
        if v < SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        Ok(())
    }

    // ---- collections ------------------------------------------------------

    pub fn upsert_collection(&self, c: &CollectionRecord) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO collections
               (slug, chain, contract, name, image_url, symbol, supply, royalty,
                floor_price, floor_symbol, created_at, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)
             ON CONFLICT(slug) DO UPDATE SET
               chain=excluded.chain,
               contract=excluded.contract,
               name=CASE WHEN excluded.name!='' THEN excluded.name ELSE collections.name END,
               image_url=CASE WHEN excluded.image_url!='' THEN excluded.image_url ELSE collections.image_url END,
               symbol=CASE WHEN excluded.symbol!='' THEN excluded.symbol ELSE collections.symbol END,
               supply=MAX(collections.supply, excluded.supply),
               royalty=excluded.royalty,
               floor_price=COALESCE(excluded.floor_price, collections.floor_price),
               floor_symbol=CASE WHEN excluded.floor_symbol!='' THEN excluded.floor_symbol ELSE collections.floor_symbol END,
               updated_at=excluded.updated_at",
            params![
                c.slug,
                c.chain,
                c.contract,
                c.name,
                c.image_url,
                c.symbol,
                c.supply,
                c.royalty,
                c.floor_price,
                c.floor_symbol,
                c.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Partial dashboard update: floor stats ONLY. A full upsert here used
    /// to wipe the resolved chain/contract/royalty with empty defaults
    /// (P0-1) — identity fields are never touched by this call.
    pub fn update_collection_market_stats(
        &self,
        slug: &str,
        floor_price: Option<f64>,
        floor_symbol: &str,
        updated_at: i64,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE collections SET
               floor_price = COALESCE(?2, floor_price),
               floor_symbol = CASE WHEN ?3 != '' THEN ?3 ELSE floor_symbol END,
               updated_at = ?4
             WHERE slug = ?1",
            params![slug, floor_price, floor_symbol, updated_at],
        )?;
        Ok(())
    }

    pub fn collection(&self, slug: &str) -> rusqlite::Result<Option<CollectionRecord>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT slug, chain, contract, name, image_url, symbol, supply, royalty,
                    floor_price, floor_symbol, updated_at
             FROM collections WHERE slug=?1",
            [slug],
            |r| {
                Ok(CollectionRecord {
                    slug: r.get(0)?,
                    chain: r.get(1)?,
                    contract: r.get(2)?,
                    name: r.get(3)?,
                    image_url: r.get(4)?,
                    symbol: r.get(5)?,
                    supply: r.get(6)?,
                    royalty: r.get(7)?,
                    floor_price: r.get(8)?,
                    floor_symbol: r.get(9)?,
                    updated_at: r.get(10)?,
                })
            },
        )
        .optional()
    }

    /// Slugs known to the DB, most recently touched first (recents list).
    pub fn known_slugs(&self, limit: usize) -> rusqlite::Result<Vec<String>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT slug FROM collections ORDER BY updated_at DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    // ---- market events ------------------------------------------------------

    /// Batch insert with dedupe. Returns how many rows were actually new.
    pub fn insert_events(&self, slug: &str, rows: &[MarketEventRow]) -> rusqlite::Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut inserted = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO market_events
                   (collection_key, event_type, token_id, price, currency, buyer, seller,
                    maker, taker, tx_hash, order_hash, external_event_id, side,
                    event_time, received_at, event_key)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            )?;
            for e in rows {
                inserted += stmt.execute(params![
                    slug,
                    e.event_type,
                    e.token_id,
                    e.price,
                    e.currency,
                    e.buyer,
                    e.seller,
                    e.maker,
                    e.taker,
                    e.tx_hash,
                    e.order_hash,
                    e.external_event_id,
                    e.side,
                    e.event_time,
                    e.received_at,
                    e.compute_event_key(slug),
                ])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Events of the given types in `[start, end]`, ascending, capped — the
    /// NEWEST `limit` rows survive, so a collection with more history than
    /// the cap keeps feeding the chart fresh data (P0).
    pub fn events(
        &self,
        slug: &str,
        types: &[&str],
        start: i64,
        end: i64,
        limit: usize,
    ) -> rusqlite::Result<Vec<MarketEventRow>> {
        if types.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = types.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT event_type, token_id, price, currency, buyer, seller, maker, taker,
                    tx_hash, order_hash, external_event_id, side, event_time, received_at, event_key
             FROM (
               SELECT id, event_type, token_id, price, currency, buyer, seller, maker, taker,
                      tx_hash, order_hash, external_event_id, side, event_time, received_at, event_key
               FROM market_events
               WHERE collection_key=? AND event_type IN ({placeholders})
                 AND event_time>=? AND event_time<=?
               ORDER BY event_time DESC, id DESC
               LIMIT ?
             )
             ORDER BY event_time ASC, id ASC"
        );
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(types.len() + 4);
        bind.push(Box::new(slug.to_string()));
        for t in types {
            bind.push(Box::new(t.to_string()));
        }
        bind.push(Box::new(start));
        bind.push(Box::new(end));
        bind.push(Box::new(limit as i64));
        self.query_events(&sql, bind)
    }

    /// Events strictly AFTER a cursor, ascending — the incremental path
    /// (`market_chart_data?after=`) queries past the cursor directly and
    /// never loads the capped full window to filter it afterwards.
    ///
    /// Unused since the audit-B5 rework (derived series need the full
    /// window, so `market_chart_data` reads it wholesale); kept as a tested
    /// cursor-query API for the next consumer.
    #[allow(dead_code)]
    pub fn events_after(
        &self,
        slug: &str,
        types: &[&str],
        after: i64,
        limit: usize,
    ) -> rusqlite::Result<Vec<MarketEventRow>> {
        if types.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = types.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT event_type, token_id, price, currency, buyer, seller, maker, taker,
                    tx_hash, order_hash, external_event_id, side, event_time, received_at, event_key
             FROM market_events
             WHERE collection_key=? AND event_type IN ({placeholders})
               AND event_time > ?
             ORDER BY event_time ASC, id ASC
             LIMIT ?"
        );
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(types.len() + 3);
        bind.push(Box::new(slug.to_string()));
        for t in types {
            bind.push(Box::new(t.to_string()));
        }
        bind.push(Box::new(after));
        bind.push(Box::new(limit as i64));
        self.query_events(&sql, bind)
    }

    fn query_events(
        &self,
        sql: &str,
        bind: Vec<Box<dyn rusqlite::ToSql>>,
    ) -> rusqlite::Result<Vec<MarketEventRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(bind.iter().map(|b| b.as_ref())),
            |r| {
                Ok(MarketEventRow {
                    event_type: r.get(0)?,
                    token_id: r.get(1)?,
                    price: r.get(2)?,
                    currency: r.get(3)?,
                    buyer: r.get(4)?,
                    seller: r.get(5)?,
                    maker: r.get(6)?,
                    taker: r.get(7)?,
                    tx_hash: r.get(8)?,
                    order_hash: r.get(9)?,
                    external_event_id: r.get(10)?,
                    side: r.get(11)?,
                    event_time: r.get(12)?,
                    received_at: r.get(13)?,
                    event_key: r.get(14)?,
                })
            },
        )?;
        rows.collect()
    }

    /// Newest events with a per-group quota, merged by time (newest first).
    ///
    /// The activity tape has tabs per kind; a flat "newest N of anything"
    /// tail lets a burst of offers/listings evict every sale from the
    /// payload, showing "no sales events yet" for a collection that trades
    /// constantly. Each group keeps its own budget, then the merge is
    /// newest-first with a total cap.
    pub fn recent_events_grouped(
        &self,
        slug: &str,
        groups: &[(&[&str], usize)],
        total_cap: usize,
    ) -> rusqlite::Result<Vec<MarketEventRow>> {
        let mut merged: Vec<MarketEventRow> = Vec::new();
        for (types, limit) in groups {
            if types.is_empty() || *limit == 0 {
                continue;
            }
            let placeholders = types.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let sql = format!(
                "SELECT event_type, token_id, price, currency, buyer, seller, maker, taker,
                        tx_hash, order_hash, external_event_id, side, event_time, received_at, event_key
                 FROM market_events
                 WHERE collection_key=? AND event_type IN ({placeholders})
                 ORDER BY event_time DESC, id DESC LIMIT ?"
            );
            let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::with_capacity(types.len() + 2);
            bind.push(Box::new(slug.to_string()));
            for t in *types {
                bind.push(Box::new(t.to_string()));
            }
            bind.push(Box::new(*limit as i64));
            merged.extend(self.query_events(&sql, bind)?);
        }
        merged.sort_by(|a, b| b.event_time.cmp(&a.event_time).then(b.event_key.cmp(&a.event_key)));
        merged.dedup_by(|a, b| a.event_key == b.event_key);
        merged.truncate(total_cap);
        Ok(merged)
    }

    // ---- floor points -------------------------------------------------------

    /// Deduped batch insert; returns the number of new points.
    pub fn insert_floor_points(
        &self,
        slug: &str,
        rows: &[FloorPointRow],
    ) -> rusqlite::Result<usize> {
        if rows.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut inserted = 0usize;
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO floor_points
                   (collection_key, timestamp, price, currency, source, quality)
                 VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            for p in rows {
                inserted += stmt.execute(params![
                    slug,
                    p.timestamp,
                    p.price,
                    p.currency,
                    p.source,
                    p.quality
                ])?;
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Merged floor series in `[start, end]`, ascending. Multiple sources at
    /// the same timestamp collapse to the authoritative one
    /// (`os_series` > `stats` > anything else); same-timestamp ties within a
    /// source keep the first write.
    pub fn floor_points(
        &self,
        slug: &str,
        start: i64,
        end: i64,
    ) -> rusqlite::Result<Vec<FloorPointRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT timestamp, price, currency, source, quality FROM (
               SELECT timestamp, price, currency, source, quality,
                      ROW_NUMBER() OVER (
                        PARTITION BY timestamp
                        ORDER BY CASE source WHEN 'os_series' THEN 0 WHEN 'stats' THEN 1 ELSE 2 END
                      ) AS rn
               FROM floor_points
               WHERE collection_key=?1 AND timestamp>=?2 AND timestamp<=?3
             ) WHERE rn=1 ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(params![slug, start, end], |r| {
            Ok(FloorPointRow {
                timestamp: r.get(0)?,
                price: r.get(1)?,
                currency: r.get(2)?,
                source: r.get(3)?,
                quality: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    // ---- listing / offer snapshots -------------------------------------------

    /// Write one snapshot; coarser than every poll — the caller throttles to
    /// "every 30–60 s or when the count changed".
    pub fn insert_listing_snapshot(
        &self,
        slug: &str,
        s: &ListingSnapshotRow,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO listing_snapshots (collection_key, timestamp, listed_count, floor)
             VALUES (?1,?2,?3,?4)",
            params![slug, s.timestamp, s.listed_count, s.floor],
        )?;
        Ok(())
    }

    pub fn last_listing_snapshot(
        &self,
        slug: &str,
    ) -> rusqlite::Result<Option<ListingSnapshotRow>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT timestamp, listed_count, floor FROM listing_snapshots
             WHERE collection_key=?1 ORDER BY timestamp DESC LIMIT 1",
            [slug],
            |r| {
                Ok(ListingSnapshotRow {
                    timestamp: r.get(0)?,
                    listed_count: r.get(1)?,
                    floor: r.get(2)?,
                })
            },
        )
        .optional()
    }

    pub fn listing_history(
        &self,
        slug: &str,
        start: i64,
        end: i64,
    ) -> rusqlite::Result<Vec<ListingSnapshotRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT timestamp, listed_count, floor FROM listing_snapshots
             WHERE collection_key=?1 AND timestamp>=?2 AND timestamp<=?3
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(params![slug, start, end], |r| {
            Ok(ListingSnapshotRow {
                timestamp: r.get(0)?,
                listed_count: r.get(1)?,
                floor: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn insert_offer_snapshot(&self, slug: &str, s: &OfferSnapshotRow) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO offer_snapshots
               (collection_key, timestamp, best_offer, offer_count, offer_volume, currency)
             VALUES (?1,?2,?3,?4,?5,?6)",
            params![
                slug,
                s.timestamp,
                s.best_offer,
                s.offer_count,
                s.offer_volume,
                s.currency
            ],
        )?;
        Ok(())
    }

    pub fn offer_history(
        &self,
        slug: &str,
        start: i64,
        end: i64,
    ) -> rusqlite::Result<Vec<OfferSnapshotRow>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT timestamp, best_offer, offer_count, offer_volume, currency
             FROM offer_snapshots
             WHERE collection_key=?1 AND timestamp>=?2 AND timestamp<=?3
             ORDER BY timestamp ASC",
        )?;
        let rows = stmt.query_map(params![slug, start, end], |r| {
            Ok(OfferSnapshotRow {
                timestamp: r.get(0)?,
                best_offer: r.get(1)?,
                offer_count: r.get(2)?,
                offer_volume: r.get(3)?,
                currency: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    // ---- sync state -----------------------------------------------------------

    pub fn sync_state(&self, slug: &str, stream: &str) -> rusqlite::Result<SyncStateRow> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT last_success_at, coverage_horizon, last_attempt_at FROM sync_state
             WHERE collection_key=?1 AND stream_type=?2",
            params![slug, stream],
            |r| {
                Ok(SyncStateRow {
                    last_success_at: r.get(0)?,
                    coverage_horizon: r.get(1)?,
                    last_attempt_at: r.get(2)?,
                })
            },
        )
        .optional()
        .map(|o| o.unwrap_or_default())
    }

    /// Merge semantics: success timestamps and the coverage horizon only
    /// move forward — a failed/older write can never rewind coverage.
    pub fn set_sync_state(
        &self,
        slug: &str,
        stream: &str,
        success_at: i64,
        horizon: i64,
    ) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sync_state (collection_key, stream_type, last_success_at, coverage_horizon, last_attempt_at)
             VALUES (?1,?2,?3,?4,?3)
             ON CONFLICT(collection_key, stream_type) DO UPDATE SET
               last_success_at=MAX(last_success_at, excluded.last_success_at),
               coverage_horizon=MAX(coverage_horizon, excluded.coverage_horizon),
               last_attempt_at=excluded.last_attempt_at",
            params![slug, stream, success_at, horizon],
        )?;
        Ok(())
    }

    pub fn note_sync_attempt(&self, slug: &str, stream: &str, at: i64) -> rusqlite::Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO sync_state (collection_key, stream_type, last_attempt_at)
             VALUES (?1,?2,?3)
             ON CONFLICT(collection_key, stream_type) DO UPDATE SET last_attempt_at=excluded.last_attempt_at",
            params![slug, stream, at],
        )?;
        Ok(())
    }

    // ---- coverage / retention ---------------------------------------------------

    /// Per-hour coverage buckets for `[start_hour, end_hour]` (hour-aligned
    /// unix seconds). Buckets with no row at all are returned as zeros, so
    /// the gap detector sees true holes, not missing rows.
    pub fn coverage_buckets(
        &self,
        slug: &str,
        start_hour: i64,
        end_hour: i64,
    ) -> rusqlite::Result<Vec<CoverageBucket>> {
        let hours = (end_hour - start_hour) / 3600 + 1;
        if hours <= 0 || hours > 24 * 200 {
            return Ok(Vec::new());
        }
        let mut events = vec![0i64; hours as usize];
        let mut marks = vec![0i64; hours as usize];
        let conn = self.conn.lock();
        {
            let mut stmt = conn.prepare(
                "SELECT event_time/3600, COUNT(*) FROM market_events
                 WHERE collection_key=?1 AND event_time>=?2 AND event_time<=?3
                 GROUP BY 1",
            )?;
            let rows = stmt.query_map(params![slug, start_hour, end_hour + 3599], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows.flatten() {
                let idx = row.0 - start_hour / 3600;
                if idx >= 0 && (idx as usize) < events.len() {
                    events[idx as usize] = row.1;
                }
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT bucket/3600, COUNT(*) FROM coverage_marks
                 WHERE collection_key=?1 AND bucket>=?2 AND bucket<=?3
                 GROUP BY 1",
            )?;
            let rows = stmt.query_map(params![slug, start_hour, end_hour + 3599], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows.flatten() {
                let idx = row.0 - start_hour / 3600;
                if idx >= 0 && (idx as usize) < marks.len() {
                    marks[idx as usize] = row.1;
                }
            }
        }
        // No floor_points here by design: the floor series is dense (one
        // fetch covers 7 days) and would mask real event holes — coverage
        // means market data, exactly what the gap detector repairs.
        Ok((0..hours)
            .map(|i| CoverageBucket {
                hour: start_hour + i * 3600,
                events: events[i as usize],
                marks: marks[i as usize],
            })
            .collect())
    }

    /// Fine-grained event buckets: the number of stored events per
    /// `bucket_secs`-aligned bucket in `[start, end]`. The fine coverage
    /// pass uses this so an event covers ONLY the 15-minute bucket it
    /// actually fell into — never the whole hour around it.
    pub fn event_buckets(
        &self,
        slug: &str,
        start: i64,
        end: i64,
        bucket_secs: i64,
    ) -> rusqlite::Result<Vec<i64>> {
        if bucket_secs <= 0 {
            return Ok(Vec::new());
        }
        let n = (end - start) / bucket_secs + 1;
        if n <= 0 || n > 24 * 4000 {
            return Ok(Vec::new());
        }
        let mut counts = vec![0i64; n as usize];
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT event_time/?2, COUNT(*) FROM market_events
             WHERE collection_key=?1 AND event_time>=?3 AND event_time<=?4
             GROUP BY 1",
        )?;
        let rows = stmt.query_map(params![slug, bucket_secs, start, end], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows.flatten() {
            let idx = row.0 - start / bucket_secs;
            if idx >= 0 && (idx as usize) < counts.len() {
                counts[idx as usize] = row.1;
            }
        }
        Ok(counts)
    }

    /// Persist a successful-poll coverage heartbeat: the current 15-minute
    /// bucket (P1-6). A quiet collection with zero sales still counts as
    /// covered while these marks keep landing; an offline stretch leaves a
    /// mark hole far finer than the 3-hour event heuristic could see.
    pub fn mark_coverage(&self, slug: &str, now: i64) -> rusqlite::Result<()> {
        let bucket = now - now.rem_euclid(900);
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO coverage_marks (collection_key, bucket) VALUES (?1, ?2)",
            params![slug, bucket],
        )?;
        Ok(())
    }

    /// Mark every 15-minute bucket in `[from, to]` as verified-covered.
    /// Used when a targeted backfill pages through a historical gap and the
    /// API comes back empty: a *quiet* gap is provably closed, not a hole
    /// to retry forever.
    pub fn mark_coverage_range(&self, slug: &str, from: i64, to: i64) -> rusqlite::Result<usize> {
        let start = from - from.rem_euclid(900);
        let end = to - to.rem_euclid(900);
        if end < start {
            return Ok(0);
        }
        let n = ((end - start) / 900 + 1) as usize;
        if n > 24 * 4000 {
            return Ok(0);
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut written = 0usize;
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO coverage_marks (collection_key, bucket) VALUES (?1, ?2)")?;
            for i in 0..n {
                written += stmt.execute(params![slug, start + (i as i64) * 900])?;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    /// The covered 15-minute buckets in `[from, to]` (inclusive), ascending.
    pub fn coverage_marks(&self, slug: &str, from: i64, to: i64) -> rusqlite::Result<Vec<i64>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT bucket FROM coverage_marks
             WHERE collection_key=?1 AND bucket>=?2 AND bucket<=?3
             ORDER BY bucket ASC",
        )?;
        let rows = stmt.query_map(params![slug, from, to], |r| r.get::<_, i64>(0))?;
        rows.collect()
    }

    /// Oldest TRUSTED market coverage for the slug (0 = unknown): the
    /// earlier of the oldest stored market event and the oldest verified
    /// poll-heartbeat mark. Marks matter — a 7-day-old interval that was
    /// paged and proved EMPTY is real history even with zero events in
    /// it, and the history-span metric must not under-report it. Floor
    /// and listing history stay excluded: they are dense from single
    /// fetches and would overstate coverage.
    pub fn oldest_observation(&self, slug: &str) -> rusqlite::Result<i64> {
        let conn = self.conn.lock();
        let mut best: Option<i64> = None;
        for sql in [
            "SELECT MIN(event_time) FROM market_events WHERE collection_key=?1",
            "SELECT MIN(bucket) FROM coverage_marks WHERE collection_key=?1",
        ] {
            if let Ok(Some(v)) = conn.query_row(sql, [slug], |r| r.get::<_, Option<i64>>(0)) {
                best = Some(match best {
                    Some(b) => b.min(v),
                    None => v,
                });
            }
        }
        Ok(best.unwrap_or(0))
    }

    /// Delete raw market data older than [`RETENTION_DAYS`]. Returns the
    /// total number of rows removed. Cheap enough for startup / daily runs;
    /// never called on the poll path.
    pub fn prune_retention(&self, now: i64) -> rusqlite::Result<usize> {
        let cutoff = now - RETENTION_DAYS * 86_400;
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        let mut removed = 0usize;
        for sql in [
            "DELETE FROM market_events WHERE event_time < ?1",
            "DELETE FROM floor_points WHERE timestamp < ?1",
            "DELETE FROM listing_snapshots WHERE timestamp < ?1",
            "DELETE FROM offer_snapshots WHERE timestamp < ?1",
            "DELETE FROM coverage_marks WHERE bucket < ?1",
        ] {
            removed += tx.execute(sql, params![cutoff])?;
        }
        tx.commit()?;
        Ok(removed)
    }
}

const SCHEMA_V1: &str = r#"
CREATE TABLE collections (
  slug         TEXT PRIMARY KEY,
  chain        TEXT NOT NULL DEFAULT '',
  contract     TEXT NOT NULL DEFAULT '',
  name         TEXT NOT NULL DEFAULT '',
  image_url    TEXT NOT NULL DEFAULT '',
  symbol       TEXT NOT NULL DEFAULT '',
  supply       INTEGER NOT NULL DEFAULT 0,
  royalty      REAL NOT NULL DEFAULT 0,
  floor_price  REAL,
  floor_symbol TEXT NOT NULL DEFAULT '',
  created_at   INTEGER NOT NULL,
  updated_at   INTEGER NOT NULL
);

CREATE TABLE market_events (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  collection_key    TEXT NOT NULL,
  event_type        TEXT NOT NULL,
  token_id          TEXT NOT NULL DEFAULT '',
  price             REAL,
  currency          TEXT NOT NULL DEFAULT '',
  buyer             TEXT NOT NULL DEFAULT '',
  seller            TEXT NOT NULL DEFAULT '',
  maker             TEXT NOT NULL DEFAULT '',
  taker             TEXT NOT NULL DEFAULT '',
  tx_hash           TEXT NOT NULL DEFAULT '',
  order_hash        TEXT NOT NULL DEFAULT '',
  external_event_id TEXT NOT NULL DEFAULT '',
  side              TEXT NOT NULL DEFAULT '',
  event_time        INTEGER NOT NULL,
  received_at       INTEGER NOT NULL,
  metadata_json     TEXT NOT NULL DEFAULT '',
  event_key         TEXT NOT NULL UNIQUE
);
CREATE INDEX idx_me_col_time      ON market_events(collection_key, event_time);
CREATE INDEX idx_me_col_type_time ON market_events(collection_key, event_type, event_time);

CREATE TABLE floor_points (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  collection_key TEXT NOT NULL,
  timestamp      INTEGER NOT NULL,
  price          REAL NOT NULL,
  currency       TEXT NOT NULL DEFAULT '',
  source         TEXT NOT NULL DEFAULT '',
  quality        TEXT NOT NULL DEFAULT 'raw',
  UNIQUE(collection_key, timestamp, source)
);
CREATE INDEX idx_fp_col_ts ON floor_points(collection_key, timestamp);

CREATE TABLE listing_snapshots (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  collection_key TEXT NOT NULL,
  timestamp      INTEGER NOT NULL,
  listed_count   INTEGER NOT NULL,
  floor          REAL,
  UNIQUE(collection_key, timestamp)
);
CREATE INDEX idx_ls_col_ts ON listing_snapshots(collection_key, timestamp);

CREATE TABLE offer_snapshots (
  id             INTEGER PRIMARY KEY AUTOINCREMENT,
  collection_key TEXT NOT NULL,
  timestamp      INTEGER NOT NULL,
  best_offer     REAL,
  offer_count    INTEGER NOT NULL DEFAULT 0,
  offer_volume   REAL,
  currency       TEXT NOT NULL DEFAULT '',
  UNIQUE(collection_key, timestamp)
);
CREATE INDEX idx_os_col_ts ON offer_snapshots(collection_key, timestamp);

CREATE TABLE sync_state (
  collection_key     TEXT NOT NULL,
  stream_type        TEXT NOT NULL,
  last_success_at    INTEGER NOT NULL DEFAULT 0,
  coverage_horizon   INTEGER NOT NULL DEFAULT 0,
  cursor             TEXT NOT NULL DEFAULT '',
  last_attempt_at    INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (collection_key, stream_type)
);
"#;

const SCHEMA_V2: &str = r#"
CREATE TABLE coverage_marks (
  collection_key TEXT NOT NULL,
  bucket         INTEGER NOT NULL,
  PRIMARY KEY (collection_key, bucket)
);
"#;

/// v3: purge the fake listing-count zeros written by the old
/// `listed.unwrap_or(0)` snapshot path — `None` from OpenSea was stored as a
/// real 0 and dropped the Listings pane to the axis while the header kept
/// the true count. The fake zeros land in the startup window (before the
/// first listings fetch), so a real non-zero snapshot always sits next to
/// them: only zeros with a non-zero neighbor within ±30 min are deleted.
/// A collection that is GENUINELY at 0 listings (a sweep, a fresh listing
/// drought) keeps its zero rows — there is no non-zero neighbor to prove
/// them fake. The next `Some(n)` poll re-writes current truth either way.
const SCHEMA_V3: &str = "
DELETE FROM listing_snapshots AS z
 WHERE z.listed_count = 0
   AND EXISTS (SELECT 1 FROM listing_snapshots n
                WHERE n.collection_key = z.collection_key
                  AND n.listed_count > 0
                  AND n.timestamp BETWEEN z.timestamp - 1800 AND z.timestamp + 1800);
";

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db(name: &str) -> MarketDb {
        let dir =
            std::env::temp_dir().join(format!("minter-marketdb-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        MarketDb::open(&dir.join("minter.db")).expect("open temp db")
    }

    fn ev(event_type: &str, token: &str, price: f64, at: i64) -> MarketEventRow {
        MarketEventRow {
            event_type: event_type.into(),
            token_id: token.into(),
            price: Some(price),
            currency: "ETH".into(),
            tx_hash: format!("0x{at:x}"),
            side: "buy".into(),
            event_time: at,
            received_at: at,
            ..Default::default()
        }
    }

    #[test]
    fn migrations_are_idempotent_and_versioned() {
        let db = tmp_db("migrate");
        assert_eq!(
            db.conn
                .lock()
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
        // A second process on the same file must wait for the write lock, not
        // fail instantly with SQLITE_BUSY.
        let busy: i64 = db
            .conn
            .lock()
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy, 5_000, "busy_timeout must be set on every open");
        // Re-opening the same file must not fail or bump twice.
        let path = db.path().to_path_buf();
        drop(db);
        let again = MarketDb::open(&path).unwrap();
        assert_eq!(
            again
                .conn
                .lock()
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn v3_migration_purges_fake_zero_listing_snapshots() {
        // The old `listed.unwrap_or(0)` path wrote OpenSea "not reported"
        // as a real 0 in the startup window — v3 prunes only zeros with a
        // non-zero neighbor within ±30 min. Genuinely-zero stretches (a
        // sweep, no listings for hours) have no such neighbor and survive.
        let db = tmp_db("v3zeros");
        let now = 1_700_000_000;
        // Fake startup zeros: bracketed by real counts within seconds.
        for (ts, count) in [(now - 60, 183), (now - 30, 0), (now, 0), (now + 30, 180)] {
            db.insert_listing_snapshot(
                "fooms",
                &ListingSnapshotRow {
                    timestamp: ts,
                    listed_count: count,
                    floor: None,
                },
            )
            .unwrap();
        }
        // A genuine zero stretch: no non-zero snapshot within ±30 min.
        for ts in (now + 4000..now + 4900).step_by(300) {
            db.insert_listing_snapshot(
                "swept",
                &ListingSnapshotRow {
                    timestamp: ts,
                    listed_count: 0,
                    floor: None,
                },
            )
            .unwrap();
        }
        // Simulate the migration against the live table.
        {
            let conn = db.conn.lock();
            conn.execute_batch(SCHEMA_V3).unwrap();
        }
        let hist = db.listing_history("fooms", 0, now + 100).unwrap();
        assert!(
            hist.iter().all(|s| s.listed_count > 0),
            "fake zero snapshots purged: {hist:?}"
        );
        assert_eq!(hist.len(), 2);
        let swept = db.listing_history("swept", 0, now + 5000).unwrap();
        assert_eq!(
            swept.len(),
            3,
            "genuine zero stretch untouched: {swept:?}"
        );
    }

    #[test]
    fn grouped_activity_keeps_every_kind_under_flood() {
        // Regression: a flat "newest 80 of anything" tail let 80 fresh
        // offers evict every sale — the Sales tab showed "no sales events
        // yet". Per-group quotas keep each kind represented.
        let db = tmp_db("actgroups");
        let t0 = 1_700_000_000;
        let mut rows = Vec::new();
        // 80 offers, newest.
        for i in 0..80i64 {
            rows.push(ev("offer", &format!("o{i}"), 1.0, t0 + 200 + i));
        }
        // 5 sales, buried older than ALL the offers.
        for i in 0..5i64 {
            rows.push(ev("sale", &format!("s{i}"), 2.0, t0 + 100 + i));
        }
        // 3 mints, older still.
        for i in 0..3i64 {
            rows.push(ev("mint", &format!("m{i}"), 0.0, t0 + i));
        }
        // One cancellation, newest of all.
        rows.push(ev("cancel", "c0", 0.0, t0 + 300));
        db.insert_events("fooms", &rows).unwrap();

        let got = db
            .recent_events_grouped(
                "fooms",
                &[
                    (&["sale"], 40),
                    (&["listing", "cancel"], 30),
                    (&["offer", "collection_offer", "trait_offer"], 30),
                    (&["transfer"], 15),
                    (&["mint"], 15),
                ],
                150,
            )
            .unwrap();
        assert_eq!(
            got.len(),
            39,
            "80 offers capped at 30 + 5 sales + 3 mints + 1 cancel"
        );
        assert_eq!(
            got.iter().filter(|r| r.event_type == "offer").count(),
            30,
            "offer quota"
        );
        assert_eq!(
            got.iter().filter(|r| r.event_type == "sale").count(),
            5,
            "sales survive the offer flood"
        );
        assert_eq!(got.iter().filter(|r| r.event_type == "mint").count(), 3);
        // Newest-first merge.
        assert!(got.windows(2).all(|w| w[0].event_time >= w[1].event_time));

        // Cancellations ride the listing quota: a stored "cancel" must
        // reach the tape (the listings tab renders them), never fall
        // outside every group.
        let got = db
            .recent_events_grouped("fooms", &[(&["listing", "cancel"], 30)], 150)
            .unwrap();
        assert!(
            got.iter().any(|r| r.event_type == "cancel"),
            "cancel visible: {got:?}"
        );
    }

    #[test]
    fn db_default_path_is_next_to_the_override_or_exe() {
        // Env override wins.
        // (current_exe in tests is the test binary; we only assert shape.)
        let p = db_default_path();
        assert!(p.to_string_lossy().contains("minter.db"));
    }

    #[test]
    fn events_return_the_newest_n_keeping_ascending_order() {
        // Regression (P0): the old `ORDER BY event_time ASC LIMIT n` handed
        // the Market the OLDEST n rows — fresh events vanished from the
        // chart once a collection exceeded the cap.
        let db = tmp_db("newest-n");
        let t0 = 1_700_000_000;
        let mut rows = Vec::with_capacity(3000);
        for i in 0..3000 {
            rows.push(ev("sale", &i.to_string(), 1.0, t0 + i as i64));
        }
        assert_eq!(db.insert_events("fooms", &rows).unwrap(), 3000);
        let got = db.events("fooms", &["sale"], 0, t0 + 4000, 2000).unwrap();
        assert_eq!(got.len(), 2000);
        // The NEWEST 2000 survived: #1000 … #2999, still ascending.
        assert_eq!(got[0].token_id, "1000");
        assert_eq!(got[got.len() - 1].token_id, "2999");
        assert!(got.windows(2).all(|w| w[0].event_time <= w[1].event_time));
    }

    #[test]
    fn events_after_returns_only_rows_past_the_cursor() {
        // Regression (P0-2): the incremental path must query past the cursor
        // directly — never load the capped full window and filter it.
        let db = tmp_db("after-cursor");
        let t0 = 1_700_000_000;
        let old_block_end = t0 + 3000;
        let mut rows = Vec::with_capacity(3010);
        for i in 0..3000 {
            rows.push(ev("sale", &format!("old{i}"), 1.0, t0 + i as i64));
        }
        for i in 0..10 {
            rows.push(ev(
                "sale",
                &format!("new{i}"),
                2.0,
                old_block_end + i as i64 + 1,
            ));
        }
        assert_eq!(db.insert_events("fooms", &rows).unwrap(), 3010);
        let got = db
            .events_after("fooms", &["sale"], old_block_end, 500)
            .unwrap();
        assert_eq!(got.len(), 10, "only the rows strictly after the cursor");
        assert!(got.iter().all(|r| r.token_id.starts_with("new")));
        assert_eq!(got[0].token_id, "new0");
        assert_eq!(got[9].token_id, "new9");
        assert!(got.windows(2).all(|w| w[0].event_time < w[1].event_time));
        // Contrast with the capped full query (P0-1): the newest 2000 of
        // 3010 rows include the new tail — the cursor query returns ONLY it.
        let full = db.events("fooms", &["sale"], 0, i64::MAX, 2000).unwrap();
        assert_eq!(full.len(), 2000);
        assert!(full.iter().any(|r| r.token_id == "new9"));
        assert_eq!(
            got.len(),
            10,
            "incremental is the exact tail, not the capped window"
        );
    }

    #[test]
    fn market_stats_update_preserves_identity() {
        // Regression (P0-1): the dashboard refresh used to run a full-row
        // upsert with empty defaults and wipe chain/contract/royalty.
        let db = tmp_db("identity");
        let now = 1_700_000_000;
        db.upsert_collection(&CollectionRecord {
            slug: "fooms".into(),
            chain: "robinhood".into(),
            contract: "0x123".into(),
            name: "fooms".into(),
            royalty: 5.0,
            updated_at: now,
            ..Default::default()
        })
        .unwrap();
        db.update_collection_market_stats("fooms", Some(203.0), "USDG", now + 60)
            .unwrap();
        let c = db.collection("fooms").unwrap().expect("row present");
        assert_eq!(c.chain, "robinhood", "chain must survive stats updates");
        assert_eq!(c.contract, "0x123", "contract must survive stats updates");
        assert_eq!(c.royalty, 5.0, "royalty must survive stats updates");
        assert_eq!(c.floor_price, Some(203.0));
        assert_eq!(c.floor_symbol, "USDG");
        assert_eq!(c.updated_at, now + 60);
        // A None floor keeps the previous value (no wipe on a missing stat).
        db.update_collection_market_stats("fooms", None, "", now + 120)
            .unwrap();
        let c = db.collection("fooms").unwrap().unwrap();
        assert_eq!(c.floor_price, Some(203.0));
        assert_eq!(c.floor_symbol, "USDG");
    }

    #[test]
    fn coverage_marks_roundtrip_and_prune() {
        let db = tmp_db("marks");
        let t0 = 1_700_000_000 - 1_700_000_000 % 900;
        // Same bucket twice → one mark (heartbeat dedupe).
        db.mark_coverage("fooms", t0).unwrap();
        db.mark_coverage("fooms", t0 + 60).unwrap();
        // Next bucket.
        db.mark_coverage("fooms", t0 + 900).unwrap();
        let marks = db.coverage_marks("fooms", t0, t0 + 1800).unwrap();
        assert_eq!(marks, vec![t0, t0 + 900]);
        // Pruned with the retention cutoff.
        let removed = db.prune_retention(t0 + 181 * 86_400).unwrap();
        assert!(removed >= 2);
        assert!(db
            .coverage_marks("fooms", t0, t0 + 1800)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn duplicate_events_are_ignored_not_doubled() {
        let db = tmp_db("dedupe-events");
        let now = 1_700_000_000;
        let rows = vec![ev("sale", "1", 1.0, now), ev("sale", "2", 2.0, now + 10)];
        assert_eq!(db.insert_events("fooms", &rows).unwrap(), 2);
        // Exact same batch again — nothing new.
        assert_eq!(db.insert_events("fooms", &rows).unwrap(), 0);
        // Overlapping backfill with one new event.
        let mut again = rows.clone();
        again.push(ev("sale", "3", 3.0, now + 20));
        assert_eq!(db.insert_events("fooms", &again).unwrap(), 1);
        let all = db.events("fooms", &["sale"], 0, now + 100, 100).unwrap();
        assert_eq!(all.len(), 3);
        assert!(all.windows(2).all(|w| w[0].event_time <= w[1].event_time));
    }

    #[test]
    fn event_key_prefers_external_id_then_tx() {
        let mut a = ev("sale", "1", 1.0, 100);
        a.external_event_id = "abc".into();
        assert_eq!(a.compute_event_key("fooms"), "id:abc");
        let b = ev("sale", "1", 1.0, 100);
        assert!(b.compute_event_key("fooms").starts_with("sale:0x64"));
        // Fallback key is deterministic and price-sensitive.
        let mut c = ev("listing", "7", 5.0, 200);
        c.tx_hash = String::new();
        let mut d = c.clone();
        d.price = Some(6.0);
        assert_eq!(c.compute_event_key("fooms"), c.compute_event_key("fooms"));
        assert_ne!(c.compute_event_key("fooms"), d.compute_event_key("fooms"));
    }

    #[test]
    fn floor_points_dedupe_per_source_and_merge_prefers_authority() {
        let db = tmp_db("floor");
        db.insert_floor_points(
            "fooms",
            &[
                FloorPointRow {
                    timestamp: 1000,
                    price: 1.0,
                    source: "stats".into(),
                    ..Default::default()
                },
                FloorPointRow {
                    timestamp: 1000,
                    price: 0.9,
                    source: "stats".into(),
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        db.insert_floor_points(
            "fooms",
            &[FloorPointRow {
                timestamp: 1000,
                price: 1.1,
                source: "os_series".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        let pts = db.floor_points("fooms", 0, 2000).unwrap();
        assert_eq!(pts.len(), 1, "same-second stats point deduped");
        assert_eq!(pts[0].price, 1.1, "os_series wins over stats");
        assert_eq!(pts[0].source, "os_series");
    }

    #[test]
    fn retention_prunes_only_older_than_180d() {
        let db = tmp_db("retention");
        let now = 1_700_000_000;
        let day = 86_400;
        let rows = vec![
            ev("sale", "1", 1.0, now - 181 * day),
            ev("sale", "2", 1.0, now - 180 * day),
            ev("sale", "3", 1.0, now - 179 * day),
            ev("sale", "4", 1.0, now),
        ];
        db.insert_events("fooms", &rows).unwrap();
        db.insert_floor_points(
            "fooms",
            &[
                FloorPointRow {
                    timestamp: now - 200 * day,
                    price: 1.0,
                    ..Default::default()
                },
                FloorPointRow {
                    timestamp: now,
                    price: 2.0,
                    ..Default::default()
                },
            ],
        )
        .unwrap();
        let removed = db.prune_retention(now).unwrap();
        assert_eq!(removed, 2, "one event + one floor point");
        let left = db.events("fooms", &["sale"], 0, now + 100, 100).unwrap();
        assert_eq!(left.len(), 3);
        assert!(left.iter().all(|e| e.event_time >= now - 180 * day));
        assert_eq!(db.floor_points("fooms", 0, now + 1).unwrap().len(), 1);
    }

    #[test]
    fn coverage_buckets_report_true_holes() {
        let db = tmp_db("coverage");
        let h0 = 1_700_000_000 - 1_700_000_000 % 3600;
        // Events in hours 0 and 3 only.
        db.insert_events(
            "fooms",
            &[
                ev("sale", "1", 1.0, h0 + 60),
                ev("sale", "2", 1.0, h0 + 3 * 3600 + 60),
            ],
        )
        .unwrap();
        let buckets = db.coverage_buckets("fooms", h0, h0 + 3 * 3600).unwrap();
        assert_eq!(buckets.len(), 4);
        assert!(buckets[0].covered());
        assert!(!buckets[1].covered());
        assert!(!buckets[2].covered());
        assert!(buckets[3].covered());
        assert_eq!(db.oldest_observation("fooms").unwrap(), h0 + 60);
    }

    #[test]
    fn oldest_observation_counts_verified_empty_coverage() {
        // A quiet week that was polled and proved EMPTY is real history:
        // the history-span start is the oldest MARK, not the oldest
        // (absent) event. Acceptance: marks spanning 7 days, zero events
        // → the span must qualify as 7d, not under-report to zero.
        let db = tmp_db("oldestmark");
        let now = 1_700_000_000;
        // Marks land 900-aligned (mark_coverage buckets down).
        let week_ago: i64 = now - 7 * 86_400;
        let week_ago = week_ago - week_ago.rem_euclid(900);
        // One recent event, far newer than the marks.
        db.insert_events("fooms", &[ev("sale", "1", 1.0, now - 3600)])
            .unwrap();
        // Sparse marks (MIN is what matters): a full week old.
        for t in [week_ago, week_ago + 900, now - 900] {
            db.mark_coverage("fooms", t).unwrap();
        }
        assert_eq!(db.oldest_observation("fooms").unwrap(), week_ago);
        // Marks only, no events at all: still real covered history.
        db.mark_coverage("quiet", week_ago + 3600).unwrap();
        assert_eq!(db.oldest_observation("quiet").unwrap(), week_ago + 3600);
        // Nothing at all: unknown.
        assert_eq!(db.oldest_observation("empty").unwrap(), 0);
    }

    #[test]
    fn sync_state_never_rewinds() {
        let db = tmp_db("sync");
        db.set_sync_state("fooms", "events", 100, 90).unwrap();
        db.set_sync_state("fooms", "events", 50, 40).unwrap();
        let s = db.sync_state("fooms", "events").unwrap();
        assert_eq!(s.last_success_at, 100);
        assert_eq!(s.coverage_horizon, 90);
        db.note_sync_attempt("fooms", "events", 120).unwrap();
        let s = db.sync_state("fooms", "events").unwrap();
        assert_eq!(s.last_attempt_at, 120);
        assert_eq!(s.last_success_at, 100, "attempt is not a success");
    }

    #[test]
    fn listing_snapshots_ignore_duplicate_timestamps() {
        let db = tmp_db("listings");
        let s = ListingSnapshotRow {
            timestamp: 1000,
            listed_count: 42,
            floor: Some(1.5),
        };
        db.insert_listing_snapshot("fooms", &s).unwrap();
        db.insert_listing_snapshot("fooms", &s).unwrap();
        let hist = db.listing_history("fooms", 0, 2000).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].listed_count, 42);
        assert_eq!(
            db.last_listing_snapshot("fooms")
                .unwrap()
                .unwrap()
                .listed_count,
            42
        );
    }

    #[test]
    fn corrupt_db_is_quarantined_not_deleted() {
        let dir =
            std::env::temp_dir().join(format!("minter-marketdb-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("minter.db");
        std::fs::write(&path, b"this is definitely not a sqlite file").unwrap();
        let db = MarketDb::open(&path).expect("reopen fresh after quarantine");
        // The junk file was preserved under a .corrupt-* name.
        let mut found = false;
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("minter.db.corrupt-") {
                found = true;
            }
        }
        assert!(found, "corrupt file preserved");
        // And the fresh DB works.
        db.insert_events("fooms", &[ev("sale", "1", 1.0, 10)])
            .unwrap();
        assert_eq!(db.events("fooms", &["sale"], 0, 100, 10).unwrap().len(), 1);
    }
}
