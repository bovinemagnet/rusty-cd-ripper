//! Explicit resource qualification: no physical device, network, or copyrighted PCM.
use rcr_core::{
    DiscSnapshot, Drive, DriveError, DriveProfile, ExtractionMode, ExtractionResult, Lba,
    Observation, ReadRequest, TrackNumber, golden_two_track_toc,
};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive, TrackExtractor};
use std::sync::atomic::Ordering;

struct ConflictingSecondPass(SimulatedDrive);
impl Drive for ConflictingSecondPass {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn profile(&self) -> DriveProfile {
        self.0.profile()
    }
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        self.0.inspect()
    }
    fn eject(&mut self) -> Result<(), DriveError> {
        self.0.eject()
    }
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
        let conflict = req.flags.force_unit_access;
        let mut observation = self.0.read_once(req)?;
        if conflict {
            for sector in observation
                .data
                .as_chunks_mut::<{ rcr_core::BYTES_PER_SECTOR }>()
                .0
            {
                sector[0] ^= 0xff;
            }
        }
        Ok(observation)
    }
}

#[test]
#[ignore = "80-minute disk and memory qualification; run explicitly in release mode"]
fn eighty_minute_track_with_every_sector_disputed_stays_under_memory_budget() {
    let mut toc = golden_two_track_toc();
    toc.tracks.truncate(1);
    toc.last_track = TrackNumber::new(1).unwrap();
    toc.lead_out_lba = Lba(80 * 60 * 75);
    let mut drive = ConflictingSecondPass(SimulatedDrive::from_fixture(
        "sim:80min",
        FixtureConfig {
            custom_toc: Some(toc),
            ..FixtureConfig::default()
        },
    ));
    let snapshot = drive.inspect().unwrap();
    let control = ExtractionControl::default();
    let cancel = control.cancel.clone();
    // The former implementation reached its maximum RAM here, before any recovery freed candidates.
    let mut callback = |done: u32, total: u32, attempts: u32, retrying: bool| {
        if attempts == 2 && done == total && !retrying {
            cancel.store(true, Ordering::SeqCst);
        }
    };
    let _started = std::time::Instant::now();
    let result = TrackExtractor::default()
        .extract_track(
            &mut drive,
            &snapshot,
            &snapshot.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &control,
            Some(&mut callback),
        )
        .unwrap();
    assert_eq!(result.result, ExtractionResult::Cancelled);
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
        let peak = usage.ru_maxrss as u64;
        #[cfg(not(target_os = "macos"))]
        let peak = peak * 1024;
        println!(
            "80-minute all-sector disagreement: peak RSS {} MiB, elapsed {:?}",
            peak / (1024 * 1024),
            _started.elapsed()
        );
        assert!(peak < 256 * 1024 * 1024, "peak RSS {peak} exceeds 256 MiB");
    }
}
