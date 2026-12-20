#![cfg(unix)]
use rcr_app::{Journal, RipRequest, RipService};
use rcr_core::{Lba, TrackNumber, golden_two_track_toc};
use rcr_drive::{ExtractionControl, FixtureConfig, SimulatedDrive};
use std::io::BufRead;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct ReapOnDrop(Child);
impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn image_sigint_exits_six_and_leaves_source_and_destination_clean() {
    let dir = tempfile::tempdir().unwrap();
    // A three-minute WAV makes source validation long enough to deliver SIGINT
    // after the real CLI has installed its handler and announced that phase.
    let mut toc = golden_two_track_toc();
    toc.tracks.truncate(1);
    toc.last_track = TrackNumber::new(1).unwrap();
    toc.lead_out_lba = Lba(3 * 60 * 75);
    let mut drive = SimulatedDrive::from_fixture(
        "sim:interrupt",
        FixtureConfig {
            custom_toc: Some(toc),
            ..FixtureConfig::default()
        },
    );
    let service = RipService::new(Journal::open_in_memory().unwrap());
    let mut req = RipRequest::default_secure_flac(dir.path().join("archive"));
    req.targets = vec![rcr_audio::AudioCodec::Wav];
    let out = service
        .run_rip(&mut drive, &req, &ExtractionControl::default(), None)
        .unwrap();
    let manifest = out.manifest_path.unwrap();
    let original = std::fs::read(&manifest).unwrap();
    let mut child = ReapOnDrop(
        Command::new(env!("CARGO_BIN_EXE_rcr"))
            .arg("image")
            .arg(&manifest)
            .arg("--output")
            .arg(dir.path().join("image"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stderr = child.0.stderr.take().unwrap();
    let (ready, wait_ready) = std::sync::mpsc::sync_channel(1);
    let reader = std::thread::spawn(move || {
        let mut messages = String::new();
        for line in std::io::BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if line.contains("Checking image sources") {
                let _ = ready.try_send(());
            }
            messages.push_str(&line);
            messages.push('\n');
        }
        messages
    });
    wait_ready
        .recv_timeout(Duration::from_secs(20))
        .expect("CLI reached source validation");
    // SAFETY: signal only the child process created by this test.
    assert_eq!(
        unsafe { libc::kill(child.0.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "CLI did not acknowledge cancellation"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let stderr = reader.join().unwrap();
    assert_eq!(status.code(), Some(6), "{stderr}");
    assert!(stderr.contains("cancelled"));
    assert_eq!(std::fs::read(manifest).unwrap(), original);
    assert!(!dir.path().join("image").exists());
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".rcr-image-")
    }));
}
