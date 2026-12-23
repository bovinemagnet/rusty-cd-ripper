# Rusty CD Ripper

An independent, local-first Rust desktop (GPUI) and CLI audio CD archiver focused on verifiable, deterministic evidence rather than false confidence.

## Architecture Overview

- **`rcr-core`**: Checked addressing newtypes (`Lba`, `MsfSectors`, `FrameIndex`, `TrackNumber`), validated TOC/session layout (CD-Extra, HTOA, 4-channel rejection), drive capability profiles, Secure Extraction Policy v1 reducer, streaming SHA-256, AccurateRip v1/v2, CTDB TOC ID & margin-trimmed CRC, MusicBrainz Disc ID, CD-Text pack decoder, historical EAC/XLD log reader, Manifest v1 schema & drive-to-drive comparator, MyMediaScanner interchange projection, and OS-safe naming templates.
- **`rcr-drive`**: Deterministic fault-injecting optical drive simulator (cache, signed offsets, C2, alternating bytes, short transfers, media changes, disconnects), bounded-RAM disk-spooled candidate evidence and Secure/Burst/Test & Copy extraction engine with guarded overlap recovery, guided read-only probe, signed offset calibration, and platform optical adapters (macOS `DKIOCCDREAD`/`DKIOCCDREADTOC` + empty-tray enumeration, Linux `SG_IO` MMC + sysfs USB bridge & multi-session Full TOC + CD-Text, Windows `IOCTL_CDROM_RAW_READ` + `IOCTL_STORAGE_QUERY_PROPERTY` + `IOCTL_CDROM_READ_TOC_EX`).
- **`rcr-audio`**: Bounded-memory streaming PCM spool with exact digital peak tracking, WAV (`hound`) and pure-Rust streaming FLAC encoder (FIXED orders 0..4, Rice coding, CRC-8/16, MD5, VorbisComment, ReplayGain tags, PICTURE), independent integer PCM readback verification (`symphonia`), streaming stdin LAME MP3 + optional FFmpeg ALAC / Opus derivatives with source PCM verification & no-clobber commits, single-image FLAC + metadata-rich CUE with explicit `DiscCoverageMap`, ReplayGain 2.0 loudness analysis & verified tag writing, non-destructive listening-advice analyzer (clipping/clicks/dropouts), and MyMediaScanner-compatible per-file CUE writer & validator.
- **`rcr-providers`**: Serial 1 req/s rate-limited MusicBrainz client (Disc ID, fuzzy TOC fallback, barcode, free-text search, and `GET /ws/2/release/{mbid}` tracklist/genre/composer enrichment) with SQLite TTL cache (including 1h absence TTL) and zero-network offline mode, Cover Art Archive client with streaming 10 MiB / 25 MP pre-decode guards, and AccurateRip binary response parser & per-record matcher (network lookup disabled by default per ADR-05).
- **`rcr-app`**: Versioned SQLite journal (schema v3, frozen resume settings, persisted disc metadata, WAL mode, 15s busy timeout, automatic `.bak` migration, downgrade protection), real OS disk-space preflight (`statvfs`/`GetDiskFreeSpaceExW`), atomic no-clobber publisher with job-ownership sidecar guards & crash-recovery reconciliation, single-job-per-drive locking + `ParallelDriveQueue`, sibling WAV & portable derivative manifests, bounded-quota failed-track snapshot retention, offline reverification, and Unix/Windows/serial privacy-redacted diagnostic export.
- **`rcr-cli` (`rcr`)**: Headless CLI with `--json`, `--events` NDJSON streaming, graceful `SIGINT` cancellation (`EXIT_CANCELLED = 6`), and standardized exit codes (`0, 2, 3, 4, 5, 6`).
- **`rcr-desktop`**: GPUI 0.3 desktop workspace sharing the exact same `RipService` and `DriveLockRegistry` as `rcr-cli` (persisted First-Run Setup, Disc Workspace with aligned track columns, rendered cover art, inline editing + clipboard paste + baseline Discard, background-threaded optical/codec I/O, Review with separate counts-by-result, CTDB IDs & listening advice, and actionable History with Resume/Verify/Open Folder).

## Desktop Quick Start

```sh
cargo run
```

Launches the GPUI desktop app (`rcr-desktop`), automatically selecting the first detected physical optical drive (or the built-in `sim:golden` offline simulator when no disc is attached).

To transfer a saved archive, open **History → Export Verified Copy…** and choose
a new destination folder. Export runs offline with progress, cancellation, and
an **Open Export** action after successful verification.

Single-image FLAC/CUE generation from **Review** also runs in the background;
use **Cancel Image** or Escape to stop it safely. The CLI `image` command supports
Ctrl-C cancellation with exit code `6`.

## CLI Quick Start

```sh
# Discovery, inspection (optional CD-Text & MCN/ISRC), probe, calibration & eject
cargo run -p rcr-cli -- drives --json
cargo run -p rcr-cli -- inspect --drive sim:golden --read-cdtext --offline --json
cargo run -p rcr-cli -- probe --drive sim:golden --json
# Test cache clearing and alignment for Secure mode (needs a real drive and at least 7 minutes of audio)
cargo run -p rcr-cli -- probe --drive macos:disk10 --qualify --db ./rcr.sqlite --json
cargo run -p rcr-cli -- calibrate --drive sim:golden --offset 6 --source manual --db ./rcr.sqlite --json
cargo run -p rcr-cli -- calibrate --drive sim:golden --reference-pcm ./ref-track1.flac --reference-is-independent --db ./rcr.sqlite --json
cargo run -p rcr-cli -- eject --drive sim:golden --json

# Metadata lookup (exact Disc ID, barcode, or free-text; zero network with --offline)
cargo run -p rcr-cli -- lookup --drive sim:golden --offline --json
cargo run -p rcr-cli -- lookup --drive sim:golden --barcode 07599258542 --offline --json

# Simulate, single-drive rip, parallel multi-drive rip, verify & compare
cargo run -p rcr-cli -- simulate --fixture fixtures/two-track.json --offline --json
cargo run -p rcr-cli -- rip --drive sim:golden --mode secure --format flac --output ./Archive --offline
cargo run -p rcr-cli -- rip-multi --drive sim:drive-a --drive sim:drive-b --output ./ArchiveMulti --offline --json
cargo run -p rcr-cli -- verify ./Archive/.../album.rip.json --offline --json
cargo run -p rcr-cli -- export-archive ./Archive/.../album.rip.json --output ./VerifiedCopy --json
cargo run -p rcr-cli -- compare ./ArchiveA/.../album.rip.json ./ArchiveB/.../album.rip.json --json

# Derivatives, single-image FLAC+CUE, ReplayGain 2.0 (measure or write verified tagged FLAC copies), listening advice & interchange
cargo run -p rcr-cli -- reencode ./Archive/.../album.rip.json --format mp3 --preset v0 --output ./Portable
cargo run -p rcr-cli -- reencode ./Archive/.../album.rip.json --format opus --output ./Opus
cargo run -p rcr-cli -- image ./Archive/.../album.rip.json --output ./SingleImage --json
cargo run -p rcr-cli -- replaygain ./Archive/.../album.rip.json --write-to ./TaggedFlac --json
cargo run -p rcr-cli -- analyze ./Archive/.../01*.flac --json
cargo run -p rcr-cli -- export-scanner ./Archive/.../album.rip.json --json
cargo run -p rcr-cli -- parse-log ./historical-eac.log --json

# Privacy-safe maintenance (never deletes archived audio)
cargo run -p rcr-cli -- clear-cache --cache-db ./cache.sqlite --json
cargo run -p rcr-cli -- clear-history --db ./rcr.sqlite --json
```

## Reproducible Build & Verification

See [release packaging, verified archive export, and scanner acceptance](docs/RELEASE.md)
for commands and the remaining release gates.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --features rcr-app/mp3 --locked
cargo test --workspace --features rcr-app/accuraterip-online --locked
./scripts/release-check.sh
# Includes native packaging, dependency/source evidence and packaged CLI smoke tests.
```

See [PRD](docs/prd/Rusty-CD-Ripper-PRD.md), [Architecture](docs/prd/Rusty-CD-Ripper-Architecture.md), [Dependency Register](docs/DEPENDENCY_REGISTER.md), [Third-Party Notices](docs/THIRD_PARTY_NOTICES.md), [Hardware Qualification](docs/HARDWARE_QUALIFICATION.md), [Troubleshooting](docs/TROUBLESHOOTING.md), and [`scripts/release-check.sh`](scripts/release-check.sh).
