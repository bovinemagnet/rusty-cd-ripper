use crate::cache::{CacheLookup, CachedEntryKind, ProviderCache};
use chrono::Utc;
use rcr_core::{
    AlbumMetadata, ArtistCredit, DiscLayout, EditableField, ReleaseCandidate, TrackMetadata,
    TrackNumber, format_artist_credits, musicbrainz_disc_id, musicbrainz_toc_param,
};
use reqwest::StatusCode;
use serde::Deserialize;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub retry_after_secs: Option<u64>,
    pub body: String,
}

/// Transport abstraction for MusicBrainz HTTP requests enabling deterministic zero-socket testing (ADR-01, ADR-06).
pub trait HttpFetcher: Send + Sync {
    fn get<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, MusicBrainzError>> + Send + 'a>>;
}

pub struct ReqwestFetcher {
    http: reqwest::Client,
}

impl HttpFetcher for ReqwestFetcher {
    fn get<'a>(
        &'a self,
        url: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, MusicBrainzError>> + Send + 'a>> {
        Box::pin(async move {
            let resp = self
                .http
                .get(url)
                .send()
                .await
                .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
            let status = resp.status().as_u16();
            let retry_after_secs = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let body = resp
                .text()
                .await
                .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
            Ok(HttpResponse {
                status,
                retry_after_secs,
                body,
            })
        })
    }
}

pub const DEFAULT_MB_BASE_URL: &str = "https://musicbrainz.org/ws/2";
pub const DEFAULT_USER_AGENT: &str =
    "RustyCdRipper/0.1.0 (https://github.com/rusty-cd-ripper/rusty-cd-ripper)";

#[derive(Debug, Error)]
pub enum MusicBrainzError {
    #[error("offline mode enabled: network lookup suppressed")]
    OfflineMode,
    #[error("HTTP/network error: {0}")]
    Network(String),
    #[error("rate-limited or service unavailable after {retries} retries (HTTP {status})")]
    TransientExhausted { retries: u32, status: u16 },
    #[error("failed to parse MusicBrainz JSON response: {0}")]
    Parse(String),
    #[error("unit error: {0}")]
    Unit(#[from] rcr_core::UnitError),
    #[error("cache error: {0}")]
    Cache(#[from] crate::cache::CacheError),
}

/// Shared serial queue enforcing >= `min_interval` between MusicBrainz request starts
/// with NO burst after idle (ADR-06).
#[derive(Clone)]
pub struct SerialRateLimiter {
    min_interval: Duration,
    last_start: Arc<Mutex<Option<Instant>>>,
}

impl SerialRateLimiter {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            min_interval,
            last_start: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn acquire(&self) {
        let mut guard = self.last_start.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        *guard = Some(Instant::now());
    }
}

#[derive(Debug, Clone)]
pub struct LookupOutcome {
    pub candidates: Vec<ReleaseCandidate>,
    pub from_cache: bool,
    pub stale_offline: bool,
    pub fuzzy_toc_fallback: bool,
    /// True when multiple candidates exist and the user MUST explicitly select one (FR-10).
    pub requires_user_selection: bool,
}

pub struct MusicBrainzClient {
    base_url: String,
    fetcher: Arc<dyn HttpFetcher>,
    limiter: SerialRateLimiter,
    offline: bool,
    max_retries: u32,
    base_backoff: Duration,
}

impl MusicBrainzClient {
    pub fn new(base_url: impl Into<String>, offline: bool) -> Result<Self, MusicBrainzError> {
        // All production clients share request-start spacing, including clients on other runtimes.
        static LIMITER: std::sync::OnceLock<SerialRateLimiter> = std::sync::OnceLock::new();
        let mut client = Self::with_timing(
            base_url,
            offline,
            Duration::from_secs(1),
            Duration::from_millis(250),
        )?;
        client.limiter = LIMITER
            .get_or_init(|| SerialRateLimiter::new(Duration::from_secs(1)))
            .clone();
        Ok(client)
    }

    pub fn with_timing(
        base_url: impl Into<String>,
        offline: bool,
        min_request_interval: Duration,
        base_backoff: Duration,
    ) -> Result<Self, MusicBrainzError> {
        let http = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|e| MusicBrainzError::Network(e.to_string()))?;
        Ok(Self::with_fetcher(
            base_url,
            Arc::new(ReqwestFetcher { http }),
            offline,
            min_request_interval,
            base_backoff,
        ))
    }

    pub fn with_fetcher(
        base_url: impl Into<String>,
        fetcher: Arc<dyn HttpFetcher>,
        offline: bool,
        min_request_interval: Duration,
        base_backoff: Duration,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            fetcher,
            limiter: SerialRateLimiter::new(min_request_interval),
            offline,
            max_retries: 3,
            base_backoff,
        }
    }

    /// Look up releases for a physical disc layout (exact Disc ID first, then fuzzy TOC fallback, ADR-06).
    /// Never silently selects between multiple candidates (FR-10).
    /// Never makes network connections in offline mode (PRD §7 Privacy).
    pub async fn lookup_disc(
        &self,
        layout: &DiscLayout,
        cache: Option<&ProviderCache>,
    ) -> Result<LookupOutcome, MusicBrainzError> {
        let disc_id = musicbrainz_disc_id(layout)?;
        let toc_param = musicbrainz_toc_param(layout)?;
        let cache_key = format!("discid:{disc_id}");
        let now = Utc::now();

        if let Some(c) = cache {
            match c.get("musicbrainz", &cache_key, now, self.offline)? {
                CacheLookup::Fresh(CachedEntryKind::Hit(json)) => {
                    let parsed =
                        parse_discid_response_for_disc(&json, layout, true, Some(&disc_id))?;
                    return Ok(LookupOutcome {
                        requires_user_selection: parsed.len() > 1,
                        candidates: parsed,
                        from_cache: true,
                        stale_offline: false,
                        fuzzy_toc_fallback: false,
                    });
                }
                CacheLookup::StaleOffline(CachedEntryKind::Hit(json)) => {
                    let parsed =
                        parse_discid_response_for_disc(&json, layout, true, Some(&disc_id))?;
                    return Ok(LookupOutcome {
                        requires_user_selection: parsed.len() > 1,
                        candidates: parsed,
                        from_cache: true,
                        stale_offline: true,
                        fuzzy_toc_fallback: false,
                    });
                }
                CacheLookup::Fresh(CachedEntryKind::Absence) => {
                    // Exact discid was recently a 404 — check cached fuzzy TOC before returning empty.
                    let toc_cache_key = format!("toc:{toc_param}");
                    match c.get("musicbrainz", &toc_cache_key, now, self.offline)? {
                        CacheLookup::Fresh(CachedEntryKind::Hit(json)) => {
                            let parsed = parse_discid_response(&json, layout, false)?;
                            return Ok(LookupOutcome {
                                requires_user_selection: parsed.len() > 1,
                                candidates: parsed,
                                from_cache: true,
                                stale_offline: false,
                                fuzzy_toc_fallback: true,
                            });
                        }
                        CacheLookup::StaleOffline(CachedEntryKind::Hit(json)) => {
                            let parsed = parse_discid_response(&json, layout, false)?;
                            return Ok(LookupOutcome {
                                requires_user_selection: parsed.len() > 1,
                                candidates: parsed,
                                from_cache: true,
                                stale_offline: true,
                                fuzzy_toc_fallback: true,
                            });
                        }
                        _ => {}
                    }
                    // Honor the 1-hour absence TTL online AND offline (ADR-06) to avoid hammering MusicBrainz for 404 discs.
                    return Ok(LookupOutcome {
                        candidates: Vec::new(),
                        from_cache: true,
                        stale_offline: false,
                        fuzzy_toc_fallback: false,
                        requires_user_selection: false,
                    });
                }
                CacheLookup::StaleOffline(CachedEntryKind::Absence) => {
                    let toc_cache_key = format!("toc:{toc_param}");
                    if let Ok(
                        CacheLookup::Fresh(CachedEntryKind::Hit(json))
                        | CacheLookup::StaleOffline(CachedEntryKind::Hit(json)),
                    ) = c.get("musicbrainz", &toc_cache_key, now, self.offline)
                    {
                        let parsed = parse_discid_response(&json, layout, false)?;
                        return Ok(LookupOutcome {
                            requires_user_selection: parsed.len() > 1,
                            candidates: parsed,
                            from_cache: true,
                            stale_offline: true,
                            fuzzy_toc_fallback: true,
                        });
                    }
                    return Ok(LookupOutcome {
                        candidates: Vec::new(),
                        from_cache: true,
                        stale_offline: true,
                        fuzzy_toc_fallback: false,
                        requires_user_selection: false,
                    });
                }
                CacheLookup::Miss => {}
            }
        }

        if self.offline {
            return Err(MusicBrainzError::OfflineMode);
        }

        let exact_url = format!(
            "{}/discid/{}?fmt=json&inc=recordings+artist-credits+labels+release-groups+genres+isrcs",
            self.base_url, disc_id
        );
        match self.get_with_retry(&exact_url).await? {
            Some(body) => {
                if let Some(c) = cache {
                    let _ = c.put_hit("musicbrainz", &cache_key, &body, Utc::now());
                }
                let candidates =
                    parse_discid_response_for_disc(&body, layout, true, Some(&disc_id))?;
                Ok(LookupOutcome {
                    requires_user_selection: candidates.len() > 1,
                    candidates,
                    from_cache: false,
                    stale_offline: false,
                    fuzzy_toc_fallback: false,
                })
            }
            None => {
                // Exact disc ID returned 404 -> cache absence (1h TTL) and try fuzzy TOC lookup!
                if let Some(c) = cache {
                    let _ = c.put_absence("musicbrainz", &cache_key, Utc::now());
                }
                let toc_cache_key = format!("toc:{toc_param}");
                let encoded_toc = toc_param.replace(' ', "+");
                let fuzzy_url = format!(
                    "{}/discid/{}?toc={}&fmt=json&inc=recordings+artist-credits+labels+release-groups+genres+isrcs",
                    self.base_url, disc_id, encoded_toc
                );
                match self.get_with_retry(&fuzzy_url).await? {
                    Some(body) => {
                        if let Some(c) = cache {
                            let _ = c.put_hit("musicbrainz", &toc_cache_key, &body, Utc::now());
                        }
                        let candidates = parse_discid_response(&body, layout, false)?;
                        Ok(LookupOutcome {
                            requires_user_selection: candidates.len() > 1,
                            candidates,
                            from_cache: false,
                            stale_offline: false,
                            fuzzy_toc_fallback: true,
                        })
                    }
                    None => {
                        if let Some(c) = cache {
                            let _ = c.put_absence("musicbrainz", &toc_cache_key, Utc::now());
                        }
                        Ok(LookupOutcome {
                            candidates: Vec::new(),
                            from_cache: false,
                            stale_offline: false,
                            fuzzy_toc_fallback: true,
                            requires_user_selection: false,
                        })
                    }
                }
            }
        }
    }

    /// Fetch a single release by MBID with full tracklists, genres, and composer relations (ADR-06).
    pub async fn lookup_release_by_mbid(
        &self,
        release_mbid: &str,
        layout: &DiscLayout,
        cache: Option<&ProviderCache>,
    ) -> Result<Option<ReleaseCandidate>, MusicBrainzError> {
        let cache_key = format!("release:{release_mbid}");
        if let Some(c) = cache {
            match c.get("musicbrainz", &cache_key, Utc::now(), self.offline) {
                Ok(CacheLookup::Fresh(CachedEntryKind::Hit(json)))
                | Ok(CacheLookup::StaleOffline(CachedEntryKind::Hit(json))) => {
                    let parsed = parse_single_release_response(&json, layout, false)?;
                    return Ok(parsed.into_iter().next());
                }
                Ok(CacheLookup::Fresh(CachedEntryKind::Absence))
                | Ok(CacheLookup::StaleOffline(CachedEntryKind::Absence)) => {
                    return Ok(None);
                }
                Ok(CacheLookup::Miss) | Err(_) => {}
            }
        }
        if self.offline {
            return Err(MusicBrainzError::OfflineMode);
        }
        let url = format!(
            "{}/release/{}?fmt=json&inc=recordings+artist-credits+labels+release-groups+genres+isrcs+artist-rels",
            self.base_url, release_mbid
        );
        match self.get_with_retry(&url).await? {
            Some(body) => {
                if let Some(c) = cache {
                    let _ = c.put_hit("musicbrainz", &cache_key, &body, Utc::now());
                }
                let mut parsed = parse_single_release_response(&body, layout, false)?;
                // Prefer the medium whose track count matches the physical disc if multi-disc!
                let phys_count = layout.audio_tracks.len();
                if let Some(idx) = parsed.iter().position(|c| c.track_count == phys_count) {
                    Ok(Some(parsed.swap_remove(idx)))
                } else {
                    Ok(parsed.into_iter().next())
                }
            }
            None => {
                if let Some(c) = cache {
                    let _ = c.put_absence("musicbrainz", &cache_key, Utc::now());
                }
                Ok(None)
            }
        }
    }

    /// Look up releases by UPC/EAN barcode (FR-10, ADR-06).
    pub async fn lookup_by_barcode(
        &self,
        barcode: &str,
        layout: &DiscLayout,
    ) -> Result<LookupOutcome, MusicBrainzError> {
        self.lookup_by_barcode_cached(barcode, layout, None).await
    }

    /// Look up releases by UPC/EAN barcode using an optional local SQLite cache (FR-10, ADR-06).
    pub async fn lookup_by_barcode_cached(
        &self,
        barcode: &str,
        layout: &DiscLayout,
        cache: Option<&ProviderCache>,
    ) -> Result<LookupOutcome, MusicBrainzError> {
        let cleaned: String = barcode
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        self.search_releases_cached(&format!("barcode:{cleaned}"), layout, cache)
            .await
    }

    /// Search releases by barcode or free-text artist/title (FR-10).
    /// Automatically enriches trackless search results via `GET /ws/2/release/{mbid}` (ADR-06).
    pub async fn search_releases(
        &self,
        query: &str,
        layout: &DiscLayout,
    ) -> Result<LookupOutcome, MusicBrainzError> {
        self.search_releases_cached(query, layout, None).await
    }

    /// Search releases by barcode or free-text artist/title with optional local cache support (FR-10, ADR-06).
    pub async fn search_releases_cached(
        &self,
        query: &str,
        layout: &DiscLayout,
        cache: Option<&ProviderCache>,
    ) -> Result<LookupOutcome, MusicBrainzError> {
        let trimmed = query.trim();
        let cache_key = format!("search:{}", trimmed.to_ascii_lowercase());
        let now = Utc::now();

        if let Some(c) = cache {
            match c.get("musicbrainz", &cache_key, now, self.offline)? {
                CacheLookup::Fresh(CachedEntryKind::Hit(json)) => {
                    let raw_candidates = parse_discid_response(&json, layout, false)?;
                    let enriched = self.enrich_candidates(raw_candidates, layout, cache).await;
                    return Ok(LookupOutcome {
                        requires_user_selection: enriched.len() > 1,
                        candidates: enriched,
                        from_cache: true,
                        stale_offline: false,
                        fuzzy_toc_fallback: false,
                    });
                }
                CacheLookup::StaleOffline(CachedEntryKind::Hit(json)) => {
                    let raw_candidates = parse_discid_response(&json, layout, false)?;
                    let enriched = self.enrich_candidates(raw_candidates, layout, cache).await;
                    return Ok(LookupOutcome {
                        requires_user_selection: enriched.len() > 1,
                        candidates: enriched,
                        from_cache: true,
                        stale_offline: true,
                        fuzzy_toc_fallback: false,
                    });
                }
                CacheLookup::Fresh(CachedEntryKind::Absence) => {
                    return Ok(LookupOutcome {
                        candidates: Vec::new(),
                        from_cache: true,
                        stale_offline: false,
                        fuzzy_toc_fallback: false,
                        requires_user_selection: false,
                    });
                }
                CacheLookup::StaleOffline(CachedEntryKind::Absence) => {
                    return Ok(LookupOutcome {
                        candidates: Vec::new(),
                        from_cache: true,
                        stale_offline: true,
                        fuzzy_toc_fallback: false,
                        requires_user_selection: false,
                    });
                }
                CacheLookup::Miss => {}
            }
        }

        if self.offline {
            return Err(MusicBrainzError::OfflineMode);
        }
        let encoded = url_encode_simple(trimmed);
        let url = format!(
            "{}/release/?query={encoded}&fmt=json&limit=10",
            self.base_url
        );
        match self.get_with_retry(&url).await? {
            Some(body) => {
                if let Some(c) = cache {
                    let _ = c.put_hit("musicbrainz", &cache_key, &body, Utc::now());
                }
                let raw_candidates = parse_discid_response(&body, layout, false)?;
                let enriched = self.enrich_candidates(raw_candidates, layout, cache).await;
                Ok(LookupOutcome {
                    requires_user_selection: enriched.len() > 1,
                    candidates: enriched,
                    from_cache: false,
                    stale_offline: false,
                    fuzzy_toc_fallback: false,
                })
            }
            None => {
                if let Some(c) = cache {
                    let _ = c.put_absence("musicbrainz", &cache_key, Utc::now());
                }
                Ok(LookupOutcome {
                    candidates: Vec::new(),
                    from_cache: false,
                    stale_offline: false,
                    fuzzy_toc_fallback: false,
                    requires_user_selection: false,
                })
            }
        }
    }

    async fn enrich_candidates(
        &self,
        raw_candidates: Vec<ReleaseCandidate>,
        layout: &DiscLayout,
        cache: Option<&ProviderCache>,
    ) -> Vec<ReleaseCandidate> {
        let mut enriched = Vec::with_capacity(raw_candidates.len());
        let mut followup_count = 0usize;
        for cand in raw_candidates {
            if cand.track_count == 0 && followup_count < 5 {
                followup_count += 1;
                if let Ok(Some(full)) = self
                    .lookup_release_by_mbid(&cand.release_mbid, layout, cache)
                    .await
                {
                    enriched.push(full);
                    continue;
                }
            }
            enriched.push(cand);
        }
        sort_release_candidates(&mut enriched);
        enriched
    }

    async fn get_with_retry(&self, url: &str) -> Result<Option<String>, MusicBrainzError> {
        let mut attempts = 0u32;
        loop {
            self.limiter.acquire().await;
            let resp = self.fetcher.get(url).await?;

            if resp.status == StatusCode::NOT_FOUND.as_u16() {
                return Ok(None);
            }
            if (200..300).contains(&resp.status) {
                return Ok(Some(resp.body));
            }

            let is_transient = resp.status == StatusCode::TOO_MANY_REQUESTS.as_u16()
                || resp.status == StatusCode::SERVICE_UNAVAILABLE.as_u16();
            if is_transient && attempts < self.max_retries {
                attempts += 1;
                let jitter_ms = (std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_millis())
                    .unwrap_or(0)
                    % 150) as u64;
                let backoff = if let Some(ra) = resp.retry_after_secs {
                    Duration::from_secs(ra.min(30))
                } else {
                    self.base_backoff
                        .saturating_mul(1u32 << attempts.min(4))
                        .saturating_add(Duration::from_millis(jitter_ms))
                        .min(Duration::from_secs(15))
                };
                tokio::time::sleep(backoff).await;
                continue;
            }

            if is_transient {
                return Err(MusicBrainzError::TransientExhausted {
                    retries: attempts,
                    status: resp.status,
                });
            }

            return Err(MusicBrainzError::Network(format!(
                "unexpected HTTP status {}",
                resp.status
            )));
        }
    }
}

#[derive(Debug, Deserialize)]
struct MbDiscResponse {
    #[serde(default)]
    releases: Vec<MbRelease>,
}

#[derive(Debug, Deserialize)]
struct MbRelease {
    id: String,
    title: String,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default)]
    barcode: Option<String>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default, rename = "label-info")]
    label_info: Vec<MbLabelInfo>,
    #[serde(default, rename = "release-group")]
    release_group: Option<MbReleaseGroup>,
    #[serde(default)]
    genres: Vec<MbGenre>,
    #[serde(default)]
    media: Vec<MbMedium>,
}

#[derive(Debug, Deserialize)]
struct MbGenre {
    name: String,
    #[serde(default)]
    count: i64,
}

#[derive(Debug, Deserialize)]
struct MbArtistCredit {
    name: String,
    #[serde(default)]
    joinphrase: String,
    #[serde(default)]
    artist: Option<MbArtist>,
}

#[derive(Debug, Deserialize)]
struct MbArtist {
    id: String,
}

#[derive(Debug, Deserialize)]
struct MbLabelInfo {
    #[serde(default, rename = "catalog-number")]
    catalog_number: Option<String>,
    #[serde(default)]
    label: Option<MbLabel>,
}

#[derive(Debug, Deserialize)]
struct MbLabel {
    name: String,
}

#[derive(Debug, Deserialize)]
struct MbReleaseGroup {
    #[serde(default, rename = "first-release-date")]
    first_release_date: Option<String>,
    #[serde(default)]
    genres: Vec<MbGenre>,
}

#[derive(Debug, Deserialize)]
struct MbMedium {
    #[serde(default = "default_one")]
    position: u16,
    #[serde(default)]
    discs: Vec<MbDiscRef>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Debug, Deserialize)]
struct MbDiscRef {
    id: String,
}

fn default_one() -> u16 {
    1
}

#[derive(Debug, Deserialize)]
struct MbTrack {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    position: u8,
    #[serde(default)]
    title: String,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    recording: Option<MbRecording>,
}

#[derive(Debug, Deserialize)]
struct MbRecording {
    id: String,
    #[serde(default)]
    isrcs: Vec<String>,
    #[serde(default)]
    relations: Vec<MbRelation>,
}

#[derive(Debug, Deserialize)]
struct MbRelation {
    #[serde(default, rename = "type")]
    rel_type: String,
    #[serde(default)]
    artist: Option<MbRelationArtist>,
}

#[derive(Debug, Deserialize)]
struct MbRelationArtist {
    #[serde(default)]
    name: String,
}

fn extract_primary_genre(rel: &MbRelease) -> String {
    let mut all: Vec<(&str, i64)> = rel
        .genres
        .iter()
        .map(|g| (g.name.as_str(), g.count))
        .collect();
    if let Some(ref rg) = rel.release_group {
        for g in &rg.genres {
            all.push((g.name.as_str(), g.count));
        }
    }
    all.sort_by_key(|a| std::cmp::Reverse(a.1));
    all.first()
        .map(|(n, _)| (*n).to_string())
        .unwrap_or_default()
}

fn extract_composer(rec: Option<&MbRecording>) -> String {
    let Some(rec) = rec else {
        return String::new();
    };
    let names: Vec<&str> = rec
        .relations
        .iter()
        .filter(|r| r.rel_type.eq_ignore_ascii_case("composer"))
        .filter_map(|r| r.artist.as_ref().map(|a| a.name.as_str()))
        .filter(|n| !n.is_empty())
        .collect();
    names.join("; ")
}

fn map_credits(raw: &[MbArtistCredit]) -> Vec<ArtistCredit> {
    raw.iter()
        .map(|c| ArtistCredit {
            name: c.name.clone(),
            join_phrase: c.joinphrase.clone(),
            artist_mbid: c.artist.as_ref().map(|a| a.id.clone()),
        })
        .collect()
}

fn normalize_opt_str(val: Option<&str>) -> Option<String> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn sort_release_candidates(candidates: &mut [ReleaseCandidate]) {
    candidates.sort_by(|a, b| {
        b.exact_disc_id_match
            .cmp(&a.exact_disc_id_match)
            .then_with(|| a.missing_tracks.len().cmp(&b.missing_tracks.len()))
            .then_with(|| {
                a.max_duration_diff_ms
                    .unwrap_or(i64::MAX)
                    .cmp(&b.max_duration_diff_ms.unwrap_or(i64::MAX))
            })
            .then_with(|| {
                a.date
                    .as_deref()
                    .unwrap_or("9999")
                    .cmp(b.date.as_deref().unwrap_or("9999"))
            })
            .then_with(|| a.release_mbid.cmp(&b.release_mbid))
    });
}

pub fn parse_single_release_response(
    json: &str,
    layout: &DiscLayout,
    exact_disc_id_match: bool,
) -> Result<Vec<ReleaseCandidate>, MusicBrainzError> {
    let rel: MbRelease =
        serde_json::from_str(json).map_err(|e| MusicBrainzError::Parse(e.to_string()))?;
    Ok(parse_releases_vec(
        vec![rel],
        layout,
        exact_disc_id_match,
        None,
    ))
}

pub fn parse_discid_response(
    json: &str,
    layout: &DiscLayout,
    exact_disc_id_match: bool,
) -> Result<Vec<ReleaseCandidate>, MusicBrainzError> {
    parse_discid_response_for_disc(json, layout, exact_disc_id_match, None)
}

pub fn parse_discid_response_for_disc(
    json: &str,
    layout: &DiscLayout,
    exact_disc_id_match: bool,
    queried_disc_id: Option<&str>,
) -> Result<Vec<ReleaseCandidate>, MusicBrainzError> {
    let resp: MbDiscResponse =
        serde_json::from_str(json).map_err(|e| MusicBrainzError::Parse(e.to_string()))?;
    Ok(parse_releases_vec(
        resp.releases,
        layout,
        exact_disc_id_match,
        queried_disc_id,
    ))
}

fn parse_releases_vec(
    releases: Vec<MbRelease>,
    layout: &DiscLayout,
    exact_disc_id_match: bool,
    queried_disc_id: Option<&str>,
) -> Vec<ReleaseCandidate> {
    let mut out = Vec::new();
    let physical_track_count = layout.audio_tracks.len();

    for rel in releases {
        let genre_str = extract_primary_genre(&rel);
        let album_credits = map_credits(&rel.artist_credit);
        let album_artist_str = if album_credits.is_empty() {
            "Unknown Artist".to_string()
        } else {
            format_artist_credits(&album_credits)
        };
        let is_compilation = album_artist_str.eq_ignore_ascii_case("Various Artists");
        let label = rel
            .label_info
            .first()
            .and_then(|l| l.label.as_ref())
            .and_then(|l| normalize_opt_str(Some(l.name.as_str())));
        let catalog_number = rel
            .label_info
            .first()
            .and_then(|l| normalize_opt_str(l.catalog_number.as_deref()));
        let country = normalize_opt_str(rel.country.as_deref());
        let date = normalize_opt_str(rel.date.as_deref());
        let barcode = normalize_opt_str(rel.barcode.as_deref());
        let original_date = rel
            .release_group
            .as_ref()
            .and_then(|rg| normalize_opt_str(rg.first_release_date.as_deref()))
            .unwrap_or_default();
        let medium_count = rel.media.len().max(1) as u16;

        let media_list: Vec<&MbMedium> = if rel.media.is_empty() {
            Vec::new()
        } else if let Some(target_disc_id) = queried_disc_id.filter(|_| exact_disc_id_match) {
            let matching: Vec<&MbMedium> = rel
                .media
                .iter()
                .filter(|m| m.discs.iter().any(|d| d.id == target_disc_id))
                .collect();
            if matching.is_empty() {
                rel.media.iter().collect()
            } else {
                matching
            }
        } else {
            rel.media.iter().collect()
        };

        if media_list.is_empty() {
            let track_nums: Vec<TrackNumber> =
                layout.audio_tracks.iter().map(|t| t.number).collect();
            let mut meta = AlbumMetadata::fallback(&rel.id, &track_nums);
            meta.album = EditableField::from_provider(&rel.title);
            meta.album_artist = EditableField::from_provider(&album_artist_str);
            meta.album_artist_credits = album_credits;
            meta.release_date = EditableField::from_provider(date.clone().unwrap_or_default());
            meta.original_date = EditableField::from_provider(original_date);
            meta.genre = EditableField::from_provider(&genre_str);
            meta.is_compilation = is_compilation;
            meta.country = country.clone();
            meta.catalog_number = catalog_number.clone();
            meta.barcode = barcode.clone();
            meta.label = label.clone();
            meta.release_mbid = Some(rel.id.clone());

            out.push(ReleaseCandidate {
                release_mbid: rel.id,
                title: rel.title,
                artist: album_artist_str,
                country,
                date,
                catalog_number,
                barcode,
                label,
                medium_position: 1,
                medium_count,
                track_count: 0,
                exact_disc_id_match,
                max_duration_diff_ms: None,
                missing_tracks: track_nums.iter().map(|t| t.get()).collect(),
                metadata: meta,
            });
            continue;
        }

        for med in media_list {
            let mut tracks_meta = Vec::with_capacity(physical_track_count);
            let mut missing_tracks = Vec::new();
            let mut max_diff_ms: Option<i64> = None;

            for phys in &layout.audio_tracks {
                let phys_ms = (phys.frames * 1000) / 44_100;
                if let Some(mb_t) = med.tracks.iter().find(|t| t.position == phys.number.get()) {
                    if let Some(len_ms) = mb_t.length {
                        let diff = (len_ms as i64 - phys_ms as i64).abs();
                        max_diff_ms = Some(max_diff_ms.map_or(diff, |cur| cur.max(diff)));
                    }
                    let t_credits = map_credits(&mb_t.artist_credit);
                    let t_artist = if t_credits.is_empty() {
                        album_artist_str.clone()
                    } else {
                        format_artist_credits(&t_credits)
                    };
                    let isrc = mb_t
                        .recording
                        .as_ref()
                        .and_then(|r| r.isrcs.first())
                        .cloned()
                        .unwrap_or_default();
                    let composer_str = extract_composer(mb_t.recording.as_ref());
                    tracks_meta.push(TrackMetadata {
                        number: phys.number,
                        title: EditableField::from_provider(&mb_t.title),
                        artist: EditableField::from_provider(&t_artist),
                        artist_credits: t_credits,
                        composer: EditableField::from_provider(composer_str),
                        isrc: EditableField::from_provider(isrc),
                        release_track_mbid: mb_t.id.clone(),
                        recording_mbid: mb_t.recording.as_ref().map(|r| r.id.clone()),
                    });
                } else {
                    missing_tracks.push(phys.number.get());
                    tracks_meta.push(TrackMetadata::fallback(phys.number, &rel.id));
                }
            }

            let meta = AlbumMetadata {
                album: EditableField::from_provider(&rel.title),
                album_artist: EditableField::from_provider(&album_artist_str),
                album_artist_credits: album_credits.clone(),
                release_date: EditableField::from_provider(date.clone().unwrap_or_default()),
                original_date: EditableField::from_provider(&original_date),
                genre: EditableField::from_provider(&genre_str),
                disc_number: med.position.max(1),
                disc_total: medium_count,
                is_compilation: is_compilation
                    || tracks_meta
                        .iter()
                        .any(|t| t.artist.value != album_artist_str),
                edition_suffix: None,
                country: country.clone(),
                catalog_number: catalog_number.clone(),
                barcode: barcode.clone(),
                label: label.clone(),
                release_mbid: Some(rel.id.clone()),
                medium_position: Some(med.position),
                tracks: tracks_meta,
                cover_art: None,
            };

            out.push(ReleaseCandidate {
                release_mbid: rel.id.clone(),
                title: rel.title.clone(),
                artist: album_artist_str.clone(),
                country: country.clone(),
                date: date.clone(),
                catalog_number: catalog_number.clone(),
                barcode: barcode.clone(),
                label: label.clone(),
                medium_position: med.position,
                medium_count,
                track_count: med.tracks.len(),
                exact_disc_id_match,
                max_duration_diff_ms: max_diff_ms,
                missing_tracks,
                metadata: meta,
            });
        }
    }

    sort_release_candidates(&mut out);
    out
}

fn url_encode_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod shared_limiter_tests {
    use super::*;

    #[tokio::test]
    async fn separate_production_clients_share_request_spacing() {
        let lookup = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, false).unwrap();
        let enrichment = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, false).unwrap();
        lookup.limiter.acquire().await;
        let start = Instant::now();
        enrichment.limiter.acquire().await;
        assert!(start.elapsed() >= Duration::from_millis(950));
    }
}
