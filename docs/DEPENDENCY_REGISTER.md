# Dependency Register & Audit

Audit date: 18 December 2026
Rust toolchain tested: `rustc 1.100.1`, `cargo 1.100.1`, Edition 2024, `rust-toolchain.toml` & `Cargo.lock` pinned.

| Component | Resolved Crate & Version | Licence | Targets | Native Requirements | Notes & Replacement Rule Status |
|---|---|---|---|---|---|
| Desktop UI | `gpui 0.3.0`, `gpui_platform 0.3.0` (`runtime_shaders`) | Apache-2.0 | Linux, macOS, Windows | Platform graphics / windowing | Single GPUI version verified; headless smoke test passing. |
| Core Hashing | `sha2 0.10.9`, `sha1 0.10.7`, `hex 0.4.3`, `base64 0.22.1` | MIT / Apache-2.0 | All | None (pure Rust) | Used for canonical PCM SHA-256, file SHA-256, and MusicBrainz Disc ID. |
| WAV Encoder | `hound 3.5.1` | Apache-2.0 | All | None (pure Rust) | Explicit `finalize()`, 4 GiB RIFF size check, reopened via `symphonia`. |
| FLAC Encoder | Internal `rcr-audio::flac` (`FlacEncoder`) | Apache-2.0 | All | None (pure Rust) | Streaming fixed-4096-frame encoder with FIXED orders 0..4, Rice coding, CRC-8/16, RFC 1321 MD5, VorbisComment, and PICTURE. Verified against both `symphonia` and reference `flac -t`. |
| Independent Decoder | `symphonia 0.5.5` (`flac`, `mp3`, `pcm`, `wav`) | MPL-2.0 | All | None (pure Rust) | Enabled only required codecs. Decodes to exact integer PCM for bit-exact lossless verification. |
| Optional MP3 | `rcr-audio::mp3` (`lame` binary adapter, optional) | Apache-2.0 (adapter); LAME LGPL (external) | Linux, macOS, Windows | External `lame` binary when MP3 requested | Zero optical re-reads; streams PCM via stdin (no uncompressed PCM temp file); writes ID3v2.4 (`TALB`, `TIT2`, `TPE1`, `TPE2`, `TRCK`, `TPOS`, `TDRC`, `TDOR`, `TCON`, `TCOM`, `TSRC`, `TXXX`, `UFID`, `APIC`); validated via `symphonia` + ID3v2.4 frame & LAME delay/padding check. Failure never invalidates lossless archive. |
| Optional ALAC/Opus | `rcr-audio::derivatives` (`ffmpeg` binary adapter, optional) | Apache-2.0 (adapter); FFmpeg LGPL/GPL (external, not bundled) | Linux, macOS, Windows | External `ffmpeg` binary only when ALAC/Opus requested | Zero optical re-reads; verifies source lossless PCM SHA-256 before transcoding; atomic no-clobber commit; verified via `ffmpeg -v error -i <dest> -f null -`. |
| Platform FFI | `libc 0.2.191` | MIT / Apache-2.0 | Linux, macOS | OS kernel ioctls (`SG_IO`, `DKIOCCDREAD`), `statvfs`, `SIGINT` | Scoped to platform drive adapters (`rcr-drive`), disk-space preflight (`rcr-app`), and graceful SIGINT cancellation (`rcr-cli`). |
| Persistence | `rusqlite 0.43.0` (`bundled` -> `libsqlite3-sys 0.40.0`) | MIT / Public Domain (SQLite) | All | Bundled C SQLite | WAL mode, 15s busy timeout, transactional schema migrations (v1/v2 -> v3 with WAL-aware `VACUUM INTO` backups), `PRAGMA user_version` downgrade guard. |
| HTTP & Providers | `reqwest 0.12.28` (`json`, `rustls-tls`), `tokio 1.54.2` | MIT / Apache-2.0 | All | None (rustls) | Process-wide serial 1 req/s MusicBrainz limiter, retry/backoff, zero network in offline mode. AccurateRip online feature-gated off by default. |
| Image Guards | `imagesize 0.15.0`, `image 0.25.10` (`jpeg`, `png`, `webp`) | MIT / Apache-2.0 | All | None (pure Rust) | Header dimension pre-check (25 MP cap) and 10 MiB limit before pixel decode. |
| CLI & Serde | `clap 4.6.10`, `serde 1.0.230`, `serde_json 1.0.157`, `chrono 0.4.46`, `uuid 1.29.3`, `thiserror 2.0.21` | MIT / Apache-2.0 | All | None (pure Rust) | Deterministic JSON manifest & NDJSON events. |
| Filesystem staging | `tempfile 3.27.0`, `libc 0.2.191` (Unix) | MIT / Apache-2.0 | All | Native filesystem APIs | Runtime private staging for extraction, archive copies and single images; exclusive directory commit shared by archive and image publication. |
| Testing | `proptest 1.12.0` | MIT / Apache-2.0 | All | None | Property & fuzz tests for signed offset math, path sanitization, TOC/sense/AccurateRip/MusicBrainz/CUE parsers. |
