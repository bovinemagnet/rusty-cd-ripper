//! Failed tracks kept for a retry, within a quota (ADR-08 §5).
//!
//! Audio is kept only once every sector is accepted, when saving its files then fails. An
//! unresolved track keeps a report without audio: its votes may not be used by another
//! session (ADR-04 §5), so a retry has to read it from the start.
use crate::journal::TrackRunRecord;
use chrono::Utc;
use rcr_core::{BYTES_PER_FRAME, ProblemRange, StreamingSha256, TrackNumber};
use rcr_drive::{CycleSummary, TrackExtractionOutcome};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const AUDIO: &str = "accepted.pcm";
const WARNINGS: &str = "accepted.json";
const REPORT: &str = "failed.json";
const PARTIAL: &str = "partial";

/// The failed tracks of one job.
pub(crate) struct RetainedTracks {
    dir: Option<PathBuf>,
    quota_bytes: u64,
    job_id: String,
}

impl RetainedTracks {
    pub(crate) fn new(dir: Option<PathBuf>, quota_bytes: u64, job_id: &str) -> Self {
        Self {
            dir: dir.filter(|_| quota_bytes > 0),
            quota_bytes,
            job_id: job_id.into(),
        }
    }

    fn path(&self, track: TrackNumber, kind: &str) -> Option<PathBuf> {
        let name = format!("{}-track-{:02}.{kind}", self.job_id, track.get());
        Some(self.dir.as_ref()?.join(name))
    }

    /// Kept audio as if it had just been read, if it is exactly what the journal accepted.
    /// The caller has already confirmed the disc, drive and settings.
    pub(crate) fn restore(
        &self,
        track: TrackNumber,
        frames: u64,
        runs: &[TrackRunRecord],
        recovered: Vec<ProblemRange>,
    ) -> Option<TrackExtractionOutcome> {
        let run = runs.first().filter(|r| r.cycle == 1)?;
        let result = run.result.filter(|r| r.is_publishable_pcm())?;
        let expected = run.pcm_sha256.as_ref()?;
        let warnings = std::fs::read(self.path(track, WARNINGS)?).ok()?;
        let mut warnings: Vec<String> = serde_json::from_slice(&warnings).ok()?;

        // Hash the bytes that will be used, not the file they come from.
        let mut kept = std::fs::File::open(self.path(track, AUDIO)?).ok()?;
        let mut copy = tempfile::NamedTempFile::new().ok()?;
        let mut sha = StreamingSha256::new();
        let mut byte_len = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = kept.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            copy.write_all(&buf[..n]).ok()?;
            byte_len += n as u64;
        }
        copy.flush().ok()?;
        if byte_len != frames * BYTES_PER_FRAME as u64 || sha.finalize_hex() != *expected {
            return None;
        }

        let note = format!(
            "Track {:02} was read earlier in this job but could not be saved; its audio was kept, checked by SHA-256 and not read again",
            track.get()
        );
        // Already there if saving failed more than once.
        if !warnings.contains(&note) {
            warnings.push(note);
        }
        // Only Test & Copy records more than one cycle.
        let cycles = if runs.len() > 1 { runs } else { &[] };
        Some(TrackExtractionOutcome {
            result,
            pcm_spool: Some(Arc::new(copy)),
            pcm_byte_len: Some(byte_len),
            pcm_sha256: Some(expected.clone()),
            min_independent_reads: run.min_independent_reads,
            retries: run.retries,
            recovered,
            unresolved: Vec::new(),
            test_and_copy_match: run.test_and_copy_match,
            cycle_summaries: cycles
                .iter()
                .filter_map(|r| {
                    Some(CycleSummary {
                        cycle: r.cycle,
                        result: r.result?,
                        pcm_sha256: r.pcm_sha256.clone(),
                        retries: r.retries,
                        min_independent_reads: r.min_independent_reads,
                    })
                })
                .collect(),
            warnings,
        })
    }

    /// Keeps `spool` if the returned guard is dropped before [`KeepUnlessSaved::saved`].
    pub(crate) fn keep_unless_saved<'a>(
        &'a self,
        track: TrackNumber,
        spool: &Path,
        warnings: &[String],
    ) -> KeepUnlessSaved<'a> {
        KeepUnlessSaved {
            tracks: self,
            track,
            spool: Some(spool.into()),
            warnings: warnings.into(),
        }
    }

    pub(crate) fn remove(&self, track: TrackNumber) {
        for kind in [AUDIO, WARNINGS, REPORT] {
            if let Some(path) = self.path(track, kind) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn keep(&self, track: TrackNumber, spool: &Path, warnings: &[String]) -> std::io::Result<()> {
        let (Some(dir), Some(audio), Some(notes)) = (
            &self.dir,
            self.path(track, AUDIO),
            self.path(track, WARNINGS),
        ) else {
            return Ok(());
        };
        let warnings = serde_json::to_vec(warnings)?;
        self.remove(track);
        let size = std::fs::metadata(spool)?.len() + warnings.len() as u64;
        if !make_room(dir, self.quota_bytes, size)? {
            return Ok(());
        }
        if std::fs::rename(spool, &audio).is_err() {
            // Another volume. Only a complete copy gets the final name.
            let partial = audio.with_extension(PARTIAL);
            let copied =
                std::fs::copy(spool, &partial).and_then(|_| std::fs::rename(&partial, &audio));
            if let Err(e) = copied {
                let _ = std::fs::remove_file(&partial);
                return Err(e);
            }
        }
        std::fs::write(notes, warnings)
    }

    /// Record why a track is unresolved or interrupted. This holds no audio.
    pub(crate) fn keep_report(
        &self,
        track: TrackNumber,
        unresolved: &[ProblemRange],
        warnings: &[String],
    ) -> std::io::Result<()> {
        let (Some(dir), Some(path)) = (&self.dir, self.path(track, REPORT)) else {
            return Ok(());
        };
        let payload = serde_json::to_vec_pretty(&serde_json::json!({
            "jobId": self.job_id,
            "trackNumber": track.get(),
            "savedUtc": Utc::now().to_rfc3339(),
            "unresolved": unresolved,
            "warnings": warnings,
        }))?;
        self.remove(track);
        if make_room(dir, self.quota_bytes, payload.len() as u64)? {
            std::fs::write(path, payload)?;
        }
        Ok(())
    }
}

/// Keeps a track's accepted audio on every early return between reading and saving.
pub(crate) struct KeepUnlessSaved<'a> {
    tracks: &'a RetainedTracks,
    track: TrackNumber,
    spool: Option<PathBuf>,
    warnings: Vec<String>,
}

impl KeepUnlessSaved<'_> {
    pub(crate) fn saved(mut self) {
        self.spool = None;
        self.tracks.remove(self.track);
    }
}

impl Drop for KeepUnlessSaved<'_> {
    fn drop(&mut self) {
        if let Some(spool) = self.spool.take() {
            // The failure being returned matters more than failing to keep the audio.
            let _ = self.tracks.keep(self.track, &spool, &self.warnings);
        }
    }
}

/// Files written by this module, oldest first. Anything else in the directory is not ours.
fn retained_files(dir: &Path) -> std::io::Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let ours = name.contains("-track-")
            && [AUDIO, WARNINGS, REPORT, PARTIAL]
                .iter()
                .any(|kind| name.ends_with(&format!(".{kind}")));
        if ours && meta.is_file() {
            files.push((meta.modified()?, entry.path(), meta.len()));
        }
    }
    files.sort();
    Ok(files.into_iter().map(|(_, p, len)| (p, len)).collect())
}

/// Remove the oldest retained files until `incoming` more bytes fit. False if they never can.
fn make_room(dir: &Path, quota_bytes: u64, incoming: u64) -> std::io::Result<bool> {
    if incoming > quota_bytes {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    let files = retained_files(dir)?;
    let mut total: u64 = files.iter().map(|(_, len)| len).sum();
    for (path, len) in files {
        if total + incoming <= quota_bytes {
            break;
        }
        std::fs::remove_file(path)?;
        total -= len;
    }
    Ok(true)
}

/// Remove every retained file, and the directory if nothing else is in it.
pub(crate) fn clear(dir: &Path) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for (path, _) in retained_files(dir)? {
        std::fs::remove_file(path)?;
    }
    let _ = std::fs::remove_dir(dir);
    Ok(())
}
