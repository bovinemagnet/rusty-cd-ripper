use proptest::prelude::*;
use rcr_core::{Lba, OffsetCorrection, OffsetSource, generate_golden_pcm, le_bytes_to_frames};
use rcr_drive::{FixtureConfig, GeneratorKind, SimulatedDrive, calibrate_offset_against_reference};

#[test]
fn offset_calibration_distinguishes_measured_zero_signed_offsets_and_rejects_silence() {
    let ref_bytes = generate_golden_pcm(0, 20 * 588);
    let ref_frames = le_bytes_to_frames(&ref_bytes).unwrap();

    // 1. Measured zero (distinct from Unknown!)
    let mut d0 = SimulatedDrive::from_fixture("cal-0", FixtureConfig::default());
    let res0 = calibrate_offset_against_reference(&mut d0, Lba(10), &ref_frames, Lba(0), 600)
        .unwrap()
        .unwrap();
    assert!(matches!(
        res0,
        OffsetCorrection::Known {
            frames: 0,
            source: OffsetSource::MeasuredZero,
            ..
        }
    ));

    // 2. Signed positive (+6) and negative (-589) offsets detected uniquely
    for k in [-589, -6, 6, 588] {
        let mut dk = SimulatedDrive::from_fixture(
            "cal-k",
            FixtureConfig {
                offset_frames: k,
                ..FixtureConfig::default()
            },
        );
        let res = calibrate_offset_against_reference(&mut dk, Lba(10), &ref_frames, Lba(0), 600)
            .unwrap()
            .unwrap();
        assert!(matches!(
            res,
            OffsetCorrection::Known {
                frames,
                source: OffsetSource::Calibrated,
                ..
            } if frames == k
        ));
    }

    // 3. Silence fixture is ambiguous -> MUST return None (never guess on silence, ADR-04!)
    let silent_ref = vec![[0i16, 0i16]; 20 * 588];
    let mut d_sil = SimulatedDrive::from_fixture(
        "cal-sil",
        FixtureConfig {
            generator: GeneratorKind::Silence,
            ..FixtureConfig::default()
        },
    );
    let res_sil =
        calibrate_offset_against_reference(&mut d_sil, Lba(10), &silent_ref, Lba(0), 100).unwrap();
    assert!(res_sil.is_none());

    // 4. Repeating pattern is ALSO ambiguous -> MUST return None (never guess on repeating patterns, ADR-04 §3 & §5!)
    let rep_ref: Vec<[i16; 2]> = (0..(20 * 588))
        .map(|i| rcr_core::repeating_pattern_frame_at(i as i64))
        .collect();
    let mut d_rep = SimulatedDrive::from_fixture(
        "cal-rep",
        FixtureConfig {
            generator: GeneratorKind::RepeatingPattern,
            ..FixtureConfig::default()
        },
    );
    let res_rep =
        calibrate_offset_against_reference(&mut d_rep, Lba(10), &rep_ref, Lba(0), 100).unwrap();
    assert!(res_rep.is_none());

    // 5. Non-periodic fixture uniquely resolves signed offsets (ADR-04 §5)
    let nonp_ref: Vec<[i16; 2]> = (0..(20 * 588))
        .map(|i| rcr_core::nonperiodic_frame_at(i as i64))
        .collect();
    let mut d_nonp = SimulatedDrive::from_fixture(
        "cal-nonp",
        FixtureConfig {
            generator: GeneratorKind::NonPeriodic,
            offset_frames: -17,
            ..FixtureConfig::default()
        },
    );
    let res_nonp = calibrate_offset_against_reference(&mut d_nonp, Lba(10), &nonp_ref, Lba(0), 100)
        .unwrap()
        .unwrap();
    assert!(matches!(
        res_nonp,
        OffsetCorrection::Known {
            frames: -17,
            source: OffsetSource::Calibrated,
            ..
        }
    ));
}

proptest! {
    #[test]
    fn toc_and_sense_parsers_never_panic_on_arbitrary_fuzz_bytes(data in proptest::collection::vec(any::<u8>(), 0..512)) {
        let _ = rcr_drive::linux::parse_mmc_formatted_toc_lba(&data);
        let _ = rcr_drive::windows::parse_windows_cdrom_toc(&data);
        let _ = rcr_drive::ScsiSense::parse_fixed(&data);
        #[cfg(target_os = "macos")]
        {
            let _ = rcr_drive::macos::parse_apple_cdtoc_bytes(&data);
        }
    }
}
