use rcr_app::{
    AppError, FailPoint, Journal, JournalError, PublishError, RipRequest, RipService,
    export_sanitized_diagnostics, resolve_safe_destination,
};
use rcr_audio::{AudioCodec, Mp3Encoder, Mp3Preset, parse_and_validate_cue};
use rcr_core::{
    AlbumMetadata, CoverArt, EditableField, FileRecheckStatus, GOLDEN_TRACK1_SHA256,
    GOLDEN_TRACK2_SHA256, TrackNumber,
};
use rcr_drive::{ExtractionControl, FixtureConfig, GeneratorKind, SimulatedDrive};
use std::path::Path;
use tempfile::tempdir;

fn night_sessions_disc2_metadata() -> AlbumMetadata {
    let t1 = TrackNumber::new(1).unwrap();
    let t2 = TrackNumber::new(2).unwrap();
    let mut meta = AlbumMetadata::fallback("golden", &[t1, t2]);
    meta.album = EditableField::from_provider("Night Sessions");
    meta.album_artist = EditableField::from_provider("Various Artists");
    meta.release_date = EditableField::from_provider("1998-05-01");
    meta.genre = EditableField::from_provider("Electronic");
    meta.disc_number = 2;
    meta.disc_total = 2;
    meta.is_compilation = true;
    meta.tracks[0].artist = EditableField::from_provider("Artist A");
    meta.tracks[0].title = EditableField::from_provider("Opening");
    meta.tracks[1].artist = EditableField::from_provider("Artist B");
    meta.tracks[1].title = EditableField::from_provider("Continuum");
    meta.cover_art = Some(CoverArt {
        mime_type: "image/png".into(),
        width: 1,
        height: 1,
        data: vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
        source: "synthetic".into(),
    });
    meta
}

#[test]
fn mymediascanner_compilation_disc2_layout_cue_manifest_and_portable_copy() {
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("Archive");
    let portable_root = dir.path().join("Portable");
    let db_path = dir.path().join("journal.sqlite");

    let service = RipService::new(Journal::open(&db_path).unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim-0", FixtureConfig::default());

    let mut targets = vec![AudioCodec::Flac];
    if Mp3Encoder::is_lame_available() {
        targets.push(AudioCodec::Mp3(Mp3Preset::V0));
    }

    let mut req = RipRequest::default_secure_flac(archive_root.clone());
    req.targets = targets;
    req.portable_root = Some(portable_root.clone());
    req.metadata = Some(night_sessions_disc2_metadata());

    let outcome = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();

    assert!(outcome.manifest.complete);
    assert!(outcome.manifest.complete_lossless_archive);
    assert_eq!(outcome.manifest.tracks.len(), 2);
    assert_eq!(
        outcome.manifest.tracks[0].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK1_SHA256)
    );
    assert_eq!(
        outcome.manifest.tracks[1].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK2_SHA256)
    );

    let expected_album_dir = archive_root.join("Various Artists/1998 - Night Sessions/Disc 02");
    assert_eq!(outcome.archive_dir, expected_album_dir);
    assert!(
        expected_album_dir
            .join("01 - Artist A - Opening.flac")
            .exists()
    );
    assert!(
        expected_album_dir
            .join("02 - Artist B - Continuum.flac")
            .exists()
    );
    assert!(expected_album_dir.join("cover.png").exists());
    assert!(expected_album_dir.join("album.cue").exists());
    assert!(expected_album_dir.join("album.rip.txt").exists());
    assert!(expected_album_dir.join("album.rip.json").exists());

    // Validate CUE resolves every file and physical track number cleanly
    let cue_text = std::fs::read_to_string(expected_album_dir.join("album.cue")).unwrap();
    let parsed_cue = parse_and_validate_cue(&cue_text, Some(&expected_album_dir)).unwrap();
    assert_eq!(parsed_cue.len(), 2);
    assert_eq!(parsed_cue[0].file, "01 - Artist A - Opening.flac");
    assert_eq!(parsed_cue[1].file, "02 - Artist B - Continuum.flac");

    // Portable copy exists separately with NO duplicate CUE in archive
    if Mp3Encoder::is_lame_available() {
        let port_dir = portable_root.join("Various Artists/1998 - Night Sessions/Disc 02");
        assert!(port_dir.join("01 - Artist A - Opening.mp3").exists());
        assert!(port_dir.join("02 - Artist B - Continuum.mp3").exists());
        assert!(!port_dir.join("album.cue").exists());
    }

    // Re-running into the same directory without resume MUST refuse overwrite (no-clobber, FR-13)!
    let err = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap_err();
    assert!(matches!(
        err,
        AppError::Publish(PublishError::TargetAlreadyExists(_))
    ));
}

#[test]
fn crash_injection_at_every_publication_step_reconciles_idempotently_on_resume() {
    let fail_points = [
        FailPoint::AfterTempWrite,
        FailPoint::AfterTempSync,
        FailPoint::AfterFileCommit,
        FailPoint::BeforeManifestPublish,
    ];

    for fp in fail_points {
        let dir = tempdir().unwrap();
        let archive_root = dir.path().join("Archive");
        let db_path = dir.path().join("journal.sqlite");

        // 1. Crash during publication at failpoint `fp`
        let job_id = {
            let service = RipService::new(Journal::open(&db_path).unwrap());
            let mut drive = SimulatedDrive::from_fixture("sim-crash", FixtureConfig::default());
            let mut req = RipRequest::default_secure_flac(archive_root.clone());
            req.fail_point = fp;
            let err = service
                .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
                .unwrap_err();
            assert!(
                matches!(err, AppError::Publish(PublishError::InjectedCrash(x)) if x == fp),
                "expected injected crash at {fp:?}, got {err:?}"
            );
            service.journal().list_jobs().unwrap()[0].job_id.clone()
        };

        // 2. Restart fresh service from SQLite journal and resume the crashed job!
        let service = RipService::new(Journal::open(&db_path).unwrap());
        let mut drive = SimulatedDrive::from_fixture("sim-crash", FixtureConfig::default());
        let mut req = RipRequest::default_secure_flac(archive_root.clone());
        req.resume_job_id = Some(job_id.clone());
        req.fail_point = FailPoint::None;

        let outcome = service
            .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
            .unwrap();
        assert_eq!(outcome.job_id, job_id);
        assert!(
            outcome.manifest.complete_lossless_archive,
            "failed resume after {fp:?}"
        );

        // Verify zero orphaned `.rcr-tmp-*` files remain and all archived files pass offline verify!
        let entries: Vec<String> = std::fs::read_dir(&outcome.archive_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            !entries.iter().any(|n| n.starts_with(".rcr-tmp-")),
            "stale temp file left behind after {fp:?}: {entries:?}"
        );

        let rev = service
            .verify_manifest_offline(outcome.manifest_path.as_ref().unwrap(), true)
            .unwrap();
        assert!(rev.all_passed);
        assert_eq!(rev.entries.len(), 2);
    }
}

#[test]
fn resume_rejects_different_pressing_with_identical_toc_and_firmware_change() {
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("Archive");
    let db_path = dir.path().join("journal.sqlite");
    let service = RipService::new(Journal::open(&db_path).unwrap());

    // Start job on GoldenTwoTrack and crash before finishing
    let mut drive1 = SimulatedDrive::from_fixture("sim-1", FixtureConfig::default());
    let mut req = RipRequest::default_secure_flac(archive_root.clone());
    req.fail_point = FailPoint::BeforeManifestPublish;
    let _ = service.run_rip(&mut drive1, &req, &ExtractionControl::default(), None);
    let job_id = service.journal().list_jobs().unwrap()[0].job_id.clone();

    // Swap in a different pressing (NonPeriodic generator) with the EXACT SAME two-track TOC!
    let mut drive_other_pressing = SimulatedDrive::from_fixture(
        "sim-1",
        FixtureConfig {
            generator: GeneratorKind::NonPeriodic,
            ..FixtureConfig::default()
        },
    );
    req.fail_point = FailPoint::None;
    req.resume_job_id = Some(job_id.clone());
    let err = service
        .run_rip(
            &mut drive_other_pressing,
            &req,
            &ExtractionControl::default(),
            None,
        )
        .unwrap_err();
    assert!(matches!(err, AppError::SessionIdentityMismatch(_)));

    // Change drive firmware on original disc -> also rejected!
    let mut drive_fw = SimulatedDrive::from_fixture("sim-1", FixtureConfig::default());
    drive_fw.profile_mut().key.firmware = "2.00".into();
    let err_fw = service
        .run_rip(&mut drive_fw, &req, &ExtractionControl::default(), None)
        .unwrap_err();
    assert!(matches!(err_fw, AppError::SessionIdentityMismatch(_)));
}

#[test]
fn offline_verify_appends_evidence_and_portable_reencode_needs_no_drive() {
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("Archive");
    let portable_root = dir.path().join("PortableLater");
    let service = RipService::new(Journal::open_in_memory().unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim-v", FixtureConfig::default());

    let req = RipRequest::default_secure_flac(archive_root.clone());
    let outcome = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    let manifest_path = outcome.manifest_path.unwrap();

    // 1. Offline verify passes and appends a ReverificationRecord without modifying original track extraction!
    let rev1 = service
        .verify_manifest_offline(&manifest_path, true)
        .unwrap();
    assert!(rev1.all_passed);
    assert!(
        rev1.entries
            .iter()
            .all(|e| e.status == FileRecheckStatus::Verified)
    );

    // 2. Corrupt Track 1 and delete Track 2 -> distinct Corrupted and Missing diagnoses!
    let t1_path = outcome
        .archive_dir
        .join(&outcome.manifest.tracks[0].artifacts[0].relative_path);
    let t2_path = outcome
        .archive_dir
        .join(&outcome.manifest.tracks[1].artifacts[0].relative_path);

    // First test portable MP3 re-encode BEFORE corrupting (zero optical reads!)
    if Mp3Encoder::is_lame_available() {
        let mp3s = service
            .reencode_portable_from_manifest(&manifest_path, Mp3Preset::V2, &portable_root, None)
            .unwrap();
        assert_eq!(mp3s.len(), 2);
        assert!(mp3s.iter().all(|p| p.exists()));
    }

    let mut raw1 = std::fs::read(&t1_path).unwrap();
    let idx = raw1.len() - 4;
    raw1[idx] ^= 0xAA;
    std::fs::write(&t1_path, &raw1).unwrap();
    std::fs::remove_file(&t2_path).unwrap();

    let rev2 = service
        .verify_manifest_offline(&manifest_path, true)
        .unwrap();
    assert!(!rev2.all_passed);
    assert_eq!(rev2.entries[0].status, FileRecheckStatus::Corrupted);
    assert_eq!(rev2.entries[1].status, FileRecheckStatus::Missing);

    // Manifest now holds BOTH reverification records, while original extraction record is untouched!
    let reloaded: rcr_core::RipManifestV1 =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    assert_eq!(reloaded.reverifications.len(), 2);
    assert_eq!(
        reloaded.tracks[0].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK1_SHA256)
    );
}

#[test]
fn storage_full_drive_lock_symlink_rejection_journal_downgrade_and_privacy_redaction() {
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("Archive");
    let db_path = dir.path().join("journal.sqlite");
    let service = RipService::new(Journal::open(&db_path).unwrap());

    // 1. Storage full preflight blocks BEFORE writing anything (FR-13)
    let mut drive = SimulatedDrive::from_fixture("sim-full", FixtureConfig::default());
    let mut req = RipRequest::default_secure_flac(archive_root.clone());
    req.simulated_free_bytes = Some(1024);
    let err = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap_err();
    assert!(matches!(
        err,
        AppError::Publish(PublishError::InsufficientSpace { .. })
    ));

    // 2. Drive lock prevents concurrent jobs and app-initiated eject while reading (FR-01, PRD §3)
    {
        let _guard = service.locks().try_lock("sim-full").unwrap();
        assert!(matches!(
            service.locks().try_lock("sim-full"),
            Err(AppError::DriveBusy(_))
        ));
        assert!(matches!(
            service.safe_eject(&mut drive),
            Err(AppError::EjectBlockedWhileReading(_))
        ));
    }
    assert!(service.safe_eject(&mut drive).is_ok());

    // 3. Symlink redirection inside destination tree is rejected (ADR-08 §1)
    #[cfg(unix)]
    {
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&archive_root).unwrap();
        std::os::unix::fs::symlink(&outside, archive_root.join("escape")).unwrap();
        let sym_err =
            resolve_safe_destination(&archive_root, Path::new("escape"), Path::new("01.flac"))
                .unwrap_err();
        assert!(matches!(sym_err, PublishError::UnsafePath(_)));
    }

    // 4. Journal downgrade protection (ADR-08)
    let future_db = dir.path().join("future.sqlite");
    {
        let conn = rusqlite::Connection::open(&future_db).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    assert!(matches!(
        Journal::open(&future_db),
        Err(JournalError::DowngradeRejected { found: 99, .. })
    ));

    // 5. Privacy diagnostic export strips home paths (PRD §7)
    let mut drive_diag = SimulatedDrive::from_fixture("sim-diag", FixtureConfig::default());
    let mut req_ok = RipRequest::default_secure_flac(archive_root.clone());
    req_ok.dry_run_no_publish = true;
    let out = service
        .run_rip(
            &mut drive_diag,
            &req_ok,
            &ExtractionControl::default(),
            None,
        )
        .unwrap();
    let mut m = out.manifest;
    m.warnings
        .push("Error reading /Users/alice/Music/test.flac".into());
    let diag = export_sanitized_diagnostics(&m);
    assert!(!diag.contains("/Users/alice"));
    assert!(diag.contains("<HOME>/Music/test.flac"));

    // 6. clear_history removes journal records without touching user files
    service.journal().clear_history().unwrap();
    assert!(service.journal().list_jobs().unwrap().is_empty());
}

#[test]
fn pre_emphasis_htoa_sibling_wav_portable_manifest_and_mp3_failure_isolation() {
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("Archive");
    let wav_root = dir.path().join("WAV");
    let portable_root = dir.path().join("Portable");

    // 1. Pre-emphasis + HTOA disc: retains exact original PCM and emits explicit warnings (FR-07)
    let mut custom_toc = rcr_core::golden_two_track_toc();
    custom_toc.tracks[0].start_lba = rcr_core::Lba(50); // HTOA before Track 1
    custom_toc.tracks[0].flags.pre_emphasis = rcr_core::TriState::True;

    let cfg = FixtureConfig {
        name: "preemph-htoa".into(),
        custom_toc: Some(custom_toc),
        ..FixtureConfig::default()
    };
    let mut sim = SimulatedDrive::from_fixture("sim:preemph-htoa", cfg);
    let service = RipService::new(Journal::open_in_memory().unwrap());

    let mut req = RipRequest::default_secure_flac(archive_root.clone());
    req.targets = vec![
        AudioCodec::Flac,
        AudioCodec::Wav,
        AudioCodec::Mp3(Mp3Preset::V0),
    ];
    req.wav_root = Some(wav_root.clone());
    req.portable_root = Some(portable_root.clone());
    req.simulate_mp3_failure = true;

    let out = service
        .run_rip(&mut sim, &req, &ExtractionControl::default(), None)
        .unwrap();

    // Lossless archive MUST remain complete & verified even though MP3 failed (FR-09, PRD §7)!
    assert!(out.manifest.complete_lossless_archive);
    assert_eq!(out.portable_errors.len(), 2);
    assert!(
        out.manifest
            .warnings
            .iter()
            .any(|w| w.contains("pre-emphasis")),
        "pre-emphasis warning missing: {:?}",
        out.manifest.warnings
    );
    assert!(
        out.manifest
            .warnings
            .iter()
            .any(|w| w.contains("hidden track one audio")),
        "HTOA warning missing: {:?}",
        out.manifest.warnings
    );
    // Sibling WAV root has WAV files + its own self-contained manifest & CUE (PRD §6)
    assert!(out.cue_path.as_ref().unwrap().exists());
    let wav_album_dir = wav_root.join(out.archive_dir.strip_prefix(&archive_root).unwrap());
    let wav_files: Vec<_> = std::fs::read_dir(&wav_album_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wav"))
        .collect();
    assert_eq!(wav_files.len(), 2);
    assert!(wav_album_dir.join("album.cue").exists());
    assert!(wav_album_dir.join("album.rip.json").exists());
    // Offline verify passes independently on BOTH Archive (FLAC) and sibling WAV manifests!
    assert!(
        service
            .verify_manifest_offline(out.manifest_path.as_ref().unwrap(), false)
            .unwrap()
            .all_passed
    );
    assert!(
        service
            .verify_manifest_offline(&wav_album_dir.join("album.rip.json"), false)
            .unwrap()
            .all_passed
    );

    // 2. When LAME is available and MP3 succeeds, portable.rip.json links back to sourceJobId (PRD §6)
    if rcr_audio::Mp3Encoder::is_lame_available() {
        let dir2 = tempdir().unwrap();
        let mut sim2 = SimulatedDrive::from_fixture("sim:golden", FixtureConfig::default());
        let svc2 = RipService::new(Journal::open_in_memory().unwrap());
        let mut req2 = RipRequest::default_secure_flac(dir2.path().join("Archive"));
        req2.targets = vec![AudioCodec::Flac, AudioCodec::Mp3(Mp3Preset::V0)];
        req2.portable_root = Some(dir2.path().join("Portable"));
        let out2 = svc2
            .run_rip(&mut sim2, &req2, &ExtractionControl::default(), None)
            .unwrap();
        assert!(out2.portable_errors.is_empty());
        let pmanifest_path = out2
            .portable_dir
            .as_ref()
            .unwrap()
            .join("portable.rip.json");
        assert!(pmanifest_path.exists());
        let pjson: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&pmanifest_path).unwrap()).unwrap();
        assert_eq!(pjson["sourceJobId"], out2.job_id);
        assert_eq!(pjson["artifacts"].as_array().unwrap().len(), 2);
    }
}

#[test]
fn real_os_disk_space_preflight_and_resume_preserves_evidence_and_dual_wav() {
    use rcr_app::{preflight_capacity_for_paths, query_available_space_bytes};
    use rcr_core::{ExtractionMode, ExtractionResult, Lba};
    use rcr_drive::{FaultKind, ScriptedFault};

    // 1. Real OS disk space query on a non-existent child path resolves ancestor and rejects impossible requirement!
    let dir = tempdir().unwrap();
    let future_child = dir.path().join("deep/nonexistent/Archive");
    let avail = query_available_space_bytes(&future_child).expect("statvfs should succeed");
    assert!(avail > 0);
    let err = preflight_capacity_for_paths(&[future_child.as_path()], u64::MAX, None).unwrap_err();
    assert!(matches!(err, PublishError::InsufficientSpace { .. }));

    // 2. Burst mode + dual FLAC/WAV interrupted at BeforeManifestPublish -> resume MUST preserve:
    //    - exact min_independent_reads == 0 (NEVER fabricated `2`!)
    //    - exact Burst result
    //    - exact peak_sample and AccurateRip v1/v2 checksums
    //    - sibling WAV reconciliation without clobbering!
    let archive_root = dir.path().join("Archive");
    let wav_root = dir.path().join("WAV");
    let db_path = dir.path().join("journal.sqlite");
    let svc = RipService::new(Journal::open(&db_path).unwrap());
    let mut drive = SimulatedDrive::from_fixture("sim-burst-dual", FixtureConfig::default());

    let mut req = RipRequest::default_secure_flac(archive_root.clone());
    req.mode = ExtractionMode::Burst;
    req.targets = vec![AudioCodec::Flac, AudioCodec::Wav];
    req.wav_root = Some(wav_root.clone());
    req.fail_point = FailPoint::BeforeManifestPublish;

    let first_err = svc.run_rip(&mut drive, &req, &ExtractionControl::default(), None);
    assert!(first_err.is_err());
    let job_id = svc.journal().list_jobs().unwrap()[0].job_id.clone();

    req.resume_job_id = Some(job_id);
    req.fail_point = FailPoint::None;
    let resumed = svc
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    assert!(resumed.manifest.complete);
    assert!(
        !resumed.manifest.complete_lossless_archive,
        "Burst mode must remain complete_lossless_archive = false after resume!"
    );
    for t in &resumed.manifest.tracks {
        assert_eq!(t.extraction.result, ExtractionResult::Burst);
        assert_eq!(
            t.extraction.min_independent_reads, 0,
            "resume must NEVER fabricate min_independent_reads = 2 for Burst!"
        );
        assert!(t.peak_sample.is_some());
        assert!(t.accurate_rip.v1.is_some());
        assert!(t.accurate_rip.v2.is_some());
    }
    let wav_album_dir = wav_root.join(resumed.archive_dir.strip_prefix(&archive_root).unwrap());
    assert!(wav_album_dir.join("album.rip.json").exists());
    assert!(
        svc.verify_manifest_offline(&wav_album_dir.join("album.rip.json"), false)
            .unwrap()
            .all_passed
    );

    // 3. Resume of a Secure track with a recovered sector preserves recovered ProblemRange!
    let dir2 = tempdir().unwrap();
    let cfg_rec = FixtureConfig {
        name: "resume-recovered".into(),
        faults: vec![ScriptedFault {
            lba: Lba(15),
            fault: FaultKind::CorruptByte {
                attempt: Some(1),
                byte_offset: 0,
                xor_mask: 0x55,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive_rec = SimulatedDrive::from_fixture("sim-rec", cfg_rec);
    let svc2 = RipService::new(Journal::open_in_memory().unwrap());
    let mut req2 = RipRequest::default_secure_flac(dir2.path().join("Archive"));
    req2.fail_point = FailPoint::BeforeManifestPublish;
    assert!(
        svc2.run_rip(&mut drive_rec, &req2, &ExtractionControl::default(), None)
            .is_err()
    );
    let job2 = svc2.journal().list_jobs().unwrap()[0].job_id.clone();
    req2.resume_job_id = Some(job2);
    req2.fail_point = FailPoint::None;
    let out2 = svc2
        .run_rip(&mut drive_rec, &req2, &ExtractionControl::default(), None)
        .unwrap();
    assert_eq!(
        out2.manifest.tracks[0].extraction.result,
        ExtractionResult::RecoveredLocal
    );
    assert!(
        !out2.manifest.tracks[0].extraction.recovered.is_empty(),
        "resumed track must preserve recovered evidence ranges!"
    );
    assert!(
        out2.manifest.tracks[0]
            .extraction
            .recovered
            .iter()
            .any(|r| r.start_lba <= Lba(15) && Lba(15) < r.end_lba_exclusive)
    );
    assert!(out2.manifest.complete_lossless_archive);
    assert!(out2.manifest.tracks[0].extraction.min_independent_reads >= 2);

    // 4. Privacy redaction strips Windows C:\Users\..., Unix /Users/... and serial numbers (PRD §7)
    let raw_diag = "Drive: ASUS BW-16D1HT Serial: SI987654321\nPath: C:\\Users\\Alice\\Music\\Archive\nUnix: /Users/bob/Archive\nS/N: SN-99999";
    let clean = rcr_app::sanitize_diagnostic_text(raw_diag);
    assert!(!clean.contains("Alice"));
    assert!(!clean.contains("bob"));
    assert!(!clean.contains("SI987654321"));
    assert!(!clean.contains("SN-99999"));
    assert!(clean.contains("<HOME>\\Music\\Archive"));
    assert!(clean.contains("<HOME>/Archive"));
    assert!(clean.contains("<REDACTED_SERIAL>"));
}
