# Rusty CD Ripper

An independent, local-first Rust desktop (GPUI) and CLI audio CD archiver focused on verifiable, deterministic evidence rather than false confidence.

## Architecture Overview

- **`rcr-core`**: Checked addressing newtypes (`Lba`, `MsfSectors`, `FrameIndex`, `TrackNumber`), validated TOC/session layout (CD-Extra, HTOA, 4-channel rejection), drive capability profiles, Secure Extraction Policy v1 reducer, streaming SHA-256, AccurateRip v1/v2, CTDB TOC ID & margin-trimmed CRC, MusicBrainz Disc ID, CD-Text pack decoder, historical EAC/XLD log reader, Manifest v1 schema & drive-to-drive comparator, MyMediaScanner interchange projection, and OS-safe naming templates.
- **`rcr-drive`**: Deterministic fault-injecting optical drive simulator (cache, signed offsets, C2, alternating bytes, short transfers, media changes, disconnects), Secure/Burst/Test & Copy extraction engine, guided read-only probe, signed offset calibration, and platform optical adapters (macOS `DKIOCCDREAD`/`DKIOCCDREADTOC`, Linux `SG_IO` MMC, Windows `IOCTL_CDROM_RAW_READ`).
- **`rcr-audio`**: Bounded-memory streaming PCM spool with exact digital peak tracking, WAV (`hound`) and pure-Rust streaming FLAC encoder (FIXED orders 0..4, Rice coding, CRC-8/16, MD5, VorbisComment, ReplayGain tags, PICTURE), independent integer PCM readback verification (`symphonia`), optional LAME MP3 / ALAC / Opus derivatives, single-image FLAC + CUE with explicit `DiscCoverageMap`, ReplayGain 2.0 loudness analysis, non-destructive listening-advice analyzer (clipping/clicks/dropouts), and MyMediaScanner-compatible per-file CUE writer & validator.
- **`rcr-providers`**: Serial 1 req/s rate-limited MusicBrainz client (Disc ID, fuzzy TOC fallback, barcode & free-text search) with SQLite TTL cache and zero-network offline mode, Cover Art Archive client with 10 MiB / 25 MP pre-decode guards, and AccurateRip binary response parser & matcher (network lookup disabled by default per ADR-05).
- **`rcr-app`**: Versioned SQLite journal (WAL mode, downgrade protection), atomic no-clobber publisher with crash-recovery reconciliation, single-job-per-drive locking + `ParallelDriveQueue`, sibling WAV & portable derivative manifests, offline reverification, and privacy-redacted diagnostic export.
- **`rcr-cli` (`rcr`)**: Headless CLI with `--json`, `--events` NDJSON streaming, and standardized exit codes (`0, 2, 3, 4, 5, 6`).
- **`rcr-desktop`**: GPUI 0.3 desktop workspace sharing the exact same `RipService` and policies as `rcr-cli` (First-Run Setup, Disc Workspace with rendered cover art & inline editing, Review with separate counts-by-result & listening advice, and persistent History).

## Desktop Quick Start

```sh
cargo run
```

Launches the GPUI desktop app (`rcr-desktop`), automatically selecting the first detected physical optical drive (or the built-in `sim:golden` offline simulator when no disc is attached).

## CLI Quick Start

```sh
# Discovery, inspection, probe & calibration
cargo run -p rcr-cli -- drives --json
cargo run -p rcr-cli -- inspect --drive sim:golden --offline --json
cargo run -p rcr-cli -- probe --drive sim:golden --json
cargo run -p rcr-cli -- calibrate --drive sim:golden --offset 6 --source manual --db ./rcr.sqlite --json

# Metadata lookup (exact Disc ID, barcode, or free-text; zero network with --offline)
cargo run -p rcr-cli -- lookup --drive sim:golden --offline --json
cargo run -p rcr-cli -- lookup --drive sim:golden --barcode 07599258542 --offline --json

# Simulate, rip, verify & compare
cargo run -p rcr-cli -- simulate --fixture fixtures/two-track.json --offline --json
cargo run -p rcr-cli -- rip --drive sim:golden --mode secure --format flac --output ./Archive --offline
cargo run -p rcr-cli -- verify ./Archive/.../album.rip.json --offline --json
cargo run -p rcr-cli -- compare ./ArchiveA/.../album.rip.json ./ArchiveB/.../album.rip.json --json

# Derivatives, single-image FLAC+CUE, ReplayGain 2.0, listening advice & interchange
cargo run -p rcr-cli -- reencode ./Archive/.../album.rip.json --format mp3 --preset v0 --output ./Portable
cargo run -p rcr-cli -- reencode ./Archive/.../album.rip.json --format opus --output ./Opus
cargo run -p rcr-cli -- image ./Archive/.../album.rip.json --output ./SingleImage --json
cargo run -p rcr-cli -- replaygain ./Archive/.../album.rip.json --json
cargo run -p rcr-cli -- analyze ./Archive/.../01*.flac --json
cargo run -p rcr-cli -- export-scanner ./Archive/.../album.rip.json --json
cargo run -p rcr-cli -- parse-log ./historical-eac.log --json

# Privacy-safe maintenance (never deletes archived audio)
cargo run -p rcr-cli -- clear-cache --cache-db ./cache.sqlite --json
cargo run -p rcr-cli -- clear-history --db ./rcr.sqlite --json
```

## Reproducible Build & Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --features rcr-app/mp3 --locked
cargo test --workspace --features rcr-app/accuraterip-online --locked
./scripts/release-check.sh
```

See [PRD](docs/prd/Rusty-CD-Ripper-PRD.md), [Architecture](docs/prd/Rusty-CD-Ripper-Architecture.md), [Dependency Register](docs/DEPENDENCY_REGISTER.md), [Third-Party Notices](docs/THIRD_PARTY_NOTICES.md), [Hardware Qualification](docs/HARDWARE_QUALIFICATION.md), [Troubleshooting](docs/TROUBLESHOOTING.md), and [`scripts/release-check.sh`](scripts/release-check.sh).
