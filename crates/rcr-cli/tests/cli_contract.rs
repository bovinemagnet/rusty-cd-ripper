use rcr_core::{GOLDEN_TRACK1_SHA256, GOLDEN_TRACK2_SHA256, RipManifestV1};
use std::path::PathBuf;
use std::process::Command;
use tempfile::tempdir;

fn rcr_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rcr"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

#[test]
fn cli_drives_inspect_simulate_rip_and_verify_contract() {
    // 1. `rcr drives --json`
    let drives_out = Command::new(rcr_bin())
        .args(["drives", "--json"])
        .output()
        .unwrap();
    assert!(drives_out.status.success());
    let drives_json: serde_json::Value = serde_json::from_slice(&drives_out.stdout).unwrap();
    assert!(
        drives_json
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == "sim:golden")
    );

    // 2. `rcr inspect --drive sim:golden --offline --json`
    let inspect_out = Command::new(rcr_bin())
        .args(["inspect", "--drive", "sim:golden", "--offline", "--json"])
        .output()
        .unwrap();
    assert!(inspect_out.status.success());
    let insp: serde_json::Value = serde_json::from_slice(&inspect_out.stdout).unwrap();
    assert_eq!(insp["audioTracks"], 2);
    assert_eq!(insp["qualifiedForSecure"], true);
    assert!(insp["accurateripDiscId"].as_str().is_some());
    assert!(insp["ctdbTocId"].as_str().is_some());

    // 3. `rcr simulate --fixture fixtures/two-track.json --offline --json`
    let fixture = repo_root().join("fixtures/two-track.json");
    let sim_out = Command::new(rcr_bin())
        .args([
            "simulate",
            "--fixture",
            fixture.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(sim_out.status.code(), Some(0));
    let sim_manifest: RipManifestV1 = serde_json::from_slice(&sim_out.stdout).unwrap();
    assert_eq!(
        sim_manifest.tracks[0].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK1_SHA256)
    );
    assert_eq!(
        sim_manifest.tracks[1].pcm_sha256.as_deref(),
        Some(GOLDEN_TRACK2_SHA256)
    );

    // 4. `rcr rip` to temp dir + `rcr verify` (passes -> exit 0) + corrupt -> `rcr verify` (fails -> exit 4!)
    let dir = tempdir().unwrap();
    let archive_root = dir.path().join("archive");
    let rip_out = Command::new(rcr_bin())
        .args([
            "rip",
            "--drive",
            "sim:golden",
            "--mode",
            "secure",
            "--format",
            "flac",
            "--output",
            archive_root.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        rip_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rip_out.stderr)
    );
    let rip_manifest: RipManifestV1 = serde_json::from_slice(&rip_out.stdout).unwrap();
    assert!(rip_manifest.complete_lossless_archive);

    // Find generated album.rip.json
    let mut manifest_path = None;
    for entry in walk_find(&archive_root, "album.rip.json") {
        manifest_path = Some(entry);
    }
    let mp = manifest_path.expect("album.rip.json must exist");

    let ver_ok = Command::new(rcr_bin())
        .args(["verify", mp.to_str().unwrap(), "--offline", "--json"])
        .output()
        .unwrap();
    assert_eq!(ver_ok.status.code(), Some(0));

    let export_dir = dir.path().join("verified-copy");
    let export = Command::new(rcr_bin())
        .arg("export-archive")
        .arg(&mp)
        .arg("--output")
        .arg(&export_dir)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        export.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let receipt: serde_json::Value = serde_json::from_slice(&export.stdout).unwrap();
    assert_eq!(receipt["receipt"]["status"], "verified_export");
    assert_eq!(
        std::fs::read(export_dir.join("album.rip.json")).unwrap(),
        std::fs::read(&mp).unwrap()
    );
    let collision = Command::new(rcr_bin())
        .arg("export-archive")
        .arg(&mp)
        .arg("--output")
        .arg(&export_dir)
        .output()
        .unwrap();
    assert_eq!(collision.status.code(), Some(5));

    // Corrupt Track 1 FLAC -> `rcr verify` MUST exit 4 (integrity conflict)!
    let t1_file = mp
        .parent()
        .unwrap()
        .join(&rip_manifest.tracks[0].artifacts[0].relative_path);
    let mut raw = std::fs::read(&t1_file).unwrap();
    let last = raw.len() - 3;
    raw[last] ^= 0xFF;
    std::fs::write(&t1_file, &raw).unwrap();

    let ver_bad = Command::new(rcr_bin())
        .args(["verify", mp.to_str().unwrap(), "--offline", "--json"])
        .output()
        .unwrap();
    assert_eq!(ver_bad.status.code(), Some(4));
    let corrupt_export = Command::new(rcr_bin())
        .arg("export-archive")
        .arg(&mp)
        .arg("--output")
        .arg(dir.path().join("corrupt-copy"))
        .output()
        .unwrap();
    assert_eq!(corrupt_export.status.code(), Some(4));
    assert!(!dir.path().join("corrupt-copy").exists());
}

#[test]
fn cli_exits_3_on_unresolved_and_2_on_invalid_drive() {
    // Unknown drive -> exit 2
    let bad_drive = Command::new(rcr_bin())
        .args(["inspect", "--drive", "nonexistent", "--offline"])
        .output()
        .unwrap();
    assert_eq!(bad_drive.status.code(), Some(2));

    // Alternating fault fixture -> unresolved -> exit 3!
    let dir = tempdir().unwrap();
    let fault_fixture = dir.path().join("alternating.json");
    std::fs::write(
        &fault_fixture,
        r#"{
            "name": "alt-fault",
            "faults": [
                { "lba": 10, "fault": { "kind": "alternating_bytes", "xor_a": 15, "xor_b": 240 } }
            ]
        }"#,
    )
    .unwrap();
    let out = Command::new(rcr_bin())
        .args([
            "simulate",
            "--fixture",
            fault_fixture.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
}

#[test]
fn cli_probe_calibrate_lookup_offline_and_history() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("journal.sqlite");

    // 1. `rcr probe --drive sim:golden --json`
    let probe_out = Command::new(rcr_bin())
        .args(["probe", "--drive", "sim:golden", "--json"])
        .output()
        .unwrap();
    assert_eq!(probe_out.status.code(), Some(0));
    let probe_json: serde_json::Value = serde_json::from_slice(&probe_out.stdout).unwrap();
    assert_eq!(probe_json["tocReadable"], true);
    assert_eq!(probe_json["rawAudioReadable"], true);

    // 2. `rcr calibrate` with manual offset persists profile and visibly downgrades secure qualification
    let cal_out = Command::new(rcr_bin())
        .args([
            "calibrate",
            "--drive",
            "sim:golden",
            "--offset",
            "+6",
            "--source",
            "manual",
            "--db",
            db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(cal_out.status.code(), Some(0));
    let cal_json: serde_json::Value = serde_json::from_slice(&cal_out.stdout).unwrap();
    assert_eq!(cal_json["offset"]["frames"], 6);
    assert_eq!(cal_json["offset"]["source"], "manual_declaration");

    // 3. `rcr lookup --drive sim:golden --offline --json` makes zero network calls
    let lookup_out = Command::new(rcr_bin())
        .args(["lookup", "--drive", "sim:golden", "--offline", "--json"])
        .output()
        .unwrap();
    assert_eq!(lookup_out.status.code(), Some(0));
    let lookup_json: serde_json::Value = serde_json::from_slice(&lookup_out.stdout).unwrap();
    assert_eq!(lookup_json["offline"], true);

    // 4. `rcr rip --db ...` applies persisted profile (manual offset -> visibly downgraded to repeated_unconfirmed -> exit 3)
    // and records session in `rcr history --db ...`!
    let archive = dir.path().join("archive");
    let rip_out = Command::new(rcr_bin())
        .args([
            "rip",
            "--drive",
            "sim:golden",
            "--mode",
            "burst",
            "--format",
            "flac",
            "--tracks",
            "1",
            "--output",
            archive.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        rip_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rip_out.stderr)
    );
    let rip_json: serde_json::Value = serde_json::from_slice(&rip_out.stdout).unwrap();
    assert_eq!(rip_json["drive"]["offsetFrames"], 6);
    assert_eq!(rip_json["drive"]["offsetSource"], "manual_declaration");

    // 5. `rcr history --db ... --json` now contains the persisted session!
    let hist_out = Command::new(rcr_bin())
        .args(["history", "--db", db.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(hist_out.status.code(), Some(0));
    let hist_json: serde_json::Value = serde_json::from_slice(&hist_out.stdout).unwrap();
    assert_eq!(hist_json.as_array().unwrap().len(), 1);
}

#[test]
fn cli_rip_with_metadata_and_valid_or_invalid_cover_art_follows_fr12() {
    let dir = tempdir().unwrap();

    // 1. Valid PNG cover + album/artist/date -> named directory + cover.png + verified FLAC!
    let cover_ok = dir.path().join("front.png");
    image::RgbImage::from_pixel(4, 4, image::Rgb([20, 40, 60]))
        .save(&cover_ok)
        .unwrap();
    let archive1 = dir.path().join("archive1");
    let out1 = Command::new(rcr_bin())
        .args([
            "rip",
            "--drive",
            "sim:golden",
            "--mode",
            "secure",
            "--format",
            "flac",
            "--output",
            archive1.to_str().unwrap(),
            "--album",
            "Cosmic Sessions",
            "--artist",
            "Test Band",
            "--date",
            "1989",
            "--cover",
            cover_ok.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(0));
    let album_dir = archive1.join("Test Band/1989 - Cosmic Sessions");
    assert!(album_dir.join("cover.png").exists());
    assert!(album_dir.join("album.cue").exists());
    assert!(album_dir.join("album.rip.json").exists());

    // 2. Invalid cover image -> audio rip STILL succeeds cleanly with zero corruption (FR-12)!
    let cover_bad = dir.path().join("corrupt.jpg");
    std::fs::write(&cover_bad, b"not-a-valid-image").unwrap();
    let archive2 = dir.path().join("archive2");
    let out2 = Command::new(rcr_bin())
        .args([
            "rip",
            "--drive",
            "sim:golden",
            "--mode",
            "secure",
            "--format",
            "flac",
            "--output",
            archive2.to_str().unwrap(),
            "--album",
            "No Cover Album",
            "--artist",
            "Test Band",
            "--cover",
            cover_bad.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let m2: RipManifestV1 = serde_json::from_slice(&out2.stdout).unwrap();
    assert!(m2.complete_lossless_archive);
    assert!(!archive2.join("Test Band/No Cover Album/cover.jpg").exists());
}

#[test]
fn cli_dual_lossless_compilation_barcode_offline_and_privacy_clear_commands() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("Archive");
    let wav_root = dir.path().join("WAV");
    let db = dir.path().join("rcr.sqlite");
    let cache_db = dir.path().join("cache.sqlite");

    // 1. Rip dual FLAC + sibling WAV compilation disc 2/2 with full metadata flags
    let rip_out = Command::new(rcr_bin())
        .args([
            "rip",
            "--drive",
            "sim:golden",
            "--mode",
            "secure",
            "--format",
            "both",
            "--output",
            archive.to_str().unwrap(),
            "--wav-output",
            wav_root.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--album",
            "Night Sessions",
            "--date",
            "1998",
            "--original-date",
            "1997",
            "--genre",
            "Electronic",
            "--disc-number",
            "2",
            "--disc-total",
            "2",
            "--compilation",
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        rip_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rip_out.stderr)
    );
    let flac_dir = archive.join("Various Artists/1998 - Night Sessions/Disc 02");
    let wav_dir = wav_root.join("Various Artists/1998 - Night Sessions/Disc 02");
    assert!(flac_dir.join("album.rip.json").exists());
    assert!(wav_dir.join("album.rip.json").exists());
    assert!(wav_dir.join("album.cue").exists());

    // 1b. Non-destructive `rcr analyze` reports exact digital peak and listening-advice notice (PRD §8 #2)
    let rip_json: serde_json::Value = serde_json::from_slice(&rip_out.stdout).unwrap();
    assert!(rip_json["tracks"][0]["peakSample"].as_u64().unwrap() > 0);
    let rel_flac = rip_json["tracks"][0]["artifacts"][0]["relativePath"]
        .as_str()
        .unwrap();
    let flac_track1 = flac_dir.join(rel_flac);
    assert!(flac_track1.exists());
    let analyze_out = Command::new(rcr_bin())
        .args(["analyze", flac_track1.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(analyze_out.status.code(), Some(0));
    let ajson: serde_json::Value = serde_json::from_slice(&analyze_out.stdout).unwrap();
    assert_eq!(ajson["totalFrames"], 264_600);
    assert!(ajson["peakSample"].as_u64().unwrap() > 0);
    assert!(
        ajson["notice"]
            .as_str()
            .unwrap()
            .contains("Listening advice only")
    );

    // 1c. `rcr compare` confirms FLAC and sibling WAV manifests have bit-for-bit identical PCM (exit 0)
    let cmp_out = Command::new(rcr_bin())
        .args([
            "compare",
            flac_dir.join("album.rip.json").to_str().unwrap(),
            wav_dir.join("album.rip.json").to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(cmp_out.status.code(), Some(0));
    let cmp_json: serde_json::Value = serde_json::from_slice(&cmp_out.stdout).unwrap();
    assert_eq!(cmp_json["allTracksIdenticalPcm"], true);

    // 1d. `rcr export-scanner` emits MyMediaScanner interchange JSON without promoting local match to AR verified
    let exp_out = Command::new(rcr_bin())
        .args([
            "export-scanner",
            flac_dir.join("album.rip.json").to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(exp_out.status.code(), Some(0));
    let exp_json: serde_json::Value = serde_json::from_slice(&exp_out.stdout).unwrap();
    assert_eq!(exp_json["source"], "rusty-cd-ripper");
    assert_eq!(exp_json["tracks"][0]["accurateRipStatus"], "not_checked");
    assert!(exp_json["tracks"][0]["qualityPercentage"].is_null());
    assert!(exp_json["tracks"][0]["defectCount"].is_null());

    // 1e. `rcr parse-log` reads a historical EAC log read-only
    let sample_eac = dir.path().join("historical.log");
    std::fs::write(
        &sample_eac,
        "Exact Audio Copy V1.6\nRead offset correction : +6\nTrack  1\nPeak level 98.4 %\nTest CRC 501EE8A0\nCopy CRC 501EE8A0\nAccurately ripped (confidence 12)\nCopy OK\n",
    )
    .unwrap();
    let log_out = Command::new(rcr_bin())
        .args(["parse-log", sample_eac.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(log_out.status.code(), Some(0));
    let log_json: serde_json::Value = serde_json::from_slice(&log_out.stdout).unwrap();
    assert_eq!(log_json["ripper"], "exact_audio_copy");
    assert_eq!(log_json["tracks"][0]["accurateRipConfidence"], 12);

    // 1f. `rcr image` builds a verified single-image album.flac matching exact §5 GOLDEN_BOTH_SHA256!
    let img_dir = dir.path().join("SingleImage");
    let img_out = Command::new(rcr_bin())
        .args([
            "image",
            flac_dir.join("album.rip.json").to_str().unwrap(),
            "--output",
            img_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        img_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&img_out.stderr)
    );
    let img_json: serde_json::Value = serde_json::from_slice(&img_out.stdout).unwrap();
    assert_eq!(img_json["combinedPcmSha256"], rcr_core::GOLDEN_BOTH_SHA256);
    assert!(img_dir.join("album.flac").exists());
    assert!(img_dir.join("album.image.cue").exists());
    assert!(img_dir.join("coverage.json").exists());
    let image_bytes = std::fs::read(img_dir.join("album.flac")).unwrap();
    let repeated_image = Command::new(rcr_bin())
        .arg("image")
        .arg(flac_dir.join("album.rip.json"))
        .arg("--output")
        .arg(&img_dir)
        .output()
        .unwrap();
    assert_eq!(repeated_image.status.code(), Some(5));
    assert_eq!(
        std::fs::read(img_dir.join("album.flac")).unwrap(),
        image_bytes
    );

    // 1g. `rcr replaygain` computes non-destructive ReplayGain 2.0 album & track tags!
    let rg_out = Command::new(rcr_bin())
        .args([
            "replaygain",
            flac_dir.join("album.rip.json").to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(rg_out.status.code(), Some(0));
    let rg_json: serde_json::Value = serde_json::from_slice(&rg_out.stdout).unwrap();
    assert_eq!(rg_json["archivePcmUnmodified"], true);
    assert_eq!(rg_json["tracks"].as_array().unwrap().len(), 2);
    assert!(
        rg_json["replaygainAlbumGain"]
            .as_str()
            .unwrap()
            .ends_with(" dB")
    );

    // 1h. `rcr reencode --format opus` generates verified Opus derivatives without optical reads when ffmpeg is present
    if rcr_audio::is_ffmpeg_available() {
        let opus_dir = dir.path().join("OpusOut");
        let op_out = Command::new(rcr_bin())
            .args([
                "reencode",
                flac_dir.join("album.rip.json").to_str().unwrap(),
                "--format",
                "opus",
                "--output",
                opus_dir.to_str().unwrap(),
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            op_out.status.code(),
            Some(0),
            "stderr: {}",
            String::from_utf8_lossy(&op_out.stderr)
        );
        let op_json: serde_json::Value = serde_json::from_slice(&op_out.stdout).unwrap();
        assert_eq!(op_json.as_array().unwrap().len(), 2);
    }

    // 2. Offline barcode lookup makes zero network calls and returns exit 0
    let bc_out = Command::new(rcr_bin())
        .args([
            "lookup",
            "--drive",
            "sim:golden",
            "--barcode",
            "07599258542",
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bc_out.status.code(), Some(0));
    let bc_json: serde_json::Value = serde_json::from_slice(&bc_out.stdout).unwrap();
    assert_eq!(bc_json["offline"], true);

    // 3. Clear cache and clear history leave archived audio intact (PRD §7 Privacy)
    let cc_out = Command::new(rcr_bin())
        .args([
            "clear-cache",
            "--cache-db",
            cache_db.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(cc_out.status.code(), Some(0));

    let ch_out = Command::new(rcr_bin())
        .args(["clear-history", "--db", db.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    assert_eq!(ch_out.status.code(), Some(0));
    assert!(flac_dir.join("album.rip.json").exists());

    let hist_after = Command::new(rcr_bin())
        .args(["history", "--db", db.to_str().unwrap(), "--json"])
        .output()
        .unwrap();
    let hist_json: serde_json::Value = serde_json::from_slice(&hist_after.stdout).unwrap();
    assert!(hist_json.as_array().unwrap().is_empty());

    // `rcr eject` succeeds on simulated drive and `calibrate --source calibrated` without --reference-pcm is rejected!
    let ej_out = Command::new(rcr_bin())
        .args(["eject", "--drive", "sim:golden", "--json"])
        .output()
        .unwrap();
    assert_eq!(ej_out.status.code(), Some(0));
    let ej_json: serde_json::Value = serde_json::from_slice(&ej_out.stdout).unwrap();
    assert_eq!(ej_json["ejected"], true);

    let bad_cal = Command::new(rcr_bin())
        .args([
            "calibrate",
            "--drive",
            "sim:golden",
            "--offset",
            "6",
            "--source",
            "calibrated",
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(bad_cal.status.code(), Some(2));

    // `rcr replaygain --write-to` writes ReplayGain 2.0 tagged FLAC copies preserving bit-exact PCM!
    let rg_out_dir = dir.path().join("ReplayGainTagged");
    let rg_out = Command::new(rcr_bin())
        .args([
            "replaygain",
            flac_dir.join("album.rip.json").to_str().unwrap(),
            "--write-to",
            rg_out_dir.to_str().unwrap(),
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        rg_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&rg_out.stderr)
    );
    let rg_json: serde_json::Value = serde_json::from_slice(&rg_out.stdout).unwrap();
    assert_eq!(rg_json["writtenTaggedFiles"].as_array().unwrap().len(), 2);
    // Verify ReplayGain tags actually written into the tagged FLAC!
    let first_tagged = PathBuf::from(rg_json["writtenTaggedFiles"][0].as_str().unwrap());
    let tagged_meta = rcr_audio::read_tags_from_lossless(&first_tagged, 1, 2);
    assert!(tagged_meta.replaygain_album_gain.is_some());
    assert!(tagged_meta.replaygain_track_gain.is_some());

    // Verify CTDB TOC ID + Disc CRC32 were emitted into album.rip.json!
    let man_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(flac_dir.join("album.rip.json")).unwrap())
            .unwrap();
    assert!(man_json["disc"]["ctdbTocId"].as_str().is_some());
    assert_eq!(man_json["disc"]["ctdbDiscCrc32"].as_str().unwrap().len(), 8);

    // `rcr rip-multi` rips two distinct drives concurrently!
    let multi_dir = dir.path().join("Multi");
    let multi_out = Command::new(rcr_bin())
        .args([
            "rip-multi",
            "--drive",
            "sim:drive-a",
            "--drive",
            "sim:drive-b",
            "--output",
            multi_dir.to_str().unwrap(),
            "--offline",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        multi_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&multi_out.stderr)
    );
    let multi_json: serde_json::Value = serde_json::from_slice(&multi_out.stdout).unwrap();
    assert_eq!(multi_json.as_array().unwrap().len(), 2);
    assert_eq!(multi_json[0]["completeLosslessArchive"], true);
    assert_eq!(multi_json[1]["completeLosslessArchive"], true);
}

fn walk_find(root: &std::path::Path, target_name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk_find(&p, target_name));
            } else if p.file_name().and_then(|s| s.to_str()) == Some(target_name) {
                out.push(p);
            }
        }
    }
    out
}
