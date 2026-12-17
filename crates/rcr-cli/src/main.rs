use clap::{Parser, Subcommand, ValueEnum};
use rcr_app::{AppError, Journal, RipRequest, RipService};
use rcr_audio::{AudioCodec, Mp3Preset};
use rcr_core::{
    AccurateRipStatus, Drive, DriveError, ExtractionMode, ExtractionResult, RipManifestV1,
    TrackNumber, musicbrainz_disc_id, render_text_report,
};
use rcr_drive::{
    ExtractionControl, FixtureConfig, SimulatedDrive, discover_system_drives,
    run_readonly_drive_probe,
};
use serde::Serialize;
use std::path::PathBuf;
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
        offline: bool,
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
    Rip {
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
        portable_output: Option<PathBuf>,
        #[arg(long, value_delimiter = ',')]
        tracks: Option<Vec<u8>>,
        #[arg(long)]
        offline: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        events: bool,
    },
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
    /// Generate portable MP3 derivatives from an already-archived verified lossless manifest.
    Reencode {
        manifest: PathBuf,
        #[arg(long, value_enum, default_value = "v0")]
        preset: Mp3PresetArg,
        #[arg(long)]
        output: PathBuf,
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
    hardware_qualified: bool,
    notes: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectOutput {
    drive_id: String,
    musicbrainz_disc_id: String,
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
                    hardware_qualified: d.hardware_qualified,
                    notes: d.notes,
                })
                .collect();
            list.push(DriveListEntry {
                id: "sim:golden".into(),
                device_path: "virtual://golden-two-track".into(),
                platform: "virtual".into(),
                hardware_qualified: true,
                notes: "Built-in deterministic §5 offline simulator".into(),
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap());
            } else {
                for d in &list {
                    println!(
                        "{} [{}] qualified={} — {}",
                        d.id, d.device_path, d.hardware_qualified, d.notes
                    );
                }
            }
            EXIT_OK
        }

        Commands::Inspect {
            drive,
            fixture,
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
                    let out = InspectOutput {
                        drive_id: drv.id().to_string(),
                        musicbrainz_disc_id: mb_id,
                        audio_tracks: snap.layout.audio_tracks.len(),
                        audio_lead_out_lba: snap.layout.audio_lead_out_lba.0,
                        qualified_for_secure: drv.profile().qualified_for_secure(),
                        limitations: probe.map(|p| p.limitations).unwrap_or_default(),
                    };
                    if json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap());
                    } else {
                        println!(
                            "Drive: {} | DiscID: {} | Tracks: {} | Secure qualified: {}",
                            out.drive_id,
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
            execute_rip(&mut drv, &req, json, events)
        }

        Commands::Rip {
            drive,
            fixture,
            mode,
            format,
            mp3,
            output,
            portable_output,
            tracks,
            offline,
            json,
            events,
        } => {
            let mut drv = match open_drive(&drive, fixture.as_ref()) {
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
            let mut req = RipRequest::default_secure_flac(output);
            req.mode = mode.into();
            req.targets = build_targets(format, mp3.map(Into::into));
            req.portable_root = portable_output;
            req.selected_tracks = selected_tracks;
            req.offline = offline;
            execute_rip(drv.as_mut(), &req, json, events)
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
            preset,
            output,
            json,
        } => {
            let service = match Journal::open_in_memory() {
                Ok(j) => RipService::new(j),
                Err(e) => {
                    eprintln!("error: {e}");
                    return EXIT_IO_FAILURE;
                }
            };
            match service.reencode_portable_from_manifest(&manifest, preset.into(), &output, None) {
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
    }
}

fn execute_rip(drive: &mut dyn Drive, req: &RipRequest, json: bool, events: bool) -> u8 {
    let journal = match Journal::open_in_memory() {
        Ok(j) => j,
        Err(e) => {
            eprintln!("error: {e}");
            return EXIT_IO_FAILURE;
        }
    };
    let service = RipService::new(journal);
    let control = ExtractionControl::default();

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

fn load_fixture(path: &PathBuf) -> Result<FixtureConfig, String> {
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
