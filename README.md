# Rusty CD Ripper

An independent, local-first Rust desktop (GPUI) and CLI audio CD archiver focused on verifiable, deterministic evidence rather than false confidence.

## Architecture Overview

- **`rcr-core`**: Checked addressing newtypes (`Lba`, `MsfSectors`, `FrameIndex`, `TrackNumber`), validated TOC/session layout (CD-Extra, HTOA, 4-channel rejection), drive capability profiles, Secure Extraction Policy v1 reducer, streaming SHA-256 and AccurateRip v1/v2 checksums, MusicBrainz Disc ID, Manifest v1 schema, and OS-safe naming templates.
- **`rcr-drive`**: Deterministic fault-injecting optical drive simulator (cache, offsets, C2, alternating bytes, short transfers, media changes, disconnects), Secure/Burst/Test & Copy extraction engine, guided read-only probe, and platform optical adapters/MMC CDB builders.
- **`rcr-audio`**: Bounded-memory streaming PCM spool, WAV (`hound`) and pure-Rust streaming FLAC encoder (FIXED predictors, Rice coding, CRC-8/16, MD5, VorbisComment, PICTURE), independent integer PCM readback verification (`symphonia`), optional LAME MP3 derivatives with ID3v2.4 tags, and MyMediaScanner-compatible per-file CUE writer & validator.
- **`rcr-providers`**: Serial 1 req/s rate-limited MusicBrainz client with SQLite TTL cache and zero-network offline mode, Cover Art Archive client with 10 MiB / 25 MP pre-decode guards, and AccurateRip binary response parser & matcher (network lookup disabled by default per ADR-05).
- **`rcr-app`**: Versioned SQLite journal with downgrade protection, atomic no-clobber publisher with crash-recovery reconciliation, single-job drive locking, offline reverification, and privacy-redacted diagnostic export.
- **`rcr-cli` (`rcr`)**: Headless CLI with `--json`, `--events` NDJSON streaming, and standardized exit codes (`0, 2, 3, 4, 5, 6`).
- **`rcr-desktop`**: GPUI 0.3 desktop workspace sharing the exact same `RipService` and policies as `rcr-cli`.

## Reproducible Build & Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --features rcr-app/mp3 --locked
cargo test --workspace --features rcr-app/accuraterip-online --locked
```

## Desktop Quick Start

```sh
cargo run
```

## CLI Quick Start (Offline Simulator)

```sh
cargo run -p rcr-cli -- drives --json
cargo run -p rcr-cli -- inspect --drive sim:golden --offline --json
cargo run -p rcr-cli -- simulate --fixture fixtures/two-track.json --offline --json
cargo run -p rcr-cli -- rip --drive sim:golden --mode secure --format flac --output ./Archive --offline
cargo run -p rcr-cli -- verify ./Archive/.../album.rip.json --offline --json
```

See [PRD](docs/prd/Rusty-CD-Ripper-PRD.md), [Architecture](docs/prd/Rusty-CD-Ripper-Architecture.md), [Dependency Register](docs/DEPENDENCY_REGISTER.md), [Third-Party Notices](docs/THIRD_PARTY_NOTICES.md), [Hardware Qualification](docs/HARDWARE_QUALIFICATION.md), [Troubleshooting](docs/TROUBLESHOOTING.md), and [`scripts/release-check.sh`](scripts/release-check.sh).
