use rcr_app::{ExportError, ExportPhase, Journal, RipRequest, RipService, export_archive};
use rcr_core::{RipManifestV1, TrackNumber};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

fn archive(root: &Path, partial: bool) -> (RipService, PathBuf) {
    let service = RipService::new(Journal::open(root.join("journal.sqlite")).unwrap());
    let mut request = RipRequest::default_secure_flac(root.join("source"));
    if partial {
        request.selected_tracks = Some(vec![TrackNumber::new(2).unwrap()]);
    }
    let mut drive = SimulatedDrive::from_fixture("sim:export", FixtureConfig::default());
    let outcome = service
        .run_rip(&mut drive, &request, &ExtractionControl::default(), None)
        .unwrap();
    (service, outcome.manifest_path.unwrap())
}

fn manifest(path: &Path) -> RipManifestV1 {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_no_stage(root: &Path) {
    assert!(!std::fs::read_dir(root).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rcr-export-")
    }));
}

#[test]
fn full_and_partial_exports_preserve_original_evidence_and_recheck_offline() {
    for partial in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (service, source) = archive(temp.path(), partial);
        let original = std::fs::read(&source).unwrap();
        let parent = source.parent().unwrap();
        std::fs::write(parent.join("cover.png"), b"sidecar bytes").unwrap();
        std::fs::write(parent.join("untracked.txt"), b"not an archive sidecar").unwrap();
        let result = export_archive(
            &source,
            &temp.path().join("copy"),
            &ExtractionControl::default(),
            |_, _| {},
        )
        .unwrap();
        assert_eq!(std::fs::read(&result.manifest_path).unwrap(), original);
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert_eq!(result.receipt.status, "verified_export");
        assert_eq!(
            manifest(&result.manifest_path).selection.full_disc,
            !partial
        );
        assert_eq!(result.directory.join("album.cue").exists(), !partial);
        assert!(!result.directory.join("untracked.txt").exists());
        for file in result.receipt.files {
            let (hash, len) =
                rcr_audio::hash_file_sha256(&result.directory.join(file.relative_path)).unwrap();
            assert_eq!(hash, file.sha256);
            assert_eq!(len, file.byte_length);
        }
        assert!(
            service
                .verify_manifest_offline(&result.manifest_path, false)
                .unwrap()
                .all_passed
        );
        assert_no_stage(temp.path());
    }
}

#[test]
fn corrupt_missing_and_retagged_sources_never_publish() {
    for failure in ["corrupt", "missing", "retagged"] {
        let temp = tempfile::tempdir().unwrap();
        let (_, source) = archive(temp.path(), false);
        let artifact = source
            .parent()
            .unwrap()
            .join(&manifest(&source).tracks[0].artifacts[0].relative_path);
        match failure {
            "missing" => std::fs::remove_file(&artifact).unwrap(),
            "retagged" => {
                let mut bytes = std::fs::read(&artifact).unwrap();
                let pos = bytes
                    .windows(14)
                    .position(|s| s == b"Unknown Artist")
                    .unwrap();
                bytes[pos] = b'u'; // valid tag edit: unchanged PCM is still not an exact copy.
                std::fs::write(&artifact, bytes).unwrap();
            }
            _ => std::fs::write(&artifact, b"broken").unwrap(),
        }
        let dest = temp.path().join("copy");
        assert!(export_archive(&source, &dest, &ExtractionControl::default(), |_, _| {}).is_err());
        assert!(!dest.exists());
        assert_no_stage(temp.path());
    }
}

#[test]
fn wav_archive_exports_with_exact_pcm_and_cue() {
    let temp = tempfile::tempdir().unwrap();
    let service = RipService::new(Journal::open(temp.path().join("journal.sqlite")).unwrap());
    let mut request = RipRequest::default_secure_flac(temp.path().join("source"));
    request.targets = vec![rcr_audio::AudioCodec::Wav];
    let mut drive = SimulatedDrive::from_fixture("sim:export", FixtureConfig::default());
    let original = service
        .run_rip(&mut drive, &request, &ExtractionControl::default(), None)
        .unwrap();
    let copy = export_archive(
        original.manifest_path.as_ref().unwrap(),
        &temp.path().join("copy"),
        &ExtractionControl::default(),
        |_, _| {},
    )
    .unwrap();
    assert!(copy.directory.join("album.cue").exists());
    assert!(
        service
            .verify_manifest_offline(&copy.manifest_path, false)
            .unwrap()
            .all_passed
    );
    assert!(
        copy.receipt
            .files
            .iter()
            .any(|f| f.relative_path.ends_with(".wav"))
    );
}

#[test]
fn cue_cannot_add_duplicate_missing_or_untracked_tracks() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    let parent = source.parent().unwrap();
    let original = std::fs::read_to_string(parent.join("album.cue")).unwrap();
    let first = &manifest(&source).tracks[0].artifacts[0].relative_path;
    std::fs::copy(parent.join(first), parent.join("undeclared.flac")).unwrap();
    let start = original.find("FILE ").unwrap();
    let second = original[start + 5..].find("FILE ").unwrap() + start + 5;
    for cue in [
        original.replace(first, "undeclared.flac"),
        format!("{original}{}", &original[start..second]),
        original[..second].to_owned(),
    ] {
        std::fs::write(parent.join("album.cue"), cue).unwrap();
        assert!(
            export_archive(
                &source,
                &temp.path().join("copy"),
                &ExtractionControl::default(),
                |_, _| {}
            )
            .is_err()
        );
        assert!(!temp.path().join("copy").exists());
        assert_no_stage(temp.path());
    }
}

#[test]
fn cancellation_during_copy_validation_and_before_commit_cleans_up() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    for phase in [
        ExportPhase::Copying,
        ExportPhase::Validating,
        ExportPhase::Committing,
    ] {
        let control = ExtractionControl::default();
        let dest = temp.path().join("copy");
        let mut chunks = 0;
        let result = export_archive(&source, &dest, &control, |current, _| {
            if current == phase {
                chunks += 1;
                if phase != ExportPhase::Copying || chunks == 2 {
                    control.cancel.store(true, Ordering::SeqCst);
                }
            }
        });
        assert!(matches!(result, Err(ExportError::Cancelled)), "{result:?}");
        assert!(!dest.exists());
        assert_no_stage(temp.path());
    }
}

#[test]
fn destination_collision_even_at_commit_never_overwrites_an_empty_directory() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    let dest = temp.path().join("copy");
    let result = export_archive(&source, &dest, &ExtractionControl::default(), |phase, _| {
        if phase == ExportPhase::Committing {
            std::fs::create_dir(&dest).unwrap();
        }
    });
    assert!(matches!(result, Err(ExportError::Io(_))));
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    assert_no_stage(temp.path());
    std::fs::write(dest.join("sentinel"), b"untouched").unwrap();
    assert!(export_archive(&source, &dest, &ExtractionControl::default(), |_, _| {}).is_err());
    assert_eq!(std::fs::read(dest.join("sentinel")).unwrap(), b"untouched");
}

#[test]
fn copied_file_corruption_is_detected_before_commit() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    let dest = temp.path().join("copy");
    let result = export_archive(
        &source,
        &dest,
        &ExtractionControl::default(),
        |phase, path| {
            if phase == ExportPhase::Validating {
                std::fs::write(path, b"corrupted copy").unwrap();
            }
        },
    );
    assert!(
        matches!(result, Err(ExportError::Integrity(_))),
        "{result:?}"
    );
    assert!(!dest.exists());
    assert_no_stage(temp.path());
}

#[test]
fn unsafe_duplicate_and_unanchored_manifests_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    let original = manifest(&source);
    for case in 0..4 {
        let mut bad = original.clone();
        match case {
            0 => bad.tracks[0].artifacts[0].relative_path = "../escape.flac".into(),
            1 => bad.tracks[0].pcm_sha256 = None,
            2 => bad.tracks[1].artifacts = bad.tracks[0].artifacts.clone(),
            _ => bad.tracks.clear(),
        }
        std::fs::write(&source, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(
            export_archive(
                &source,
                &temp.path().join("copy"),
                &ExtractionControl::default(),
                |_, _| {}
            )
            .is_err()
        );
        assert_no_stage(temp.path());
    }
}

#[cfg(unix)]
#[test]
fn source_and_destination_symlinks_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    let (_, source) = archive(temp.path(), false);
    let artifact = source
        .parent()
        .unwrap()
        .join(&manifest(&source).tracks[0].artifacts[0].relative_path);
    let moved = temp.path().join("outside.flac");
    std::fs::rename(&artifact, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &artifact).unwrap();
    let dest = temp.path().join("copy");
    assert!(matches!(
        export_archive(&source, &dest, &ExtractionControl::default(), |_, _| {}),
        Err(ExportError::Invalid(_))
    ));
    std::fs::remove_file(&artifact).unwrap();
    std::fs::rename(moved, &artifact).unwrap();
    std::os::unix::fs::symlink(temp.path().join("nonexistent"), &dest).unwrap();
    assert!(export_archive(&source, &dest, &ExtractionControl::default(), |_, _| {}).is_err());
    assert!(
        std::fs::symlink_metadata(dest)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_no_stage(temp.path());
}
