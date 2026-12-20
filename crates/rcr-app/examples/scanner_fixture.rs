//! Deterministic, synthetic two-disc compilation for the external scanner acceptance check.
use rcr_app::{Journal, RipRequest, RipService};
use rcr_core::{AlbumMetadata, TrackNumber};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::path::PathBuf::from(std::env::args_os().nth(1).ok_or("output root required")?);
    std::fs::create_dir(&root)?;
    let service = RipService::new(Journal::open(root.join("journal.sqlite"))?);
    for disc in 1..=2 {
        let mut metadata = AlbumMetadata::fallback(
            "scanner-fixture",
            &[TrackNumber::new(1)?, TrackNumber::new(2)?],
        );
        metadata.album.value = "Scanner Compilation".into();
        metadata.album_artist.value = "Various Artists".into();
        metadata.disc_number = disc;
        metadata.disc_total = 2;
        metadata.is_compilation = true;
        metadata.tracks[0].title.value = "Étoile".into();
        metadata.tracks[0].artist.value = "Artist One".into();
        metadata.tracks[1].title.value = "夜の音".into();
        metadata.tracks[1].artist.value = "Artist Two".into();
        let mut req = RipRequest::default_secure_flac(root.join("archive"));
        req.metadata = Some(metadata);
        let mut drive = SimulatedDrive::from_fixture("sim:scanner", FixtureConfig::default());
        let out = service.run_rip(&mut drive, &req, &ExtractionControl::default(), None)?;
        assert!(out.manifest.complete_lossless_archive);
        let manifest = out.manifest_path.unwrap();
        let image = rcr_audio::build_single_image_from_manifest(
            &manifest,
            &root.join("images").join(format!("Disc {disc:02}")),
        )?;
        assert_eq!(image.combined_pcm_sha256, rcr_core::GOLDEN_BOTH_SHA256);
        println!("{}", manifest.display());
    }
    Ok(())
}
