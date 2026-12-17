use chrono::{Duration, Utc};
use rcr_core::{
    AccurateRipStatus, Drive, ExtractionMode, ExtractionResult, FRAMES_PER_SECTOR, Lba,
    accuraterip_disc_id, compute_accuraterip, generate_golden_pcm, golden_two_track_layout,
};
use rcr_drive::{
    ExtractionControl, FaultKind, FixtureConfig, ScriptedFault, SimulatedDrive, TrackExtractor,
};
use rcr_providers::{
    AccurateRipError, AccurateRipPressing, AccurateRipTrackRecord, CacheLookup, CachedEntryKind,
    CoverArtClient, CoverArtError, MusicBrainzClient, MusicBrainzError, ProviderCache,
    compare_track_against_pressings, encode_accuraterip_response, fetch_accuraterip_online,
    parse_accuraterip_response, parse_discid_response, validate_cover_art_bytes,
};

#[test]
fn accuraterip_binary_roundtrip_and_systematic_corruption_shows_local_secure_plus_external_mismatch()
 {
    let layout = golden_two_track_layout();
    let ar_disc_id = accuraterip_disc_id(&layout).unwrap();

    let t1_frames = (450 * FRAMES_PER_SECTOR) as i64;
    let t1_pcm = generate_golden_pcm(0, t1_frames);
    let t2_pcm = generate_golden_pcm(t1_frames, 2 * t1_frames);
    let ar1 = compute_accuraterip(&t1_pcm, true, false).unwrap();
    let ar2 = compute_accuraterip(&t2_pcm, false, true).unwrap();

    // Build two pressing records: pressing 1 matches v2 with conf=12, pressing 2 matches v2 with conf=5.
    // Must report confidence=12 (NOT 17 — never sum unrelated matches!).
    let pressings = vec![
        AccurateRipPressing {
            track_count: ar_disc_id.track_count,
            disc_id1: ar_disc_id.disc_id1,
            disc_id2: ar_disc_id.disc_id2,
            cddb_disc_id: ar_disc_id.cddb_disc_id,
            tracks: vec![
                AccurateRipTrackRecord {
                    confidence: 12,
                    crc: ar1.v2,
                    offset_450_crc: 0,
                },
                AccurateRipTrackRecord {
                    confidence: 12,
                    crc: ar2.v2,
                    offset_450_crc: 0,
                },
            ],
        },
        AccurateRipPressing {
            track_count: ar_disc_id.track_count,
            disc_id1: ar_disc_id.disc_id1,
            disc_id2: ar_disc_id.disc_id2,
            cddb_disc_id: ar_disc_id.cddb_disc_id,
            tracks: vec![
                AccurateRipTrackRecord {
                    confidence: 5,
                    crc: ar1.v2,
                    offset_450_crc: 0,
                },
                AccurateRipTrackRecord {
                    confidence: 5,
                    crc: ar2.v2,
                    offset_450_crc: 0,
                },
            ],
        },
    ];

    let wire = encode_accuraterip_response(&pressings);
    let parsed = parse_accuraterip_response(&wire).unwrap();
    assert_eq!(parsed, pressings);

    // Truncated response is MalformedResponse (distinct from absence)
    assert!(matches!(
        parse_accuraterip_response(&wire[..wire.len() - 3]),
        Err(AccurateRipError::MalformedResponse(_))
    ));

    // Clean pressing matches with conf=12 (never summed!)
    let res_ok = compare_track_against_pressings(&ar_disc_id, 1, ar1, true, &parsed);
    assert_eq!(res_ok.status, AccurateRipStatus::Verified);
    assert_eq!(res_ok.confidence, Some(12));

    // Unknown offset -> NotChecked (incomparable), NOT Mismatch
    let res_unk = compare_track_against_pressings(&ar_disc_id, 1, ar1, false, &parsed);
    assert_eq!(res_unk.status, AccurateRipStatus::NotChecked);

    // PRD §7: Systematic corruption on a qualified simulated drive ->
    // Local extraction agrees (SecureLocal), while external reference reports Mismatch!
    let cfg = FixtureConfig {
        name: "systematic-corrupt".into(),
        faults: vec![ScriptedFault {
            lba: Lba(50), // well past the 5-sector AR first-track skip!
            fault: FaultKind::SystematicCorruption {
                byte_offset: 100,
                xor_mask: 0x5A,
            },
        }],
        ..FixtureConfig::default()
    };
    let mut drive = SimulatedDrive::from_fixture("sim-sys", cfg);
    let snap = drive.inspect().unwrap();
    let mut ext = TrackExtractor::default();
    let out = ext
        .extract_track(
            &mut drive,
            &snap,
            &snap.layout.audio_tracks[0],
            ExtractionMode::Secure,
            &ExtractionControl::default(),
            None,
        )
        .unwrap();
    assert_eq!(out.result, ExtractionResult::SecureLocal);

    let corrupt_ar = compute_accuraterip(out.pcm_bytes.as_ref().unwrap(), true, false).unwrap();
    let res_mismatch = compare_track_against_pressings(&ar_disc_id, 1, corrupt_ar, true, &parsed);
    assert_eq!(res_mismatch.status, AccurateRipStatus::Mismatch);
}

#[tokio::test]
async fn accuraterip_online_is_disabled_by_default() {
    let layout = golden_two_track_layout();
    let ar_id = accuraterip_disc_id(&layout).unwrap();
    let res = fetch_accuraterip_online("https://example.invalid", &ar_id).await;
    #[cfg(not(feature = "accuraterip-online"))]
    assert_eq!(res, Err(AccurateRipError::OnlineDisabled));
    #[cfg(feature = "accuraterip-online")]
    assert!(res.is_err());
}

#[test]
fn musicbrainz_two_identical_toc_releases_require_explicit_user_choice() {
    let layout = golden_two_track_layout();
    let sample_json = r#"{
        "releases": [
            {
                "id": "rel-jp-1998",
                "title": "Night Sessions",
                "country": "JP",
                "date": "1998-05-01",
                "barcode": "4988001000011",
                "artist-credit": [{"name": "Various Artists", "joinphrase": ""}],
                "label-info": [{"catalog-number": "CAT-JP-01", "label": {"name": "Tokyo Sound"}}],
                "release-group": {"first-release-date": "1998-04-20"},
                "media": [{
                    "position": 2,
                    "tracks": [
                        {
                            "id": "trk-1", "position": 1, "title": "Opening", "length": 6000,
                            "artist-credit": [
                                {"name": "Artist A", "joinphrase": " & ", "artist": {"id": "a1"}},
                                {"name": "Guest Z", "joinphrase": "", "artist": {"id": "a2"}}
                            ],
                            "recording": {"id": "rec-1", "isrcs": ["USRC12600001"]}
                        },
                        {
                            "id": "trk-2", "position": 2, "title": "Continuum", "length": 6000,
                            "artist-credit": [{"name": "Artist B", "joinphrase": ""}],
                            "recording": {"id": "rec-2", "isrcs": ["USRC12600002"]}
                        }
                    ]
                }]
            },
            {
                "id": "rel-uk-1999",
                "title": "Night Sessions",
                "country": "GB",
                "date": "1999-01-15",
                "barcode": "5012345678900",
                "artist-credit": [{"name": "Various Artists", "joinphrase": ""}],
                "label-info": [{"catalog-number": "CAT-UK-02", "label": {"name": "London Sound"}}],
                "media": [{
                    "position": 1,
                    "tracks": [
                        {"position": 1, "title": "Opening", "length": 6000},
                        {"position": 2, "title": "Continuum", "length": 6000}
                    ]
                }]
            }
        ]
    }"#;

    let candidates = parse_discid_response(sample_json, &layout, true).unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].country.as_deref(), Some("JP"));
    assert_eq!(candidates[0].catalog_number.as_deref(), Some("CAT-JP-01"));
    assert_eq!(candidates[0].label.as_deref(), Some("Tokyo Sound"));
    assert_eq!(candidates[0].medium_position, 2);
    assert_eq!(
        candidates[0].metadata.tracks[0].artist.value,
        "Artist A & Guest Z"
    );
    assert_eq!(candidates[0].metadata.original_date.value, "1998-04-20");
    assert_eq!(candidates[1].country.as_deref(), Some("GB"));
}

#[tokio::test]
async fn provider_cache_ttl_and_offline_zero_network_guarantee() {
    let cache = ProviderCache::open_in_memory().unwrap();
    let t0 = Utc::now();
    cache
        .put_hit("musicbrainz", "discid:abc", r#"{"releases":[]}"#, t0)
        .unwrap();
    cache
        .put_absence("musicbrainz", "discid:missing", t0)
        .unwrap();

    // Fresh hit within 7 days
    assert!(matches!(
        cache
            .get("musicbrainz", "discid:abc", t0 + Duration::days(6), false)
            .unwrap(),
        CacheLookup::Fresh(CachedEntryKind::Hit(_))
    ));
    // Expired hit online -> Miss; offline -> StaleOffline!
    assert_eq!(
        cache
            .get("musicbrainz", "discid:abc", t0 + Duration::days(8), false)
            .unwrap(),
        CacheLookup::Miss
    );
    assert!(matches!(
        cache
            .get("musicbrainz", "discid:abc", t0 + Duration::days(8), true)
            .unwrap(),
        CacheLookup::StaleOffline(CachedEntryKind::Hit(_))
    ));

    // Absence TTL = 1 hour
    assert_eq!(
        cache
            .get(
                "musicbrainz",
                "discid:missing",
                t0 + Duration::minutes(30),
                false
            )
            .unwrap(),
        CacheLookup::Fresh(CachedEntryKind::Absence)
    );
    assert_eq!(
        cache
            .get(
                "musicbrainz",
                "discid:missing",
                t0 + Duration::hours(2),
                false
            )
            .unwrap(),
        CacheLookup::Miss
    );

    // Offline client makes ZERO network calls
    let layout = golden_two_track_layout();
    let mb = MusicBrainzClient::new("https://127.0.0.1:1", true).unwrap();
    assert!(matches!(
        mb.lookup_disc(&layout, None).await,
        Err(MusicBrainzError::OfflineMode)
    ));

    let caa = CoverArtClient::new("https://127.0.0.1:1", true, false).unwrap();
    assert!(matches!(
        caa.fetch_front_cover("11111111-1111-4111-8111-111111111111")
            .await,
        Err(CoverArtError::OfflineMode)
    ));
}

#[tokio::test]
async fn cover_art_validation_rejects_invalid_and_oversized_and_insecure_http() {
    // Rejects non-HTTPS when allow_insecure_localhost is false
    let caa = CoverArtClient::new("http://example.com", false, false).unwrap();
    assert!(matches!(
        caa.fetch_front_cover("mbid").await,
        Err(CoverArtError::InsecureScheme(_))
    ));

    // Rejects garbage bytes
    assert!(matches!(
        validate_cover_art_bytes(b"not an image", "test".into()),
        Err(CoverArtError::InvalidImage(_))
    ));

    // Craft a tiny PNG header claiming 10000x10000 (100 megapixels > 25 MP limit) -> rejected BEFORE decode!
    let mut bomb_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bomb_png.extend_from_slice(&13u32.to_be_bytes());
    bomb_png.extend_from_slice(b"IHDR");
    bomb_png.extend_from_slice(&10_000u32.to_be_bytes()); // width
    bomb_png.extend_from_slice(&10_000u32.to_be_bytes()); // height
    bomb_png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    assert!(matches!(
        validate_cover_art_bytes(&bomb_png, "test".into()),
        Err(CoverArtError::DimensionsExceeded {
            width: 10_000,
            height: 10_000
        })
    ));

    // Valid 1x1 PNG accepted!
    let mut buf = std::io::Cursor::new(Vec::new());
    let img = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
    img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
    let cover = validate_cover_art_bytes(&buf.into_inner(), "local".into()).unwrap();
    assert_eq!(cover.mime_type, "image/png");
    assert_eq!((cover.width, cover.height), (2, 2));
}

#[tokio::test]
async fn rate_limiter_enforces_serial_spacing_without_burst() {
    use rcr_providers::SerialRateLimiter;
    use std::time::{Duration as StdDuration, Instant};

    let limiter = SerialRateLimiter::new(StdDuration::from_millis(40));
    let start = Instant::now();
    let l1 = limiter.clone();
    let l2 = limiter.clone();
    let l3 = limiter.clone();
    let ((), (), ()) = tokio::join!(l1.acquire(), l2.acquire(), l3.acquire());
    // 3 serial starts spaced by 40ms each => >= 75ms total elapsed (no simultaneous burst!)
    assert!(start.elapsed() >= StdDuration::from_millis(75));
}
