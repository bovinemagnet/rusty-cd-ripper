use rcr_app::{AppError, Journal, RipRequest, RipService};
use rcr_audio::AudioCodec;
use rcr_core::{
    EventKind, ExtractionResult, JobPhase, OffsetCorrection, OffsetSource, TrackNumber,
};
use rcr_drive::{ExtractionControl, FaultKind, FixtureConfig, ScriptedFault, SimulatedDrive};
use std::sync::atomic::Ordering;

#[test]
fn empty_and_duplicate_selections_fail_without_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let svc = RipService::new(Journal::open_in_memory().unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
    let mut req = RipRequest::default_secure_flac(dir.path().join("archive"));
    let one = TrackNumber::new(1).unwrap();
    for tracks in [vec![], vec![one, one]] {
        req.selected_tracks = Some(tracks);
        assert!(matches!(
            svc.run_rip(&mut drive, &req, &ExtractionControl::default(), None),
            Err(AppError::InvalidSelection(_))
        ));
    }
    assert!(!req.archive_root.exists());
    assert!(svc.journal().list_jobs().unwrap().is_empty());
}

#[test]
fn resume_rejects_changed_offset_targets_metadata_and_policy() {
    let dir = tempfile::tempdir().unwrap();
    let svc = RipService::new(Journal::open_in_memory().unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
    let mut req = RipRequest::default_secure_flac(dir.path().join("archive"));
    let before = svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    let original_manifest = std::fs::read(before.manifest_path.as_ref().unwrap()).unwrap();
    req.resume_job_id = Some(before.job_id.clone());
    for case in 0..5 {
        let mut changed = req.clone();
        let mut drive = SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
        match case {
            0 => {
                drive.profile_mut().offset = OffsetCorrection::Known {
                    frames: 6,
                    source: OffsetSource::Calibrated,
                    calibrated_utc: None,
                }
            }
            1 => changed.targets.push(AudioCodec::Wav),
            2 => changed.policy_config.conflict_required_votes += 1,
            3 => {
                changed.metadata = Some(rcr_core::AlbumMetadata::fallback(
                    "another-album",
                    &[TrackNumber::new(1).unwrap(), TrackNumber::new(2).unwrap()],
                ))
            }
            _ => changed.archive_root = dir.path().join("elsewhere"),
        }
        assert!(
            matches!(
                svc.run_rip(&mut drive, &changed, &ExtractionControl::default(), None),
                Err(AppError::SessionIdentityMismatch(_))
            ),
            "case {case}"
        );
        assert_eq!(
            std::fs::read(before.manifest_path.as_ref().unwrap()).unwrap(),
            original_manifest
        );
    }
    let restored = svc.resume_request(&before.job_id).unwrap();
    let resumed = svc
        .run_rip(&mut drive, &restored, &ExtractionControl::default(), None)
        .unwrap();
    assert!(resumed.manifest.complete_lossless_archive);
    assert_eq!(
        resumed.manifest.tracks[0].pcm_sha256,
        before.manifest.tracks[0].pcm_sha256
    );
}

#[test]
fn cancellation_in_each_output_phase_preserves_completed_tracks_and_can_resume() {
    for phase in [
        JobPhase::Encoding,
        JobPhase::Validating,
        JobPhase::Publishing,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let svc = RipService::new(Journal::open_in_memory().unwrap());
        let mut drive = SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
        let req = RipRequest::default_secure_flac(dir.path().join("archive"));
        let ctrl = ExtractionControl::default();
        let flag = ctrl.cancel.clone();
        let mut events = Vec::new();
        let mut cb = |ev: &rcr_core::JobEvent| {
            if ev.track == Some(TrackNumber::new(2).unwrap())
                && matches!(ev.kind, EventKind::TrackPhaseChanged { phase: p } if p == phase)
            {
                flag.store(true, Ordering::SeqCst);
            }
            events.push(ev.clone());
        };
        assert!(matches!(
            svc.run_rip(&mut drive, &req, &ctrl, Some(&mut cb)),
            Err(AppError::Cancelled)
        ));
        assert!(matches!(
            events.last().unwrap().kind,
            EventKind::JobFinished {
                phase: JobPhase::Cancelled,
                ..
            }
        ));
        let job = svc.journal().list_jobs().unwrap().remove(0);
        assert_eq!(job.phase, JobPhase::Cancelled);
        let artifacts = svc.journal().get_artifacts(&job.job_id).unwrap();
        assert_eq!(artifacts.len(), 1);
        assert!(
            std::path::Path::new(&job.archive_dir)
                .join(&artifacts[0].relative_path)
                .exists()
        );
        let mut restarted_drive =
            SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
        let resume = svc.resume_request(&job.job_id).unwrap();
        let out = svc
            .run_rip(
                &mut restarted_drive,
                &resume,
                &ExtractionControl::default(),
                None,
            )
            .unwrap();
        assert!(out.manifest.complete_lossless_archive);
    }
}

struct EvictionFailureDrive {
    inner: SimulatedDrive,
    passed_initial_eviction: bool,
}
impl rcr_core::Drive for EvictionFailureDrive {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn profile(&self) -> rcr_core::DriveProfile {
        self.inner.profile()
    }
    fn inspect(&mut self) -> Result<rcr_core::DiscSnapshot, rcr_core::DriveError> {
        self.inner.inspect()
    }
    fn eject(&mut self) -> Result<(), rcr_core::DriveError> {
        self.inner.eject()
    }
    fn read_once(
        &mut self,
        req: rcr_core::ReadRequest,
    ) -> Result<rcr_core::Observation, rcr_core::DriveError> {
        if !req.flags.request_c2 {
            if self.passed_initial_eviction {
                return Err(rcr_core::DriveError::Uncorrectable {
                    lba: req.start_lba.0,
                    detail: "eviction read failed".into(),
                });
            }
            self.passed_initial_eviction = true;
        }
        self.inner.read_once(req)
    }
}
#[test]
fn failed_eviction_never_reports_recovered_local() {
    use rcr_core::Drive;
    let mut inner = SimulatedDrive::from_fixture(
        "sim-review",
        FixtureConfig {
            faults: vec![rcr_drive::ScriptedFault {
                lba: rcr_core::Lba(100),
                fault: rcr_drive::FaultKind::CorruptByte {
                    attempt: Some(1),
                    byte_offset: 0,
                    xor_mask: 0xff,
                },
            }],
            ..FixtureConfig::default()
        },
    );
    inner.profile_mut().caps.cache_policy = rcr_core::CachePolicy::EvictionValidated {
        cache_bound_sectors: 1,
        margin_sectors: 1,
    };
    let mut drive = EvictionFailureDrive {
        inner,
        passed_initial_eviction: false,
    };
    let snapshot = drive.inspect().unwrap();
    let out = rcr_drive::TrackExtractor::default()
        .extract_track(
            &mut drive,
            &snapshot,
            &snapshot.layout.audio_tracks[0],
            rcr_core::ExtractionMode::Secure,
            &ExtractionControl::default(),
            None,
        )
        .unwrap();
    assert!(out.warnings.iter().any(|w| w.contains("during recovery")));
    assert_eq!(out.result, rcr_core::ExtractionResult::RepeatedUnconfirmed);
    assert!(!out.result.qualifies_for_complete_lossless_archive());
    assert_eq!(out.min_independent_reads, 1);
}

#[test]
fn legacy_jobs_migrate_with_a_wal_aware_backup_and_cannot_resume_without_settings() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("journal.sqlite");
    let job_id;
    {
        let svc = RipService::new(Journal::open(&db).unwrap());
        let mut drive = SimulatedDrive::from_fixture("sim-review", FixtureConfig::default());
        let req = RipRequest::default_secure_flac(dir.path().join("archive"));
        job_id = svc
            .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
            .unwrap()
            .job_id;
    }
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection.execute_batch("ALTER TABLE jobs DROP COLUMN settings_json; DROP TABLE disc_metadata; PRAGMA user_version = 2; CREATE TABLE wal_check (value TEXT); INSERT INTO wal_check VALUES ('committed in WAL');").unwrap();
    let svc = RipService::new(Journal::open(&db).unwrap());
    assert_eq!(
        svc.journal().schema_version().unwrap(),
        rcr_app::JOURNAL_SCHEMA_VERSION
    );
    assert!(matches!(
        svc.resume_request(&job_id),
        Err(AppError::SessionIdentityMismatch(_))
    ));
    let backup = rusqlite::Connection::open(db.with_extension("sqlite.v2.bak")).unwrap();
    let value: String = backup
        .query_row("SELECT value FROM wal_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "committed in WAL");
}

#[test]
fn missing_original_pcm_anchor_blocks_resume() {
    let dir = tempfile::tempdir().unwrap();
    let svc = RipService::new(Journal::open_in_memory().unwrap());
    let mut drive = SimulatedDrive::from_fixture(
        "sim-review",
        FixtureConfig {
            faults: vec![rcr_drive::ScriptedFault {
                lba: rcr_core::Lba(0),
                fault: rcr_drive::FaultKind::Uncorrectable { attempt: Some(1) },
            }],
            ..FixtureConfig::default()
        },
    );
    let req = RipRequest::default_secure_flac(dir.path().join("archive"));
    let out = svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    assert!(
        svc.journal()
            .get_job(&out.job_id)
            .unwrap()
            .unwrap()
            .pcm_anchor_sha256
            .is_none()
    );
    let resume = svc.resume_request(&out.job_id).unwrap();
    assert!(matches!(
        svc.run_rip(&mut drive, &resume, &ExtractionControl::default(), None),
        Err(AppError::SessionIdentityMismatch(_))
    ));
}

#[test]
fn removing_the_disc_mid_rip_keeps_completed_tracks_and_records_interruption() {
    let dir = tempfile::tempdir().unwrap();
    let svc = RipService::new(Journal::open_in_memory().unwrap());
    let mut drive = SimulatedDrive::from_fixture(
        "sim-review",
        FixtureConfig {
            faults: vec![ScriptedFault {
                lba: rcr_core::Lba(600),
                fault: FaultKind::MediaRemoved { on_attempt: 1 },
            }],
            ..FixtureConfig::default()
        },
    );
    let req = RipRequest::default_secure_flac(dir.path().join("archive"));
    let out = svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();

    let [first, second] = out.manifest.tracks.as_slice() else {
        panic!("expected both tracks in the manifest");
    };
    assert_eq!(first.extraction.result, ExtractionResult::SecureLocal);
    assert_eq!(first.artifacts.len(), 1);
    assert_eq!(second.extraction.result, ExtractionResult::Interrupted);
    assert!(second.artifacts.is_empty());
    assert!(!out.manifest.complete);
    let jobs = svc.journal().list_jobs().unwrap();
    assert_eq!(jobs[0].phase, JobPhase::Interrupted);
}

#[test]
fn a_rip_never_replaces_tested_evidence_with_an_untested_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut untested = SimulatedDrive::from_fixture(
        "sim-evidence",
        FixtureConfig {
            cache_sectors: 10,
            accurate_stream: false,
            offset_unknown: true,
            ..FixtureConfig::default()
        },
    );
    // The drive has been tested, but its offset is still unknown.
    let mut tested = rcr_core::Drive::profile(&untested);
    tested.caps.accurate_stream = rcr_core::CapabilityState::Tested;
    tested.caps.cache_policy = rcr_core::CachePolicy::EvictionValidated {
        cache_bound_sectors: 64,
        margin_sectors: 32,
    };
    let svc = RipService::new(Journal::open_in_memory().unwrap());
    svc.journal().upsert_drive_profile(&tested).unwrap();

    let mut req = RipRequest::default_secure_flac(dir.path().join("archive"));
    req.mode = rcr_core::ExtractionMode::Burst;
    svc.run_rip(&mut untested, &req, &ExtractionControl::default(), None)
        .unwrap();
    let saved = svc.journal().get_drive_profile(&tested.key.canonical_id());
    assert_eq!(saved.unwrap().unwrap().caps, tested.caps);
}
