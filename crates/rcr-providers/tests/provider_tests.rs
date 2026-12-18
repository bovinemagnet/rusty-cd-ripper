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

    let corrupt_ar = compute_accuraterip(&out.read_pcm_bytes().unwrap(), true, false).unwrap();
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

struct ScriptedFetcher {
    responses: std::sync::Mutex<std::collections::VecDeque<rcr_providers::HttpResponse>>,
    seen_urls: std::sync::Mutex<Vec<String>>,
}

impl ScriptedFetcher {
    fn new(responses: Vec<rcr_providers::HttpResponse>) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            responses: std::sync::Mutex::new(responses.into()),
            seen_urls: std::sync::Mutex::new(Vec::new()),
        })
    }
}

impl rcr_providers::HttpFetcher for ScriptedFetcher {
    fn get<'a>(
        &'a self,
        url: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<rcr_providers::HttpResponse, MusicBrainzError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.seen_urls.lock().unwrap().push(url.to_string());
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| MusicBrainzError::Network("no scripted response left".into()))
        })
    }
}

#[tokio::test]
async fn mock_http_musicbrainz_404_fuzzy_fallback_and_503_retry_never_caches_503_as_absence() {
    use rcr_providers::HttpResponse;
    use std::time::Duration as StdDuration;
    let layout = golden_two_track_layout();

    // Scenario 1: Exact discid -> 404 (cached as absence 1h), fuzzy TOC -> 200 with 1 release
    let fuzzy_body = r#"{"releases":[{"id":"fuzzy-1","title":"Fuzzy Edition","country":"AU","date":"2020","artist-credit":[{"name":"Test Artist","joinphrase":""}],"media":[{"position":1,"tracks":[{"position":1,"title":"T1"},{"position":2,"title":"T2"}]}]}]}"#;
    let fetcher1 = ScriptedFetcher::new(vec![
        HttpResponse {
            status: 404,
            retry_after_secs: None,
            body: "{}".into(),
        },
        HttpResponse {
            status: 200,
            retry_after_secs: None,
            body: fuzzy_body.into(),
        },
    ]);

    let cache = ProviderCache::open_in_memory().unwrap();
    let client = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        fetcher1.clone(),
        false,
        StdDuration::from_millis(5),
        StdDuration::from_millis(5),
    );
    let outcome = client.lookup_disc(&layout, Some(&cache)).await.unwrap();
    assert!(outcome.fuzzy_toc_fallback);
    assert_eq!(outcome.candidates.len(), 1);
    assert!(!outcome.candidates[0].exact_disc_id_match);
    assert_eq!(outcome.candidates[0].title, "Fuzzy Edition");
    {
        let urls = fetcher1.seen_urls.lock().unwrap();
        assert_eq!(urls.len(), 2);
        assert!(urls[1].contains("toc=1+2+1050+150+600"));
    }

    // Scenario 2: 503 x 4 -> TransientExhausted (3 retries), and NEVER cached as absence (ADR-06)!
    let fetcher2 = ScriptedFetcher::new(
        (0..4)
            .map(|_| HttpResponse {
                status: 503,
                retry_after_secs: None,
                body: "busy".into(),
            })
            .collect(),
    );
    let cache2 = ProviderCache::open_in_memory().unwrap();
    let client2 = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        fetcher2,
        false,
        StdDuration::from_millis(2),
        StdDuration::from_millis(2),
    );
    let err = client2
        .lookup_disc(&layout, Some(&cache2))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        MusicBrainzError::TransientExhausted {
            retries: 3,
            status: 503
        }
    ));
    let disc_id = rcr_core::musicbrainz_disc_id(&layout).unwrap();
    assert_eq!(
        cache2
            .get(
                "musicbrainz",
                &format!("discid:{disc_id}"),
                Utc::now(),
                false
            )
            .unwrap(),
        CacheLookup::Miss
    );

    // Scenario 3: 503 transient recovers on retry 2 -> cached as Fresh Hit!
    let fetcher3 = ScriptedFetcher::new(vec![
        HttpResponse {
            status: 503,
            retry_after_secs: None,
            body: "busy".into(),
        },
        HttpResponse {
            status: 200,
            retry_after_secs: None,
            body: fuzzy_body.into(),
        },
    ]);
    let client3 = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        fetcher3,
        false,
        StdDuration::from_millis(2),
        StdDuration::from_millis(2),
    );
    let ok = client3.lookup_disc(&layout, Some(&cache2)).await.unwrap();
    assert!(!ok.fuzzy_toc_fallback);
    assert_eq!(ok.candidates.len(), 1);
    assert!(matches!(
        cache2
            .get(
                "musicbrainz",
                &format!("discid:{disc_id}"),
                Utc::now(),
                false
            )
            .unwrap(),
        CacheLookup::Fresh(CachedEntryKind::Hit(_))
    ));

    // Clear metadata cache separately from audio/history (PRD §7 Privacy)
    cache2.clear_all().unwrap();
    assert_eq!(
        cache2
            .get(
                "musicbrainz",
                &format!("discid:{disc_id}"),
                Utc::now(),
                false
            )
            .unwrap(),
        CacheLookup::Miss
    );

    // Barcode & free-text search (FR-10)
    let search_fetcher = ScriptedFetcher::new(vec![
        HttpResponse {
            status: 200,
            retry_after_secs: None,
            body: fuzzy_body.into(),
        },
        HttpResponse {
            status: 200,
            retry_after_secs: None,
            body: fuzzy_body.into(),
        },
    ]);
    let search_client = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        search_fetcher.clone(),
        false,
        StdDuration::from_millis(2),
        StdDuration::from_millis(2),
    );
    let bc_res = search_client
        .lookup_by_barcode("07599-25854-2", &layout)
        .await
        .unwrap();
    assert_eq!(bc_res.candidates.len(), 1);
    let text_res = search_client
        .search_releases("Cosmic Thing", &layout)
        .await
        .unwrap();
    assert_eq!(text_res.candidates.len(), 1);
    let urls = search_fetcher.seen_urls.lock().unwrap();
    assert!(urls[0].contains("barcode%3A07599258542") || urls[0].contains("barcode:07599258542"));
    assert!(urls.iter().any(|u| u.contains("Cosmic")));
}

#[tokio::test]
async fn online_fresh_absence_cache_skips_network_and_release_mbid_enriches_genre_and_composer() {
    use rcr_providers::{HttpFetcher, HttpResponse};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration as StdDuration;

    struct LocalMockFetcher {
        responses: Mutex<VecDeque<Result<HttpResponse, MusicBrainzError>>>,
        seen_urls: Mutex<Vec<String>>,
    }
    impl HttpFetcher for LocalMockFetcher {
        fn get<'a>(
            &'a self,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<HttpResponse, MusicBrainzError>>
                    + Send
                    + 'a,
            >,
        > {
            self.seen_urls.lock().unwrap().push(url.to_string());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(MusicBrainzError::Network("unexpected call".into())));
            Box::pin(async move { next })
        }
    }

    let layout = golden_two_track_layout();
    let cache = ProviderCache::open_in_memory().unwrap();
    let disc_id = rcr_core::musicbrainz_disc_id(&layout).unwrap();

    // 1. Seed a fresh 404 absence in cache -> online lookup MUST return empty from cache with 0 HTTP calls!
    cache
        .put_absence("musicbrainz", &format!("discid:{disc_id}"), Utc::now())
        .unwrap();
    let zero_fetcher = Arc::new(LocalMockFetcher {
        responses: Mutex::new(VecDeque::new()),
        seen_urls: Mutex::new(Vec::new()),
    });
    let client_zero = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        zero_fetcher.clone(),
        false,
        StdDuration::from_millis(1),
        StdDuration::from_millis(1),
    );
    let absent = client_zero
        .lookup_disc(&layout, Some(&cache))
        .await
        .unwrap();
    assert!(absent.from_cache);
    assert!(absent.candidates.is_empty());
    assert!(zero_fetcher.seen_urls.lock().unwrap().is_empty());

    // 2. lookup_release_by_mbid parses genre + composer + tracks cleanly
    let full_release = r#"{
        "id": "rel-enriched-1",
        "title": "Enriched Suite",
        "date": "2001-03-04",
        "genres": [{"name": "Classical", "count": 5}],
        "artist-credit": [{"name": "Ensemble", "joinphrase": "", "artist": {"id": "a1"}}],
        "media": [{
            "position": 1,
            "tracks": [
                {
                    "id": "t1", "position": 1, "title": "Movement I", "length": 6000,
                    "recording": {
                        "id": "rec1", "isrcs": ["US123"],
                        "relations": [{"type": "composer", "artist": {"name": "J. S. Bach"}}]
                    }
                },
                {
                    "id": "t2", "position": 2, "title": "Movement II", "length": 8000,
                    "recording": {"id": "rec2", "isrcs": []}
                }
            ]
        }]
    }"#;
    let rel_fetcher = Arc::new(LocalMockFetcher {
        responses: Mutex::new(VecDeque::from(vec![Ok(HttpResponse {
            status: 200,
            body: full_release.into(),
            retry_after_secs: None,
        })])),
        seen_urls: Mutex::new(Vec::new()),
    });
    let client_rel = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        rel_fetcher,
        false,
        StdDuration::from_millis(1),
        StdDuration::from_millis(1),
    );
    let cand = client_rel
        .lookup_release_by_mbid("rel-enriched-1", &layout, Some(&cache))
        .await
        .unwrap()
        .expect("release candidate");
    assert_eq!(cand.metadata.genre.value, "Classical");
    assert_eq!(cand.metadata.tracks[0].composer.value, "J. S. Bach");
    assert_eq!(cand.track_count, 2);
}

#[tokio::test]
async fn multidisc_filtering_empty_field_normalization_ranking_isrcs_and_cached_search_lookup() {
    use rcr_providers::{HttpFetcher, HttpResponse, parse_discid_response_for_disc};
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::time::Duration as StdDuration;

    struct QueueFetcher {
        responses: Mutex<VecDeque<Result<HttpResponse, MusicBrainzError>>>,
        seen_urls: Mutex<Vec<String>>,
    }
    impl HttpFetcher for QueueFetcher {
        fn get<'a>(
            &'a self,
            url: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<HttpResponse, MusicBrainzError>>
                    + Send
                    + 'a,
            >,
        > {
            self.seen_urls.lock().unwrap().push(url.to_string());
            let next = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Err(MusicBrainzError::Network("unexpected network call".into()))
                });
            Box::pin(async move { next })
        }
    }

    let layout = golden_two_track_layout();
    let disc_id = rcr_core::musicbrainz_disc_id(&layout).unwrap();

    // 1. Multi-disc release + empty optional fields + candidate ranking (lowest Δms first!)
    let payload = format!(
        r#"{{
            "releases": [
                {{
                    "id": "rel-slower",
                    "title": "Cosmic Thing",
                    "country": "US",
                    "date": "1997",
                    "barcode": "",
                    "label-info": [{{"catalog-number": "   ", "label": {{"name": ""}}}}],
                    "artist-credit": [{{"name": "The B-52's", "joinphrase": "", "artist": {{"id": "a1"}}}}],
                    "media": [
                        {{
                            "position": 1,
                            "discs": [{{"id": "{disc_id}"}}],
                            "tracks": [
                                {{"id": "t1", "position": 1, "title": "Track One", "length": 8500, "recording": {{"id": "r1", "isrcs": ["USWB18900001"]}}}},
                                {{"id": "t2", "position": 2, "title": "Track Two", "length": 10000, "recording": {{"id": "r2", "isrcs": []}}}}
                            ]
                        }},
                        {{
                            "position": 2,
                            "discs": [{{"id": "other-disc-id"}}],
                            "tracks": [
                                {{"id": "t3", "position": 1, "title": "Bonus Disc Track", "length": 99999}}
                            ]
                        }}
                    ]
                }},
                {{
                    "id": "rel-exact-timing",
                    "title": "Cosmic Thing",
                    "country": "FR",
                    "date": "1989",
                    "barcode": "075992585422",
                    "label-info": [{{"catalog-number": "7599-25854-2", "label": {{"name": "Reprise Records"}}}}],
                    "artist-credit": [{{"name": "The B-52's", "joinphrase": "", "artist": {{"id": "a1"}}}}],
                    "media": [
                        {{
                            "position": 1,
                            "discs": [{{"id": "{disc_id}"}}],
                            "tracks": [
                                {{"id": "t1b", "position": 1, "title": "Track One", "length": 6000, "recording": {{"id": "r1b", "isrcs": ["USWB18900001"]}}}},
                                {{"id": "t2b", "position": 2, "title": "Track Two", "length": 6000, "recording": {{"id": "r2b", "isrcs": ["USWB18900002"]}}}}
                            ]
                        }}
                    ]
                }}
            ]
        }}"#
    );

    let parsed = parse_discid_response_for_disc(&payload, &layout, true, Some(&disc_id)).unwrap();
    // Disc 2 of rel-slower was filtered out because Disc 1 matched the exact queried disc_id!
    assert_eq!(parsed.len(), 2);
    // Closest duration match (0ms diff) is ranked FIRST; slower (2500ms diff) second!
    assert_eq!(parsed[0].release_mbid, "rel-exact-timing");
    assert_eq!(parsed[0].max_duration_diff_ms, Some(0));
    assert_eq!(parsed[0].metadata.tracks[0].isrc.value, "USWB18900001");
    assert_eq!(parsed[0].metadata.tracks[1].isrc.value, "USWB18900002");

    assert_eq!(parsed[1].release_mbid, "rel-slower");
    assert_eq!(parsed[1].medium_position, 1);
    assert_eq!(parsed[1].medium_count, 2);
    // Empty/whitespace optional strings normalized to None!
    assert_eq!(parsed[1].barcode, None);
    assert_eq!(parsed[1].catalog_number, None);
    assert_eq!(parsed[1].label, None);

    // 2. Live lookup requests `+isrcs` and caches fuzzy TOC + barcode search for offline reuse!
    let cache = ProviderCache::open_in_memory().unwrap();
    let fetcher = Arc::new(QueueFetcher {
        responses: Mutex::new(VecDeque::from(vec![
            // Exact discid 404 -> fuzzy TOC 200
            Ok(HttpResponse {
                status: 404,
                body: "{}".into(),
                retry_after_secs: None,
            }),
            Ok(HttpResponse {
                status: 200,
                body: payload.clone(),
                retry_after_secs: None,
            }),
            // Barcode search 200
            Ok(HttpResponse {
                status: 200,
                body: payload,
                retry_after_secs: None,
            }),
        ])),
        seen_urls: Mutex::new(Vec::new()),
    });

    let online = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        fetcher.clone(),
        false,
        StdDuration::from_millis(1),
        StdDuration::from_millis(1),
    );
    let fuzzy = online.lookup_disc(&layout, Some(&cache)).await.unwrap();
    assert!(fuzzy.fuzzy_toc_fallback);
    assert!(fuzzy.requires_user_selection);
    assert!(!fuzzy.from_cache);

    let bc_online = online
        .lookup_by_barcode_cached("075992585422", &layout, Some(&cache))
        .await
        .unwrap();
    assert!(!bc_online.from_cache);
    assert!(bc_online.candidates.len() >= 2);

    {
        let urls = fetcher.seen_urls.lock().unwrap();
        assert!(urls[0].contains("+isrcs"), "discid URL must request +isrcs");
        assert!(
            urls[1].contains("+isrcs"),
            "fuzzy TOC URL must request +isrcs"
        );
        assert_eq!(urls.len(), 3);
    }

    // 3. Offline client serves BOTH cached fuzzy TOC and cached barcode search with ZERO network calls!
    let offline = MusicBrainzClient::with_fetcher(
        "https://musicbrainz.test/ws/2",
        fetcher.clone(),
        true,
        StdDuration::from_millis(1),
        StdDuration::from_millis(1),
    );
    let fuzzy_offline = offline.lookup_disc(&layout, Some(&cache)).await.unwrap();
    assert!(fuzzy_offline.from_cache);
    assert!(fuzzy_offline.fuzzy_toc_fallback);
    assert!(!fuzzy_offline.candidates.is_empty());

    let bc_offline = offline
        .lookup_by_barcode_cached("075992585422", &layout, Some(&cache))
        .await
        .unwrap();
    assert!(bc_offline.from_cache);
    assert!(!bc_offline.candidates.is_empty());
    assert_eq!(fetcher.seen_urls.lock().unwrap().len(), 3);
}

proptest::proptest! {
    #[test]
    fn accuraterip_and_musicbrainz_parsers_never_panic_on_fuzz_inputs(
        bin in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..512),
        text in ".*"
    ) {
        let _ = parse_accuraterip_response(&bin);
        let layout = golden_two_track_layout();
        let _ = parse_discid_response(&text, &layout, true);
    }
}
