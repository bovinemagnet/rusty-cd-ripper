//! Saving measured drive evidence, and refusing references that prove nothing (FR-03, ADR-03).

use rcr_core::{Lba, generate_golden_pcm, golden_two_track_toc};
use rcr_drive::{FixtureConfig, GeneratorKind};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::{TempDir, tempdir};

/// Run `rcr` and return its exit code, JSON output and diagnostics.
fn rcr(args: &[&str]) -> (i32, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_rcr"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        String::from_utf8(out.stderr).unwrap(),
    )
}

struct Bench {
    dir: TempDir,
}

impl Bench {
    fn new() -> Self {
        Self {
            dir: tempdir().unwrap(),
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().into()
    }

    fn fixture(&self, file: &str, cfg: FixtureConfig) -> String {
        std::fs::write(self.path(file), serde_json::to_vec(&cfg).unwrap()).unwrap();
        self.path(file)
    }

    /// One drive with an unknown offset of +6, holding a disc long enough to test it with.
    fn long_disc(&self) -> String {
        let mut toc = golden_two_track_toc();
        toc.tracks[1].start_lba = Lba(20_000);
        toc.lead_out_lba = Lba(45_000);
        self.fixture(
            "long.json",
            FixtureConfig {
                generator: GeneratorKind::NonPeriodic,
                custom_toc: Some(toc),
                disc_read_ms: 20,
                ..Self::drive()
            },
        )
    }

    /// The same drive holding the short golden disc.
    fn golden_disc(&self) -> String {
        self.fixture("golden.json", Self::drive())
    }

    fn drive() -> FixtureConfig {
        FixtureConfig {
            name: "bench".into(),
            cache_sectors: 100,
            accurate_stream: false,
            offset_frames: 6,
            offset_unknown: true,
            ..FixtureConfig::default()
        }
    }

    fn reference(&self) -> String {
        std::fs::write(
            self.path("reference.pcm"),
            generate_golden_pcm(0, 450 * 588),
        )
        .unwrap();
        self.path("reference.pcm")
    }

    fn qualify(&self, fixture: &str) -> (i32, Value, String) {
        let db = self.path("rcr.sqlite");
        rcr(&[
            "probe",
            "--drive",
            "sim:bench",
            "--fixture",
            fixture,
            "--qualify",
            "--db",
            &db,
            "--json",
        ])
    }

    fn calibrate(&self, fixture: &str, reference: &str, extra: &[&str]) -> (i32, Value, String) {
        let db = self.path("rcr.sqlite");
        let mut args = vec![
            "calibrate",
            "--drive",
            "sim:bench",
            "--fixture",
            fixture,
            "--reference-pcm",
            reference,
            "--db",
            &db,
            "--json",
        ];
        args.extend(extra);
        rcr(&args)
    }

    /// Rip the golden disc on a drive and return its first FLAC file.
    fn rip(&self, cfg: FixtureConfig) -> String {
        self.rip_with(cfg, &[])
    }

    fn rip_with(&self, cfg: FixtureConfig, extra: &[&str]) -> String {
        let archive = self.path(&format!("archive-{}", cfg.name));
        let fixture = self.fixture("rip.json", cfg);
        let args = [
            "rip",
            "--drive",
            "sim:bench",
            "--fixture",
            &fixture,
            "--mode",
            "burst",
            "--output",
            &archive,
            "--offline",
            "--json",
        ];
        let (_, _, stderr) = rcr(&[&args[..], extra].concat());
        let flac = files(Path::new(&archive))
            .into_iter()
            .filter(|p| p.extension().is_some_and(|e| e == "flac"))
            .min()
            .unwrap_or_else(|| panic!("no FLAC written: {stderr}"));
        flac.to_str().unwrap().into()
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .flat_map(|p| if p.is_dir() { files(&p) } else { vec![p] })
        .collect()
}

#[test]
fn testing_and_calibrating_in_either_order_keep_each_others_evidence() {
    for calibrate_first in [false, true] {
        let bench = Bench::new();
        let (long, golden, reference) = (bench.long_disc(), bench.golden_disc(), bench.reference());
        if calibrate_first {
            let (code, profile, stderr) =
                bench.calibrate(&golden, &reference, &["--reference-is-independent"]);
            assert_eq!(code, 0, "{stderr}");
            assert_eq!(profile["caps"]["accurateStream"], "unknown");
        }
        let (code, report, stderr) = bench.qualify(&long);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(report["cacheEvictionProven"], true);
        assert_eq!(report["accurateStreamProven"], true);
        assert_eq!(report["qualifiedForSecure"], calibrate_first);

        let profile = if calibrate_first {
            report["updatedProfile"].clone()
        } else {
            let (code, profile, stderr) =
                bench.calibrate(&golden, &reference, &["--reference-is-independent"]);
            assert_eq!(code, 0, "{stderr}");
            profile
        };
        assert_eq!(profile["offset"]["frames"], 6);
        assert_eq!(profile["offset"]["source"], "calibrated");
        assert_eq!(profile["caps"]["accurateStream"], "tested");
        assert_eq!(profile["caps"]["cachePolicy"]["kind"], "eviction_validated");

        // A disc that is too short teaches nothing, so the evidence stays.
        let (code, _, stderr) = bench.qualify(&golden);
        assert_eq!(code, 3);
        assert!(stderr.contains("too short"), "{stderr}");
        let (_, profile, _) = bench.calibrate(&golden, &reference, &["--reference-is-independent"]);
        assert_eq!(profile["caps"]["accurateStream"], "tested");
    }
}

#[test]
fn a_drive_that_fails_the_test_exits_three_and_loses_earlier_evidence() {
    let bench = Bench::new();
    let long = bench.long_disc();
    assert_eq!(bench.qualify(&long).0, 0);
    let mut cfg: FixtureConfig = serde_json::from_slice(&std::fs::read(&long).unwrap()).unwrap();
    cfg.seek_jitter_frames = 3;
    let (code, report, _) = bench.qualify(&bench.fixture("jitter.json", cfg));
    assert_eq!(code, 3);
    assert_eq!(report["accurateStreamProven"], false);
    let (_, profile, _) = bench.calibrate(
        &bench.golden_disc(),
        &bench.reference(),
        &["--reference-is-independent"],
    );
    assert_eq!(profile["caps"]["accurateStream"], "unknown");
}

#[test]
fn a_database_is_only_accepted_with_the_drive_test() {
    let bench = Bench::new();
    let db = bench.path("rcr.sqlite");
    let (code, _, stderr) = rcr(&["probe", "--drive", "sim:golden", "--db", &db]);
    assert_eq!(code, 2);
    assert!(stderr.contains("--qualify"), "{stderr}");
}

#[test]
fn a_reference_without_a_record_needs_confirmation() {
    let bench = Bench::new();
    let golden = bench.golden_disc();
    // A guessed offset, a rip that used it, and a copy of that rip without its record.
    // The copy reproduces the guess, which would then look like a measurement.
    let db = bench.path("rcr.sqlite");
    let guess = ["calibrate", "--drive", "sim:bench", "--fixture", &golden];
    let (code, ..) = rcr(&[&guess[..], &["--offset", "3", "--db", &db]].concat());
    assert_eq!(code, 0);
    let copy = bench.path("copy.flac");
    std::fs::copy(bench.rip_with(Bench::drive(), &["--db", &db]), &copy).unwrap();

    let (code, _, stderr) = bench.calibrate(&golden, &copy, &[]);
    assert_eq!(code, 2, "{stderr}");
    assert!(stderr.contains("--reference-is-independent"), "{stderr}");

    let (code, profile, stderr) =
        bench.calibrate(&golden, &bench.reference(), &["--reference-is-independent"]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(profile["offset"]["frames"], 6);
}

#[test]
fn a_reference_is_judged_by_the_record_of_its_own_rip() {
    let bench = Bench::new();
    let golden = bench.golden_disc();
    let refused = |cfg: FixtureConfig, reason: &str| {
        let reference = bench.rip(cfg);
        let (code, _, stderr) =
            bench.calibrate(&golden, &reference, &["--reference-is-independent"]);
        assert_eq!(code, 2, "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
    };
    // Its own uncorrected rip would match perfectly and hide the offset of +6.
    refused(Bench::drive(), "same drive model");
    refused(
        FixtureConfig {
            name: "uncorrected".into(),
            ..Bench::drive()
        },
        "offset was not measured",
    );

    let independent = bench.rip(FixtureConfig {
        name: "calibrated".into(),
        ..FixtureConfig::default()
    });
    let (code, profile, stderr) = bench.calibrate(&golden, &independent, &[]);
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(profile["offset"]["frames"], 6);
}

#[test]
fn ripping_several_drives_uses_their_saved_profiles() {
    let bench = Bench::new();
    let (db, archive) = (bench.path("rcr.sqlite"), bench.path("archive"));
    let (code, ..) = rcr(&[
        "calibrate",
        "--drive",
        "sim:golden",
        "--offset",
        "6",
        "--db",
        &db,
        "--json",
    ]);
    assert_eq!(code, 0);
    rcr(&[
        "rip-multi",
        "--drive",
        "sim:golden",
        "--mode",
        "burst",
        "--output",
        &archive,
        "--db",
        &db,
        "--offline",
        "--json",
    ]);
    let manifests: Vec<_> = files(Path::new(&archive))
        .into_iter()
        .filter(|p| p.ends_with("album.rip.json"))
        .collect();
    assert_eq!(manifests.len(), 1);
    let manifest: Value = serde_json::from_slice(&std::fs::read(&manifests[0]).unwrap()).unwrap();
    assert_eq!(manifest["drive"]["offsetFrames"], 6);
}
