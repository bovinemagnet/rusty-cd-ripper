//! Full 80-minute offline archive qualification. Run separately to measure process peak RSS.
use rcr_app::{Journal, RipRequest, RipService};
use rcr_core::{Lba, TrackNumber, golden_two_track_toc};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive};

#[test]
#[ignore = "80-minute extraction, FLAC encode/decode, and disk/RSS qualification; run explicitly in release mode"]
fn eighty_minute_full_archive_stays_under_memory_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut toc = golden_two_track_toc();
    toc.tracks.truncate(1);
    toc.last_track = TrackNumber::new(1).unwrap();
    toc.lead_out_lba = Lba(80 * 60 * 75);
    let mut drive = SimulatedDrive::from_fixture(
        "sim:80min",
        FixtureConfig {
            custom_toc: Some(toc),
            ..FixtureConfig::default()
        },
    );
    let service = RipService::new(Journal::open(dir.path().join("journal.sqlite")).unwrap());
    let req = RipRequest::default_secure_flac(dir.path().join("archive"));
    let _started = std::time::Instant::now();
    let out = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    assert!(out.manifest.complete_lossless_archive);
    assert_eq!(out.manifest.tracks[0].frames * 4, 846_720_000);
    assert!(
        service
            .verify_manifest_offline(out.manifest_path.as_ref().unwrap(), false)
            .unwrap()
            .all_passed
    );
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let peak = usage.ru_maxrss as u64;
        #[cfg(not(target_os = "macos"))]
        let peak = peak * 1024;
        println!(
            "80-minute secure FLAC archive and offline recheck: peak RSS {} MiB, elapsed {:?}",
            peak / (1024 * 1024),
            _started.elapsed()
        );
        assert!(peak < 256 * 1024 * 1024, "peak RSS {peak} exceeds 256 MiB");
    }
}
