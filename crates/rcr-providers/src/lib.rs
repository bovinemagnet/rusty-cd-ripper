//! MusicBrainz, Cover Art Archive, and AccurateRip provider clients and response parsers.

pub mod accuraterip;
pub mod cache;
pub mod coverart;
pub mod musicbrainz;

pub use accuraterip::{
    AccurateRipError, AccurateRipPressing, AccurateRipTrackRecord, compare_track_against_pressings,
    encode_accuraterip_response, fetch_accuraterip_online, offline_accuraterip_manifest,
    parse_accuraterip_response,
};
pub use cache::{
    ABSENCE_TTL_HOURS, CACHE_SCHEMA_VERSION, CacheError, CacheLookup, CachedEntryKind,
    ProviderCache, SUCCESS_TTL_DAYS,
};
pub use coverart::{
    CoverArtClient, CoverArtError, DEFAULT_CAA_BASE_URL, MAX_COVER_BYTES, MAX_COVER_PIXELS,
    validate_cover_art_bytes,
};
pub use musicbrainz::{
    DEFAULT_MB_BASE_URL, DEFAULT_USER_AGENT, HttpFetcher, HttpResponse, LookupOutcome,
    MusicBrainzClient, MusicBrainzError, ReqwestFetcher, SerialRateLimiter, parse_discid_response,
    parse_discid_response_for_disc, parse_single_release_response,
};
