use crate::units::TrackNumber;
use serde::{Deserialize, Serialize};

/// Editable field tracking original provider value separately from user override & lock state (FR-11, ADR-06).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditableField {
    pub value: String,
    pub provider_original: Option<String>,
    pub locked: bool,
}

impl EditableField {
    pub fn from_provider(value: impl Into<String>) -> Self {
        let v = value.into();
        Self {
            provider_original: Some(v.clone()),
            value: v,
            locked: false,
        }
    }

    pub fn manual(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            provider_original: None,
            locked: true,
        }
    }

    /// Apply a manual user edit, locking the field against provider refreshes (FR-11).
    pub fn set_manual(&mut self, value: impl Into<String>) {
        self.value = value.into();
        self.locked = true;
    }

    /// Apply an update from a metadata provider refresh ONLY if not locked by the user.
    pub fn apply_provider_refresh(&mut self, value: impl Into<String>) {
        let v = value.into();
        self.provider_original = Some(v.clone());
        if !self.locked {
            self.value = v;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistCredit {
    pub name: String,
    pub join_phrase: String,
    pub artist_mbid: Option<String>,
}

pub fn format_artist_credits(credits: &[ArtistCredit]) -> String {
    let mut out = String::new();
    for c in credits {
        out.push_str(&c.name);
        out.push_str(&c.join_phrase);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackMetadata {
    pub number: TrackNumber,
    pub title: EditableField,
    pub artist: EditableField,
    pub artist_credits: Vec<ArtistCredit>,
    pub composer: EditableField,
    pub isrc: EditableField,
    pub release_track_mbid: Option<String>,
    pub recording_mbid: Option<String>,
}

impl TrackMetadata {
    pub fn fallback(number: TrackNumber, disc_id: &str) -> Self {
        Self {
            number,
            title: EditableField::from_provider(format!("Track {:02}", number.get())),
            artist: EditableField::from_provider(format!("Unknown Artist ({disc_id})")),
            artist_credits: Vec::new(),
            composer: EditableField::default(),
            isrc: EditableField::default(),
            release_track_mbid: None,
            recording_mbid: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoverArt {
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumMetadata {
    pub album: EditableField,
    pub album_artist: EditableField,
    pub album_artist_credits: Vec<ArtistCredit>,
    pub release_date: EditableField,
    pub original_date: EditableField,
    pub genre: EditableField,
    pub disc_number: u16,
    pub disc_total: u16,
    pub is_compilation: bool,
    pub edition_suffix: Option<String>,
    pub country: Option<String>,
    pub catalog_number: Option<String>,
    pub barcode: Option<String>,
    pub label: Option<String>,
    pub release_mbid: Option<String>,
    pub medium_position: Option<u16>,
    pub tracks: Vec<TrackMetadata>,
    #[serde(skip)]
    pub cover_art: Option<CoverArt>,
}

impl AlbumMetadata {
    pub fn fallback(disc_id: &str, track_numbers: &[TrackNumber]) -> Self {
        Self {
            album: EditableField::from_provider(format!("Unknown Album [{disc_id}]")),
            album_artist: EditableField::from_provider("Unknown Artist"),
            album_artist_credits: Vec::new(),
            release_date: EditableField::default(),
            original_date: EditableField::default(),
            genre: EditableField::default(),
            disc_number: 1,
            disc_total: 1,
            is_compilation: false,
            edition_suffix: None,
            country: None,
            catalog_number: None,
            barcode: None,
            label: None,
            release_mbid: None,
            medium_position: Some(1),
            tracks: track_numbers
                .iter()
                .map(|&n| TrackMetadata::fallback(n, disc_id))
                .collect(),
            cover_art: None,
        }
    }

    /// Merge a newly selected release candidate while preserving every user-locked edit (FR-11).
    pub fn apply_candidate_preserving_locks(&mut self, incoming: &AlbumMetadata) {
        self.album.apply_provider_refresh(&incoming.album.value);
        self.album_artist
            .apply_provider_refresh(&incoming.album_artist.value);
        if !self.album_artist.locked {
            self.album_artist_credits = incoming.album_artist_credits.clone();
        }
        self.release_date
            .apply_provider_refresh(&incoming.release_date.value);
        self.original_date
            .apply_provider_refresh(&incoming.original_date.value);
        self.genre.apply_provider_refresh(&incoming.genre.value);
        self.disc_number = incoming.disc_number;
        self.disc_total = incoming.disc_total;
        self.is_compilation = incoming.is_compilation;
        self.country = incoming.country.clone();
        self.catalog_number = incoming.catalog_number.clone();
        self.barcode = incoming.barcode.clone();
        self.label = incoming.label.clone();
        self.release_mbid = incoming.release_mbid.clone();
        self.medium_position = incoming.medium_position;

        for in_track in &incoming.tracks {
            if let Some(existing) = self.tracks.iter_mut().find(|t| t.number == in_track.number) {
                existing.title.apply_provider_refresh(&in_track.title.value);
                existing
                    .artist
                    .apply_provider_refresh(&in_track.artist.value);
                if !existing.artist.locked {
                    existing.artist_credits = in_track.artist_credits.clone();
                }
                existing
                    .composer
                    .apply_provider_refresh(&in_track.composer.value);
                existing.isrc.apply_provider_refresh(&in_track.isrc.value);
                existing.release_track_mbid = in_track.release_track_mbid.clone();
                existing.recording_mbid = in_track.recording_mbid.clone();
            }
        }
    }

    pub fn has_manual_edits(&self) -> bool {
        self.album.locked
            || self.album_artist.locked
            || self.release_date.locked
            || self.original_date.locked
            || self.genre.locked
            || self
                .tracks
                .iter()
                .any(|t| t.title.locked || t.artist.locked || t.composer.locked || t.isrc.locked)
    }
}

/// Candidate release presented to user when MusicBrainz returns one or more matches (FR-10, ADR-06).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseCandidate {
    pub release_mbid: String,
    pub title: String,
    pub artist: String,
    pub country: Option<String>,
    pub date: Option<String>,
    pub catalog_number: Option<String>,
    pub barcode: Option<String>,
    pub label: Option<String>,
    pub medium_position: u16,
    pub medium_count: u16,
    pub track_count: usize,
    pub exact_disc_id_match: bool,
    pub max_duration_diff_ms: Option<i64>,
    pub missing_tracks: Vec<u8>,
    pub metadata: AlbumMetadata,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_preserves_locked_edits_on_two_disc_compilation() {
        let t1 = TrackNumber::new(1).unwrap();
        let t2 = TrackNumber::new(2).unwrap();
        let mut meta = AlbumMetadata::fallback("disc1", &[t1, t2]);
        meta.album.set_manual("My Custom Edition");
        meta.tracks[0].title.set_manual("Locked Opening");

        let mut incoming = AlbumMetadata::fallback("disc1", &[t1, t2]);
        incoming.album = EditableField::from_provider("Night Sessions");
        incoming.album_artist = EditableField::from_provider("Various Artists");
        incoming.disc_number = 2;
        incoming.disc_total = 2;
        incoming.is_compilation = true;
        incoming.tracks[0].title = EditableField::from_provider("Opening");
        incoming.tracks[0].artist = EditableField::from_provider("Artist A");
        incoming.tracks[1].title = EditableField::from_provider("Continuum");
        incoming.tracks[1].artist = EditableField::from_provider("Artist B");

        meta.apply_candidate_preserving_locks(&incoming);

        // Locked edits survive refresh
        assert_eq!(meta.album.value, "My Custom Edition");
        assert_eq!(
            meta.album.provider_original.as_deref(),
            Some("Night Sessions")
        );
        assert_eq!(meta.tracks[0].title.value, "Locked Opening");

        // Unlocked fields update cleanly
        assert_eq!(meta.album_artist.value, "Various Artists");
        assert_eq!(meta.tracks[0].artist.value, "Artist A");
        assert_eq!(meta.tracks[1].title.value, "Continuum");
        assert_eq!(meta.tracks[1].artist.value, "Artist B");
        assert_eq!(meta.disc_number, 2);
        assert_eq!(meta.disc_total, 2);
        assert!(meta.is_compilation);
    }
}
