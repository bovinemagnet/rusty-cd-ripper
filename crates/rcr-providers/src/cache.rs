use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use thiserror::Error;

pub const CACHE_SCHEMA_VERSION: i64 = 1;
pub const SUCCESS_TTL_DAYS: i64 = 7;
pub const ABSENCE_TTL_HOURS: i64 = 1;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("SQLite cache error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedEntryKind {
    Hit(String),
    Absence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheLookup {
    Fresh(CachedEntryKind),
    /// Entry exists but TTL expired; usable in offline mode with explicit stale marker (ADR-06).
    StaleOffline(CachedEntryKind),
    Miss,
}

/// SQLite-backed provider metadata cache (ADR-06).
/// Keyed by `(provider, request_key, schema_version)`.
/// TTL: 7 days for hits, 1 hour for absence. Never caches timeouts/5xx as absence.
pub struct ProviderCache {
    conn: Connection,
}

impl ProviderCache {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CacheError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self, CacheError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, CacheError> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS provider_cache (
                provider TEXT NOT NULL,
                request_key TEXT NOT NULL,
                schema_version INTEGER NOT NULL,
                is_absence INTEGER NOT NULL,
                payload TEXT NOT NULL,
                stored_utc TEXT NOT NULL,
                expires_utc TEXT NOT NULL,
                PRIMARY KEY (provider, request_key, schema_version)
            );",
        )?;
        Ok(Self { conn })
    }

    pub fn put_hit(
        &self,
        provider: &str,
        request_key: &str,
        payload: &str,
        now: DateTime<Utc>,
    ) -> Result<(), CacheError> {
        let expires = now + Duration::days(SUCCESS_TTL_DAYS);
        self.put_raw(provider, request_key, false, payload, now, expires)
    }

    pub fn put_absence(
        &self,
        provider: &str,
        request_key: &str,
        now: DateTime<Utc>,
    ) -> Result<(), CacheError> {
        let expires = now + Duration::hours(ABSENCE_TTL_HOURS);
        self.put_raw(provider, request_key, true, "", now, expires)
    }

    fn put_raw(
        &self,
        provider: &str,
        request_key: &str,
        is_absence: bool,
        payload: &str,
        now: DateTime<Utc>,
        expires: DateTime<Utc>,
    ) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO provider_cache
                (provider, request_key, schema_version, is_absence, payload, stored_utc, expires_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                provider,
                request_key,
                CACHE_SCHEMA_VERSION,
                if is_absence { 1i64 } else { 0i64 },
                payload,
                now.to_rfc3339(),
                expires.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn get(
        &self,
        provider: &str,
        request_key: &str,
        now: DateTime<Utc>,
        offline: bool,
    ) -> Result<CacheLookup, CacheError> {
        let row: Option<(i64, String, String)> = self
            .conn
            .query_row(
                "SELECT is_absence, payload, expires_utc
                 FROM provider_cache
                 WHERE provider = ?1 AND request_key = ?2 AND schema_version = ?3",
                params![provider, request_key, CACHE_SCHEMA_VERSION],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;

        let Some((is_absence, payload, expires_str)) = row else {
            return Ok(CacheLookup::Miss);
        };

        let kind = if is_absence != 0 {
            CachedEntryKind::Absence
        } else {
            CachedEntryKind::Hit(payload)
        };

        let expires = DateTime::parse_from_rfc3339(&expires_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

        if now < expires {
            Ok(CacheLookup::Fresh(kind))
        } else if offline {
            Ok(CacheLookup::StaleOffline(kind))
        } else {
            Ok(CacheLookup::Miss)
        }
    }

    /// Clear all cached provider metadata separately from audio and rip history (PRD §7 Privacy).
    pub fn clear_all(&self) -> Result<(), CacheError> {
        self.conn.execute("DELETE FROM provider_cache", [])?;
        Ok(())
    }
}
