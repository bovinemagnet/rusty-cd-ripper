use crate::metadata::{AlbumMetadata, TrackMetadata};
use crate::units::TrackNumber;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum NamingError {
    #[error("path traversal component rejected: {0}")]
    PathTraversal(String),
    #[error("absolute path rejected where relative path required: {0}")]
    AbsolutePathRejected(String),
    #[error("empty path segment produced for template")]
    EmptyPathSegment,
    #[error("duplicate or case-colliding destination path detected: {0}")]
    DuplicateDestination(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamingTemplate {
    pub album_dir_template: String,
    pub track_file_template: String,
    pub compilation_track_template: String,
}

impl Default for NamingTemplate {
    fn default() -> Self {
        // Matches PRD §6 Output contract & MyMediaScanner layout:
        // Various Artists/1998 - Night Sessions/Disc 02/01 - Artist A - Opening.flac
        Self {
            album_dir_template: "{album_artist}/{year_prefix}{album}{edition_suffix}{disc_subdir}"
                .into(),
            track_file_template: "{track:02} - {title}".into(),
            compilation_track_template: "{track:02} - {artist} - {title}".into(),
        }
    }
}

/// Sanitize a single filename or directory component safely across Linux, macOS, and Windows (FR-13).
pub fn sanitize_path_component(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0'
            )
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Trim leading/trailing spaces and trailing dots (Windows forbids trailing dots/spaces).
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    let base = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_".to_string()
    } else {
        trimmed
    };

    // Guard Windows reserved device names (e.g., CON, NUL, COM1, even with extensions like CON.txt).
    let stem = base.split('.').next().unwrap_or(&base).to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        format!("_{base}")
    } else {
        base
    }
}

/// Validate that a relative path has no root, prefix, or `..` traversal components.
pub fn validate_safe_relative_path(path: &Path) -> Result<(), NamingError> {
    if path.is_absolute() {
        return Err(NamingError::AbsolutePathRejected(
            path.display().to_string(),
        ));
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(NamingError::PathTraversal(path.display().to_string()));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(NamingError::AbsolutePathRejected(
                    path.display().to_string(),
                ));
            }
        }
    }
    if !has_normal {
        return Err(NamingError::EmptyPathSegment);
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedAlbumPaths {
    pub album_rel_dir: PathBuf,
    pub track_rel_paths: Vec<(TrackNumber, PathBuf)>,
}

/// Render and validate the relative directory and per-track filenames for an album + extension.
/// Detects duplicate destinations and case-insensitive collisions (FR-13).
pub fn plan_album_paths(
    template: &NamingTemplate,
    metadata: &AlbumMetadata,
    selected_tracks: &[TrackNumber],
    extension: &str,
) -> Result<PlannedAlbumPaths, NamingError> {
    let album_artist_raw = if metadata.album_artist.value.trim().is_empty() {
        if metadata.is_compilation {
            "Various Artists"
        } else {
            "Unknown Artist"
        }
    } else {
        metadata.album_artist.value.trim()
    };
    let album_artist = sanitize_path_component(album_artist_raw);

    let year_raw = if !metadata.release_date.value.trim().is_empty() {
        metadata.release_date.value.trim()
    } else {
        metadata.original_date.value.trim()
    };
    let year_only = if year_raw.len() >= 4 && year_raw[..4].chars().all(|c| c.is_ascii_digit()) {
        &year_raw[..4]
    } else {
        ""
    };
    let year_prefix = if !year_only.is_empty() {
        format!("{year_only} - ")
    } else {
        String::new()
    };

    let album_title = sanitize_path_component(if metadata.album.value.trim().is_empty() {
        "Unknown Album"
    } else {
        metadata.album.value.trim()
    });
    let edition_suffix = metadata
        .edition_suffix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(" ({})", sanitize_path_component(s)))
        .unwrap_or_default();
    let disc_subdir = if metadata.disc_total > 1 {
        format!("/Disc {:02}", metadata.disc_number.max(1))
    } else {
        String::new()
    };
    let genre_clean = sanitize_path_component(if metadata.genre.value.trim().is_empty() {
        "Unknown Genre"
    } else {
        metadata.genre.value.trim()
    });

    let rendered_dir = template
        .album_dir_template
        .replace("{album_artist}", &album_artist)
        .replace("{year_prefix}", &year_prefix)
        .replace("{year}", year_only)
        .replace("{album}", &album_title)
        .replace("{edition_suffix}", &edition_suffix)
        .replace("{disc_subdir}", &disc_subdir)
        .replace(
            "{disc_number}",
            &format!("{:02}", metadata.disc_number.max(1)),
        )
        .replace("{genre}", &genre_clean);

    let mut album_rel_dir = PathBuf::new();
    for raw_seg in rendered_dir.split(['/', '\\']) {
        let seg = raw_seg.trim();
        if seg.is_empty() {
            continue;
        }
        if seg == ".." {
            return Err(NamingError::PathTraversal(rendered_dir));
        }
        if seg == "." {
            continue;
        }
        album_rel_dir.push(sanitize_path_component(seg));
    }
    if album_rel_dir.as_os_str().is_empty() {
        return Err(NamingError::EmptyPathSegment);
    }
    validate_safe_relative_path(&album_rel_dir)?;

    let ext = sanitize_path_component(extension.trim_start_matches('.'));
    let mut seen_casefolded = HashSet::new();
    let mut track_rel_paths = Vec::with_capacity(selected_tracks.len());

    for &track_num in selected_tracks {
        let track_meta: Option<&TrackMetadata> =
            metadata.tracks.iter().find(|t| t.number == track_num);
        let title = track_meta
            .map(|t| t.title.value.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Untitled");
        let artist = track_meta
            .map(|t| t.artist.value.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&metadata.album_artist.value);

        let raw_stem = if metadata.is_compilation {
            template
                .compilation_track_template
                .replace("{track:02}", &format!("{:02}", track_num.get()))
                .replace("{track}", &track_num.get().to_string())
                .replace("{artist}", artist)
                .replace("{title}", title)
        } else {
            template
                .track_file_template
                .replace("{track:02}", &format!("{:02}", track_num.get()))
                .replace("{track}", &track_num.get().to_string())
                .replace("{artist}", artist)
                .replace("{title}", title)
        };

        // Guard against user-provided templates containing traversal directly
        if raw_stem.contains("..") {
            return Err(NamingError::PathTraversal(raw_stem));
        }

        let filename = format!("{}.{}", sanitize_path_component(&raw_stem), ext);
        let rel = PathBuf::from(&filename);
        validate_safe_relative_path(&rel)?;

        let folded = filename.to_lowercase();
        if !seen_casefolded.insert(folded) {
            return Err(NamingError::DuplicateDestination(filename));
        }
        track_rel_paths.push((track_num, rel));
    }

    Ok(PlannedAlbumPaths {
        album_rel_dir,
        track_rel_paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::EditableField;

    #[test]
    fn matches_prd_section_6_compilation_disc2_layout() {
        let t1 = TrackNumber::new(1).unwrap();
        let t2 = TrackNumber::new(2).unwrap();
        let mut meta = AlbumMetadata::fallback("d", &[t1, t2]);
        meta.album = EditableField::from_provider("Night Sessions");
        meta.album_artist = EditableField::from_provider("Various Artists");
        meta.release_date = EditableField::from_provider("1998-05-01");
        meta.disc_number = 2;
        meta.disc_total = 2;
        meta.is_compilation = true;
        meta.tracks[0].artist = EditableField::from_provider("Artist A");
        meta.tracks[0].title = EditableField::from_provider("Opening");
        meta.tracks[1].artist = EditableField::from_provider("Artist B");
        meta.tracks[1].title = EditableField::from_provider("Continuum");

        let plan = plan_album_paths(&NamingTemplate::default(), &meta, &[t1, t2], "flac").unwrap();
        assert_eq!(
            plan.album_rel_dir,
            PathBuf::from("Various Artists/1998 - Night Sessions/Disc 02")
        );
        assert_eq!(
            plan.track_rel_paths[0].1,
            PathBuf::from("01 - Artist A - Opening.flac")
        );
        assert_eq!(
            plan.track_rel_paths[1].1,
            PathBuf::from("02 - Artist B - Continuum.flac")
        );
    }

    #[test]
    fn sanitizes_reserved_names_and_detects_case_collisions_and_traversal() {
        assert_eq!(sanitize_path_component("CON"), "_CON");
        assert_eq!(sanitize_path_component("nul.flac"), "_nul.flac");
        assert_eq!(sanitize_path_component("A:B/C*D?"), "A_B_C_D_");
        assert_eq!(sanitize_path_component("trailing... "), "trailing");

        assert!(matches!(
            validate_safe_relative_path(Path::new("../escape.flac")),
            Err(NamingError::PathTraversal(_))
        ));

        // Case-insensitive duplicate destination collision when template omits {track}
        let t1 = TrackNumber::new(1).unwrap();
        let t2 = TrackNumber::new(2).unwrap();
        let mut meta = AlbumMetadata::fallback("d", &[t1, t2]);
        meta.tracks[0].title = EditableField::from_provider("Intro");
        meta.tracks[1].title = EditableField::from_provider("intro");
        let tpl = NamingTemplate {
            track_file_template: "{title}".into(),
            ..NamingTemplate::default()
        };
        assert!(matches!(
            plan_album_paths(&tpl, &meta, &[t1, t2], "flac"),
            Err(NamingError::DuplicateDestination(_))
        ));

        // Custom album_dir_template is honored and traversal is rejected (FR-13)
        meta.album_artist = EditableField::from_provider("AC/DC");
        meta.album = EditableField::from_provider("Back in Black");
        meta.release_date = EditableField::from_provider("1980-07-25");
        meta.genre = EditableField::from_provider("Rock");
        let custom = NamingTemplate {
            album_dir_template: "{genre}/{album_artist}/{year} - {album}".into(),
            ..NamingTemplate::default()
        };
        let planned = plan_album_paths(&custom, &meta, &[t1], "flac").unwrap();
        assert_eq!(
            planned.album_rel_dir,
            PathBuf::from("Rock/AC_DC/1980 - Back in Black")
        );
        let evil = NamingTemplate {
            album_dir_template: "../escape/{album}".into(),
            ..NamingTemplate::default()
        };
        assert!(matches!(
            plan_album_paths(&evil, &meta, &[t1], "flac"),
            Err(NamingError::PathTraversal(_))
        ));
    }

    proptest::proptest! {
        #[test]
        fn sanitize_component_always_produces_safe_non_empty_name(raw in ".*") {
            let s = sanitize_path_component(&raw);
            proptest::prop_assert!(!s.is_empty());
            proptest::prop_assert_ne!(s.as_str(), ".");
            proptest::prop_assert_ne!(s.as_str(), "..");
            proptest::prop_assert!(!s.chars().any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0')));
            proptest::prop_assert!(!s.ends_with('.'));
            proptest::prop_assert!(!s.ends_with(' '));
            let stem = s.split('.').next().unwrap_or(&s).to_ascii_uppercase();
            proptest::prop_assert!(!WINDOWS_RESERVED_NAMES.contains(&stem.as_str()));
        }
    }
}
