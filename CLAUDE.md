# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Rusty CD Ripper: a local-first Rust audio CD archiver with a GPUI desktop app (`rcr-desktop`) and a headless CLI (`rcr`, crate `rcr-cli`). The design goal is **verifiable evidence, never false confidence**: a drive can return the same corrupt buffer twice, a valid FLAC can faithfully store that corruption, and a network failure says nothing about the disc. Code must keep these observations distinct rather than reducing them to a single success boolean.

The authoritative specs are `docs/prd/Rusty-CD-Ripper-PRD.md` (FR-xx requirements) and `docs/prd/Rusty-CD-Ripper-Architecture.md` (ADR-01..08, the CLI contract, the golden fixture and the qualification matrix). Code comments and commits cite FR/ADR IDs, so read the relevant ADR before changing extraction, addressing, provider or publication behaviour.

## Commands

The toolchain is pinned in `rust-toolchain.toml` (1.100.1, edition 2024).

**`default-members` is only `rcr-desktop`.** A bare `cargo build`/`cargo test` covers only the desktop crate, so pass `--workspace` or `-p <crate>`. `cargo run` launches the desktop app.

The full gate, as run in CI and `scripts/release-check.sh`:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo test --workspace --features rcr-app/mp3 --locked
cargo test --workspace --features rcr-app/accuraterip-online --locked
cargo tree -p rcr-desktop -i gpui          # must show exactly one gpui version
python3 -m unittest discover -s scripts/tests -v   # packaging tooling tests
./scripts/release-check.sh                 # all of the above + native package build, verify & smoke test
```

Targeted runs:

```sh
cargo test -p rcr-core                                  # one crate
cargo test -p rcr-cli --test cli_contract               # one integration-test file
cargo test -p rcr-drive --test qualification_matrix offset_correction_restores_exact_hashes   # one test (name filter)
cargo run -p rcr-cli -- simulate --fixture fixtures/two-track.json --offline --json
cargo run -p rcr-cli -- rip --drive sim:golden --mode secure --format flac --output ./Archive --offline
```

Any drive ID starting with `sim:` (e.g. `sim:golden`, `sim:drive-a`) opens an in-process `SimulatedDrive`, so CLI and desktop flows can be exercised without hardware. See `README.md` for the full CLI command list. Supply-chain checks (cargo-deny via `deny.toml`, cargo-audit) run only in CI.

## Architecture

### Crate layering (ADR-01)

```
rcr-core  ←  rcr-drive, rcr-audio, rcr-providers  ←  rcr-app  ←  rcr-cli, rcr-desktop
```

- **rcr-core**: pure domain with no I/O. It holds the checked addressing newtypes (`Lba`, `MsfSectors`, `FrameIndex`, `TrackNumber`, `ByteCount`), TOC/layout validation, the `Drive` trait, the secure evidence reducer (`evidence.rs`), checksums (SHA-256, AccurateRip, CTDB, Disc IDs), the manifest v1 schema (`manifest.rs`), naming templates and the golden fixture generator.
- **rcr-drive**: `SimulatedDrive` (fault injection), the `TrackExtractor` engine (Secure/Burst/Test & Copy), probe/calibration and the platform adapters (`macos.rs`, `linux.rs`, `windows.rs`). Unsafe OS calls belong in these platform modules, with their invariants documented.
- **rcr-audio**: PCM spools, the WAV and pure-Rust FLAC encoders, MP3 (via external LAME, behind the `mp3` feature), FFmpeg derivatives, independent decode verification (`verify.rs`), CUE/single-image output, ReplayGain and listening-advice analysis.
- **rcr-providers**: the MusicBrainz client (serial ≥1 s rate limiter), Cover Art Archive (size/pixel guards), the AccurateRip parser and the SQLite TTL cache. The AccurateRip network lookup is behind the `accuraterip-online` feature and is off by default (ADR-05).
- **rcr-app**: the composition root. `RipService` (`service.rs`) is the single application service that both front ends use. Also here: `Journal` (versioned SQLite, migrations with backup and downgrade protection), `DriveLockRegistry`, `ParallelDriveQueue`, the no-clobber publisher (`publish.rs`) and offline export/verify.
- **rcr-cli** (`src/main.rs`) and **rcr-desktop** (`controller.rs` holds state and logic, `ui.rs` holds the GPUI views): thin front ends. The desktop must keep feature parity with the CLI through the same `RipService`/`DriveLockRegistry`, and `rcr-desktop/tests/desktop_parity.rs` enforces this.

Keep GPUI, database handles, provider DTOs and drive-specific errors out of domain state. The optional `mp3`/`accuraterip-online` features are defined on `rcr-app` and forwarded by the front-end crates.

### Invariants that tests and reviewers enforce

- **Addressing (ADR-02):** canonical PCM is interleaved signed 16-bit little-endian L/R. A sector is 2352 bytes or 588 frames. Absolute MSF = LBA + 150, converted once at a boundary and never applied to CUE file positions. Offset correction `k` means output frame `i` = raw frame `i + k`. Use the `units.rs` helpers (`plan_offset_read`, Euclidean division) instead of ad-hoc arithmetic.
- **Secure policy (ADR-04):** a repeat counts as an independent vote only on a validated non-caching path or after tested cache eviction. Clean ranges need 2 identical independent reads. After any conflict, C2 alert or read error, a range needs ≥3 votes with a lead of ≥2. Never interpolate, fill or vote across sessions or drives. Exhausting the budget gives *unresolved*, never success.
- **Encode then validate (ADR-07):** each output is reopened from disk, decoded as integers and compared by full PCM SHA-256 against the accepted spool. MP3 is never labelled bit-exact.
- **Publication (ADR-08):** write temp files on the destination filesystem, sync, commit no-clobber, then acknowledge in the journal. The manifest snapshot (`album.rip.json`, the authoritative record; `album.rip.txt` is only a human report) is published last. Recovery reconciles by hash and never overwrites blindly. Clearing history or cache never deletes archived audio.
- **Threading:** never do hardware I/O, encoding or synchronous DB access on the GPUI thread. Desktop actions use `cx.spawn` plus `background_executor().spawn` (see `ui.rs`), with cancellation through `ExtractionControl`.
- **CLI contract (Architecture §4):** diagnostics go to stderr. `--json` emits one final object on stdout, and `--events` emits NDJSON. Exit codes: 0 ok, 2 invalid/unsupported, 3 incomplete/unconfirmed, 4 integrity/reference conflict, 5 I/O, 6 cancelled. An integrity failure outranks lesser warnings, and an unresolved track must never exit 0. `rcr-cli/tests/cli_contract.rs` locks this down.
- **Offline:** `--offline` must make zero network connections. CI must not depend on real media or live services, so use the simulator, synthetic provider responses and the golden fixture. The expected golden hashes are in `rcr-core/src/fixture.rs` and Architecture §5.

### Schemas and fixtures

- `docs/schema/rip-v1.schema.json` is the manifest v1 schema. `fixtures/schema/` holds valid and invalid examples. Unknown major versions and path traversal must be rejected.
- `fixtures/two-track.json` is a simulator fixture for `rcr simulate`/`--fixture`.

### Release tooling

`scripts/` contains Python 3.11+ packaging tools. `package-release.py` builds a native package with a dependency/source evidence inventory, and `verify-package.py` checks a package and runs `--smoke` tests. Their unit tests live in `scripts/tests`. `third-party/` holds supplemental upstream notice provenance. Details and the manual release gates are in `docs/RELEASE.md`. When a dependency changes, update `docs/DEPENDENCY_REGISTER.md` and `docs/THIRD_PARTY_NOTICES.md`, and keep its licence within the `deny.toml` allow-list.
