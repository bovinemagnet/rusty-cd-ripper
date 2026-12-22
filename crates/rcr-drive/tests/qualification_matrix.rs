use rcr_core::{
    CachePolicy, Drive, DriveError, ExtractionMode, ExtractionResult, GOLDEN_BOTH_SHA256,
    GOLDEN_TRACK1_SHA256, GOLDEN_TRACK2_SHA256, Lba, ProblemCause, TrackNumber, sha256_hex,
};
use rcr_drive::{
    ExtractionControl, FaultKind, FixtureConfig, GuardConfig, ScriptedFault, ScsiSense,
    SimulatedDrive, TrackExtractor, build_mmc_read_cd_cdb, build_mmc_read_toc_cdb,
    run_readonly_drive_probe,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn golden_two_track_secure_rip_matches_prd_section_5_and_partial_track2_identical() {
    let mut drive = SimulatedDrive::from_fixture("sim-0", FixtureConfig::default());
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    let o1 = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    let o2 = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[1],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();

    assert_eq!(o1.result, ExtractionResult::SecureLocal);
    assert_eq!(o2.result, ExtractionResult::SecureLocal);
    assert_eq!(o1.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
    assert_eq!(o2.pcm_sha256.as_deref(), Some(GOLDEN_TRACK2_SHA256));
    assert!(o1.min_independent_reads >= 2);
    assert!(o2.min_independent_reads >= 2);

    let mut combined = o1.read_pcm_bytes().unwrap();
    combined.extend_from_slice(&o2.read_pcm_bytes().unwrap());
    assert_eq!(sha256_hex(&combined), GOLDEN_BOTH_SHA256);

    // FR-06: Selecting ONLY Track 2 yields identical bytes to Track 2 from a full rip.
    let mut drive_single = SimulatedDrive::from_fixture("sim-t2", FixtureConfig::default());
    let snap2 = drive_single.inspect().unwrap();
    let o2_only = ext
        .extract_track(
            &mut drive_single,
            &snap2,
            snap2.layout.track(TrackNumber::new(2).unwrap()).unwrap(),
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(o2_only.pcm_sha256.as_deref(), Some(GOLDEN_TRACK2_SHA256));
    assert_eq!(o2_only.read_pcm_bytes(), o2.read_pcm_bytes());
}

#[test]
fn offset_correction_restores_exact_hashes_for_all_prd_section_5_offsets() {
    let offsets = [-589, -588, -587, -6, -1, 1, 6, 587, 588, 589];
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    for k in offsets {
        // WITH guards available -> both tracks yield exact §5 SHA-256 digests!
        let cfg = FixtureConfig {
            name: format!("offset-{k}"),
            offset_frames: k,
            guards: GuardConfig {
                lead_in_readable: true,
                lead_out_readable: true,
            },
            ..FixtureConfig::default()
        };
        let mut drive = SimulatedDrive::from_fixture("sim-off", cfg);
        let snap = drive.inspect().unwrap();

        let o1 = ext
            .extract_track(
                &mut drive,
                &snap,
                &snap.layout.audio_tracks[0],
                ExtractionMode::Secure,
                &ctrl,
                None,
            )
            .unwrap();
        let o2 = ext
            .extract_track(
                &mut drive,
                &snap,
                &snap.layout.audio_tracks[1],
                ExtractionMode::Secure,
                &ctrl,
                None,
            )
            .unwrap();

        assert_eq!(
            o1.result,
            ExtractionResult::SecureLocal,
            "offset {k} track 1"
        );
        assert_eq!(
            o2.result,
            ExtractionResult::SecureLocal,
            "offset {k} track 2"
        );
        assert_eq!(
            o1.pcm_sha256.as_deref(),
            Some(GOLDEN_TRACK1_SHA256),
            "offset {k} track 1 sha"
        );
        assert_eq!(
            o2.pcm_sha256.as_deref(),
            Some(GOLDEN_TRACK2_SHA256),
            "offset {k} track 2 sha"
        );
    }
}

#[test]
fn missing_edge_guards_block_affected_track_without_silent_padding() {
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    // Negative offset -6 without lead-in guard: Track 1 blocked, Track 2 succeeds via adjacent Track 1 audio!
    let cfg_neg = FixtureConfig {
        name: "neg-no-guard".into(),
        offset_frames: -6,
        guards: GuardConfig {
            lead_in_readable: false,
            lead_out_readable: false,
        },
        ..FixtureConfig::default()
    };
    let mut drive_neg = SimulatedDrive::from_fixture("sim-neg", cfg_neg);
    let snap = drive_neg.inspect().unwrap();
    let o1 = ext
        .extract_track(
            &mut drive_neg,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    let o2 = ext
        .extract_track(
            &mut drive_neg,
            &snap,
            &snap.layout.audio_tracks[1],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();

    assert_eq!(o1.result, ExtractionResult::Unresolved);
    assert!(!o1.has_pcm());
    assert_eq!(o1.unresolved[0].cause, ProblemCause::UnavailableEdge);
    assert_eq!(o2.result, ExtractionResult::SecureLocal);
    assert_eq!(o2.pcm_sha256.as_deref(), Some(GOLDEN_TRACK2_SHA256));

    // Positive offset +6 without lead-out guard: Track 1 succeeds via adjacent Track 2 audio, Track 2 blocked!
    let cfg_pos = FixtureConfig {
        name: "pos-no-guard".into(),
        offset_frames: 6,
        guards: GuardConfig {
            lead_in_readable: false,
            lead_out_readable: false,
        },
        ..FixtureConfig::default()
    };
    let mut drive_pos = SimulatedDrive::from_fixture("sim-pos", cfg_pos);
    let snap = drive_pos.inspect().unwrap();
    let o1 = ext
        .extract_track(
            &mut drive_pos,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    let o2 = ext
        .extract_track(
            &mut drive_pos,
            &snap,
            &snap.layout.audio_tracks[1],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(o1.result, ExtractionResult::SecureLocal);
    assert_eq!(o1.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
    assert_eq!(o2.result, ExtractionResult::Unresolved);
    assert!(!o2.has_pcm());
}

#[test]
fn one_wrong_sector_then_three_independent_correct_reads_recovers_canonical_digest() {
    // PRD §7: One wrong sector then three matching independent correct reads -> Recovered range logged and canonical digest restored
    let cfg = FixtureConfig {
        name: "recover-1".into(),
        faults: vec![ScriptedFault {
            lba: Lba(100),
            fault: FaultKind::CorruptByte {
                attempt: Some(1),
                byte_offset: 12,
                xor_mask: 0xFF,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-rec", cfg);
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    let o1 = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();

    assert_eq!(o1.result, ExtractionResult::RecoveredLocal);
    assert_eq!(o1.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
    assert_eq!(o1.recovered.len(), 1);
    assert_eq!(o1.recovered[0].start_lba, Lba(100));
    assert_eq!(o1.recovered[0].end_lba_exclusive, Lba(101));
    assert!(o1.unresolved.is_empty());
    assert!(o1.retries >= 2);
}

#[test]
fn alternating_bytes_exhaust_budget_and_block_publication() {
    let cfg = FixtureConfig {
        name: "alternating".into(),
        faults: vec![ScriptedFault {
            lba: Lba(50),
            fault: FaultKind::AlternatingBytes {
                xor_a: 0x0F,
                xor_b: 0xF0,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-alt", cfg);
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    let o1 = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(o1.result, ExtractionResult::Unresolved);
    assert!(!o1.has_pcm());
    assert_eq!(o1.unresolved.len(), 1);
    assert_eq!(o1.unresolved[0].start_lba, Lba(50));
}

#[test]
fn cached_wrong_data_never_earns_secure_badge_while_validated_eviction_recovers() {
    // 1. Caching drive with unknown cache policy: cached corrupt data repeats -> NEVER SecureLocal!
    let cfg_cached = FixtureConfig {
        name: "cached-unqualified".into(),
        cache_sectors: 1024, // larger than 450-sector track!
        faults: vec![ScriptedFault {
            lba: Lba(20),
            fault: FaultKind::CorruptByte {
                attempt: Some(1),
                byte_offset: 0,
                xor_mask: 0xAA,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-cache", cfg_cached);
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    let out = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    // MUST NOT be SecureLocal or RecoveredLocal!
    assert_eq!(out.result, ExtractionResult::RepeatedUnconfirmed);
    assert_eq!(out.min_independent_reads, 0);

    // 2. Caching drive with small cache (64 sectors) and VALIDATED eviction policy (bound=64, margin=32):
    // Eviction reads disjoint audio > 96 sectors, flushing the bad cached sector and recovering exact PCM!
    let cfg_evict = FixtureConfig {
        name: "cached-evictable".into(),
        cache_sectors: 64,
        faults: vec![ScriptedFault {
            lba: Lba(20),
            fault: FaultKind::CorruptByte {
                attempt: Some(1),
                byte_offset: 0,
                xor_mask: 0xAA,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive_ev = SimulatedDrive::from_fixture("sim-evict", cfg_evict);
    drive_ev.profile_mut().caps.cache_policy = CachePolicy::EvictionValidated {
        cache_bound_sectors: 64,
        margin_sectors: 32,
    };
    let snap_ev = drive_ev.inspect().unwrap();
    let out_ev = ext
        .extract_track(
            &mut drive_ev,
            &snap_ev,
            &snap_ev.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(out_ev.result, ExtractionResult::RecoveredLocal);
    assert_eq!(out_ev.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
}

#[test]
fn failed_cache_eviction_never_grants_independent_votes() {
    // Fault every disjoint sector outside Track 1 (LBA 450..1050) so cache eviction reads fail!
    // Must downgrade to RepeatedUnconfirmed rather than silently granting false Independent votes.
    let mut faults = Vec::new();
    for lba in 450..1050 {
        faults.push(ScriptedFault {
            lba: Lba(lba),
            fault: FaultKind::Uncorrectable { attempt: None },
        });
    }
    let cfg = FixtureConfig {
        name: "eviction-failure".into(),
        cache_sectors: 64,
        faults,
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-evict-fail", cfg);
    drive.profile_mut().caps.cache_policy = CachePolicy::EvictionValidated {
        cache_bound_sectors: 64,
        margin_sectors: 32,
    };
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let out = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ExtractionControl::default(),
            None,
        )
        .unwrap();
    assert_eq!(out.result, ExtractionResult::RepeatedUnconfirmed);
    assert!(
        out.warnings
            .iter()
            .any(|w| w.contains("Cache eviction could not read enough disjoint sectors")),
        "expected cache eviction downgrade warning, got: {:?}",
        out.warnings
    );
}

#[test]
fn c2_only_alert_short_transfer_and_hidden_retries_handled_strictly() {
    // C2-only alert on attempt 1 -> triggers rereading and recovers with 3 clean votes
    let cfg_c2 = FixtureConfig {
        name: "c2-alert".into(),
        c2_supported: true,
        faults: vec![ScriptedFault {
            lba: Lba(10),
            fault: FaultKind::C2OnlyAlert { attempt: Some(1) },
        }],
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-c2", cfg_c2);
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();
    let out = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(out.result, ExtractionResult::RecoveredLocal);
    assert_eq!(out.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
    assert_eq!(out.recovered[0].cause, ProblemCause::C2Alert);

    // Short transfer on attempt 1 -> rejected, split to individual sector, recovered on clean reads
    let cfg_short = FixtureConfig {
        name: "short-xfer".into(),
        faults: vec![ScriptedFault {
            lba: Lba(15),
            fault: FaultKind::ShortTransfer {
                attempt: Some(1),
                truncate_bytes: 100,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive_s = SimulatedDrive::from_fixture("sim-short", cfg_short);
    let snap_s = drive_s.inspect().unwrap();
    let out_s = ext
        .extract_track(
            &mut drive_s,
            &snap_s,
            &snap_s.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(out_s.result, ExtractionResult::RecoveredLocal);
    assert_eq!(out_s.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));

    // Hidden retries never earn independent votes -> exhausts budget -> Unresolved
    let cfg_hidden = FixtureConfig {
        name: "hidden-retry".into(),
        faults: vec![ScriptedFault {
            lba: Lba(5),
            fault: FaultKind::HiddenRetries,
        }],
        ..FixtureConfig::default()
    };
    let mut drive_h = SimulatedDrive::from_fixture("sim-hidden", cfg_hidden);
    let snap_h = drive_h.inspect().unwrap();
    let out_h = ext
        .extract_track(
            &mut drive_h,
            &snap_h,
            &snap_h.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(out_h.result, ExtractionResult::Unresolved);
    assert!(!out_h.has_pcm());
}

#[test]
fn test_and_copy_and_burst_and_disconnect_and_cancel() {
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();

    // Test & Copy clean pass
    let mut drive = SimulatedDrive::from_fixture("sim-tc", FixtureConfig::default());
    let snap = drive.inspect().unwrap();
    let tc_ok = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::TestAndCopy,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(tc_ok.result, ExtractionResult::SecureLocal);
    assert_eq!(tc_ok.test_and_copy_match, Some(true));
    assert_eq!(tc_ok.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));
    assert!(tc_ok.min_independent_reads >= 4);

    // Burst mode never grants SecureLocal
    let mut drive_b = SimulatedDrive::from_fixture("sim-burst", FixtureConfig::default());
    let snap_b = drive_b.inspect().unwrap();
    let burst = ext
        .extract_track(
            &mut drive_b,
            &snap_b,
            &snap_b.layout.audio_tracks[0],
            ExtractionMode::Burst,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(burst.result, ExtractionResult::Burst);
    assert_eq!(burst.pcm_sha256.as_deref(), Some(GOLDEN_TRACK1_SHA256));

    // Disconnect mid-read -> Interrupted and stops issuing reads (FR-01)
    let cfg_disc = FixtureConfig {
        name: "disconnect".into(),
        faults: vec![ScriptedFault {
            lba: Lba(100),
            fault: FaultKind::Disconnect { on_attempt: 1 },
        }],
        ..FixtureConfig::default()
    };
    let mut drive_d = SimulatedDrive::from_fixture("sim-disc", cfg_disc);
    let snap_d = drive_d.inspect().unwrap();
    let disc_out = ext
        .extract_track(
            &mut drive_d,
            &snap_d,
            &snap_d.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            None,
        )
        .unwrap();
    assert_eq!(disc_out.result, ExtractionResult::Interrupted);
    assert!(!disc_out.has_pcm());
    assert!(matches!(drive_d.inspect(), Err(DriveError::Disconnected)));

    // Cancellation stops cleanly
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let ctrl_cancel = ExtractionControl {
        cancel: cancel_flag.clone(),
        pause: Arc::new(AtomicBool::new(false)),
    };
    let mut drive_c = SimulatedDrive::from_fixture("sim-cancel", FixtureConfig::default());
    let snap_c = drive_c.inspect().unwrap();
    let cancel_out = ext
        .extract_track(
            &mut drive_c,
            &snap_c,
            &snap_c.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl_cancel,
            None,
        )
        .unwrap();
    assert_eq!(cancel_out.result, ExtractionResult::Cancelled);
    assert_eq!(drive_c.total_commands(), 0);
    assert!(cancel_flag.load(Ordering::SeqCst));
}

#[test]
fn mmc_cdb_builders_sense_decoder_and_probe() {
    let cdb = build_mmc_read_cd_cdb(Lba(450), 16, true);
    assert_eq!(cdb[0], 0xBE);
    assert_eq!(cdb[1], 0x04);
    assert_eq!(i32::from_be_bytes([cdb[2], cdb[3], cdb[4], cdb[5]]), 450);
    assert_eq!(cdb[8], 16);
    assert_eq!(cdb[9], 0x12);

    let toc_cdb = build_mmc_read_toc_cdb(804);
    assert_eq!(toc_cdb[0], 0x43);
    assert_eq!(u16::from_be_bytes([toc_cdb[7], toc_cdb[8]]), 804);

    let cdtext_cdb = rcr_drive::build_mmc_read_cdtext_cdb(4096);
    assert_eq!(cdtext_cdb[0], 0x43);
    assert_eq!(cdtext_cdb[2], 0x05);
    assert_eq!(u16::from_be_bytes([cdtext_cdb[7], cdtext_cdb[8]]), 4096);

    let mut sense_buf = [0u8; 18];
    sense_buf[0] = 0x70;
    sense_buf[2] = 0x02;
    sense_buf[12] = 0x3A;
    let sense = ScsiSense::parse_fixed(&sense_buf).unwrap();
    assert_eq!(sense.to_drive_error(Lba(0)), DriveError::NoMedia);

    let mut drive = SimulatedDrive::from_fixture("sim-probe", FixtureConfig::default());
    let report = run_readonly_drive_probe(&mut drive).unwrap();
    assert!(report.toc_readable);
    assert!(report.raw_audio_readable);
    assert!(report.repeat_read_stable);
    assert!(report.qualified_for_secure);
}

#[test]
fn removed_media_stops_reads_in_every_phase_exactly_like_a_disconnect() {
    // FR-01 & ADR-04 §5: burst, pass A, pass B, recovery rereads and cache eviction.
    let phases = [
        ("burst", ExtractionMode::Burst, 100, 1, false, 0),
        ("pass A", ExtractionMode::Secure, 100, 1, false, 0),
        ("pass B", ExtractionMode::Secure, 100, 2, false, 0),
        ("recovery", ExtractionMode::Secure, 100, 3, true, 0),
        ("eviction", ExtractionMode::Secure, 500, 1, false, 64),
    ];
    for (phase, mode, lba, on_attempt, corrupt_first, cache_sectors) in phases {
        let run = |fault: FaultKind| {
            let mut faults = vec![ScriptedFault {
                lba: Lba(lba),
                fault,
            }];
            if corrupt_first {
                faults.push(ScriptedFault {
                    lba: Lba(lba),
                    fault: FaultKind::CorruptByte {
                        attempt: Some(1),
                        byte_offset: 0,
                        xor_mask: 0xFF,
                    },
                });
            }
            let mut drive = SimulatedDrive::from_fixture(
                "sim-removed",
                FixtureConfig {
                    cache_sectors,
                    faults,
                    ..FixtureConfig::default()
                },
            );
            if cache_sectors > 0 {
                drive.profile_mut().caps.cache_policy = CachePolicy::EvictionValidated {
                    cache_bound_sectors: cache_sectors,
                    margin_sectors: 32,
                };
            }
            let snap = drive.inspect().unwrap();
            let out = TrackExtractor::default()
                .extract_track(
                    &mut drive,
                    &snap,
                    &snap.layout.audio_tracks[0],
                    mode,
                    &ExtractionControl::default(),
                    None,
                )
                .unwrap();
            (out.result, out.has_pcm(), drive.total_commands())
        };
        let disconnected = run(FaultKind::Disconnect { on_attempt });
        assert_eq!(disconnected.0, ExtractionResult::Interrupted, "{phase}");
        assert_eq!(
            run(FaultKind::MediaRemoved { on_attempt }),
            disconnected,
            "{phase}"
        );
    }
}

#[test]
fn cancel_acknowledges_well_within_prd_section_7_250ms_target() {
    let mut drive = SimulatedDrive::from_fixture("sim-cancel-lat", FixtureConfig::default());
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let ctrl = ExtractionControl::default();
    let cancel_handle = ctrl.cancel.clone();
    let mut cancelled_at: Option<std::time::Instant> = None;

    let mut progress = |done: u32, _total: u32, _attempts: u32, _retrying: bool| {
        if done >= 16 && cancelled_at.is_none() {
            cancelled_at = Some(std::time::Instant::now());
            cancel_handle.store(true, Ordering::SeqCst);
        }
    };
    let out = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ctrl,
            Some(&mut progress),
        )
        .unwrap();
    let ack_elapsed = cancelled_at
        .expect("cancel triggered during read")
        .elapsed();
    assert_eq!(out.result, ExtractionResult::Cancelled);
    assert!(
        ack_elapsed < std::time::Duration::from_millis(250),
        "cancel ack took {:?} (>= 250 ms PRD §7 budget)",
        ack_elapsed
    );
}
