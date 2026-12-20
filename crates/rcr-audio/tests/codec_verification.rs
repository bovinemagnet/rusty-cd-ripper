use rcr_audio::{
    CueTrackEntry, Encoder, FlacEncoder, Mp3Encoder, Mp3Preset, PcmSpool, TrackTags, WavEncoder,
    generate_per_file_cue, parse_and_validate_cue, recheck_lossless_artifact,
    stream_decode_lossless_frames, verify_lossless_against_source, verify_mp3_derivative,
};
use rcr_core::{
    AlbumMetadata, CoverArt, EditableField, FRAMES_PER_SECTOR, FileRecheckStatus,
    GOLDEN_TRACK1_SHA256, GOLDEN_TRACK2_SHA256, TrackNumber, generate_golden_pcm,
    le_bytes_to_frames,
};
use std::process::Command;
use tempfile::tempdir;

fn sample_tags() -> TrackTags {
    TrackTags {
        album: "Night Sessions".into(),
        title: "Opening".into(),
        artist: "Artist A".into(),
        album_artist: "Various Artists".into(),
        track_number: 1,
        track_total: 2,
        disc_number: 2,
        disc_total: 2,
        date: "1998".into(),
        original_date: "1998".into(),
        genre: "Electronic".into(),
        composer: "Composer X".into(),
        isrc: "USRC12600001".into(),
        musicbrainz_album_id: Some("11111111-1111-4111-8111-111111111111".into()),
        musicbrainz_track_id: Some("22222222-2222-4222-8222-222222222222".into()),
        cover_art: Some(CoverArt {
            mime_type: "image/png".into(),
            width: 1,
            height: 1,
            data: vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A],
            source: "synthetic".into(),
        }),
        ..TrackTags::default()
    }
}

#[test]
fn wav_and_flac_roundtrip_golden_tracks_and_pass_reference_flac_verify() {
    let dir = tempdir().unwrap();
    let t1_frames = (450 * FRAMES_PER_SECTOR) as u64;
    let t1_pcm = generate_golden_pcm(0, t1_frames as i64);

    let spool_path = dir.path().join("track01.pcm");
    let mut spool = PcmSpool::create(&spool_path, t1_frames, true, false).unwrap();
    spool.write_pcm_bytes(&t1_pcm).unwrap();
    let (pcm_sha, _ar) = spool.finalize().unwrap();
    assert_eq!(pcm_sha, GOLDEN_TRACK1_SHA256);

    // 1. WAV round-trip
    let wav_path = dir.path().join("01.wav");
    let mut wav_enc: Box<dyn Encoder> = Box::new(WavEncoder::create(&wav_path).unwrap());
    spool
        .stream_frames(4096, |chunk| wav_enc.write_frames(chunk))
        .unwrap();
    let wav_staged = wav_enc.finish().unwrap();
    assert_eq!(wav_staged.total_frames, t1_frames);
    let wav_ver = verify_lossless_against_source(&wav_path, &pcm_sha, t1_frames).unwrap();
    assert_eq!(wav_ver.decoded_pcm_sha256, GOLDEN_TRACK1_SHA256);

    // 2. FLAC round-trip with tags and embedded picture
    let flac_path = dir.path().join("01.flac");
    let tags = sample_tags();
    let mut flac_enc: Box<dyn Encoder> = Box::new(FlacEncoder::create(&flac_path, &tags).unwrap());
    spool
        .stream_frames(4096, |chunk| flac_enc.write_frames(chunk))
        .unwrap();
    let flac_staged = flac_enc.finish().unwrap();
    assert_eq!(flac_staged.total_frames, t1_frames);

    let flac_ver = verify_lossless_against_source(&flac_path, &pcm_sha, t1_frames).unwrap();
    assert_eq!(flac_ver.decoded_pcm_sha256, GOLDEN_TRACK1_SHA256);
    assert_eq!(flac_ver.sample_rate, 44_100);
    assert_eq!(flac_ver.channels, 2);

    // Cross-check with reference `flac -t` if installed (ADR-07 interoperability check!)
    if let Ok(output) = Command::new("flac")
        .args(["-t", "-s"])
        .arg(&flac_path)
        .output()
    {
        assert!(
            output.status.success(),
            "reference flac -t failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Track 2 check as well
    let t2_pcm = generate_golden_pcm(t1_frames as i64, (2 * t1_frames) as i64);
    let flac2_path = dir.path().join("02.flac");
    let mut flac2 = Box::new(FlacEncoder::create(&flac2_path, &tags).unwrap());
    let frames2 = le_bytes_to_frames(&t2_pcm).unwrap();
    flac2.write_frames(&frames2).unwrap();
    flac2.finish().unwrap();
    let v2 = verify_lossless_against_source(&flac2_path, GOLDEN_TRACK2_SHA256, t1_frames).unwrap();
    assert_eq!(v2.decoded_pcm_sha256, GOLDEN_TRACK2_SHA256);
}

#[test]
fn rejects_changed_sample_swapped_channels_truncated_and_wrong_rate() {
    let dir = tempdir().unwrap();
    let frames = 4096u64;
    let pcm = generate_golden_pcm(0, frames as i64);
    let expected_sha = rcr_core::sha256_hex(&pcm);
    let orig_frames = le_bytes_to_frames(&pcm).unwrap();

    // 1. Changed sample rejected
    let mut altered = orig_frames.clone();
    altered[100][0] = altered[100][0].wrapping_add(1);
    let p_alt = dir.path().join("altered.flac");
    let mut enc = Box::new(FlacEncoder::create(&p_alt, &TrackTags::default()).unwrap());
    enc.write_frames(&altered).unwrap();
    enc.finish().unwrap();
    assert!(verify_lossless_against_source(&p_alt, &expected_sha, frames).is_err());

    // 2. Swapped L/R channels rejected
    let swapped: Vec<[i16; 2]> = orig_frames.iter().map(|&[l, r]| [r, l]).collect();
    let p_swap = dir.path().join("swapped.wav");
    let mut enc_s = Box::new(WavEncoder::create(&p_swap).unwrap());
    enc_s.write_frames(&swapped).unwrap();
    enc_s.finish().unwrap();
    assert!(verify_lossless_against_source(&p_swap, &expected_sha, frames).is_err());

    // 3. Truncated file rejected
    let p_trunc = dir.path().join("truncated.flac");
    let mut enc_t = Box::new(FlacEncoder::create(&p_trunc, &TrackTags::default()).unwrap());
    enc_t
        .write_frames(&orig_frames[..frames as usize - 10])
        .unwrap();
    enc_t.finish().unwrap();
    assert!(verify_lossless_against_source(&p_trunc, &expected_sha, frames).is_err());

    // 4. Wrong sample rate (48 kHz WAV) rejected
    let p_48k = dir.path().join("48k.wav");
    {
        let mut w = hound::WavWriter::create(
            &p_48k,
            hound::WavSpec {
                channels: 2,
                sample_rate: 48_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for &[l, r] in &orig_frames {
            w.write_sample(l).unwrap();
            w.write_sample(r).unwrap();
        }
        w.finalize().unwrap();
    }
    assert!(verify_lossless_against_source(&p_48k, &expected_sha, frames).is_err());
}

#[test]
fn offline_recheck_distinguishes_verified_retagged_corrupted_and_missing() {
    let dir = tempdir().unwrap();
    let frames = 4096u64;
    let pcm = generate_golden_pcm(0, frames as i64);
    let expected_pcm_sha = rcr_core::sha256_hex(&pcm);
    let orig_frames = le_bytes_to_frames(&pcm).unwrap();

    let path = dir.path().join("track.flac");
    let mut tags = sample_tags();
    let mut enc = Box::new(FlacEncoder::create(&path, &tags).unwrap());
    enc.write_frames(&orig_frames).unwrap();
    let staged = enc.finish().unwrap();

    // 1. Original -> Verified
    let (status, _, _, _) =
        recheck_lossless_artifact(&path, &staged.file_sha256, &expected_pcm_sha, frames);
    assert_eq!(status, FileRecheckStatus::Verified);

    // 2. Retagged (different title, identical PCM) -> Retagged!
    tags.title = "Opening (Remastered Tag)".into();
    let mut enc2 = Box::new(FlacEncoder::create(&path, &tags).unwrap());
    enc2.write_frames(&orig_frames).unwrap();
    enc2.finish().unwrap();
    let (status_retag, _, dec_sha, _) =
        recheck_lossless_artifact(&path, &staged.file_sha256, &expected_pcm_sha, frames);
    assert_eq!(status_retag, FileRecheckStatus::Retagged);
    assert_eq!(dec_sha.as_deref(), Some(expected_pcm_sha.as_str()));

    // 3. Bit flip in encoded file -> Corrupted!
    let mut raw = std::fs::read(&path).unwrap();
    let last = raw.len() - 5;
    raw[last] ^= 0xFF;
    std::fs::write(&path, &raw).unwrap();
    let (status_corrupt, _, _, _) =
        recheck_lossless_artifact(&path, &staged.file_sha256, &expected_pcm_sha, frames);
    assert_eq!(status_corrupt, FileRecheckStatus::Corrupted);

    // 4. Deleted file -> Missing!
    std::fs::remove_file(&path).unwrap();
    let (status_missing, _, _, _) =
        recheck_lossless_artifact(&path, &staged.file_sha256, &expected_pcm_sha, frames);
    assert_eq!(status_missing, FileRecheckStatus::Missing);
}

#[test]
fn mp3_derivative_encodes_from_verified_flac_without_disc_reads_and_validates() {
    if !Mp3Encoder::is_lame_available() {
        return;
    }
    let dir = tempdir().unwrap();
    let frames = 44_100u64; // 1 second
    let pcm = generate_golden_pcm(0, frames as i64);
    let orig_frames = le_bytes_to_frames(&pcm).unwrap();
    let tags = sample_tags();

    let flac_path = dir.path().join("source.flac");
    let mut flac_enc = Box::new(FlacEncoder::create(&flac_path, &tags).unwrap());
    flac_enc.write_frames(&orig_frames).unwrap();
    flac_enc.finish().unwrap();

    for preset in [Mp3Preset::V0, Mp3Preset::V2, Mp3Preset::Cbr320] {
        let mp3_path = dir.path().join(format!("portable-{}.mp3", preset.label()));
        let mut mp3_enc: Box<dyn Encoder> =
            Box::new(Mp3Encoder::create(&mp3_path, preset, tags.clone()).unwrap());
        // Decode from verified FLAC — zero optical reads!
        let decoded_count =
            stream_decode_lossless_frames(&flac_path, |chunk| mp3_enc.write_frames(chunk)).unwrap();
        assert_eq!(decoded_count, frames);
        let staged = mp3_enc.finish().unwrap();
        assert!(staged.byte_length > 1000);

        // Verify ID3v2.4 header present + symphonia decodability & length with LAME delay/padding
        let raw_head = std::fs::read(&mp3_path).unwrap();
        assert_eq!(&raw_head[..5], b"ID3\x04\x00");
        let (_sha, _len, mp3_frames) = verify_mp3_derivative(&mp3_path, frames).unwrap();
        assert!(mp3_frames >= frames);
    }
}

#[test]
fn cue_sheet_generation_and_parser_roundtrip() {
    let dir = tempdir().unwrap();
    let t1 = TrackNumber::new(1).unwrap();
    let t2 = TrackNumber::new(2).unwrap();
    let mut meta = AlbumMetadata::fallback("disc", &[t1, t2]);
    meta.album = EditableField::from_provider("Night Sessions");
    meta.album_artist = EditableField::from_provider("Various Artists");
    meta.release_date = EditableField::from_provider("1998");
    meta.genre = EditableField::from_provider("Electronic");
    meta.disc_number = 2;
    meta.disc_total = 2;
    meta.is_compilation = true;

    let f1 = "01 - Artist A - Opening.flac";
    let f2 = "02 - Artist B - Continuum.flac";
    std::fs::write(dir.path().join(f1), b"stub").unwrap();
    std::fs::write(dir.path().join(f2), b"stub").unwrap();

    let entries = vec![
        CueTrackEntry {
            number: t1,
            relative_filename: f1.into(),
            title: "Opening".into(),
            performer: "Artist A".into(),
            isrc: Some("USRC12600001".into()),
        },
        CueTrackEntry {
            number: t2,
            relative_filename: f2.into(),
            title: "Continuum".into(),
            performer: "Artist B".into(),
            isrc: None,
        },
    ];

    // Partial selection omits CUE with explicit error/reason (FR-14)
    assert!(generate_per_file_cue(&meta, "MBID", &entries[..1], false).is_err());

    let cue = generate_per_file_cue(&meta, "MBID", &entries, true).unwrap();
    assert!(cue.contains("REM DISCNUMBER 2\n"));
    assert!(cue.contains("REM TOTALDISCS 2\n"));
    let parsed = parse_and_validate_cue(&cue, Some(dir.path())).unwrap();
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].file, f1);
    assert_eq!(parsed[0].track_number, 1);
    assert_eq!(parsed[0].index01, "00:00:00");
    assert_eq!(parsed[0].performer.as_deref(), Some("Artist A"));
    assert_eq!(parsed[1].file, f2);
    assert_eq!(parsed[1].track_number, 2);
}

#[test]
fn streaming_long_track_encodes_and_verifies_in_bounded_chunks_and_80min_byte_math() {
    // PRD §7 Resources: verify exact 80-minute canonical PCM size (846,720,000 bytes)
    let eighty_min_frames: u64 = 80 * 60 * 44_100;
    assert_eq!(
        rcr_core::ByteCount::from_frames(eighty_min_frames)
            .unwrap()
            .0,
        846_720_000
    );

    // Stream 60 seconds (2,646,000 frames = 10.58 MiB) in 4096-frame bounded chunks without holding full PCM in memory!
    let dir = tempdir().unwrap();
    let total_frames: u64 = 60 * 44_100;
    let spool_path = dir.path().join("long.pcm");
    let mut spool = PcmSpool::create(&spool_path, total_frames, true, true).unwrap();

    let chunk_frames: usize = 4096;
    let mut written: u64 = 0;
    while written < total_frames {
        let take = (total_frames - written).min(chunk_frames as u64);
        let bytes = generate_golden_pcm(written as i64, (written + take) as i64);
        spool.write_pcm_bytes(&bytes).unwrap();
        written += take;
    }
    let (expected_pcm_sha, _ar) = spool.finalize().unwrap();

    let flac_path = dir.path().join("long.flac");
    let mut enc: Box<dyn Encoder> =
        Box::new(FlacEncoder::create(&flac_path, &TrackTags::default()).unwrap());
    spool
        .stream_frames(chunk_frames, |frames| enc.write_frames(frames))
        .unwrap();
    let staged = enc.finish().unwrap();
    assert_eq!(staged.total_frames, total_frames);

    let ver = verify_lossless_against_source(&flac_path, &expected_pcm_sha, total_frames).unwrap();
    assert_eq!(ver.decoded_pcm_sha256, expected_pcm_sha);
    assert_eq!(ver.decoded_frames, total_frames);
}

proptest::proptest! {
    #[test]
    fn cue_parser_never_panics_on_arbitrary_input(text in ".*") {
        let _ = parse_and_validate_cue(&text, None);
    }
}
