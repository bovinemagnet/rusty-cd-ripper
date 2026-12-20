use rcr_app::{Journal, RipRequest, RipService};
use rcr_audio::{build_single_image_from_manifest, read_tags_from_lossless};
use rcr_core::{AlbumMetadata, GOLDEN_BOTH_SHA256, RipManifestV1, TrackNumber};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive};
use std::path::{Path, PathBuf};

#[test]
fn image_cancellation_during_each_phase_cleans_up_and_allows_retry() {
    use rcr_audio::{AudioError, SingleImagePhase, build_single_image_from_manifest_cancellable};
    use std::cell::Cell;
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let original = std::fs::read(&source).unwrap();
    for target in [
        SingleImagePhase::CheckingSources,
        SingleImagePhase::Encoding,
        SingleImagePhase::Finalizing,
        SingleImagePhase::Validating,
        SingleImagePhase::Committing,
    ] {
        let phase = Cell::new(None);
        let checks = Cell::new(0);
        let result = build_single_image_from_manifest_cancellable(
            &source,
            &temp.path().join("image"),
            &|| {
                if phase.get() != Some(target) {
                    return false;
                }
                checks.set(checks.get() + 1);
                // Cancel within chunked work, rather than only at the phase boundary.
                checks.get()
                    >= if target == SingleImagePhase::Committing {
                        1
                    } else {
                        3
                    }
            },
            |current, _| phase.set(Some(current)),
        );
        assert!(
            matches!(result, Err(AudioError::Cancelled)),
            "{target:?}: {result:?}"
        );
        assert_unpublished(temp.path());
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }
    let retry = build_single_image_from_manifest(&source, &temp.path().join("image")).unwrap();
    assert_eq!(retry.combined_pcm_sha256, GOLDEN_BOTH_SHA256);
}

#[test]
fn cancellation_before_start_does_not_touch_the_filesystem() {
    let temp = tempfile::tempdir().unwrap();
    let result = rcr_audio::build_single_image_from_manifest_cancellable(
        &temp.path().join("missing.json"),
        &temp.path().join("parent/image"),
        &|| true,
        |_, _| panic!("no work expected"),
    );
    assert!(matches!(result, Err(rcr_audio::AudioError::Cancelled)));
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn destination_appearing_immediately_before_image_commit_is_preserved() {
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let dest = temp.path().join("image");
    let result = rcr_audio::build_single_image_from_manifest_cancellable(
        &source,
        &dest,
        &|| false,
        |phase, _| {
            if phase == rcr_audio::SingleImagePhase::Committing {
                std::fs::create_dir(&dest).unwrap();
            }
        },
    );
    assert!(matches!(result, Err(rcr_audio::AudioError::Io(_))));
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    std::fs::remove_dir(dest).unwrap();
    assert_unpublished(temp.path());
}

fn archive(root: &Path) -> PathBuf {
    let service = RipService::new(Journal::open_in_memory().unwrap());
    let mut request = RipRequest::default_secure_flac(root.join("archive"));
    let mut metadata = AlbumMetadata::fallback(
        "image",
        &[TrackNumber::new(1).unwrap(), TrackNumber::new(2).unwrap()],
    );
    metadata.disc_number = 2;
    metadata.disc_total = 2;
    metadata.album.value = "Compilation".into();
    metadata.album_artist.value = "Various Artists".into();
    metadata.tracks[0].title.value = "Étoile\nlive".into();
    metadata.tracks[0].artist.value = "Artist One".into();
    metadata.tracks[1].title.value = "夜の音".into();
    metadata.tracks[1].artist.value = "Artist Two".into();
    request.metadata = Some(metadata);
    let mut drive = SimulatedDrive::from_fixture("sim:image", FixtureConfig::default());
    service
        .run_rip(&mut drive, &request, &ExtractionControl::default(), None)
        .unwrap()
        .manifest_path
        .unwrap()
}

fn manifest(path: &Path) -> RipManifestV1 {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_unpublished(root: &Path) {
    assert!(!root.join("image").exists());
    assert!(!std::fs::read_dir(root).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rcr-image-")
    }));
}

#[test]
fn image_preserves_disc_two_metadata_exact_audio_and_cue_boundaries() {
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let original = std::fs::read(&source).unwrap();
    let result = build_single_image_from_manifest(&source, &temp.path().join("image")).unwrap();
    assert_eq!(result.combined_pcm_sha256, GOLDEN_BOTH_SHA256);
    assert_eq!(result.total_frames, 529_200);
    assert_eq!(result.coverage.total_covered_frames, result.total_frames);
    let tags = read_tags_from_lossless(&result.image_flac_path, 1, 2);
    assert_eq!(
        (tags.disc_number, tags.disc_total, tags.track_total),
        (2, 2, 2)
    );
    assert_eq!(tags.album_artist, "Various Artists");
    let cue = std::fs::read_to_string(result.image_cue_path).unwrap();
    assert!(cue.contains("REM DISCNUMBER 2\nREM TOTALDISCS 2\n"));
    assert!(cue.contains("TITLE \"Étoile live\""));
    assert!(cue.contains("PERFORMER \"Artist Two\""));
    let tracks = rcr_audio::parse_and_validate_cue(&cue, Some(&temp.path().join("image"))).unwrap();
    assert_eq!(tracks[0].index01, "00:00:00");
    assert_eq!(tracks[1].index01, "00:06:00");
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn swapped_retagged_corrupt_or_missing_source_cannot_become_a_verified_image() {
    for case in ["swapped", "retagged", "corrupt", "missing"] {
        let temp = tempfile::tempdir().unwrap();
        let source = archive(temp.path());
        let m = manifest(&source);
        let first = source
            .parent()
            .unwrap()
            .join(&m.tracks[0].artifacts[0].relative_path);
        match case {
            "swapped" => {
                let other = source
                    .parent()
                    .unwrap()
                    .join(&m.tracks[1].artifacts[0].relative_path);
                std::fs::copy(other, first).unwrap(); // still a valid FLAC of the same length
            }
            "retagged" => {
                let mut bytes = std::fs::read(&first).unwrap();
                let position = bytes.windows(10).position(|s| s == b"Artist One").unwrap();
                bytes[position] = b'a';
                std::fs::write(first, bytes).unwrap();
            }
            "missing" => std::fs::remove_file(first).unwrap(),
            _ => std::fs::write(first, b"corrupt").unwrap(),
        }
        assert!(
            build_single_image_from_manifest(&source, &temp.path().join("image")).is_err(),
            "{case}"
        );
        assert_unpublished(temp.path());
    }
}

#[test]
fn forged_completeness_and_inconsistent_layout_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let original = manifest(&source);
    for case in 0..5 {
        let mut changed = original.clone();
        match case {
            0 => changed.tracks.swap(0, 1),
            1 => {
                changed.tracks.pop();
            }
            2 => changed.tracks[0].frames -= 1,
            3 => changed.tracks[0].extraction.result = rcr_core::ExtractionResult::Unresolved,
            _ => changed.tracks[0].end_lba_exclusive.0 -= 1,
        }
        std::fs::write(&source, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(build_single_image_from_manifest(&source, &temp.path().join("image")).is_err());
        assert_unpublished(temp.path());
    }
}

#[test]
fn existing_image_directory_is_never_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let destination = temp.path().join("image");
    std::fs::create_dir(&destination).unwrap();
    std::fs::write(destination.join("album.flac"), b"existing archive").unwrap();
    assert!(build_single_image_from_manifest(&source, &destination).is_err());
    assert_eq!(
        std::fs::read(destination.join("album.flac")).unwrap(),
        b"existing archive"
    );
    assert_eq!(std::fs::read_dir(destination).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn image_source_and_destination_symlinks_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let source = archive(temp.path());
    let first = source
        .parent()
        .unwrap()
        .join(&manifest(&source).tracks[0].artifacts[0].relative_path);
    let moved = temp.path().join("outside.flac");
    std::fs::rename(&first, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &first).unwrap();
    assert!(build_single_image_from_manifest(&source, &temp.path().join("image")).is_err());
    assert_unpublished(temp.path());
    std::fs::remove_file(&first).unwrap();
    std::fs::rename(moved, first).unwrap();
    std::os::unix::fs::symlink(temp.path().join("nonexistent"), temp.path().join("image")).unwrap();
    assert!(build_single_image_from_manifest(&source, &temp.path().join("image")).is_err());
    assert!(!temp.path().join("nonexistent").exists());
}
