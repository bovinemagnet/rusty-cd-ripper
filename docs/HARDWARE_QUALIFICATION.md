# Hardware Qualification & Support Matrix

Date: 19 December 2026

Per the PRD (§7 Stop Conditions and §2 Release Boundaries), **compilation alone never establishes physical drive support**. Every untested physical hardware target is explicitly recorded below as **untested** and defaults to an unqualified profile until calibrated on real optical hardware.

## Verified Software & Synthetic Matrix (Passed)

- **Host runner tested**: macOS 27.2.0 (`Darwin arm64`, Apple Silicon), Rust `1.100.1`
- **Synthetic §5 golden fixture**: Exact byte-for-byte SHA-256 verification on Track 1 (`c189a872...`), Track 2 (`43fdd782...`), and concatenated stream (`1c346d94...`).
- **Signed offset correction**: Tested for `k ∈ {-589, -588, -587, -6, -1, +1, +6, +587, +588, +589}` with guards (canonical hashes restored) and without guards (missing edges explicitly blocked without silent padding).
- **Fault & cache qualification matrix**:
  - Cached corrupt repeats never earn independent votes; unqualified cache stays `Repeated, unconfirmed`.
  - Validated eviction reads disjoint permitted audio > `cache_bound + margin` and recovers cleanly.
  - 1 corrupt sector + 3 independent clean reads -> `Recovered locally` with canonical digest restored.
  - Alternating bytes -> budget exhausted (12 attempts) -> `Unresolved`, publication blocked.
  - C2-only alerts, short transfers, hidden retries, media changes, disconnects, cancellations -> no false secure claims.
  - Systematic corruption on qualified simulated drive -> `Secure locally` + external `AccurateRip mismatch` simultaneously surfaced as review required.
- **Audio verification**: WAV (`hound`) and streaming FLAC (`rcr-audio::flac`) independently decoded via `symphonia` and cross-checked with `/opt/homebrew/bin/flac -t -s`. Optional MP3 (`V0`, `V2`, `320`) encoded from verified FLAC via `lame` with ID3v2.4 tags and verified via `symphonia`.
- **Crash recovery**: Deterministic crash injection at `AfterTempWrite`, `AfterTempSync`, `AfterFileCommit`, and `BeforeManifestPublish` reconciled idempotently by SHA-256 on restart.
- **CLI & Desktop parity**: Identical normalized Manifest v1 output verified between `rcr-cli` and `rcr-desktop` controller.

## Physical Optical Hardware Matrix

| Platform | Interface | Drive Model & Firmware | Status | Notes |
|---|---|---|---|---|
| macOS 27.2.0 (`arm64`, Apple Silicon) | External USB via **Ugreen Storage Device (`174c:1153`)** (`/dev/rdisk10`, `DKIOCCDREAD` / `DKIOCCDREADTOC`) | **ASUS BW-16D1HT** (FW `1.01`) | **Partially tested (Burst / Secure downgrade / TOC / Probe / CD-Text / Readback verified; Secure qualification pending offset & cache calibration)** | Non-root user (`cr--r----- paul operator`). Discovered via `rcr drives` with USB bridge identity captured (no serial numbers; empty-tray drives also enumerated via `drutil list`). `rcr probe` confirmed `tocReadable=true`, `rawAudioReadable=true`, `repeatReadStable=true`, and `qualifiedForSecure=false`. Inspected 10-track pressed audio CD (*Cosmic Thing*, MusicBrainz Disc ID `Uil9P0azj8TVzCY.42r8CnCy0sA-`, AccurateRip ID `010-0011f5da-0090732e-770b160a`, CTDB TOC ID `2t8PTD5nlRsOE86cOrLcVipaABk-`, lead-out LBA `212857`) in `< 1s` via `rcr inspect --drive macos:disk10 --read-cdtext --json`, matching `cd-paranoia -Q` sector-for-sector; `rcr lookup --drive macos:disk10` resolved all 4 real MusicBrainz pressings of *The B-52's — Cosmic Thing* (US 1997, CA 1989, US 1989-06-06, FR 1989) with explicit disambiguation (FR-10). Track 1 (`17512` sectors / `41,188,224` bytes) ripped to FLAC via `rcr` in both Burst and Secure modes: **bit-for-bit identical PCM SHA-256** (`6277c47673b37046c85f39c13d5efae45bf4a989d6ba95c202198a6b7a283ba5`) vs. `cd-paranoia -w 1` (libcdio 2.4.0) and reference `flac -t`, passing `rcr verify --offline`. Secure mode on the unqualified drive strictly enforced ADR-03/PRD §7 stop conditions: exited with code `3`, recorded `result = "repeated_unconfirmed"`, `minIndependentReads = 0`, `completeLosslessArchive = false`, and emitted explicit warnings for unknown `accurate_stream`, `cache_policy`, and `offset correction`. Per ADR-03 stop conditions, `qualifiedForSecure` remains `false` until drive offset, accurate stream, and cache eviction are formally calibrated. No commercial audio retained in repository or `/tmp`. |
| Linux (incl. Garuda) | SATA / USB (`SG_IO` MMC `READ CD`) | *Pending physical drive 1 (internal)* | **Untested on hardware** | MMC CDB builders (READ CD, READ TOC, Full TOC 0x02, CD-Text 0x05), sense decoder, and sysfs USB bridge parser unit-tested cross-platform; requires physical drive testing & permission audit. |
| Linux (incl. Garuda) | USB bridge (`SG_IO`) | *Pending physical drive 2 (USB)* | **Untested on hardware** | Sysfs USB bridge ID detection implemented & unit-tested; requires live unplug test and calibration. |
| Windows | SATA / USB (`IOCTL_CDROM_RAW_READ`) | *Pending Windows runner + drive* | **Untested on hardware** | `STORAGE_DEVICE_DESCRIPTOR`, `CDROM_TOC`, Full TOC (`IOCTL_CDROM_READ_TOC_EX`), and `RAW_READ_INFO` parsers unit-tested cross-platform; requires Windows CI runner + physical hardware protocol. |

## Stop Conditions Enforced in Code

- Cached retries and hidden backend retries are **never** counted as independent votes (`classify_independence`).
- Missing leading/trailing samples due to drive offset without guard overread **never** receive silent zero-padding (`check_track_edges` blocks the track as `Unresolved`).
- Corrupted, swapped-channel, truncated, or wrong-sample-rate files **never** pass lossless validation (`verify_lossless_against_source`).
- Physical system drives discovered without calibration start **unqualified** and visibly downgrade confidence.
