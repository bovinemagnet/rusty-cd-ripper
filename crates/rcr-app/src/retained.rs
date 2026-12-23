//! Failed tracks kept for a retry, within a quota (ADR-08 §5).
//!
//! Audio is kept once every sector is accepted, until its files are saved, so it survives both
//! a failure to save them and the end of the process. An unresolved track keeps a report
//! without audio: its votes may not be used by another session (ADR-04 §5), so a retry has to
//! read it from the start.
use crate::journal::TrackRunRecord;
use crate::publish::preflight_capacity_for_paths;
use chrono::Utc;
use rcr_core::{BYTES_PER_FRAME, ProblemRange, StreamingSha256, TrackNumber};
use rcr_drive::{CycleSummary, TrackExtractionOutcome};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const AUDIO: &str = "accepted.pcm";
const WARNINGS: &str = "accepted.json";
const REPORT: &str = "failed.json";
const PARTIAL: &str = "accepted.partial";

/// Left free on the volume that holds the journal, which a rip cannot go on without.
const JOURNAL_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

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

    /// Keeps `spool` at once, in case the process is killed, until [`KeepUnlessSaved::saved`].
    /// The caller goes on using `spool` itself, so losing the kept audio does no harm.
    pub(crate) fn keep_unless_saved<'a>(
        &'a self,
        track: TrackNumber,
        spool: &Path,
        warnings: &[String],
    ) -> KeepUnlessSaved<'a> {
        // Saving can still succeed without it.
        let _ = self.keep(track, spool, warnings, false);
        KeepUnlessSaved {
            tracks: self,
            track,
            spool: Some(spool.into()),
            warnings: warnings.into(),
        }
    }

    pub(crate) fn remove(&self, track: TrackNumber) {
        for kind in [AUDIO, WARNINGS, REPORT, PARTIAL] {
            if let Some(path) = self.path(track, kind) {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    /// A track that `failed` to save evicts older ones. One still being saved must not, so it
    /// may exceed the quota, but only if the failed ones do not already.
    fn keep(
        &self,
        track: TrackNumber,
        spool: &Path,
        warnings: &[String],
        failed: bool,
    ) -> std::io::Result<()> {
        let (Some(dir), Some(audio), Some(notes), Some(partial)) = (
            &self.dir,
            self.path(track, AUDIO),
            self.path(track, WARNINGS),
            self.path(track, PARTIAL),
        ) else {
            return Ok(());
        };
        let warnings = serde_json::to_vec(warnings)?;
        let size = std::fs::metadata(spool)?.len() + warnings.len() as u64;
        if size > self.quota_bytes {
            return Ok(());
        }
        std::fs::create_dir_all(dir)?;
        // A track is only read after removing what was kept, so this is the same audio.
        let already_kept = audio.exists();
        let fits = if failed {
            make_room(dir, self.quota_bytes, if already_kept { 0 } else { size })?
        } else {
            total_bytes(&retained_files(dir)?) <= self.quota_bytes
        };
        if already_kept || !fits {
            return Ok(());
        }
        // The audio comes last, and only a complete copy gets its name.
        std::fs::write(notes, warnings)?;
        if std::fs::hard_link(spool, &audio).is_err() {
            // Another volume, or one without hard links.
            copy_leaving_room(spool, &partial, &audio, None)?;
        }
        Ok(())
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
            let _ = self.tracks.keep(self.track, &spool, &self.warnings, true);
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

fn total_bytes(files: &[(PathBuf, u64)]) -> u64 {
    files.iter().map(|(_, len)| len).sum()
}

/// Remove the oldest retained files until `incoming` more bytes fit. False if they never can.
fn make_room(dir: &Path, quota_bytes: u64, incoming: u64) -> std::io::Result<bool> {
    if incoming > quota_bytes {
        return Ok(false);
    }
    std::fs::create_dir_all(dir)?;
    let files = retained_files(dir)?;
    let mut total = total_bytes(&files);
    for (path, len) in files {
        if total + incoming <= quota_bytes {
            break;
        }
        std::fs::remove_file(path)?;
        total -= len;
    }
    Ok(true)
}

/// Copy `spool` to `audio` by way of `partial`, unless the journal could run out of space.
fn copy_leaving_room(
    spool: &Path,
    partial: &Path,
    audio: &Path,
    simulated_free_bytes: Option<u64>,
) -> std::io::Result<()> {
    let required = std::fs::metadata(spool)?.len() + JOURNAL_RESERVE_BYTES;
    preflight_capacity_for_paths(&[partial], required, simulated_free_bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::StorageFull, e))?;
    let copied = std::fs::copy(spool, partial).and_then(|_| std::fs::rename(partial, audio));
    if copied.is_err() {
        let _ = std::fs::remove_file(partial);
    }
    copied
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_leaves_room_for_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let [spool, audio, partial] = ["spool", "audio", "partial"].map(|n| dir.path().join(n));
        std::fs::write(&spool, [7; 1000]).unwrap();
        let enough = 1000 + JOURNAL_RESERVE_BYTES;

        assert!(copy_leaving_room(&spool, &partial, &audio, Some(enough - 1)).is_err());
        assert!(!audio.exists() && !partial.exists());

        copy_leaving_room(&spool, &partial, &audio, Some(enough)).unwrap();
        assert_eq!(std::fs::read(&audio).unwrap(), [7; 1000]);
        assert!(!partial.exists());
    }
}
