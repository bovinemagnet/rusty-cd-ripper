use rcr_core::CoverArt;
use reqwest::redirect::Policy;
use std::time::Duration;
use thiserror::Error;

pub const DEFAULT_CAA_BASE_URL: &str = "https://coverartarchive.org";
pub const MAX_COVER_BYTES: usize = 10 * 1024 * 1024; // 10 MiB (ADR-06)
pub const MAX_COVER_PIXELS: u64 = 25_000_000; // 25 megapixels (ADR-06)
pub const MAX_REDIRECTS: usize = 5;

#[derive(Debug, Error)]
pub enum CoverArtError {
    #[error("offline mode enabled: cover art download suppressed")]
    OfflineMode,
    #[error("insecure scheme rejected (HTTPS required): {0}")]
    InsecureScheme(String),
    #[error("cover art exceeds maximum size of {MAX_COVER_BYTES} bytes")]
    TooLarge,
    #[error("cover art dimensions {width}x{height} exceed 25 megapixel limit")]
    DimensionsExceeded { width: u32, height: u32 },
    #[error("invalid or unsupported image data: {0}")]
    InvalidImage(String),
    #[error("cover art not found (HTTP 404)")]
    NotFound,
    #[error("HTTP error: {0}")]
    Network(String),
}

pub struct CoverArtClient {
    base_url: String,
    http: reqwest::Client,
    offline: bool,
    allow_insecure_localhost: bool,
}

impl CoverArtClient {
    pub fn new(
        base_url: impl Into<String>,
        offline: bool,
        allow_insecure_localhost: bool,
    ) -> Result<Self, CoverArtError> {
        let allow_http = allow_insecure_localhost;
        let http = reqwest::Client::builder()
            .user_agent(crate::musicbrainz::DEFAULT_USER_AGENT)
            .timeout(Duration::from_secs(15))
            .redirect(Policy::custom(move |attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                let scheme = attempt.url().scheme();
                let is_local = matches!(attempt.url().host_str(), Some("127.0.0.1" | "localhost"));
                if scheme != "https" && !(allow_http && scheme == "http" && is_local) {
                    return attempt.error("redirect to non-HTTPS destination rejected");
                }
                attempt.follow()
            }))
            .build()
            .map_err(|e| CoverArtError::Network(e.to_string()))?;

        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
            offline,
            allow_insecure_localhost,
        })
    }

    pub async fn fetch_front_cover(&self, release_mbid: &str) -> Result<CoverArt, CoverArtError> {
        if self.offline {
            return Err(CoverArtError::OfflineMode);
        }
        let url = format!("{}/release/{release_mbid}/front", self.base_url);
        let parsed =
            reqwest::Url::parse(&url).map_err(|e| CoverArtError::Network(e.to_string()))?;
        let is_local = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"));
        if parsed.scheme() != "https"
            && !(self.allow_insecure_localhost && parsed.scheme() == "http" && is_local)
        {
            return Err(CoverArtError::InsecureScheme(url));
        }

        let mut resp = self
            .http
            .get(parsed)
            .send()
            .await
            .map_err(|e| CoverArtError::Network(e.to_string()))?;

        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CoverArtError::NotFound);
        }
        if !resp.status().is_success() {
            return Err(CoverArtError::Network(format!("HTTP {}", resp.status())));
        }
        if let Some(len) = resp.content_length()
            && len as usize > MAX_COVER_BYTES
        {
            return Err(CoverArtError::TooLarge);
        }

        // Stream chunks incrementally so chunked responses without Content-Length never exceed 10 MiB in RAM (ADR-06)!
        let mut bytes = Vec::with_capacity(
            resp.content_length()
                .map(|l| (l as usize).min(MAX_COVER_BYTES))
                .unwrap_or(64 * 1024),
        );
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| CoverArtError::Network(e.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_COVER_BYTES {
                return Err(CoverArtError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        validate_cover_art_bytes(&bytes, format!("coverartarchive:{release_mbid}"))
    }
}

/// Validate cover art bytes BEFORE full decoding (size cap, header dimensions <= 25 MP, image decode check, ADR-06).
pub fn validate_cover_art_bytes(bytes: &[u8], source: String) -> Result<CoverArt, CoverArtError> {
    if bytes.len() > MAX_COVER_BYTES {
        return Err(CoverArtError::TooLarge);
    }

    // 1. Pre-check image type & dimensions WITHOUT decoding pixels (protects against decompression bombs!)
    let size = imagesize::blob_size(bytes)
        .map_err(|e| CoverArtError::InvalidImage(format!("unrecognized image header: {e}")))?;
    let width = u32::try_from(size.width)
        .map_err(|_| CoverArtError::InvalidImage("width overflow".into()))?;
    let height = u32::try_from(size.height)
        .map_err(|_| CoverArtError::InvalidImage("height overflow".into()))?;
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels == 0 || pixels > MAX_COVER_PIXELS {
        return Err(CoverArtError::DimensionsExceeded { width, height });
    }

    let img_type = imagesize::image_type(bytes)
        .map_err(|e| CoverArtError::InvalidImage(format!("unsupported image type: {e}")))?;
    let mime_type = match img_type {
        imagesize::ImageType::Jpeg => "image/jpeg",
        imagesize::ImageType::Png => "image/png",
        imagesize::ImageType::Webp => "image/webp",
        other => {
            return Err(CoverArtError::InvalidImage(format!(
                "unsupported cover art format: {other:?}"
            )));
        }
    };

    // 2. Full decode verification to reject corrupt payloads
    image::load_from_memory(bytes)
        .map_err(|e| CoverArtError::InvalidImage(format!("image decode failed: {e}")))?;

    Ok(CoverArt {
        mime_type: mime_type.to_string(),
        width,
        height,
        data: bytes.to_vec(),
        source,
    })
}
