//! Measured cache and alignment evidence for Secure mode (FR-03, ADR-03, ADR-04 §2).

use rcr_core::{
    CachePolicy, CapabilityState, DiscSnapshot, Drive, DriveError, DriveProfile, Lba, Observation,
    OffsetSource, RawToc, ReadRequest, golden_two_track_toc,
};
use rcr_drive::{
    DriveQualificationReport, ExtractionControl, FaultKind, FixtureConfig, GeneratorKind,
    QualifyError, ScriptedFault, SimulatedDrive, qualify_drive_behaviour,
};
use std::sync::atomic::Ordering;

/// A ten-minute disc.
fn long_toc() -> RawToc {
    let mut toc = golden_two_track_toc();
    toc.tracks[1].start_lba = Lba(20_000);
    toc.lead_out_lba = Lba(45_000);
    toc
}

/// A drive with a cache, whose saved profile says nothing about it.
fn cached_drive() -> FixtureConfig {
    FixtureConfig {
        generator: GeneratorKind::NonPeriodic,
        custom_toc: Some(long_toc()),
        cache_sectors: 500,
        accurate_stream: false,
        disc_read_ms: 20,
        ..FixtureConfig::default()
    }
}

fn qualify(cfg: FixtureConfig) -> Result<DriveQualificationReport, QualifyError> {
    let mut drive = SimulatedDrive::from_fixture("sim", cfg);
    qualify_drive_behaviour(&mut drive, &ExtractionControl::default())
}

#[test]
fn a_steady_drive_with_a_clearable_cache_is_proven() {
    let report = qualify(cached_drive()).unwrap();
    assert!(report.cache_eviction_proven, "{:?}", report.notes);
    assert!(report.accurate_stream_proven, "{:?}", report.notes);
    assert!(report.alignment_reads_matched >= 100);
    let caps = &report.updated_profile.caps;
    assert_eq!(caps.accurate_stream, CapabilityState::Tested);
    let CachePolicy::EvictionValidated {
        cache_bound_sectors,
        margin_sectors,
    } = caps.cache_policy
    else {
        panic!("{:?}", caps.cache_policy);
    };
    assert!(cache_bound_sectors >= 500 && margin_sectors > 0);
    assert!(report.updated_profile.cache_test_method.is_some());
    // The simulated offset is a measured zero, so nothing else is missing.
    assert!(report.qualified_for_secure);
}

#[test]
fn an_unknown_offset_still_prevents_qualification() {
    let report = qualify(FixtureConfig {
        offset_unknown: true,
        ..cached_drive()
    })
    .unwrap();
    assert!(report.cache_eviction_proven && report.accurate_stream_proven);
    assert!(!report.qualified_for_secure);
    assert_eq!(
        report.updated_profile.offset.source(),
        OffsetSource::Unknown
    );
    assert!(report.notes.iter().any(|n| n.contains("offset")));
}

#[test]
fn a_cache_too_large_to_clear_is_not_proven() {
    let report = qualify(FixtureConfig {
        cache_sectors: 40_000,
        ..cached_drive()
    })
    .unwrap();
    assert!(!report.cache_eviction_proven);
    // Without knowing which reads came from the disc, alignment proves nothing either.
    assert!(!report.accurate_stream_proven);
    assert_eq!(
        report.updated_profile.caps.cache_policy,
        CachePolicy::Unknown
    );
}

#[test]
fn reads_that_all_take_the_same_time_prove_nothing_and_replace_earlier_claims() {
    // The simulator claims a tested non-caching drive here. The measurement must decide.
    for cache_sectors in [0, 500] {
        let report = qualify(FixtureConfig {
            cache_sectors,
            accurate_stream: true,
            disc_read_ms: 1,
            ..cached_drive()
        })
        .unwrap();
        assert!(!report.cache_eviction_proven && !report.accurate_stream_proven);
        let caps = &report.updated_profile.caps;
        assert_eq!(caps.cache_policy, CachePolicy::Unknown);
        assert_eq!(caps.accurate_stream, CapabilityState::Unknown);
        assert_eq!(report.updated_profile.cache_test_method, None);
        assert!(!report.qualified_for_secure);
    }
}

#[test]
fn audio_that_moves_after_a_seek_is_never_accurate() {
    for seek_jitter_frames in [1, -7, 588] {
        let report = qualify(FixtureConfig {
            seek_jitter_frames,
            accurate_stream: true,
            ..cached_drive()
        })
        .unwrap();
        assert!(!report.accurate_stream_proven, "{seek_jitter_frames}");
        assert_ne!(
            report.updated_profile.caps.accurate_stream,
            CapabilityState::Tested
        );
        assert!(!report.qualified_for_secure);
    }
}

#[test]
fn silence_and_repeating_audio_cannot_prove_alignment() {
    for generator in [GeneratorKind::Silence, GeneratorKind::RepeatingPattern] {
        let report = qualify(FixtureConfig {
            generator,
            ..cached_drive()
        })
        .unwrap();
        assert!(report.cache_eviction_proven && !report.accurate_stream_proven);
        assert_eq!(report.alignment_reads_matched, 0);
    }
}

#[test]
fn a_scratch_is_not_mistaken_for_audio_that_moves() {
    // Each of these sectors reads differently every time, wherever it falls in a read.
    let faults = (100..400).step_by(5).map(|lba| ScriptedFault {
        lba: Lba(lba),
        fault: FaultKind::AlternatingBytes { xor_a: 1, xor_b: 2 },
    });
    let result = qualify(FixtureConfig {
        faults: faults.collect(),
        ..cached_drive()
    });
    assert!(
        matches!(result, Err(QualifyError::NotMeasured(_))),
        "{result:?}"
    );
}

#[test]
fn a_disc_that_cannot_be_measured_is_an_error_so_saved_evidence_survives() {
    let short = qualify(FixtureConfig {
        custom_toc: None,
        ..cached_drive()
    });
    assert!(
        matches!(short, Err(QualifyError::NotMeasured(_))),
        "{short:?}"
    );

    // The test always reads the start of the disc to clear the cache.
    for fault in [
        FaultKind::Uncorrectable { attempt: None },
        FaultKind::ShortTransfer {
            attempt: None,
            truncate_bytes: 4,
        },
        FaultKind::HiddenRetries,
    ] {
        let result = qualify(FixtureConfig {
            faults: vec![ScriptedFault {
                lba: Lba(5),
                fault: fault.clone(),
            }],
            ..cached_drive()
        });
        assert!(
            matches!(result, Err(QualifyError::NotMeasured(_))),
            "{fault:?}: {result:?}"
        );
    }
    let removed = qualify(FixtureConfig {
        faults: vec![ScriptedFault {
            lba: Lba(5),
            fault: FaultKind::MediaRemoved { on_attempt: 1 },
        }],
        ..cached_drive()
    });
    assert!(
        matches!(removed, Err(QualifyError::Drive(DriveError::NoMedia))),
        "{removed:?}"
    );
}

#[test]
fn a_four_megabyte_cache_can_be_cleared_and_alignment_tested() {
    let report = qualify(FixtureConfig {
        cache_sectors: 1_783,
        ..cached_drive()
    })
    .unwrap();
    assert!(report.cache_eviction_proven, "{:?}", report.notes);
    assert!(report.accurate_stream_proven, "{:?}", report.notes);
}

/// Answers as quickly as a cache would once a number of reads have been made.
struct FastAfter(SimulatedDrive, u64);

impl Drive for FastAfter {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn profile(&self) -> DriveProfile {
        self.0.profile()
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        self.0.inspect()
    }
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
        let mut obs = self.0.read_once(req)?;
        if self.0.total_commands() > self.1 {
            obs.elapsed_ms = 1;
        }
        Ok(obs)
    }
    fn eject(&mut self) -> Result<(), DriveError> {
        self.0.eject()
    }
}

#[test]
fn matching_reads_as_quick_as_the_cache_do_not_show_alignment() {
    let run = |slow_reads| {
        let sim = SimulatedDrive::from_fixture("sim", cached_drive());
        let mut drive = FastAfter(sim, slow_reads);
        let report = qualify_drive_behaviour(&mut drive, &ExtractionControl::default()).unwrap();
        (report, drive.0.total_commands())
    };
    let (report, reads) = run(u64::MAX);
    assert!(report.accurate_stream_proven);
    // The last hundred reads are the alignment test's own.
    let (report, _) = run(reads - 50);
    assert!(report.cache_eviction_proven && !report.accurate_stream_proven);
    assert_eq!(
        report.updated_profile.caps.accurate_stream,
        CapabilityState::Unknown
    );
}

/// Cancels after a number of reads.
struct CancelAfter(SimulatedDrive, u32, ExtractionControl);

impl Drive for CancelAfter {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn profile(&self) -> DriveProfile {
        self.0.profile()
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        self.0.inspect()
    }
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
        assert!(self.1 > 0, "read after cancellation");
        self.1 -= 1;
        self.2.cancel.store(self.1 == 0, Ordering::SeqCst);
        self.0.read_once(req)
    }
    fn eject(&mut self) -> Result<(), DriveError> {
        self.0.eject()
    }
}

#[test]
fn cancelling_stops_at_the_next_read() {
    for reads in [1, 30, 300] {
        let control = ExtractionControl::default();
        let sim = SimulatedDrive::from_fixture("sim", cached_drive());
        let mut drive = CancelAfter(sim, reads, control.clone());
        assert_eq!(
            qualify_drive_behaviour(&mut drive, &control),
            Err(QualifyError::Cancelled)
        );
    }
}
