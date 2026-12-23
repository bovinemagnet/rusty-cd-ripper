//! Audio kept when a track was read but its files could not be saved (ADR-08 §5).
//!
//! The kill tests run this test binary again and end that process part-way through a rip, so
//! that nothing gets the chance to clean up.
use rcr_app::{AppError, FailPoint, Journal, RipOutcome, RipRequest, RipService};
use rcr_core::{
    DiscSnapshot, Drive, DriveError, DriveProfile, EventKind, ExtractionMode, ExtractionResult,
    JobPhase, Lba, Observation, ReadRequest, TrackNumber,
};
use rcr_drive::{ExtractionControl, FaultKind, FixtureConfig, ScriptedFault, SimulatedDrive};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

/// Counts reads, so a test can tell whether a track was read again.
struct CountingDrive {
    inner: SimulatedDrive,
    reads: usize,
}

impl Drive for CountingDrive {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn profile(&self) -> DriveProfile {
        self.inner.profile()
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        self.inner.inspect()
    }
    fn eject(&mut self) -> Result<(), DriveError> {
        self.inner.eject()
    }
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
        self.reads += 1;
        self.inner.read_once(req)
    }
}

/// One sector of track 2 reads differently at first and is then recovered.
fn recovered_fixture() -> FixtureConfig {
    FixtureConfig {
        name: "retained".into(),
        faults: vec![ScriptedFault {
            lba: Lba(500),
            fault: FaultKind::CorruptByte {
                attempt: Some(1),
                byte_offset: 100,
                xor_mask: 0x01,
            },
        }],
        ..Default::default()
    }
}

struct Session {
    dir: tempfile::TempDir,
    svc: RipService,
    fixture: FixtureConfig,
}

impl Session {
    fn new(fixture: FixtureConfig) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let svc = RipService::new(Journal::open(dir.path().join("rcr.sqlite")).unwrap());
        Self { dir, svc, fixture }
    }

    fn request(&self) -> RipRequest {
        RipRequest::default_secure_flac(self.dir.path().join("archive"))
    }

    /// Rip, cancelling when `track` reaches `phase`.
    fn cancel_at(&self, req: &RipRequest, track: u8, phase: JobPhase) {
        let control = ExtractionControl::default();
        let flag = control.cancel.clone();
        let mut stop = |ev: &rcr_core::JobEvent| {
            if ev.track == TrackNumber::new(track).ok()
                && matches!(ev.kind, EventKind::TrackPhaseChanged { phase: p } if p == phase)
            {
                flag.store(true, Ordering::SeqCst);
            }
        };
        let mut drive = SimulatedDrive::from_fixture("sim-retained", self.fixture.clone());
        let result = self.svc.run_rip(&mut drive, req, &control, Some(&mut stop));
        assert!(matches!(result, Err(AppError::Cancelled)));
    }

    /// Resume the only job, returning its outcome and how often the drive was read.
    fn resume(&self) -> (RipOutcome, usize) {
        let job = self.svc.journal().list_jobs().unwrap().remove(0);
        let mut req = self.svc.resume_request(&job.job_id).unwrap();
        req.offline = true;
        let mut drive = CountingDrive {
            inner: SimulatedDrive::from_fixture("sim-retained", self.fixture.clone()),
            reads: 0,
        };
        let out = self
            .svc
            .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
            .unwrap();
        (out, drive.reads)
    }

    fn kept_audio(&self) -> Vec<PathBuf> {
        files_in(&self.dir.path().join("rcr.failed-tracks"), "pcm")
    }
}

fn files_in(dir: &Path, extension: &str) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == extension))
        .collect()
}

/// An uninterrupted rip, and the reads needed to resume it when nothing is left to do.
fn uninterrupted(fixture: &FixtureConfig, mode: ExtractionMode) -> (RipOutcome, usize) {
    let session = Session::new(fixture.clone());
    let mut req = session.request();
    req.mode = mode;
    let mut drive = SimulatedDrive::from_fixture("sim-retained", fixture.clone());
    let out = session
        .svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    assert!(session.kept_audio().is_empty(), "nothing failed");
    (out, session.resume().1)
}

fn assert_not_read_again(mode: ExtractionMode) {
    let (expected, identity_reads) = uninterrupted(&recovered_fixture(), mode);
    assert_eq!(expected.manifest.tracks[1].extraction.recovered.len(), 1);
    for phase in [
        JobPhase::Encoding,
        JobPhase::Validating,
        JobPhase::Publishing,
    ] {
        let session = Session::new(recovered_fixture());
        let mut req = session.request();
        req.mode = mode;
        session.cancel_at(&req, 2, phase);
        assert_eq!(session.kept_audio().len(), 1, "{mode:?} {phase:?}");

        assert_resumes_without_reading(
            &session,
            &expected,
            identity_reads,
            &format!("{mode:?} {phase:?}"),
        );
    }
}

/// Track 2 is saved from its kept audio, with the evidence it would have had anyway.
fn assert_resumes_without_reading(
    session: &Session,
    expected: &RipOutcome,
    identity_reads: usize,
    case: &str,
) {
    let (out, reads) = session.resume();
    // Only the check that this is the same disc.
    assert_eq!(reads, identity_reads, "{case}");
    // The evidence is that of the original reads, neither lost nor improved.
    assert_eq!(
        out.manifest.tracks[1], expected.manifest.tracks[1],
        "{case}"
    );
    assert!(out.manifest.complete_lossless_archive, "{case}");
    assert!(
        out.manifest
            .warnings
            .iter()
            .any(|w| w.contains("Track 02") && w.contains("not read again")),
        "{case}: {:?}",
        out.manifest.warnings
    );
    for warning in &expected.manifest.warnings {
        assert!(out.manifest.warnings.contains(warning), "{case}: {warning}");
    }
    assert!(
        session.kept_audio().is_empty(),
        "{case}: saved, so no longer kept"
    );
}

const KILLED_SESSION: &str = "RCR_TEST_KILLED_SESSION";
const KILLED_MODE: &str = "RCR_TEST_KILLED_MODE";
const KILLED_PHASE: &str = "RCR_TEST_KILLED_PHASE";
const KILLED_EXIT: i32 = 86;

/// In a process started by [`kill_at`], rip until track 2 reaches the phase, then end the
/// process without unwinding. Does nothing in an ordinary test process.
fn rip_until_killed() {
    let Some(dir) = std::env::var_os(KILLED_SESSION).map(PathBuf::from) else {
        return;
    };
    let phase = std::env::var(KILLED_PHASE).unwrap();
    let svc = RipService::new(Journal::open(dir.join("rcr.sqlite")).unwrap());
    let mut req = RipRequest::default_secure_flac(dir.join("archive"));
    if std::env::var(KILLED_MODE).unwrap() == format!("{:?}", ExtractionMode::TestAndCopy) {
        req.mode = ExtractionMode::TestAndCopy;
    }
    let mut kill = |ev: &rcr_core::JobEvent| {
        let reached = match ev.kind {
            EventKind::Progress { phase: p, .. } => p,
            // Reading is announced before the first read.
            EventKind::TrackPhaseChanged { phase: p } if p != JobPhase::Reading => p,
            _ => return,
        };
        if ev.track == TrackNumber::new(2).ok() && format!("{reached:?}") == phase {
            std::process::exit(KILLED_EXIT);
        }
    };
    let mut drive = SimulatedDrive::from_fixture("sim-retained", recovered_fixture());
    let result = svc.run_rip(
        &mut drive,
        &req,
        &ExtractionControl::default(),
        Some(&mut kill),
    );
    panic!(
        "{phase} was never reached: {:?}",
        result.map(|o| o.manifest)
    );
}

/// Run `test` again in a new process, which ends when track 2 reaches `phase`.
fn kill_at(session: &Session, test: &str, mode: ExtractionMode, phase: JobPhase, scratch: &Path) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(KILLED_SESSION, session.dir.path())
        .env(KILLED_MODE, format!("{mode:?}"))
        .env(KILLED_PHASE, format!("{phase:?}"))
        // The killed process leaves its scratch files behind.
        .env("TMPDIR", scratch)
        .env("TMP", scratch)
        .env("TEMP", scratch)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(KILLED_EXIT),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_track_being_saved_when_the_process_is_killed_is_not_read_again() {
    rip_until_killed();
    let test = "a_track_being_saved_when_the_process_is_killed_is_not_read_again";
    for mode in [ExtractionMode::Secure, ExtractionMode::TestAndCopy] {
        let (expected, identity_reads) = uninterrupted(&recovered_fixture(), mode);
        for phase in [
            JobPhase::Encoding,
            JobPhase::Validating,
            JobPhase::Publishing,
        ] {
            let session = Session::new(recovered_fixture());
            let scratch = tempfile::tempdir().unwrap();
            kill_at(&session, test, mode, phase, scratch.path());
            let case = format!("{mode:?} {phase:?}");
            assert_eq!(session.kept_audio().len(), 1, "{case}");
            assert_resumes_without_reading(&session, &expected, identity_reads, &case);
        }
    }
}

#[test]
fn audio_is_kept_when_scratch_files_are_on_another_volume() {
    rip_until_killed();
    let test = "audio_is_kept_when_scratch_files_are_on_another_volume";
    let mode = ExtractionMode::Secure;
    let (expected, identity_reads) = uninterrupted(&recovered_fixture(), mode);
    // Which of these is another volume depends on the machine.
    for parent in [env!("CARGO_TARGET_TMPDIR"), "/dev/shm"].map(Path::new) {
        if !parent.is_dir() {
            continue;
        }
        let session = Session::new(recovered_fixture());
        let scratch = tempfile::tempdir_in(parent).unwrap();
        kill_at(&session, test, mode, JobPhase::Encoding, scratch.path());
        let case = parent.display().to_string();
        assert_eq!(session.kept_audio().len(), 1, "{case}");
        assert_resumes_without_reading(&session, &expected, identity_reads, &case);
    }
}

#[test]
fn a_track_being_read_when_the_process_is_killed_is_read_from_the_start() {
    rip_until_killed();
    let test = "a_track_being_read_when_the_process_is_killed_is_read_from_the_start";
    let mode = ExtractionMode::Secure;
    let (expected, identity_reads) = uninterrupted(&recovered_fixture(), mode);
    let session = Session::new(recovered_fixture());
    let scratch = tempfile::tempdir().unwrap();
    kill_at(&session, test, mode, JobPhase::Reading, scratch.path());
    assert!(session.kept_audio().is_empty());

    let (out, reads) = session.resume();
    assert!(reads > identity_reads);
    assert_eq!(out.manifest.tracks[1], expected.manifest.tracks[1]);
}

/// Rip without a failure, calling `encoding` when each track is about to be encoded.
fn rip_observing(session: &Session, req: &RipRequest, encoding: &mut dyn FnMut()) {
    let mut observe = |ev: &rcr_core::JobEvent| {
        if matches!(
            ev.kind,
            EventKind::TrackPhaseChanged {
                phase: JobPhase::Encoding
            }
        ) {
            encoding();
        }
    };
    let mut drive = SimulatedDrive::from_fixture("sim-retained", session.fixture.clone());
    let out = session
        .svc
        .run_rip(
            &mut drive,
            req,
            &ExtractionControl::default(),
            Some(&mut observe),
        )
        .unwrap();
    assert!(out.manifest.complete_lossless_archive);
}

#[test]
fn losing_the_kept_audio_while_saving_does_not_affect_the_rip() {
    // Another job making room, or cleared history.
    let session = Session::new(FixtureConfig::default());
    let mut removed = 0;
    rip_observing(&session, &session.request(), &mut || {
        for kept in session.kept_audio() {
            std::fs::remove_file(kept).unwrap();
            removed += 1;
        }
    });
    assert_eq!(removed, 2);
}

#[test]
fn a_track_being_saved_never_evicts_a_failed_one() {
    let kept_dir = tempfile::tempdir().unwrap();
    let failed = Session::new(FixtureConfig::default());
    let mut req = failed.request();
    req.failed_spool_dir = Some(kept_dir.path().into());
    req.failed_spool_quota_bytes = 450 * 2352 + 4096;
    failed.cancel_at(&req, 1, JobPhase::Encoding);
    let kept = files_in(kept_dir.path(), "pcm");
    assert_eq!(kept.len(), 1);

    let session = Session::new(FixtureConfig::default());
    let mut while_saving = Vec::new();
    req.archive_root = session.request().archive_root;
    rip_observing(&session, &req, &mut || {
        while_saving.push(files_in(kept_dir.path(), "pcm").len());
    });
    // Both are there, although the limit has room for only one.
    assert_eq!(while_saving[0], 2);
    assert_eq!(files_in(kept_dir.path(), "pcm"), kept);
}

#[test]
fn a_track_being_saved_is_not_kept_when_the_folder_is_already_over_its_limit() {
    let kept_dir = tempfile::tempdir().unwrap();
    let quota = 450 * 2352 + 4096;
    let older = kept_dir.path().join("older-track-01.accepted.pcm");
    std::fs::write(&older, vec![0; quota + 1]).unwrap();

    let session = Session::new(FixtureConfig::default());
    let mut req = session.request();
    req.failed_spool_dir = Some(kept_dir.path().into());
    req.failed_spool_quota_bytes = quota as u64;
    let mut tracks = 0;
    rip_observing(&session, &req, &mut || {
        assert_eq!(
            files_in(kept_dir.path(), "pcm"),
            std::slice::from_ref(&older)
        );
        tracks += 1;
    });
    assert_eq!(tracks, 2);
}

#[test]
fn resuming_removes_what_a_killed_process_left_for_a_saved_track() {
    let session = Session::new(FixtureConfig::default());
    rip_observing(&session, &session.request(), &mut || {});
    let job = session.svc.journal().list_jobs().unwrap().remove(0);
    let kept = session.dir.path().join("rcr.failed-tracks");
    std::fs::create_dir_all(&kept).unwrap();
    for kind in ["pcm", "json", "partial"] {
        let name = format!("{}-track-02.accepted.{kind}", job.job_id);
        std::fs::write(kept.join(name), "left").unwrap();
    }
    session.resume();
    assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 0);
}

#[test]
fn a_secure_track_that_could_not_be_saved_is_not_read_again() {
    assert_not_read_again(ExtractionMode::Secure);
}

#[test]
fn a_test_and_copy_track_that_could_not_be_saved_is_not_read_again() {
    assert_not_read_again(ExtractionMode::TestAndCopy);
}

#[test]
fn a_publication_failure_keeps_the_audio_and_the_disc_checksum() {
    let fixture = FixtureConfig {
        offset_unknown: true,
        ..Default::default()
    };
    let (expected, _) = uninterrupted(&fixture, ExtractionMode::Secure);
    assert!(!expected.manifest.warnings.is_empty());
    let mut reads = Vec::new();
    for fail_point in [
        FailPoint::AfterTempWrite,
        FailPoint::AfterTempSync,
        FailPoint::AfterFileCommit, // The file is already in the archive when this fails.
        FailPoint::UnsupportedAtomicCommit,
    ] {
        let session = Session::new(fixture.clone());
        let mut req = session.request();
        req.fail_point = fail_point;
        let mut drive = SimulatedDrive::from_fixture("sim-retained", fixture.clone());
        assert!(
            session
                .svc
                .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
                .is_err()
        );
        assert_eq!(session.kept_audio().len(), 1, "{fail_point:?}");

        let (out, resumed_reads) = session.resume();
        reads.push(resumed_reads);
        let (actual, expected) = (&out.manifest, &expected.manifest);
        assert_eq!(actual.tracks, expected.tracks, "{fail_point:?}");
        for warning in &expected.warnings {
            let count = |w: &[String]| w.iter().filter(|w| *w == warning).count();
            assert_eq!(count(&actual.warnings), count(&expected.warnings));
        }
        assert!(
            actual
                .warnings
                .iter()
                .any(|w| w.contains("Track 01") && w.contains("not read again")),
            "{fail_point:?}"
        );
        assert!(expected.disc.ctdb_disc_crc32.is_some());
        assert_eq!(actual.disc.ctdb_disc_crc32, expected.disc.ctdb_disc_crc32);
        assert!(session.kept_audio().is_empty(), "{fail_point:?}");
    }
    assert!(reads.iter().all(|r| *r == reads[0]), "{reads:?}");
}

#[test]
fn resuming_a_saved_test_and_copy_job_keeps_the_evidence_of_both_passes() {
    let session = Session::new(recovered_fixture());
    let mut req = session.request();
    req.mode = ExtractionMode::TestAndCopy;
    let mut drive = SimulatedDrive::from_fixture("sim-retained", recovered_fixture());
    let before = session
        .svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    let (after, _) = session.resume();
    for (before, after) in before.manifest.tracks.iter().zip(&after.manifest.tracks) {
        assert_eq!(before.extraction, after.extraction);
    }
}

#[test]
fn damaged_audio_is_discarded_and_the_track_is_read() {
    let (expected, identity_reads) = uninterrupted(&recovered_fixture(), ExtractionMode::Secure);
    for damage in ["altered", "truncated", "extended"] {
        let session = Session::new(recovered_fixture());
        session.cancel_at(&session.request(), 2, JobPhase::Encoding);
        let kept = session.kept_audio().remove(0);
        let mut bytes = std::fs::read(&kept).unwrap();
        match damage {
            "altered" => bytes[1000] ^= 1,
            "truncated" => bytes.truncate(bytes.len() - 4),
            _ => bytes.extend([0; 4]),
        }
        std::fs::write(&kept, bytes).unwrap();

        let (out, reads) = session.resume();
        assert!(reads > identity_reads, "{damage}");
        assert_eq!(
            out.manifest.tracks[1].pcm_sha256, expected.manifest.tracks[1].pcm_sha256,
            "{damage}"
        );
        assert!(session.kept_audio().is_empty(), "{damage}");
    }
}

#[test]
fn an_unresolved_track_keeps_no_audio() {
    let mut fixture = recovered_fixture();
    fixture.faults[0].fault = FaultKind::AlternatingBytes { xor_a: 1, xor_b: 2 };
    let session = Session::new(fixture.clone());
    let mut drive = SimulatedDrive::from_fixture("sim-retained", fixture);
    let out = session
        .svc
        .run_rip(
            &mut drive,
            &session.request(),
            &ExtractionControl::default(),
            None,
        )
        .unwrap();
    assert_eq!(
        out.manifest.tracks[1].extraction.result,
        ExtractionResult::Unresolved
    );
    // Votes never carry over to another session (ADR-04 §5), so only the report is kept.
    assert!(session.kept_audio().is_empty());
    let kept = session.dir.path().join("rcr.failed-tracks");
    assert_eq!(files_in(&kept, "json").len(), 1);
}

#[test]
fn kept_audio_stays_within_its_quota_and_never_evicts_other_files() {
    let kept_dir = tempfile::tempdir().unwrap();
    let other = kept_dir.path().join("holiday.pcm");
    std::fs::write(&other, vec![0; 64]).unwrap();
    let run = |quota: u64| {
        let session = Session::new(FixtureConfig::default());
        let mut req = session.request();
        req.failed_spool_dir = Some(kept_dir.path().into());
        req.failed_spool_quota_bytes = quota;
        session.cancel_at(&req, 1, JobPhase::Encoding);
        let mut kept = files_in(kept_dir.path(), "pcm");
        kept.retain(|p| *p != other);
        kept
    };
    let track_bytes = 450 * 2352;
    assert!(run(0).is_empty());
    assert!(run(track_bytes - 1).is_empty());

    let first = run(track_bytes + 4096);
    assert_eq!(first.len(), 1);
    let second = run(track_bytes + 4096);
    assert_eq!(second.len(), 1, "the older track made room");
    assert_ne!(first, second);
    assert!(other.exists());
}

#[test]
fn clearing_history_removes_kept_audio_but_no_archived_files() {
    let session = Session::new(FixtureConfig::default());
    session.cancel_at(&session.request(), 2, JobPhase::Encoding);
    let job = session.svc.journal().list_jobs().unwrap().remove(0);
    let archived = files_in(Path::new(&job.archive_dir), "flac");
    assert_eq!(archived.len(), 1);
    assert_eq!(session.kept_audio().len(), 1);

    session.svc.journal().clear_history().unwrap();
    assert!(session.kept_audio().is_empty());
    assert!(archived[0].exists());
}
