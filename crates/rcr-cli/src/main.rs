use chrono::Utc;
use clap::{Parser, Subcommand, ValueEnum};
use rcr_app::{AppError, Journal, RipRequest, RipService};
use rcr_audio::{
    AudioCodec, DerivativeFormat, Mp3Preset, analyze_lossless_file_listening_advice,
    build_single_image_from_manifest_cancellable, finalize_from_energies,
    measure_lossless_file_replaygain, transcode_lossless_derivative,
};
use rcr_core::{
    AccurateRipStatus, AlbumMetadata, Drive, DriveError, ExtractionMode, ExtractionResult,
    OffsetCorrection, OffsetSource, RipManifestV1, TrackNumber, accuraterip_disc_id,
    compare_manifests, ctdb_toc_id, musicbrainz_disc_id, parse_legacy_rip_log, render_text_report,
    to_mymediascanner_export,
};
use rcr_drive::{
    ExtractionControl, FixtureConfig, QualifyError, SimulatedDrive, discover_system_drives,
    qualify_drive_behaviour, run_readonly_drive_probe,
};
use rcr_providers::{
    DEFAULT_MB_BASE_URL, MusicBrainzClient, MusicBrainzError, ProviderCache,
    validate_cover_art_bytes,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Architecture §4 standardized CLI exit codes.
pub const EXIT_OK: u8 = 0;
pub const EXIT_INVALID_OR_UNSUPPORTED: u8 = 2;
pub const EXIT_INCOMPLETE_OR_UNCONFIRMED: u8 = 3;
pub const EXIT_INTEGRITY_OR_REFERENCE_CONFLICT: u8 = 4;
pub const EXIT_IO_FAILURE: u8 = 5;
pub const EXIT_CANCELLED: u8 = 6;

#[derive(Debug, Parser)]
#[command(
    name = "rcr",
    version,
    about = "Rusty CD Ripper — deterministic, evidence-backed audio CD archiver"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ModeArg {
    Secure,
    Burst,
    TestAndCopy,
}

impl From<ModeArg> for ExtractionMode {
    fn from(value: ModeArg) -> Self {
        match value {
            ModeArg::Secure => ExtractionMode::Secure,
            ModeArg::Burst => ExtractionMode::Burst,
            ModeArg::TestAndCopy => ExtractionMode::TestAndCopy,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FormatArg {
    Flac,
    Wav,
    Both,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mp3PresetArg {
    V0,
    V2,
    #[value(name = "320")]
    Cbr320,
}

impl From<Mp3PresetArg> for Mp3Preset {
    fn from(value: Mp3PresetArg) -> Self {
        match value {
            Mp3PresetArg::V0 => Mp3Preset::V0,
            Mp3PresetArg::V2 => Mp3Preset::V2,
            Mp3PresetArg::Cbr320 => Mp3Preset::Cbr320,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ReencodeFormatArg {
    Mp3,
    Alac,
    Opus,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum OffsetSourceArg {
    Manual,
    Calibrated,
    MeasuredZero,
}

impl From<OffsetSourceArg> for OffsetSource {
    fn from(value: OffsetSourceArg) -> Self {
        match value {
            OffsetSourceArg::Manual => OffsetSource::ManualDeclaration,
            OffsetSourceArg::Calibrated => OffsetSource::Calibrated,
            OffsetSourceArg::MeasuredZero => OffsetSource::MeasuredZero,
        }
    }
}

#[derive(Debug, clap::Args)]
struct RipArgs {
    #[arg(long)]
    drive: String,
    #[arg(long)]
    fixture: Option<PathBuf>,
    #[arg(long, value_enum, default_value = "secure")]
    mode: ModeArg,
    #[arg(long, value_enum, default_value = "flac")]
    format: FormatArg,
    #[arg(long, value_enum)]
    mp3: Option<Mp3PresetArg>,
    #[arg(long)]
    output: PathBuf,
    #[arg(long)]
    wav_output: Option<PathBuf>,
    #[arg(long)]
    portable_output: Option<PathBuf>,
    #[arg(long, value_delimiter = ',')]
    tracks: Option<Vec<u8>>,
    #[arg(long)]
    db: Option<PathBuf>,
    #[arg(long)]
    cache_db: Option<PathBuf>,
    #[arg(long)]
    resume: Option<String>,
    #[arg(long)]
    release_mbid: Option<String>,
    #[arg(long)]
    album: Option<String>,
    #[arg(long)]
    artist: Option<String>,
    #[arg(long)]
    date: Option<String>,
    #[arg(long)]
    original_date: Option<String>,
    #[arg(long)]
    genre: Option<String>,
    #[arg(long)]
    disc_number: Option<u16>,
    #[arg(long)]
    disc_total: Option<u16>,
    #[arg(long)]
    compilation: bool,
    #[arg(long)]
    cover: Option<PathBuf>,
    #[arg(long)]
    no_cover_sidecar: bool,
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    json: bool,
    #[arg(long)]
    events: bool,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Enumerate available optical drives (plus built-in simulator target).
    Drives {
        #[arg(long)]
        json: bool,
    },
    /// Inspect disc TOC, layout, MusicBrainz Disc ID, and drive qualification.
    Inspect {
        #[arg(long)]
        drive: String,
        #[arg(long)]
        fixture: Option<PathBuf>,
        #[arg(long)]
        read_cdtext: bool,
        #[arg(long)]
        read_isrc: bool,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run a guided read-only hardware capability probe on a drive.
    Probe {
        #[arg(long)]
        drive: String,
        #[arg(long)]
        fixture: Option<PathBuf>,
        /// Also test cache clearing and audio alignment for Secure mode. Takes a minute or more
        /// and needs a clean audio CD of at least 7 minutes.
        #[arg(long)]
        qualify: bool,
        /// Save the test result in this drive's profile.
        #[arg(long, requires = "qualify")]
        db: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Persist signed offset calibration (verified via `--reference-pcm`) or manual declaration for a drive profile (FR-03).
    Calibrate {
        #[arg(long)]
        drive: String,
        #[arg(long)]
        fixture: Option<PathBuf>,
        #[arg(long, allow_hyphen_values = true)]
        offset: Option<i32>,
        /// The disc's first track, ripped on another drive with its offset corrected.
        #[arg(long)]
        reference_pcm: Option<PathBuf>,
        /// Confirm that the reference was not ripped on this drive. Needed when it matches with
        /// no offset, because this drive's own uncorrected rip would match in the same way.
        #[arg(long, requires = "reference_pcm")]
        reference_is_independent: bool,
        #[arg(long, value_enum, default_value = "manual")]
        source: OffsetSourceArg,
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Eject the media tray of an optical drive (FR-01).
    Eject {
        #[arg(long)]
        drive: String,
        #[arg(long)]
        fixture: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Look up MusicBrainz release candidates by disc TOC, barcode, or free-text query (FR-10).
    Lookup {
        #[arg(long)]
        drive: String,
        #[arg(long)]
        fixture: Option<PathBuf>,
        #[arg(long)]
        barcode: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        cache_db: Option<PathBuf>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Clear cached MusicBrainz metadata separately from audio and rip history (PRD §7 Privacy).
    ClearCache {
        #[arg(long)]
        cache_db: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Clear recorded rip session history without deleting archived audio files (PRD §7 Privacy).
    ClearHistory {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// List recorded rip sessions from a SQLite journal database.
    History {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Run a synthetic disc fixture through the full extraction engine.
    Simulate {
        #[arg(long)]
        fixture: PathBuf,
        #[arg(long, value_enum, default_value = "secure")]
        mode: ModeArg,
        #[arg(long, value_enum, default_value = "flac")]
        format: FormatArg,
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        events: bool,
    },
    /// Rip an audio CD to verified lossless archive (and optional portable MP3).
    Rip(Box<RipArgs>),
    /// Verify archived lossless files offline against an album.rip.json manifest.
    Verify {
        manifest: PathBuf,
        #[arg(long)]
        append: bool,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
    /// Copy a FLAC/WAV archive offline, verifying files before publishing a new directory.
    ExportArchive {
        manifest: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Generate portable derivatives (MP3, ALAC, or Opus) from an already-archived verified lossless manifest.
    Reencode {
        manifest: PathBuf,
        #[arg(long, value_enum, default_value = "mp3")]
        format: ReencodeFormatArg,
        #[arg(long, value_enum, default_value = "v0")]
        preset: Mp3PresetArg,
        #[arg(long, default_value_t = 160)]
        opus_bitrate: u16,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Run non-destructive listening-advice analysis (peak, clipping, clicks, dropouts) on an archived FLAC/WAV file (PRD §8 #2).
    Analyze {
        file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Compare two album.rip.json manifests track-by-track (e.g. drive-to-drive verification, PRD §7 & §8 #4).
    Compare {
        left: PathBuf,
        right: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Read a historical EAC or XLD rip log read-only into structured JSON/text (PRD §8 #2).
    ParseLog {
        log_file: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Export an album.rip.json manifest as a MyMediaScanner read-only interchange document (Arch §3).
    ExportScanner {
        manifest: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Assemble a verified single-image album.flac + album.image.cue + coverage.json from a complete archive (PRD §8 #1).
    Image {
        manifest: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Compute non-destructive ReplayGain 2.0 track and album gain/peak tags from an archived manifest (PRD §8 #4).
    /// Pass `--write-to <DIR>` to write bit-exact verified FLAC copies with ReplayGain 2.0 VorbisComment tags.
    Replaygain {
        manifest: PathBuf,
        #[arg(long)]
        write_to: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Rip multiple distinct optical drives concurrently using ParallelDriveQueue with strict one-job-per-drive locking (PRD §8 #4).
    RipMulti {
        #[arg(long = "drive", required = true)]
        drives: Vec<String>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, value_enum, default_value = "secure")]
        mode: ModeArg,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DriveListEntry {
    id: String,
    device_path: String,
    platform: String,
    vendor: String,
    model: String,
    firmware: String,
    usb_bridge: Option<String>,
    hardware_qualified: bool,
    notes: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectOutput {
    drive_id: String,
    vendor: String,
    model: String,
    firmware: String,
    usb_bridge: Option<String>,
    musicbrainz_disc_id: String,
    accuraterip_disc_id: Option<String>,
    ctdb_toc_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cd_text: Option<rcr_core::CdTextData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_catalog_number: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    track_isrcs: Vec<(u8, String)>,
    audio_tracks: usize,
    audio_lead_out_lba: i32,
    qualified_for_secure: bool,
    limitations: Vec<String>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let code = run(cli);
    ExitCode::from(code)
}

fn run(cli: Cli) -> u8 {
    match cli.command {
        Commands::Drives { json } => {
            let mut list: Vec<DriveListEntry> = discover_system_drives()
                .into_iter()
                .map(|d| DriveListEntry {
                    id: d.id,
                    device_path: d.device_path,
                    platform: d.platform,
                    vendor: d.profile.key.vendor,
                    model: d.profile.key.model,
                    firmware: d.profile.key.firmware,
                    usb_bridge: d.profile.key.usb_bridge,
                    hardware_qualified: d.hardware_qualified,
                    notes: d.notes,
                })
                .collect();
            list.push(DriveListEntry {
                id: "sim:golden".into(),
                device_path: "virtual://golden-two-track".into(),
                platform: "virtual".into(),
                vendor: "RCR".into(),
                model: "SimDrive-golden-two-track".into(),
                firmware: "1.00".into(),
                usb_bridge: None,
                hardware_qualified: true,
                notes: "Built-in deterministic §5 offline simulator".into(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap());
            } else {
                for d in &list {
                    let bridge = d
                        .usb_bridge
                        .as_deref()
                        .map(|b| format!(" via {b}"))
                        .unwrap_or_default();
                    println!(
                        "{} [{}] {} {} (FW {}){} qualified={} — {}",
                        d.id,
                        d.device_path,
                        d.vendor,
                        d.model,
                        d.firmware,
                        bridge,
                        d.hardware_qualified,
                        d.notes
                    );
                }
            }
            EXIT_OK
        }

        Commands::Inspect {
            drive,
            fixture,
            read_cdtext,
            read_isrc,
            offline: _,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            match drv.inspect() {
                Ok(snap) => {
                    let probe = run_readonly_drive_probe(drv.as_mut()).ok();
                    let mb_id = musicbrainz_disc_id(&snap.layout).unwrap_or_default();
                    let ar_id = accuraterip_disc_id(&snap.layout)
                        .ok()
                        .map(|a| a.formatted());
                    let ctdb_id = ctdb_toc_id(&snap.layout).ok();
                    let cd_text = if read_cdtext { drv.read_cdtext() } else { None };
                    let media_catalog_number = if read_isrc {
                        drv.read_mcn()
                    } else {
                        snap.raw_toc.media_catalog_number.clone()
                    };
                    let mut track_isrcs = Vec::new();
                    if read_isrc {
                        for t in &snap.layout.audio_tracks {
                            if let Some(code) = drv.read_isrc(t.number.get()) {
                                track_isrcs.push((t.number.get(), code));
                            }
                        }
                    }
                    let prof = drv.profile();
                    let out = InspectOutput {
                        drive_id: drv.id().to_string(),
                        vendor: prof.key.vendor.clone(),
                        model: prof.key.model.clone(),
                        firmware: prof.key.firmware.clone(),
                        usb_bridge: prof.key.usb_bridge.clone(),
                        musicbrainz_disc_id: mb_id,
                        accuraterip_disc_id: ar_id,
                        ctdb_toc_id: ctdb_id,
                        cd_text,
                        media_catalog_number,
                        track_isrcs,
                        audio_tracks: snap.layout.audio_tracks.len(),
                        audio_lead_out_lba: snap.layout.audio_lead_out_lba.0,
                        qualified_for_secure: prof.qualified_for_secure(),
                        limitations: probe.map(|p| p.limitations).unwrap_or_default(),
                    };
                    if json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        println!(
                            "Drive: {} ({} {} FW {}) | DiscID: {} | Tracks: {} | Secure qualified: {}",
                            out.drive_id,
                            out.vendor,
                            out.model,
                            out.firmware,
                            out.musicbrainz_disc_id,
                            out.audio_tracks,
                            out.qualified_for_secure
                        );
                    }
                    EXIT_OK
                }
                Err(e) => map_drive_error(e),
            }
        }

        Commands::Probe {
            drive,
            fixture,
            qualify: true,
            db,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => apply_saved_profile_if_present(d, db.as_deref()),
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            let control = ExtractionControl::default();
            install_sigint_cancel_hook(&control);
            eprintln!("Testing how the drive reads. This takes a minute or more...");
            let report = match qualify_drive_behaviour(drv.as_mut(), &control) {
                Ok(report) => report,
                Err(QualifyError::Drive(e)) => return map_drive_error(e),
                Err(e) => {
                    eprintln!("error: {e}");
                    return match e {
                        QualifyError::Cancelled => EXIT_CANCELLED,
                        _ => EXIT_INCOMPLETE_OR_UNCONFIRMED,
                    };
                }
            };
            if let Some(db) = db
                && let Err(e) = Journal::open(&db)
                    .and_then(|journal| journal.upsert_drive_profile(&report.updated_profile))
            {
                eprintln!("error: {e}");
                return EXIT_IO_FAILURE;
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&report).unwrap());
            } else {
                println!(
                    "Drive test {} | CacheClearing={} Alignment={} SecureQualified={}",
                    report.drive_id,
                    report.cache_eviction_proven,
                    report.accurate_stream_proven,
                    report.qualified_for_secure
                );
                for note in &report.notes {
                    println!("  - {note}");
                }
            }
            if report.cache_eviction_proven && report.accurate_stream_proven {
                EXIT_OK
            } else {
                EXIT_INCOMPLETE_OR_UNCONFIRMED
            }
        }

        Commands::Probe {
            drive,
            fixture,
            qualify: false,
            db: _,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            match run_readonly_drive_probe(drv.as_mut()) {
                Ok(report) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    } else {
                        println!(
                            "Probe {} | TOC={} RawAudio={} RepeatStable={} C2={} SecureQualified={}",
                            report.drive_id,
                            report.toc_readable,
                            report.raw_audio_readable,
                            report.repeat_read_stable,
                            report.c2_reported,
                            report.qualified_for_secure
                        );
                        for lim in &report.limitations {
                            println!("  - {lim}");
                        }
                    }
                    EXIT_OK
                }
                Err(e) => map_drive_error(e),
            }
        }

        Commands::Calibrate {
            drive,
            fixture,
            offset,
            reference_pcm,
            reference_is_independent,
            source,
            db,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            let src: OffsetSource = source.into();
            let measured_offset;

            if let Some(ref ref_path) = reference_pcm {
                let recorded = match check_reference_origin(ref_path, &drv.profile().key) {
                    Ok(recorded) => recorded,
                    Err(reason) => {
                        eprintln!("error: {reason}");
                        return EXIT_INVALID_OR_UNSUPPORTED;
                    }
                };
                let mut ref_frames: Vec<[i16; 2]> = Vec::new();
                let ext = ref_path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext == "flac" || ext == "wav" {
                    if let Err(e) = rcr_audio::stream_decode_lossless_frames(ref_path, |chunk| {
                        ref_frames.extend_from_slice(chunk);
                        Ok(())
                    }) {
                        eprintln!(
                            "error: failed to decode reference audio {}: {e}",
                            ref_path.display()
                        );
                        return EXIT_IO_FAILURE;
                    }
                } else {
                    let ref_bytes = match std::fs::read(ref_path) {
                        Ok(b) => b,
                        Err(e) => {
                            eprintln!(
                                "error: failed to read reference PCM {}: {e}",
                                ref_path.display()
                            );
                            return EXIT_IO_FAILURE;
                        }
                    };
                    match rcr_core::le_bytes_to_frames(&ref_bytes) {
                        Ok(f) => ref_frames = f,
                        Err(e) => {
                            eprintln!(
                                "error: reference PCM must be 4-byte aligned stereo 16-bit LE: {e}"
                            );
                            return EXIT_INVALID_OR_UNSUPPORTED;
                        }
                    }
                }
                let snap = match drv.inspect() {
                    Ok(s) => s,
                    Err(e) => return map_drive_error(e),
                };
                let Some(t1) = snap.layout.audio_tracks.first() else {
                    eprintln!("error: disc has no audio tracks");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                };
                // Pick an interior anchor sector safely away from edges (+/- 2 sectors margin)
                let anchor_lba = rcr_core::Lba(
                    t1.start_lba.0
                        + (t1.sector_count() as i32 / 2)
                            .max(2)
                            .min(t1.sector_count().saturating_sub(2) as i32),
                );
                match rcr_drive::calibrate_offset_against_reference(
                    drv.as_mut(),
                    anchor_lba,
                    &ref_frames,
                    t1.start_lba,
                    600,
                ) {
                    Ok(Some(measured)) => {
                        if measured.effective_frames() == 0
                            && !recorded
                            && !reference_is_independent
                        {
                            eprintln!(
                                "error: the reference matches with no offset, but so would an uncorrected rip from this drive; if it came from another drive with its offset corrected, add --reference-is-independent"
                            );
                            return EXIT_INVALID_OR_UNSUPPORTED;
                        }
                        measured_offset = measured;
                    }
                    Ok(None) => {
                        eprintln!(
                            "error: no unique exact offset match found against reference (silence, repeating pattern, or different pressing)"
                        );
                        return EXIT_INTEGRITY_OR_REFERENCE_CONFLICT;
                    }
                    Err(e) => return map_drive_error(e),
                }
            } else {
                // FR-03: Never allow unverified self-declaration of Calibrated or MeasuredZero!
                if matches!(src, OffsetSource::Calibrated | OffsetSource::MeasuredZero) {
                    eprintln!(
                        "error: --source calibrated/measured-zero requires --reference-pcm verification (use --source manual for unverified manual declarations)"
                    );
                    return EXIT_INVALID_OR_UNSUPPORTED;
                }
                let Some(off) = offset else {
                    eprintln!("error: --offset is required unless --reference-pcm is provided");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                };
                measured_offset = OffsetCorrection::Known {
                    frames: off,
                    source: src,
                    calibrated_utc: Some(Utc::now()),
                };
            }
            // Keep the cache and alignment evidence already saved for this drive.
            let mut profile = apply_saved_profile_if_present(drv, Some(&db)).profile();
            profile.offset = measured_offset;
            profile.evidence_date_utc = Some(Utc::now());
            let journal = match Journal::open(&db) {
                Ok(j) => j,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            if let Err(e) = journal.upsert_drive_profile(&profile) {
                eprintln!("error: {e}");
                return EXIT_IO_FAILURE;
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&profile).unwrap());
            } else {
                println!(
                    "Saved profile {} (offset={:+} frames, source={:?}, qualified_for_secure={})",
                    profile.key.canonical_id(),
                    profile.offset.effective_frames(),
                    profile.offset.source(),
                    profile.qualified_for_secure()
                );
            }
            EXIT_OK
        }

        Commands::Eject {
            drive,
            fixture,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            match drv.eject() {
                Ok(()) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&serde_json::json!({
                                "drive": drive,
                                "ejected": true,
                            }))
                            .unwrap()
                        );
                    } else {
                        println!("Ejected {drive}");
                    }
                    EXIT_OK
                }
                Err(e) => map_drive_error(e),
            }
        }

        Commands::Lookup {
            drive,
            fixture,
            barcode,
            query,
            cache_db,
            offline,
            json,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            let snap = match drv.inspect() {
                Ok(s) => s,
                Err(e) => return map_drive_error(e),
            };
            let cache = match cache_db {
                Some(ref p) => match ProviderCache::open(p) {
                    Ok(c) => Some(c),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return EXIT_IO_FAILURE;
                    }
                },
                None => None,
            };
            let client = match MusicBrainzClient::new(DEFAULT_MB_BASE_URL, offline) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
            let lookup_res = if let Some(ref bc) = barcode {
                rt.block_on(client.lookup_by_barcode_cached(bc, &snap.layout, cache.as_ref()))
            } else if let Some(ref q) = query {
                rt.block_on(client.search_releases_cached(q, &snap.layout, cache.as_ref()))
            } else {
                rt.block_on(client.lookup_disc(&snap.layout, cache.as_ref()))
            };
            match lookup_res {
                Ok(outcome) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&outcome.candidates).unwrap()
                        );
                    } else if outcome.candidates.is_empty() {
                        println!("No MusicBrainz releases found.");
                    } else {
                        if outcome.requires_user_selection {
                            println!(
                                "Found {} matching releases (explicit user selection required):",
                                outcome.candidates.len()
                            );
                        }
                        for (i, c) in outcome.candidates.iter().enumerate() {
                            let match_kind = if c.exact_disc_id_match {
                                "exact"
                            } else {
                                "fuzzy"
                            };
                            let diff = c
                                .max_duration_diff_ms
                                .map(|ms| format!("Δ{ms}ms"))
                                .unwrap_or_else(|| "Δ?".into());
                            println!(
                                "  [{}] [{}] {} — {} ({}, {}, {}, cat={}, barcode={}, disc {}/{}, {}, missing={}, mbid={})",
                                i + 1,
                                match_kind,
                                c.artist,
                                c.title,
                                c.country.as_deref().unwrap_or("?"),
                                c.date.as_deref().unwrap_or("?"),
                                c.label.as_deref().unwrap_or("n/a"),
                                c.catalog_number.as_deref().unwrap_or("n/a"),
                                c.barcode.as_deref().unwrap_or("n/a"),
                                c.medium_position,
                                c.medium_count,
                                diff,
                                c.missing_tracks.len(),
                                c.release_mbid
                            );
                        }
                    }
                    EXIT_OK
                }
                Err(MusicBrainzError::OfflineMode) => {
                    let disc_id = musicbrainz_disc_id(&snap.layout).unwrap_or_default();
                    if json {
                        println!(
                            "{}",
                            serde_json::json!({
                                "offline": true,
                                "musicbrainzDiscId": disc_id,
                                "candidates": []
                            })
                        );
                    } else {
                        println!(
                            "Offline mode active (zero network calls). Local Disc ID: {disc_id}"
                        );
                    }
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    EXIT_IO_FAILURE
                }
            }
        }

        Commands::ClearCache { cache_db, json } => {
            let cache = match ProviderCache::open(&cache_db) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            if let Err(e) = cache.clear_all() {
                eprintln!("error: {e}");
                return EXIT_IO_FAILURE;
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "cleared": "metadata_cache", "audioUntouched": true })
                );
            } else {
                println!("Metadata cache cleared (audio files and rip history untouched).");
            }
            EXIT_OK
        }

        Commands::ClearHistory { db, json } => {
            let journal = match Journal::open(&db) {
                Ok(j) => j,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            if let Err(e) = journal.clear_history() {
                eprintln!("error: {e}");
                return EXIT_IO_FAILURE;
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "cleared": "history", "audioUntouched": true })
                );
            } else {
                println!("Session history cleared (archived audio files untouched).");
            }
            EXIT_OK
        }

        Commands::History { db, json } => {
            let journal = match Journal::open(&db) {
                Ok(j) => j,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            match journal.list_jobs() {
                Ok(jobs) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&jobs).unwrap());
                    } else if jobs.is_empty() {
                        println!("No recorded sessions.");
                    } else {
                        for j in &jobs {
                            println!(
                                "{} | {} | {:?} | complete={} | {}",
                                j.created_utc.to_rfc3339(),
                                j.drive_id,
                                j.phase,
                                j.complete,
                                j.archive_dir
                            );
                        }
                    }
                    EXIT_OK
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    EXIT_IO_FAILURE
                }
            }
        }

        Commands::Simulate {
            fixture,
            mode,
            format,
            output,
            offline,
            json,
            events,
        } => {
            let cfg = match load_fixture(&fixture) {
                Ok(c) => c,
                Err(msg) => {
                    eprintln!("error: {msg}");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                }
            };
            let mut drv = SimulatedDrive::from_fixture(format!("sim:{}", cfg.name), cfg);
            let dry_run = output.is_none();
            let archive_root = output.unwrap_or_else(|| std::env::temp_dir().join("rcr-sim"));
            let mut req = RipRequest::default_secure_flac(archive_root);
            req.mode = mode.into();
            req.targets = build_targets(format, None);
            req.offline = offline || true;
            req.dry_run_no_publish = dry_run;
            execute_rip(&mut drv, &req, None, json, events)
        }

        Commands::Rip(args) => {
            let RipArgs {
                drive,
                fixture,
                mode,
                format,
                mp3,
                output,
                wav_output,
                portable_output,
                tracks,
                db,
                cache_db,
                resume,
                release_mbid,
                album,
                artist,
                date,
                original_date,
                genre,
                disc_number,
                disc_total,
                compilation,
                cover,
                no_cover_sidecar,
                offline,
                json,
                events,
            } = *args;
            let drv = match open_drive(&drive, fixture.as_ref()) {
                Ok(d) => d,
                Err((code, msg)) => {
                    eprintln!("error: {msg}");
                    return code;
                }
            };
            let selected_tracks = match tracks {
                Some(nums) => {
                    let mut parsed = Vec::with_capacity(nums.len());
                    for n in nums {
                        match TrackNumber::new(n) {
                            Ok(tn) => parsed.push(tn),
                            Err(e) => {
                                eprintln!("error: {e}");
                                return EXIT_INVALID_OR_UNSUPPORTED;
                            }
                        }
                    }
                    Some(parsed)
                }
                None => None,
            };

            // Load persisted per-drive calibration profile matching exact hardware/firmware/bridge key (FR-03)
            let mut active_drive = apply_saved_profile_if_present(drv, db.as_deref());

            // Resolve optional metadata overrides / release-mbid / cover art (FR-10..FR-12)
            let mut meta_opt: Option<AlbumMetadata> = None;
            let has_meta_opts = release_mbid.is_some()
                || album.is_some()
                || artist.is_some()
                || date.is_some()
                || original_date.is_some()
                || genre.is_some()
                || disc_number.is_some()
                || disc_total.is_some()
                || compilation
                || cover.is_some();
            if has_meta_opts && let Ok(snap) = active_drive.inspect() {
                let disc_id = musicbrainz_disc_id(&snap.layout).unwrap_or_default();
                let all_tracks: Vec<TrackNumber> =
                    snap.layout.audio_tracks.iter().map(|t| t.number).collect();
                let mut meta = AlbumMetadata::fallback(&disc_id, &all_tracks);

                if let Some(ref target_mbid) = release_mbid {
                    let cache = cache_db.as_ref().and_then(|p| ProviderCache::open(p).ok());
                    if let Ok(client) = MusicBrainzClient::new(DEFAULT_MB_BASE_URL, offline) {
                        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
                        let matched_from_disc = rt
                            .block_on(client.lookup_disc(&snap.layout, cache.as_ref()))
                            .ok()
                            .and_then(|outcome| {
                                outcome
                                    .candidates
                                    .into_iter()
                                    .find(|c| c.release_mbid == *target_mbid)
                            });
                        if let Some(found) = matched_from_disc {
                            meta.apply_candidate_preserving_locks(&found.metadata);
                        } else if let Ok(Some(found)) = rt.block_on(client.lookup_release_by_mbid(
                            target_mbid,
                            &snap.layout,
                            cache.as_ref(),
                        )) {
                            meta.apply_candidate_preserving_locks(&found.metadata);
                        }
                    }
                }

                if let Some(ref a) = album {
                    meta.album.set_manual(a);
                }
                if let Some(ref ar) = artist {
                    meta.album_artist.set_manual(ar);
                    for t in &mut meta.tracks {
                        if !t.artist.locked {
                            t.artist.set_manual(ar);
                        }
                    }
                }
                if let Some(ref d) = date {
                    meta.release_date.set_manual(d);
                }
                if let Some(ref od) = original_date {
                    meta.original_date.set_manual(od);
                }
                if let Some(ref g) = genre {
                    meta.genre.set_manual(g);
                }
                if let Some(dn) = disc_number {
                    meta.disc_number = dn.max(1);
                }
                if let Some(dt) = disc_total {
                    meta.disc_total = dt.max(meta.disc_number);
                }
                if compilation {
                    meta.is_compilation = true;
                    if artist.is_none() {
                        meta.album_artist.set_manual("Various Artists");
                    }
                }
                if let Some(ref cover_path) = cover {
                    // FR-12: Missing or invalid cover leaves audio unaffected!
                    match std::fs::read(cover_path)
                        .map_err(|e| e.to_string())
                        .and_then(|bytes| {
                            validate_cover_art_bytes(
                                &bytes,
                                format!(
                                    "local:{}",
                                    cover_path
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                        .unwrap_or("cover")
                                ),
                            )
                            .map_err(|e| e.to_string())
                        }) {
                        Ok(valid_cover) => meta.cover_art = Some(valid_cover),
                        Err(e) => {
                            eprintln!("warning: ignoring invalid cover art ({e}); audio unaffected")
                        }
                    }
                }
                meta_opt = Some(meta);
            }

            let mut req = RipRequest::default_secure_flac(output);
            req.mode = mode.into();
            req.targets = build_targets(format, mp3.map(Into::into));
            req.wav_root = wav_output;
            req.portable_root = portable_output;
            req.selected_tracks = selected_tracks;
            req.metadata = meta_opt;
            req.resume_job_id = resume;
            req.offline = offline;
            req.write_cover_sidecar = !no_cover_sidecar;

            execute_rip(active_drive.as_mut(), &req, db.as_deref(), json, events)
        }

        Commands::Verify {
            manifest,
            append,
            offline: _,
            json,
        } => {
            let service = match Journal::open_in_memory() {
                Ok(j) => RipService::new(j),
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            match service.verify_manifest_offline(&manifest, append) {
                Ok(record) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&record).unwrap());
                    } else {
                        for e in &record.entries {
                            println!(
                                "Track {:02} {} => {:?} ({})",
                                e.track_number.get(),
                                e.relative_path,
                                e.status,
                                e.detail
                            );
                        }
                    }
                    if record.all_passed {
                        EXIT_OK
                    } else {
                        EXIT_INTEGRITY_OR_REFERENCE_CONFLICT
                    }
                }
                Err(e) => map_app_error(e),
            }
        }

        Commands::Reencode {
            manifest,
            format,
            preset,
            opus_bitrate,
            output,
            json,
        } => match format {
            ReencodeFormatArg::Mp3 => {
                let service = match Journal::open_in_memory() {
                    Ok(j) => RipService::new(j),
                    Err(e) => {
                        eprintln!("error: {e}");
                        return EXIT_IO_FAILURE;
                    }
                };
                match service.reencode_portable_from_manifest(
                    &manifest,
                    preset.into(),
                    &output,
                    None,
                ) {
                    Ok(paths) => {
                        if json {
                            println!("{}", serde_json::to_string_pretty(&paths).unwrap());
                        } else {
                            for p in paths {
                                println!("{}", p.display());
                            }
                        }
                        EXIT_OK
                    }
                    Err(e) => map_app_error(e),
                }
            }
            ReencodeFormatArg::Alac | ReencodeFormatArg::Opus => {
                let raw = match std::fs::read_to_string(&manifest) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: {e}");
                        return EXIT_IO_FAILURE;
                    }
                };
                let parsed: RipManifestV1 = match serde_json::from_str(&raw) {
                    Ok(m) => m,
                    Err(e) => {
                        eprintln!("error: invalid manifest JSON: {e}");
                        return EXIT_INVALID_OR_UNSUPPORTED;
                    }
                };
                if let Err(e) = parsed.validate() {
                    eprintln!("error: manifest validation failed: {e}");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                }
                let Some(src_dir) = manifest.parent() else {
                    eprintln!("error: manifest has no parent directory");
                    return EXIT_IO_FAILURE;
                };
                let dfmt = match format {
                    ReencodeFormatArg::Alac => DerivativeFormat::Alac,
                    ReencodeFormatArg::Opus => DerivativeFormat::Opus {
                        bitrate_kbps: opus_bitrate,
                    },
                    ReencodeFormatArg::Mp3 => unreachable!(),
                };
                let mut outputs = Vec::new();
                for t in &parsed.tracks {
                    let Some(art) = t.artifacts.first() else {
                        continue;
                    };
                    let src = src_dir.join(&art.relative_path);
                    // Verify lossless archive integrity BEFORE transcoding derivative!
                    if let Some(ref exp_pcm) = art.decoded_pcm_sha256
                        && let Err(e) =
                            rcr_audio::verify_lossless_against_source(&src, exp_pcm, t.frames)
                    {
                        eprintln!(
                            "error: source lossless integrity check failed for {}: {e}",
                            art.relative_path
                        );
                        return EXIT_INTEGRITY_OR_REFERENCE_CONFLICT;
                    }
                    let dest_rel =
                        PathBuf::from(&art.relative_path).with_extension(dfmt.extension());
                    let dest = output.join(dest_rel);
                    match transcode_lossless_derivative(&src, &dest, dfmt) {
                        Ok(o) => outputs.push(o),
                        Err(e) => {
                            eprintln!("error: {e}");
                            return EXIT_IO_FAILURE;
                        }
                    }
                }
                if json {
                    println!("{}", serde_json::to_string_pretty(&outputs).unwrap());
                } else {
                    for o in outputs {
                        println!("{}", o.path.display());
                    }
                }
                EXIT_OK
            }
        },

        Commands::Analyze { file, json } => match analyze_lossless_file_listening_advice(&file) {
            Ok(report) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&report).unwrap());
                } else {
                    println!(
                        "Listening Advice for {} ({} frames):",
                        file.display(),
                        report.total_frames
                    );
                    println!(
                        "  Peak Level:   {} ({}/32768)",
                        report.peak_percent, report.peak_sample
                    );
                    println!("  Clipped Runs: {}", report.clipped_runs.len());
                    println!("  Click Events: {}", report.click_events.len());
                    println!("  Dropouts:     {}", report.dropout_runs.len());
                    println!("  Notice:       {}", report.notice);
                }
                EXIT_OK
            }
            Err(e) => {
                eprintln!("error: {e}");
                EXIT_IO_FAILURE
            }
        },

        Commands::Compare { left, right, json } => {
            let load = |p: &Path| -> Result<RipManifestV1, String> {
                let raw =
                    std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
                let m: RipManifestV1 =
                    serde_json::from_str(&raw).map_err(|e| format!("{}: {e}", p.display()))?;
                m.validate().map_err(|e| format!("{}: {e}", p.display()))?;
                Ok(m)
            };
            let lm = match load(&left) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            let rm = match load(&right) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            let cmp = compare_manifests(&lm, &rm);
            if json {
                println!("{}", serde_json::to_string_pretty(&cmp).unwrap());
            } else {
                println!(
                    "Comparing {} vs {} (all_tracks_identical_pcm={}):",
                    cmp.left_drive, cmp.right_drive, cmp.all_tracks_identical_pcm
                );
                for t in &cmp.tracks {
                    println!(
                        "  Track {:02}: {:?} (frames {:?} vs {:?})",
                        t.track_number.get(),
                        t.status,
                        t.left_frames,
                        t.right_frames
                    );
                }
            }
            if cmp.all_tracks_identical_pcm {
                EXIT_OK
            } else {
                EXIT_INTEGRITY_OR_REFERENCE_CONFLICT
            }
        }

        Commands::ParseLog { log_file, json } => match std::fs::read_to_string(&log_file) {
            Ok(text) => {
                let summary = parse_legacy_rip_log(&text);
                if json {
                    println!("{}", serde_json::to_string_pretty(&summary).unwrap());
                } else {
                    println!(
                        "Historical Log ({:?}) — Drive: {}, Offset: {:?}, Tracks: {}",
                        summary.ripper,
                        summary.drive_model.as_deref().unwrap_or("unknown"),
                        summary.read_offset_correction,
                        summary.tracks.len()
                    );
                    for t in &summary.tracks {
                        println!(
                            "  Track {:02}: Peak={} | T&C={:?} | AR={} (conf={:?})",
                            t.number,
                            t.peak_level_percent.as_deref().unwrap_or("n/a"),
                            t.test_and_copy_match,
                            t.accurate_rip_status,
                            t.accurate_rip_confidence
                        );
                    }
                }
                EXIT_OK
            }
            Err(e) => {
                eprintln!("error: {e}");
                EXIT_IO_FAILURE
            }
        },

        Commands::ExportArchive {
            manifest,
            output,
            json,
        } => {
            let control = ExtractionControl::default();
            install_sigint_cancel_hook(&control);
            match rcr_app::export_archive(&manifest, &output, &control, |_, _| {}) {
                Ok(result) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&result).unwrap());
                    } else {
                        println!("Verified export: {}", result.directory.display());
                    }
                    EXIT_OK
                }
                Err(error) => {
                    eprintln!("error: {error}");
                    match error {
                        rcr_app::ExportError::Cancelled => EXIT_CANCELLED,
                        rcr_app::ExportError::Invalid(_) => EXIT_INVALID_OR_UNSUPPORTED,
                        rcr_app::ExportError::Integrity(_) => EXIT_INTEGRITY_OR_REFERENCE_CONFLICT,
                        rcr_app::ExportError::Io(_) => EXIT_IO_FAILURE,
                    }
                }
            }
        }
        Commands::ExportScanner { manifest, json } => {
            let raw = match std::fs::read_to_string(&manifest) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            let parsed: RipManifestV1 = match serde_json::from_str(&raw) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("error: invalid manifest JSON: {e}");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                }
            };
            if let Err(e) = parsed.validate() {
                eprintln!("error: manifest validation failed: {e}");
                return EXIT_INVALID_OR_UNSUPPORTED;
            }
            let exported = to_mymediascanner_export(&parsed);
            if json {
                println!("{}", serde_json::to_string_pretty(&exported).unwrap());
            } else {
                println!(
                    "MyMediaScanner export: source={} discId={} tracks={} completeLosslessArchive={}",
                    exported.source,
                    exported.music_brainz_disc_id,
                    exported.tracks.len(),
                    exported.complete_lossless_archive
                );
            }
            EXIT_OK
        }

        Commands::Image {
            manifest,
            output,
            json,
        } => {
            let control = ExtractionControl::default();
            install_sigint_cancel_hook(&control);
            let mut last_phase = None;
            let result = build_single_image_from_manifest_cancellable(
                &manifest,
                &output,
                &|| control.is_cancelled(),
                |phase, _| {
                    if !json && last_phase != Some(phase) {
                        eprintln!("{}…", phase.label());
                    }
                    last_phase = Some(phase);
                },
            );
            match result {
                Ok(res) => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&res).unwrap());
                    } else {
                        println!(
                            "Built verified single-image FLAC ({} frames, PCM SHA-256 {}): {}",
                            res.total_frames,
                            res.combined_pcm_sha256,
                            res.image_flac_path.display()
                        );
                    }
                    EXIT_OK
                }
                Err(e) => map_app_error(AppError::Audio(e)),
            }
        }

        Commands::Replaygain {
            manifest,
            write_to,
            json,
        } => {
            let raw = match std::fs::read_to_string(&manifest) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            let parsed: RipManifestV1 = match serde_json::from_str(&raw) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("error: invalid manifest JSON: {e}");
                    return EXIT_INVALID_OR_UNSUPPORTED;
                }
            };
            if let Err(e) = parsed.validate() {
                eprintln!("error: manifest validation failed: {e}");
                return EXIT_INVALID_OR_UNSUPPORTED;
            }
            let Some(dir) = manifest.parent() else {
                eprintln!("error: manifest has no parent directory");
                return EXIT_IO_FAILURE;
            };
            let mut all_energies: Vec<f64> = Vec::new();
            let mut album_peak: u16 = 0;
            let mut track_measurements = Vec::new();
            let mut track_results: Vec<serde_json::Value> = Vec::new();

            for t in &parsed.tracks {
                let Some(art) = t.artifacts.first() else {
                    continue;
                };
                let p = dir.join(&art.relative_path);
                match measure_lossless_file_replaygain(&p) {
                    Ok((m, energies)) => {
                        album_peak = album_peak.max(m.peak_sample);
                        all_energies.extend(energies);
                        track_results.push(serde_json::json!({
                            "trackNumber": t.number.get(),
                            "relativePath": art.relative_path,
                            "replaygainTrackGain": m.gain_tag,
                            "replaygainTrackPeak": m.peak_tag,
                            "integratedLufs": m.integrated_lufs,
                        }));
                        track_measurements.push((t, art, p, m));
                    }
                    Err(e) => {
                        eprintln!("error measuring {}: {e}", p.display());
                        return EXIT_IO_FAILURE;
                    }
                }
            }
            let album = finalize_from_energies(&all_energies, album_peak);

            let mut written_files: Vec<String> = Vec::new();
            if let Some(ref out_dir) = write_to {
                if let Err(e) = std::fs::create_dir_all(out_dir) {
                    eprintln!("error creating {}: {e}", out_dir.display());
                    return EXIT_IO_FAILURE;
                }
                let audio_total = parsed.tracks.len() as u8;
                for (t, art, src_path, m) in track_measurements {
                    let expected_pcm = art
                        .decoded_pcm_sha256
                        .as_deref()
                        .or(t.pcm_sha256.as_deref())
                        .unwrap_or("");
                    if expected_pcm.is_empty() {
                        eprintln!("error: missing PCM SHA-256 for track {:02}", t.number.get());
                        return EXIT_INTEGRITY_OR_REFERENCE_CONFLICT;
                    }
                    let mut tags =
                        rcr_audio::read_tags_from_lossless(&src_path, t.number.get(), audio_total);
                    tags.replaygain_track_gain = Some(m.gain_tag.clone());
                    tags.replaygain_track_peak = Some(m.peak_tag.clone());
                    tags.replaygain_album_gain = Some(album.gain_tag.clone());
                    tags.replaygain_album_peak = Some(album.peak_tag.clone());

                    let dest_rel = PathBuf::from(&art.relative_path).with_extension("flac");
                    let dest_path = out_dir.join(&dest_rel);
                    if dest_path.exists() {
                        eprintln!(
                            "error: refusing to clobber existing {}",
                            dest_path.display()
                        );
                        return EXIT_IO_FAILURE;
                    }
                    let mut enc: Box<dyn rcr_audio::Encoder> =
                        match rcr_audio::FlacEncoder::create(&dest_path, &tags) {
                            Ok(e) => Box::new(e),
                            Err(e) => {
                                eprintln!("error creating FLAC {}: {e}", dest_path.display());
                                return EXIT_IO_FAILURE;
                            }
                        };
                    if let Err(e) = rcr_audio::stream_decode_lossless_frames(&src_path, |chunk| {
                        enc.write_frames(chunk)
                    }) {
                        eprintln!("error decoding {}: {e}", src_path.display());
                        return EXIT_IO_FAILURE;
                    }
                    if let Err(e) = enc.finish() {
                        eprintln!("error finalizing {}: {e}", dest_path.display());
                        return EXIT_IO_FAILURE;
                    }
                    if let Err(e) = rcr_audio::verify_lossless_against_source(
                        &dest_path,
                        expected_pcm,
                        t.frames,
                    ) {
                        let _ = std::fs::remove_file(&dest_path);
                        eprintln!("error: tagged FLAC PCM verification failed: {e}");
                        return EXIT_INTEGRITY_OR_REFERENCE_CONFLICT;
                    }
                    written_files.push(dest_path.display().to_string());
                }
            }

            let out_json = serde_json::json!({
                "replaygainAlbumGain": album.gain_tag,
                "replaygainAlbumPeak": album.peak_tag,
                "albumIntegratedLufs": album.integrated_lufs,
                "archivePcmUnmodified": true,
                "writtenTaggedFiles": written_files,
                "tracks": track_results,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&out_json).unwrap());
            } else {
                println!(
                    "Album ReplayGain 2.0: {} (Peak {}, {:.2} LUFS, archive PCM unmodified{})",
                    album.gain_tag,
                    album.peak_tag,
                    album.integrated_lufs,
                    if written_files.is_empty() {
                        String::new()
                    } else {
                        format!(", wrote {} tagged FLAC(s)", written_files.len())
                    }
                );
            }
            EXIT_OK
        }

        Commands::RipMulti {
            drives,
            output,
            db,
            mode,
            offline,
            json,
        } => {
            let queue = rcr_app::ParallelDriveQueue::new(db.clone());
            let mut jobs: Vec<(Box<dyn Drive>, RipRequest)> = Vec::new();
            for (idx, drv_id) in drives.iter().enumerate() {
                let drv = match open_drive(drv_id, None) {
                    Ok(d) => apply_saved_profile_if_present(d, db.as_deref()),
                    Err((code, msg)) => {
                        eprintln!("error opening {drv_id}: {msg}");
                        return code;
                    }
                };
                let mut req = RipRequest::default_secure_flac(output.join(format!("drive-{idx}")));
                req.mode = mode.into();
                req.offline = offline;
                jobs.push((drv, req));
            }
            let ctrl = ExtractionControl::default();
            install_sigint_cancel_hook(&ctrl);
            let results = queue.run_parallel(jobs, &ctrl);
            let mut any_err = false;
            let mut summaries = Vec::new();
            for (drv_id, res) in drives.iter().zip(results) {
                match res {
                    Ok(out) => {
                        summaries.push(serde_json::json!({
                            "drive": drv_id,
                            "jobId": out.job_id,
                            "complete": out.manifest.complete,
                            "completeLosslessArchive": out.manifest.complete_lossless_archive,
                            "archiveDir": out.archive_dir.display().to_string(),
                        }));
                    }
                    Err(e) => {
                        any_err = true;
                        summaries.push(serde_json::json!({
                            "drive": drv_id,
                            "error": e.to_string(),
                        }));
                    }
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&summaries).unwrap());
            } else {
                for s in &summaries {
                    println!("{s}");
                }
            }
            if any_err {
                EXIT_INTEGRITY_OR_REFERENCE_CONFLICT
            } else {
                EXIT_OK
            }
        }
    }
}

struct ProfileOverrideDrive {
    inner: Box<dyn Drive>,
    profile: rcr_core::DriveProfile,
}

impl Drive for ProfileOverrideDrive {
    fn id(&self) -> &str {
        self.inner.id()
    }
    fn profile(&self) -> rcr_core::DriveProfile {
        self.profile.clone()
    }
    fn inspect(&mut self) -> Result<rcr_core::DiscSnapshot, DriveError> {
        self.inner.inspect()
    }
    fn read_once(
        &mut self,
        req: rcr_core::ReadRequest,
    ) -> Result<rcr_core::Observation, DriveError> {
        self.inner.read_once(req)
    }
    fn eject(&mut self) -> Result<(), DriveError> {
        self.inner.eject()
    }
    fn read_cdtext(&self) -> Option<rcr_core::CdTextData> {
        self.inner.read_cdtext()
    }
}

/// Check the rip record beside a reference, if there is one. Returns whether it shows that the
/// reference came from another drive model with a measured offset.
fn check_reference_origin(
    reference: &Path,
    key: &rcr_core::DriveProfileKey,
) -> Result<bool, String> {
    let record = reference.with_file_name("album.rip.json");
    let Some(manifest) = std::fs::read(record)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RipManifestV1>(&bytes).ok())
    else {
        return Ok(false);
    };
    if manifest.drive.vendor == key.vendor && manifest.drive.model == key.model {
        return Err(
            "the reference was ripped on the same drive model, so it cannot show this drive's offset"
                .into(),
        );
    }
    let measured = [OffsetSource::Calibrated, OffsetSource::MeasuredZero];
    if !measured
        .iter()
        .any(|s| s.as_str() == manifest.drive.offset_source)
    {
        return Err("the reference was ripped on a drive whose own offset was not measured".into());
    }
    Ok(true)
}

fn apply_saved_profile_if_present(drive: Box<dyn Drive>, db: Option<&Path>) -> Box<dyn Drive> {
    let Some(db_path) = db else {
        return drive;
    };
    let Ok(journal) = Journal::open(db_path) else {
        return drive;
    };
    let key = drive.profile().key.canonical_id();
    if let Ok(Some(saved)) = journal.get_drive_profile(&key) {
        return Box::new(ProfileOverrideDrive {
            inner: drive,
            profile: saved,
        });
    }
    drive
}

fn execute_rip(
    drive: &mut dyn Drive,
    req: &RipRequest,
    db: Option<&Path>,
    json: bool,
    events: bool,
) -> u8 {
    let journal = match db {
        Some(p) => Journal::open(p),
        None => Journal::open_in_memory(),
    };
    let journal = match journal {
        Ok(j) => j,
        Err(e) => {
            eprintln!("error: {e}");
            return EXIT_IO_FAILURE;
        }
    };
    let service = RipService::new(journal);
    let control = ExtractionControl::default();
    install_sigint_cancel_hook(&control);

    let mut ev_cb = |ev: &rcr_core::JobEvent| {
        if events && let Ok(line) = serde_json::to_string(ev) {
            println!("{line}");
        }
    };

    let cb_opt: Option<&mut dyn FnMut(&rcr_core::JobEvent)> =
        if events { Some(&mut ev_cb) } else { None };

    match service.run_rip(drive, req, &control, cb_opt) {
        Ok(outcome) => {
            if json && !events {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome.manifest).unwrap()
                );
            } else if !events {
                println!("{}", render_text_report(&outcome.manifest));
            }
            classify_manifest_exit_code(&outcome.manifest, req.mode)
        }
        Err(e) => map_app_error(e),
    }
}

/// Architecture §4 exit code classification prioritizing integrity/reference conflict over lesser warnings.
fn classify_manifest_exit_code(manifest: &RipManifestV1, mode: ExtractionMode) -> u8 {
    if manifest
        .tracks
        .iter()
        .any(|t| t.extraction.result == ExtractionResult::Cancelled)
    {
        return EXIT_CANCELLED;
    }

    // Priority 1: Integrity or reference conflict -> Exit 4
    let has_ref_conflict = manifest
        .tracks
        .iter()
        .any(|t| t.accurate_rip.status == AccurateRipStatus::Mismatch);
    let has_file_failure = manifest.tracks.iter().any(|t| {
        t.artifacts
            .iter()
            .any(|a| a.validation_outcome == rcr_core::FileValidationOutcome::FileFailed)
    });
    if has_ref_conflict || has_file_failure {
        return EXIT_INTEGRITY_OR_REFERENCE_CONFLICT;
    }

    // Priority 2: Incomplete, unresolved, interrupted, or unconfirmed secure extraction -> Exit 3
    let has_unresolved = manifest.tracks.iter().any(|t| {
        matches!(
            t.extraction.result,
            ExtractionResult::Unresolved | ExtractionResult::Interrupted
        )
    });
    if has_unresolved {
        return EXIT_INCOMPLETE_OR_UNCONFIRMED;
    }

    if mode != ExtractionMode::Burst {
        let any_unconfirmed = manifest.tracks.iter().any(|t| {
            !t.extraction
                .result
                .qualifies_for_complete_lossless_archive()
        });
        if any_unconfirmed {
            return EXIT_INCOMPLETE_OR_UNCONFIRMED;
        }
    }

    EXIT_OK
}

fn build_targets(format: FormatArg, mp3: Option<Mp3Preset>) -> Vec<AudioCodec> {
    let mut targets = match format {
        FormatArg::Flac => vec![AudioCodec::Flac],
        FormatArg::Wav => vec![AudioCodec::Wav],
        FormatArg::Both => vec![AudioCodec::Flac, AudioCodec::Wav],
    };
    if let Some(p) = mp3 {
        targets.push(AudioCodec::Mp3(p));
    }
    targets
}

fn load_fixture(path: &Path) -> Result<FixtureConfig, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read fixture {}: {e}", path.display()))?;
    serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse fixture {}: {e}", path.display()))
}

fn open_drive(drive_id: &str, fixture: Option<&PathBuf>) -> Result<Box<dyn Drive>, (u8, String)> {
    if let Some(path) = fixture {
        let cfg = load_fixture(path).map_err(|m| (EXIT_INVALID_OR_UNSUPPORTED, m))?;
        return Ok(Box::new(SimulatedDrive::from_fixture(drive_id, cfg)));
    }
    if drive_id == "sim:golden" || drive_id.starts_with("sim:") {
        return Ok(Box::new(SimulatedDrive::from_fixture(
            drive_id,
            FixtureConfig::default(),
        )));
    }
    let system = discover_system_drives();
    if let Some(found) = system.into_iter().find(|d| d.id == drive_id) {
        return rcr_drive::open_system_drive(found).map_err(|e| (EXIT_IO_FAILURE, e.to_string()));
    }
    Err((
        EXIT_INVALID_OR_UNSUPPORTED,
        format!(
            "unknown or unavailable drive '{drive_id}' (run `rcr drives` to list available drives)"
        ),
    ))
}

fn map_drive_error(err: DriveError) -> u8 {
    eprintln!("error: {err}");
    match err {
        DriveError::Unsupported(_) => EXIT_INVALID_OR_UNSUPPORTED,
        _ => EXIT_IO_FAILURE,
    }
}

fn map_app_error(err: AppError) -> u8 {
    eprintln!("error: {err}");
    match err {
        AppError::Cancelled | AppError::Audio(rcr_audio::AudioError::Cancelled) => EXIT_CANCELLED,
        AppError::InvalidSelection(_)
        | AppError::Naming(_)
        | AppError::Drive(DriveError::Unsupported(_)) => EXIT_INVALID_OR_UNSUPPORTED,
        AppError::Audio(rcr_audio::AudioError::PcmMismatch { .. })
        | AppError::Audio(rcr_audio::AudioError::DecodeFailed(_))
        | AppError::Audio(rcr_audio::AudioError::FormatMismatch(_))
        | AppError::Manifest(_) => EXIT_INTEGRITY_OR_REFERENCE_CONFLICT,
        _ => EXIT_IO_FAILURE,
    }
}

#[cfg(any(unix, windows))]
static INTERRUPT_RECEIVED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_sigint(_sig: libc::c_int) {
    INTERRUPT_RECEIVED.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(windows)]
unsafe extern "system" fn handle_console_interrupt(event: u32) -> i32 {
    // Win32 CTRL_C_EVENT / CTRL_BREAK_EVENT. Let the default handler deal with
    // close/logoff/shutdown events, which have different lifetime guarantees.
    if event == 0 || event == 1 {
        INTERRUPT_RECEIVED.store(true, std::sync::atomic::Ordering::SeqCst);
        1
    } else {
        0
    }
}

/// Wire console interruption into cooperative cancellation. Signal callbacks
/// only set an atomic flag; filesystem cleanup stays on the normal worker path.
fn install_sigint_cancel_hook(control: &ExtractionControl) {
    #[cfg(any(unix, windows))]
    INTERRUPT_RECEIVED.store(false, std::sync::atomic::Ordering::SeqCst);
    #[cfg(unix)]
    unsafe {
        libc::signal(
            libc::SIGINT,
            handle_sigint as *const () as libc::sighandler_t,
        );
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        // SAFETY: the callback has the Win32 handler ABI and lives for the
        // process lifetime. It performs only a lock-free atomic store.
        if unsafe { SetConsoleCtrlHandler(Some(handle_console_interrupt), 1) } == 0 {
            eprintln!(
                "Could not install console cancellation handler: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    #[cfg(any(unix, windows))]
    {
        let cancel_flag = control.cancel.clone();
        std::thread::spawn(move || {
            while !cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
                if INTERRUPT_RECEIVED.load(std::sync::atomic::Ordering::SeqCst) {
                    cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = control;
    }
}
