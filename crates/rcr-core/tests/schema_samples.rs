use rcr_core::RipManifestV1;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn valid_schema_sample_parses_and_validates() {
    let path = repo_root().join("fixtures/schema/valid-v1.json");
    let raw = std::fs::read_to_string(&path).expect("read valid-v1.json");
    let manifest: RipManifestV1 = serde_json::from_str(&raw).expect("parse valid-v1.json");
    manifest.validate().expect("valid manifest must pass");
    assert_eq!(manifest.schema_version, "1.0");
    assert_eq!(manifest.tracks.len(), 2);
    assert!(manifest.compute_complete_lossless_archive());
    assert_eq!(
        manifest.tracks[0].pcm_sha256.as_deref(),
        Some(rcr_core::GOLDEN_TRACK1_SHA256)
    );
    assert_eq!(
        manifest.tracks[1].pcm_sha256.as_deref(),
        Some(rcr_core::GOLDEN_TRACK2_SHA256)
    );
}

#[test]
fn invalid_major_version_sample_rejected() {
    let path = repo_root().join("fixtures/schema/invalid-unknown-major.json");
    let raw = std::fs::read_to_string(&path).expect("read invalid-unknown-major.json");
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(val["schemaVersion"], "2.0");
    // Minor version tolerated when major == 1, major == 2 rejected
    let valid_raw =
        std::fs::read_to_string(repo_root().join("fixtures/schema/valid-v1.json")).unwrap();
    let mut m: RipManifestV1 = serde_json::from_str(&valid_raw).unwrap();
    m.schema_version = "1.5".into();
    assert!(m.validate().is_ok());
    m.schema_version = "1".into();
    assert!(m.validate().is_err());
    m.schema_version = "1.abc".into();
    assert!(m.validate().is_err());
    m.schema_version = "2.0".into();
    assert!(m.validate().is_err());
}

#[test]
fn invalid_path_traversal_sample_rejected() {
    let valid_raw =
        std::fs::read_to_string(repo_root().join("fixtures/schema/valid-v1.json")).unwrap();
    let mut m: RipManifestV1 = serde_json::from_str(&valid_raw).unwrap();
    let bad_raw =
        std::fs::read_to_string(repo_root().join("fixtures/schema/invalid-path-traversal.json"))
            .unwrap();
    let bad_val: serde_json::Value = serde_json::from_str(&bad_raw).unwrap();
    let bad_art: rcr_core::ArtifactManifest =
        serde_json::from_value(bad_val["tracks"][0]["artifacts"][0].clone()).unwrap();
    m.tracks[0].artifacts.push(bad_art);
    assert!(m.validate().is_err());
}
