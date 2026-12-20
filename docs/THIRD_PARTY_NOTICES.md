# Third-Party Notices

Rusty CD Ripper is licensed under the Apache License, Version 2.0 (see [LICENSE](../LICENSE)).
This application incorporates direct open-source Rust dependencies pinned in `Cargo.lock`:

Development packages also contain `third-party/inventory.json` and a readable
`third-party/README.md` beside the bundled `docs/` directory. These enumerate the
external crates reported by the native Cargo build, including build scripts and
proc macros, with their declared licences, enabled features, exact source archives,
available notice files and outstanding review items. They do not assert that every
compiled crate is linked into the executables or that distribution review is complete.
The table below remains a direct-dependency overview.

| Crate | Version | License | Purpose |
|---|---|---|---|
| `gpui` / `gpui_platform` | `0.3.0` | Apache-2.0 | Cross-platform desktop UI framework |
| `symphonia` (and selected codec/format sub-crates) | `0.5.5` | MPL-2.0 | Independent audio readback decoding (FLAC, WAV, MP3) |
| `hound` | `3.5.1` | Apache-2.0 | RIFF PCM WAV encoding |
| `rusqlite` / `libsqlite3-sys` (bundled SQLite) | `0.43.0` / `0.40.0` | MIT / Public Domain | Local SQLite journal & provider cache |
| `reqwest` (rustls-tls) / `tokio` | `0.12.28` / `1.54.2` | MIT OR Apache-2.0 | MusicBrainz & Cover Art Archive HTTP client |
| `image` / `imagesize` | `0.25.10` / `0.15.0` | MIT OR Apache-2.0 | Cover art header pre-validation & decoding |
| `sha1` / `sha2` / `hex` / `base64` | `0.10.7` / `0.10.9` / `0.4.3` / `0.22.1` | MIT OR Apache-2.0 | Canonical PCM/file SHA-256 and MusicBrainz Disc ID |
| `serde` / `serde_json` / `chrono` / `uuid` / `clap` / `thiserror` / `libc` / `tempfile` | See `Cargo.lock` | MIT OR Apache-2.0 | Serialization, CLI, OS bindings, and temporary staging |
| `proptest` (dev-only) | `1.12.0` | MIT OR Apache-2.0 | Property and parser fuzz testing |

### Optional External Tools (Not Bundled)
- **LAME (`lame`)**: LGPL-2.0. Invoked optionally as an external process only when the user requests portable MP3 derivatives. No LAME library code is statically linked.
- **FFmpeg (`ffmpeg`)**: LGPL-2.1+ / GPL (depending on user-installed build). Invoked optionally as an external process only when the user requests ALAC (`.m4a`) or Opus (`.opus`) derivatives via `rcr reencode --format alac|opus`. No FFmpeg library code is linked or bundled.
- **FLAC (`flac`)**: BSD-3-Clause. Used optionally as an external reference verifier in test suites (`flac -t`). Production FLAC encoding is implemented in pure Rust (`rcr-audio::flac`).

### Brand & Specification Independence
- Exact Audio Copy (EAC) is referenced solely as a workflow/conceptual benchmark; Rusty CD Ripper contains no EAC code or assets and never brands reports as EAC logs.
- MusicBrainz and Cover Art Archive APIs are queried strictly in accordance with their published rate limits (1 req/s serial queue, identifying `User-Agent`).
- AccurateRip online database lookups are **disabled by default** in public builds pending explicit third-party provider agreement (ADR-05).
