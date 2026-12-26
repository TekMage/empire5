// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 1986-2021, Dave Pare, Jeff Bailey, Thomas Ruschak,
//               Ken Stevens, Steve McClure, Markus Armbruster
// Copyright (C) 2024-2026, Dave Nye
//
// Empire is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.
//
// Ported from: include/file.h, src/lib/common/file.c
// Known contributors to the original:
//    Dave Pare, 1989
//    Steve McClure, 2000
//    Markus Armbruster, 2005-2014

// Database layer for Empire 5.
// Wraps sqlx SQLite with typed accessors for each game-object table.

use sqlx::{SqlitePool, sqlite::SqliteConnectOptions};
use std::path::Path;
use std::str::FromStr;
use thiserror::Error;
use tracing::info;

mod cargo;
pub mod nations;
pub mod sectors;
pub mod ships;
pub mod planes;
pub mod land_units;
pub mod nukes;
pub mod relations;
pub mod scan;
pub mod xdump;
pub mod xundump;
pub mod trades;
pub mod loans;
pub mod telegrams;
pub mod news;
pub mod bmap;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("record not found: {0}")]
    NotFound(String),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    /// A save from a copy older than the database: someone else changed
    /// the record after this copy was read.  ref: new_seqno() in file.c
    #[error("{table} #{uid} has changed (copy at version {have}, database at {current})")]
    Stale { table: &'static str, uid: i64, have: u32, current: String },
}

// ── Record versions (stale-write detection) ──────────────────────────────────

static STRICT_WRITES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// true: a stale save is refused with `DbError::Stale`.  false: it is
/// logged and written anyway (the old last-writer-wins behaviour).
pub fn set_strict_writes(on: bool) {
    STRICT_WRITES.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn strict_writes() -> bool {
    STRICT_WRITES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Current stored version of a record, or None if it doesn't exist.
pub async fn current_seqno(db: &Db, table: &'static str, uid: i64) -> DbResult<Option<u32>> {
    let sql = format!("SELECT seqno FROM {table} WHERE uid = ?");
    let v: Option<i64> = sqlx::query_scalar(&sql).bind(uid).fetch_optional(db.pool()).await?;
    Ok(v.map(|v| v as u32))
}

/// Check that a copy read at version `have` is still current, and return
/// the version the save should store.  A record built from scratch
/// (`have == 0`, e.g. a newly built ship reusing a uid) may always be
/// saved.  A record that was deleted after the copy was read counts as
/// changed, so a stale copy of a sunk ship isn't brought back.
pub(crate) async fn next_seqno(db: &Db, table: &'static str, uid: i64, have: u32) -> DbResult<u32> {
    let cur = current_seqno(db, table, uid).await?;
    let ok = have == 0 || cur == Some(have);
    if !ok {
        let current = cur.map_or_else(|| "deleted".to_string(), |c| c.to_string());
        tracing::warn!(table, uid, have, current = %current, strict = strict_writes(), "stale write");
        if strict_writes() {
            return Err(DbError::Stale { table, uid, have, current });
        }
    }
    Ok(cur.unwrap_or(0).max(have) + 1)
}

pub type DbResult<T> = Result<T, DbError>;

/// Shared database handle passed to all subsystems.
#[derive(Clone, Debug)]
pub struct Db {
    pub(crate) pool: SqlitePool,
}

impl Db {
    /// Open (or create) the SQLite database at `path`, run migrations.
    pub async fn open(path: &Path) -> DbResult<Self> {
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let opts = SqliteConnectOptions::from_str(&url)?
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
            .foreign_keys(true);

        let pool = SqlitePool::connect_with(opts).await?;

        info!("Running database migrations");
        Self::migrate(&pool).await?;

        Ok(Db { pool })
    }

    /// Run embedded SQL migrations in version order.
    async fn migrate(pool: &SqlitePool) -> DbResult<()> {
        // 001: always idempotent (CREATE TABLE IF NOT EXISTS)
        sqlx::raw_sql(include_str!("migrations/001_initial.sql"))
            .execute(pool).await?;

        // Subsequent migrations guarded by schema_version
        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 2 {
            sqlx::raw_sql(include_str!("migrations/002_passwords.sql"))
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 3 {
            sqlx::raw_sql(include_str!("migrations/003_che_fields.sql"))
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 4 {
            sqlx::raw_sql(include_str!("migrations/004_thresholds_and_relations.sql"))
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 5 {
            sqlx::raw_sql(include_str!("migrations/005_trade_loans.sql"))
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 6 {
            // Multi-statement DDL migrations are unreliable with raw_sql in sqlx SQLite.
            // Execute each ALTER TABLE individually, then bump the version.
            let stmts = [
                "ALTER TABLE telegrams ADD COLUMN tel_type INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE nations   ADD COLUMN ann_cnt       INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE nations   ADD COLUMN last_ann_read INTEGER NOT NULL DEFAULT 0",
            ];
            for stmt in &stmts {
                // Ignore "duplicate column" errors from idempotent re-runs.
                let _ = sqlx::raw_sql(stmt).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (6)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 7 {
            let stmts = [
                // Create news table (single statement — multi-stmt raw_sql is unreliable in SQLite)
                "CREATE TABLE IF NOT EXISTS news (\
                    id      INTEGER PRIMARY KEY AUTOINCREMENT,\
                    actor   INTEGER NOT NULL,\
                    verb    INTEGER NOT NULL,\
                    victim  INTEGER NOT NULL DEFAULT 0,\
                    times   INTEGER NOT NULL DEFAULT 1,\
                    when_ts INTEGER NOT NULL\
                )",
                "CREATE INDEX IF NOT EXISTS news_when ON news(when_ts)",
                "ALTER TABLE nations ADD COLUMN news_time INTEGER NOT NULL DEFAULT 0",
            ];
            for stmt in &stmts {
                let _ = sqlx::raw_sql(stmt).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (7)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 8 {
            // Migration 007 was initially deployed with wrong column names (uid/item/happened_at).
            // Drop and recreate with the correct schema.
            let stmts = [
                "DROP TABLE IF EXISTS news",
                "CREATE TABLE news (\
                    id      INTEGER PRIMARY KEY AUTOINCREMENT,\
                    actor   INTEGER NOT NULL,\
                    verb    INTEGER NOT NULL,\
                    victim  INTEGER NOT NULL DEFAULT 0,\
                    times   INTEGER NOT NULL DEFAULT 1,\
                    when_ts INTEGER NOT NULL\
                )",
                "CREATE INDEX IF NOT EXISTS news_when ON news(when_ts)",
            ];
            for stmt in &stmts {
                let _ = sqlx::raw_sql(stmt).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (8)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 9 {
            // Add per-nation fog-of-war map (bmap BLOB).
            // Empty blob = all unseen; updated by radar sweeps.
            let _ = sqlx::raw_sql(
                "ALTER TABLE nations ADD COLUMN bmap BLOB NOT NULL DEFAULT X''"
            ).execute(pool).await;
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (9)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 10 {
            // Sector infrastructure: road / rail / defense, the three values
            // `improve` raises.  See migrations/010_infrastructure.sql.
            for stmt in &[
                "ALTER TABLE sectors ADD COLUMN road    INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE sectors ADD COLUMN rail    INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE sectors ADD COLUMN defense INTEGER NOT NULL DEFAULT 0",
            ] {
                // Ignore "duplicate column" errors from idempotent re-runs.
                let _ = sqlx::raw_sql(stmt).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (10)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 11 {
            // Bureaucratic Time Units (nat_btu) and the time they were last
            // granted.  Existing nations start full, as 4.4.1's new.c does.
            for stmt in &[
                "ALTER TABLE nations ADD COLUMN btu      INTEGER NOT NULL DEFAULT 640",
                "ALTER TABLE nations ADD COLUMN btu_tick INTEGER NOT NULL DEFAULT 0",
            ] {
                // Ignore "duplicate column" errors from idempotent re-runs.
                let _ = sqlx::raw_sql(stmt).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (11)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 12 {
            // Seconds played today (nat_timeused), shown in the prompt and
            // limited by m_m_p_d.
            let _ = sqlx::raw_sql(
                "ALTER TABLE nations ADD COLUMN timeused INTEGER NOT NULL DEFAULT 0"
            ).execute(pool).await;
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (12)")
                .execute(pool).await?;
        }

        let version: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(version), 1) FROM schema_version")
                .fetch_one(pool).await?;

        if version < 13 {
            // Record versions for stale-write detection.  See seqno.rs in
            // empire-types and next_seqno() above.
            for t in ["sectors", "ships", "planes", "land_units"] {
                let _ = sqlx::raw_sql(&format!(
                    "ALTER TABLE {t} ADD COLUMN seqno INTEGER NOT NULL DEFAULT 1"
                )).execute(pool).await;
            }
            sqlx::query("INSERT OR IGNORE INTO schema_version(version) VALUES (13)")
                .execute(pool).await?;
        }

        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}

#[cfg(test)]
pub(crate) async fn test_db() -> Db {
    let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
    // Run the production migration path.  This used to be a hand-maintained
    // copy of every migration, which meant tests could pass against a schema
    // the server would never actually produce (and every new migration had to
    // be written twice).
    Db::migrate(&pool).await.unwrap();
    Db { pool }
}
