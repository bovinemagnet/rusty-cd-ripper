use chrono::{DateTime, Utc};
use rcr_core::{
    DriveProfile, ExtractionMode, ExtractionResult, JobPhase, ProblemRange, TrackNumber,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const JOURNAL_SCHEMA_VERSION: i32 = 3;

#[derive(Debug, Error)]
pub enum JournalError {
    #[error("SQLite journal error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "journal schema version {found} is newer than supported version {supported} (downgrade rejected)"
    )]
    DowngradeRejected { found: i32, supported: i32 },
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRecord {
    pub job_id: String,
    pub created_utc: DateTime<Utc>,
    pub updated_utc: DateTime<Utc>,
    pub drive_id: String,
    pub drive_profile_json: String,
    pub toc_fingerprint: String,
    pub musicbrainz_disc_id: String,
    pub mode: ExtractionMode,
    pub phase: JobPhase,
    pub archive_dir: String,
    pub manifest_path: Option<String>,
    pub complete: bool,
    pub complete_lossless_archive: bool,
    pub pcm_anchor_sha256: Option<String>,
    #[serde(default)]
    pub settings_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackRunRecord {
    pub job_id: String,
    pub track_number: TrackNumber,
    pub cycle: u32,
    pub phase: JobPhase,
    pub result: Option<ExtractionResult>,
    pub pcm_sha256: Option<String>,
    pub frames: u64,
    pub retries: u32,
    #[serde(default)]
    pub min_independent_reads: u32,
    #[serde(default)]
    pub peak_sample: Option<u16>,
    #[serde(default)]
    pub ar_v1_hex: Option<String>,
    #[serde(default)]
    pub ar_v2_hex: Option<String>,
    #[serde(default)]
    pub test_and_copy_match: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactIntentRecord {
    pub job_id: String,
    pub track_number: TrackNumber,
    pub codec: String,
    #[serde(default = "default_root_kind")]
    pub root_kind: String,
    pub relative_path: String,
    pub expected_file_sha256: String,
    pub expected_pcm_sha256: Option<String>,
    pub byte_length: u64,
    pub committed: bool,
}

fn default_root_kind() -> String {
    "archive".into()
}

/// Versioned single-writer SQLite journal with transactional migration and downgrade protection (ADR-08).
pub struct Journal {
    conn: Connection,
}

impl Journal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, JournalError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        let current_mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !current_mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Self::migrate(conn, Some(path))
    }

    pub fn open_in_memory() -> Result<Self, JournalError> {
        let conn = Connection::open_in_memory()?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Self::migrate(conn, None)
    }

    fn migrate(mut conn: Connection, db_path: Option<&Path>) -> Result<Self, JournalError> {
        let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > JOURNAL_SCHEMA_VERSION {
            return Err(JournalError::DowngradeRejected {
                found: version,
                supported: JOURNAL_SCHEMA_VERSION,
            });
        }

        if version < JOURNAL_SCHEMA_VERSION {
            // Backup existing DB file before transactional migration (ADR-08)
            if version > 0
                && let Some(p) = db_path
                && p.exists()
            {
                let mut bak = p.with_extension(format!("sqlite.v{version}.bak"));
                if bak.exists() {
                    bak =
                        p.with_extension(format!("sqlite.v{version}.{}.bak", uuid::Uuid::new_v4()));
                }
                // Include committed WAL pages; copying only the main file can lose jobs.
                conn.execute("VACUUM INTO ?1", params![bak.to_string_lossy()])?;
            }

            let tx = conn.transaction()?;
            if version == 0 {
                tx.execute_batch(
                    "CREATE TABLE IF NOT EXISTS drive_profiles (
                        profile_key TEXT PRIMARY KEY,
                        profile_json TEXT NOT NULL,
                        updated_utc TEXT NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS jobs (
                        job_id TEXT PRIMARY KEY,
                        created_utc TEXT NOT NULL,
                        updated_utc TEXT NOT NULL,
                        drive_id TEXT NOT NULL,
                        drive_profile_json TEXT NOT NULL,
                        toc_fingerprint TEXT NOT NULL,
                        musicbrainz_disc_id TEXT NOT NULL,
                        mode TEXT NOT NULL,
                        phase TEXT NOT NULL,
                        archive_dir TEXT NOT NULL,
                        manifest_path TEXT,
                        complete INTEGER NOT NULL DEFAULT 0,
                        complete_lossless_archive INTEGER NOT NULL DEFAULT 0,
                        pcm_anchor_sha256 TEXT
                    );
                    CREATE TABLE IF NOT EXISTS track_runs (
                        job_id TEXT NOT NULL,
                        track_number INTEGER NOT NULL,
                        cycle INTEGER NOT NULL,
                        phase TEXT NOT NULL,
                        result TEXT,
                        pcm_sha256 TEXT,
                        frames INTEGER NOT NULL DEFAULT 0,
                        retries INTEGER NOT NULL DEFAULT 0,
                        min_independent_reads INTEGER NOT NULL DEFAULT 0,
                        peak_sample INTEGER,
                        ar_v1_hex TEXT,
                        ar_v2_hex TEXT,
                        test_and_copy_match INTEGER,
                        PRIMARY KEY (job_id, track_number, cycle),
                        FOREIGN KEY (job_id) REFERENCES jobs(job_id) ON DELETE CASCADE
                    );
                    CREATE TABLE IF NOT EXISTS evidence_ranges (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        job_id TEXT NOT NULL,
                        track_number INTEGER NOT NULL,
                        range_json TEXT NOT NULL,
                        FOREIGN KEY (job_id) REFERENCES jobs(job_id) ON DELETE CASCADE
                    );
                    CREATE TABLE IF NOT EXISTS artifacts (
                        job_id TEXT NOT NULL,
                        track_number INTEGER NOT NULL,
                        codec TEXT NOT NULL,
                        root_kind TEXT NOT NULL DEFAULT 'archive',
                        relative_path TEXT NOT NULL,
                        expected_file_sha256 TEXT NOT NULL,
                        expected_pcm_sha256 TEXT,
                        byte_length INTEGER NOT NULL,
                        committed INTEGER NOT NULL DEFAULT 0,
                        PRIMARY KEY (job_id, track_number, codec),
                        FOREIGN KEY (job_id) REFERENCES jobs(job_id) ON DELETE CASCADE
                    );
                    CREATE TABLE IF NOT EXISTS events (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        job_id TEXT NOT NULL,
                        seq INTEGER NOT NULL,
                        event_json TEXT NOT NULL,
                        FOREIGN KEY (job_id) REFERENCES jobs(job_id) ON DELETE CASCADE
                    );
                    PRAGMA user_version = 2;",
                )?;
            } else if version == 1 {
                tx.execute_batch(
                    "ALTER TABLE track_runs ADD COLUMN min_independent_reads INTEGER NOT NULL DEFAULT 0;
                     ALTER TABLE track_runs ADD COLUMN peak_sample INTEGER;
                     ALTER TABLE track_runs ADD COLUMN ar_v1_hex TEXT;
                     ALTER TABLE track_runs ADD COLUMN ar_v2_hex TEXT;
                     ALTER TABLE track_runs ADD COLUMN test_and_copy_match INTEGER;
                     ALTER TABLE artifacts ADD COLUMN root_kind TEXT NOT NULL DEFAULT 'archive';
                     PRAGMA user_version = 2;",
                )?;
            }
            tx.execute_batch(
                "ALTER TABLE jobs ADD COLUMN settings_json TEXT;
                 CREATE TABLE disc_metadata (
                     toc_fingerprint TEXT PRIMARY KEY,
                     metadata_json TEXT NOT NULL,
                     baseline_json TEXT NOT NULL
                 );
                 PRAGMA user_version = 3;",
            )?;
            tx.commit()?;
        }

        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<i32, JournalError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    pub fn upsert_drive_profile(&self, profile: &DriveProfile) -> Result<(), JournalError> {
        let key = profile.key.canonical_id();
        let json = serde_json::to_string(profile)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO drive_profiles (profile_key, profile_json, updated_utc)
             VALUES (?1, ?2, ?3)",
            params![key, json, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn get_drive_profile(
        &self,
        profile_key: &str,
    ) -> Result<Option<DriveProfile>, JournalError> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT profile_json FROM drive_profiles WHERE profile_key = ?1",
                params![profile_key],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn save_disc_metadata(
        &self,
        fingerprint: &str,
        metadata: &rcr_core::AlbumMetadata,
        baseline: &rcr_core::AlbumMetadata,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO disc_metadata (toc_fingerprint, metadata_json, baseline_json) VALUES (?1, ?2, ?3)",
            params![fingerprint, serde_json::to_string(metadata)?, serde_json::to_string(baseline)?],
        )?;
        Ok(())
    }

    pub fn load_disc_metadata(
        &self,
        fingerprint: &str,
    ) -> Result<Option<(rcr_core::AlbumMetadata, rcr_core::AlbumMetadata)>, JournalError> {
        let row: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT metadata_json, baseline_json FROM disc_metadata WHERE toc_fingerprint = ?1",
                params![fingerprint],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(metadata, baseline)| {
            Ok((
                serde_json::from_str(&metadata)?,
                serde_json::from_str(&baseline)?,
            ))
        })
        .transpose()
    }

    pub fn create_job(&self, rec: &JobRecord) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO jobs (
                job_id, created_utc, updated_utc, drive_id, drive_profile_json,
                toc_fingerprint, musicbrainz_disc_id, mode, phase, archive_dir,
                manifest_path, complete, complete_lossless_archive, pcm_anchor_sha256, settings_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                rec.job_id,
                rec.created_utc.to_rfc3339(),
                rec.updated_utc.to_rfc3339(),
                rec.drive_id,
                rec.drive_profile_json,
                rec.toc_fingerprint,
                rec.musicbrainz_disc_id,
                serde_json::to_string(&rec.mode)?,
                serde_json::to_string(&rec.phase)?,
                rec.archive_dir,
                rec.manifest_path,
                if rec.complete { 1i64 } else { 0i64 },
                if rec.complete_lossless_archive {
                    1i64
                } else {
                    0i64
                },
                rec.pcm_anchor_sha256,
                rec.settings_json,
            ],
        )?;
        Ok(())
    }

    pub fn update_job_status(
        &self,
        job_id: &str,
        phase: JobPhase,
        manifest_path: Option<&str>,
        complete: bool,
        complete_lossless_archive: bool,
        pcm_anchor_sha256: Option<&str>,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "UPDATE jobs
             SET updated_utc = ?1, phase = ?2, manifest_path = COALESCE(?3, manifest_path),
                 complete = ?4, complete_lossless_archive = ?5,
                 pcm_anchor_sha256 = COALESCE(?6, pcm_anchor_sha256)
             WHERE job_id = ?7",
            params![
                Utc::now().to_rfc3339(),
                serde_json::to_string(&phase)?,
                manifest_path,
                if complete { 1i64 } else { 0i64 },
                if complete_lossless_archive {
                    1i64
                } else {
                    0i64
                },
                pcm_anchor_sha256,
                job_id,
            ],
        )?;
        Ok(())
    }

    pub fn get_job(&self, job_id: &str) -> Result<Option<JobRecord>, JournalError> {
        let row = self
            .conn
            .query_row(
                "SELECT job_id, created_utc, updated_utc, drive_id, drive_profile_json,
                        toc_fingerprint, musicbrainz_disc_id, mode, phase, archive_dir,
                        manifest_path, complete, complete_lossless_archive, pcm_anchor_sha256, settings_json
                 FROM jobs WHERE job_id = ?1",
                params![job_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, Option<String>>(10)?,
                        r.get::<_, i64>(11)?,
                        r.get::<_, i64>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            job_id,
            created,
            updated,
            drive_id,
            drive_profile_json,
            toc_fingerprint,
            mb_id,
            mode_s,
            phase_s,
            archive_dir,
            manifest_path,
            complete,
            complete_lossless,
            anchor,
            settings_json,
        )) = row
        else {
            return Ok(None);
        };

        Ok(Some(JobRecord {
            job_id,
            created_utc: DateTime::parse_from_rfc3339(&created)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            updated_utc: DateTime::parse_from_rfc3339(&updated)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now()),
            drive_id,
            drive_profile_json,
            toc_fingerprint,
            musicbrainz_disc_id: mb_id,
            mode: serde_json::from_str(&mode_s)?,
            phase: serde_json::from_str(&phase_s)?,
            archive_dir,
            manifest_path,
            complete: complete != 0,
            complete_lossless_archive: complete_lossless != 0,
            pcm_anchor_sha256: anchor,
            settings_json,
        }))
    }

    pub fn list_jobs(&self) -> Result<Vec<JobRecord>, JournalError> {
        let mut stmt = self
            .conn
            .prepare("SELECT job_id FROM jobs ORDER BY created_utc DESC")?;
        let ids: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(j) = self.get_job(&id)? {
                out.push(j);
            }
        }
        Ok(out)
    }

    pub fn upsert_track_run(&self, run: &TrackRunRecord) -> Result<(), JournalError> {
        let result_s = run.result.map(|r| serde_json::to_string(&r)).transpose()?;
        let tc_int = run.test_and_copy_match.map(|b| if b { 1i64 } else { 0i64 });
        self.conn.execute(
            "INSERT OR REPLACE INTO track_runs
                (job_id, track_number, cycle, phase, result, pcm_sha256, frames, retries,
                 min_independent_reads, peak_sample, ar_v1_hex, ar_v2_hex, test_and_copy_match)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                run.job_id,
                run.track_number.get() as i64,
                run.cycle as i64,
                serde_json::to_string(&run.phase)?,
                result_s,
                run.pcm_sha256,
                run.frames as i64,
                run.retries as i64,
                run.min_independent_reads as i64,
                run.peak_sample.map(|p| p as i64),
                run.ar_v1_hex,
                run.ar_v2_hex,
                tc_int,
            ],
        )?;
        Ok(())
    }

    pub fn get_track_runs(&self, job_id: &str) -> Result<Vec<TrackRunRecord>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT track_number, cycle, phase, result, pcm_sha256, frames, retries,
                    min_independent_reads, peak_sample, ar_v1_hex, ar_v2_hex, test_and_copy_match
             FROM track_runs WHERE job_id = ?1 ORDER BY track_number ASC, cycle ASC",
        )?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, Option<i64>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<i64>>(11)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut out = Vec::with_capacity(rows.len());
        for (tn, cyc, phase_s, res_s, sha, frames, retries, min_indep, peak, ar_v1, ar_v2, tc) in
            rows
        {
            out.push(TrackRunRecord {
                job_id: job_id.to_string(),
                track_number: TrackNumber::new(tn as u8).unwrap(),
                cycle: cyc as u32,
                phase: serde_json::from_str(&phase_s)?,
                result: res_s.map(|s| serde_json::from_str(&s)).transpose()?,
                pcm_sha256: sha,
                frames: frames as u64,
                retries: retries as u32,
                min_independent_reads: min_indep as u32,
                peak_sample: peak.map(|p| p as u16),
                ar_v1_hex: ar_v1,
                ar_v2_hex: ar_v2,
                test_and_copy_match: tc.map(|v| v != 0),
            });
        }
        Ok(out)
    }

    pub fn record_evidence_ranges(
        &self,
        job_id: &str,
        track_number: TrackNumber,
        ranges: &[ProblemRange],
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "DELETE FROM evidence_ranges WHERE job_id = ?1 AND track_number = ?2",
            params![job_id, track_number.get() as i64],
        )?;
        for r in ranges {
            let json = serde_json::to_string(r)?;
            self.conn.execute(
                "INSERT INTO evidence_ranges (job_id, track_number, range_json) VALUES (?1, ?2, ?3)",
                params![job_id, track_number.get() as i64, json],
            )?;
        }
        Ok(())
    }

    pub fn get_evidence_ranges(
        &self,
        job_id: &str,
        track_number: TrackNumber,
    ) -> Result<Vec<ProblemRange>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT range_json FROM evidence_ranges
             WHERE job_id = ?1 AND track_number = ?2 ORDER BY id ASC",
        )?;
        let raw_list = stmt
            .query_map(params![job_id, track_number.get() as i64], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(raw_list.len());
        for s in raw_list {
            out.push(serde_json::from_str(&s)?);
        }
        Ok(out)
    }

    pub fn record_artifact_intent(&self, art: &ArtifactIntentRecord) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT OR REPLACE INTO artifacts
                (job_id, track_number, codec, root_kind, relative_path, expected_file_sha256, expected_pcm_sha256, byte_length, committed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                art.job_id,
                art.track_number.get() as i64,
                art.codec,
                art.root_kind,
                art.relative_path,
                art.expected_file_sha256,
                art.expected_pcm_sha256,
                art.byte_length as i64,
                if art.committed { 1i64 } else { 0i64 },
            ],
        )?;
        Ok(())
    }

    pub fn mark_artifact_committed(
        &self,
        job_id: &str,
        track_number: TrackNumber,
        codec: &str,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "UPDATE artifacts SET committed = 1
             WHERE job_id = ?1 AND track_number = ?2 AND codec = ?3",
            params![job_id, track_number.get() as i64, codec],
        )?;
        Ok(())
    }

    pub fn get_artifacts(&self, job_id: &str) -> Result<Vec<ArtifactIntentRecord>, JournalError> {
        let mut stmt = self.conn.prepare(
            "SELECT track_number, codec, root_kind, relative_path, expected_file_sha256, expected_pcm_sha256, byte_length, committed
             FROM artifacts WHERE job_id = ?1 ORDER BY track_number ASC",
        )?;
        let rows = stmt
            .query_map(params![job_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(
                |(tn, codec, root_kind, rel, fsha, psha, len, comm)| ArtifactIntentRecord {
                    job_id: job_id.to_string(),
                    track_number: TrackNumber::new(tn as u8).unwrap(),
                    codec,
                    root_kind,
                    relative_path: rel,
                    expected_file_sha256: fsha,
                    expected_pcm_sha256: psha,
                    byte_length: len as u64,
                    committed: comm != 0,
                },
            )
            .collect())
    }

    pub fn append_event(
        &self,
        job_id: &str,
        seq: u64,
        event_json: &str,
    ) -> Result<(), JournalError> {
        self.conn.execute(
            "INSERT INTO events (job_id, seq, event_json) VALUES (?1, ?2, ?3)",
            params![job_id, seq as i64, event_json],
        )?;
        Ok(())
    }

    /// Clear session history in SQLite without deleting any user audio files (ADR-08 §5, PRD §7).
    pub fn clear_history(&self) -> Result<(), JournalError> {
        self.conn.execute("DELETE FROM jobs", [])?;
        // Kept tracks can only be used by resuming their job, so they go with it.
        if let Some(dir) = self.failed_tracks_dir() {
            crate::retained::clear(&dir)?;
        }
        Ok(())
    }

    /// Where failed tracks are kept by default: beside the journal, or nowhere if it is in memory.
    pub fn failed_tracks_dir(&self) -> Option<PathBuf> {
        let path = self.conn.path().filter(|p| !p.is_empty())?;
        Some(Path::new(path).with_extension("failed-tracks"))
    }
}
