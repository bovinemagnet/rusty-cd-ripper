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
| macOS 27.2.0 (`arm64`, Apple Silicon) | External USB via **Ugreen Storage Device (`174c:1153`)** (`/dev/rdisk10`, `DKIOCCDREAD` / `DKIOCCDREADTOC`) | **ASUS BW-16D1HT** (FW `1.01`) | **Partially tested (Burst / Secure downgrade / TOC / Probe / CD-Text / Readback / Cache clearing / Alignment verified; Secure qualification pending offset calibration)** | Non-root user (`cr--r----- paul operator`). Discovered via `rcr drives` with USB bridge identity captured (no serial numbers; empty-tray drives also enumerated via `drutil list`). `rcr probe` confirmed `tocReadable=true`, `rawAudioReadable=true`, `repeatReadStable=true`, and `qualifiedForSecure=false`. Inspected 10-track pressed audio CD (*Cosmic Thing*, MusicBrainz Disc ID `Uil9P0azj8TVzCY.42r8CnCy0sA-`, AccurateRip ID `010-0011f5da-0090732e-770b160a`, CTDB TOC ID `2t8PTD5nlRsOE86cOrLcVipaABk-`, lead-out LBA `212857`) in `< 1s` via `rcr inspect --drive macos:disk10 --read-cdtext --json`, matching `cd-paranoia -Q` sector-for-sector; `rcr lookup --drive macos:disk10` resolved all 4 real MusicBrainz pressings of *The B-52's — Cosmic Thing* (US 1997, CA 1989, US 1989-06-06, FR 1989) with explicit disambiguation (FR-10). Track 1 (`17512` sectors / `41,188,224` bytes) ripped to FLAC via `rcr` in both Burst and Secure modes: **bit-for-bit identical PCM SHA-256** (`6277c47673b37046c85f39c13d5efae45bf4a989d6ba95c202198a6b7a283ba5`) vs. `cd-paranoia -w 1` (libcdio 2.4.0) and reference `flac -t`, passing `rcr verify --offline`. Secure mode on the unqualified drive strictly enforced ADR-03/PRD §7 stop conditions: exited with code `3`, recorded `result = "repeated_unconfirmed"`, `minIndependentReads = 0`, `completeLosslessArchive = false`, and emitted explicit warnings for unknown `accurate_stream`, `cache_policy`, and `offset correction`. Per ADR-03 stop conditions, `qualifiedForSecure` remains `false` until the drive offset is calibrated against an independent reference. Accurate stream and cache eviction were measured on 24 December 2026 (see below). No commercial audio retained in repository or `/tmp`. |
| Linux (incl. Garuda) | SATA / USB (`SG_IO` MMC `READ CD`) | *Pending physical drive 1 (internal)* | **Untested on hardware** | MMC CDB builders (READ CD, READ TOC, Full TOC 0x02, CD-Text 0x05), sense decoder, and sysfs USB bridge parser unit-tested cross-platform; requires physical drive testing & permission audit. |
| Linux (incl. Garuda) | USB bridge (`SG_IO`) | *Pending physical drive 2 (USB)* | **Untested on hardware** | Sysfs USB bridge ID detection implemented & unit-tested; requires live unplug test and calibration. |
| Windows | SATA / USB (`IOCTL_CDROM_RAW_READ`) | *Pending Windows runner + drive* | **Untested on hardware** | `STORAGE_DEVICE_DESCRIPTOR`, `CDROM_TOC`, Full TOC (`IOCTL_CDROM_READ_TOC_EX`), and `RAW_READ_INFO` parsers unit-tested cross-platform; requires Windows CI runner + physical hardware protocol. |

## Stop Conditions Enforced in Code

- Cached retries and hidden backend retries are **never** counted as independent votes (`classify_independence`).
- Missing leading/trailing samples due to drive offset without guard overread **never** receive silent zero-padding (`check_track_edges` blocks the track as `Unresolved`).
- Corrupted, swapped-channel, truncated, or wrong-sample-rate files **never** pass lossless validation (`verify_lossless_against_source`).
- Physical system drives discovered without calibration start **unqualified** and visibly downgrade confidence.

## Drive Test for Secure Mode — 24 December 2026

`rcr probe --qualify` and **Test Drive for Secure Mode** on the Setup screen measure cache
clearing and audio alignment and save the result in the drive's profile. Before this, only
the simulator could pass either check, so no physical drive could qualify.

The ASUS BW-16D1HT (firmware 1.01, Ugreen USB bridge) gave the same result in two runs, of
27 and 22 seconds, with the 10-track disc described above:

| Check | Result |
|---|---|
| Immediate reread | Typically 0 ms (1 sector) and 1 ms (26 sectors), so the drive caches audio |
| First read of other audio | At least 15 ms (1 sector) and 28 ms (26 sectors) |
| Reread after 64 + 32 other sectors | At least 17 ms (1 sector) and 30 ms (26 sectors), as slow as unread audio: cache eviction validated |
| Random reads from the disc compared with a sequential read | 100 matched and none differed: accurate stream tested |
| Offset | Not measured. No independent reference was available, so the drive stays **unqualified** |

Limits of this evidence: one drive, one disc and the drive's default speed. The test never
records a drive as having no cache, because a missing cache and a hidden one look the same.
No Secure rip has yet used this eviction on a physical drive. The test has not been run on a
physical drive on Linux or Windows.

## Interruption and Accessibility — 23 December 2026

Removing the disc during burst, pass A, pass B, recovery or cache eviction now stops
reads immediately and records the track as interrupted, exactly as a disconnect does.
Completed tracks are kept (FR-01, ADR-04 §5). Previously an empty tray was treated as a
run of bad sectors: nothing was published, but every remaining sector was retried.
Win32 errors 55 and 1167 now report a disconnected drive. This is tested with the
simulator and synthetic error codes only; no drive has been unplugged on Windows.

The desktop exposes names for its controls, names, results and states for track rows, the
status line and the text on each screen through GPUI's accessibility tree on every platform.
An automated test reads that tree on each screen. Remaining accessibility gaps:

- No screen reader (VoiceOver, Narrator or Orca) has been tried with the application.
- Every button can be reached with Tab and pressed with Enter or Space, and its pane scrolls
  to show it. This is tested by position in a simulated window, not on a real display.
- The column headings of the track table are not exposed, because each row names its values.

Two behaviours differ from the architecture. Command deadlines are enforced by the
operating system interface on Linux only. An unresolved track keeps a report but not its
audio, because votes may not carry over to another session, so a retry reads it again. A
track that was read but not saved does keep its audio, even if the application is killed
while saving it (see Troubleshooting).

## Implementation Hardening Qualification — 19 December 2026

On the macOS host above, explicit release-mode synthetic resource tests passed:

| Test | Peak process RSS | Test execution time | Scope |
|---|---:|---:|---|
| 80-minute track, all 360,000 sectors disagree between passes | 25 MiB | 4.76 s | Exercises spill storage at maximum disputed coverage; cancels before recovery, without publishing |
| 80-minute Secure FLAC archive plus offline reverification | 18 MiB | 23.39 s | Reads 846,720,000 canonical PCM bytes per pass; encodes, independently decodes, publishes, and rechecks the archive |

These measurements include the simulator and worker in one process, exclude compilation, and are below the 256 MiB incremental worker target. They do not establish physical-drive timing or qualification. Reproduce with:

```sh
cargo test -p rcr-drive --release --locked --test resource_budget -- --ignored --nocapture
cargo test -p rcr-app --release --locked --test resource_budget -- --ignored --nocapture
```

Regression tests now cover cache eviction failure during recovery (always unconfirmed), changed resume settings/correction, missing disc anchors, WAL-aware journal migration, cancellation during encoding/validation/publication, refusal of non-atomic publication, empty selections, metadata refresh/restart, and shared MusicBrainz throttling. Cancellation is checked between software chunks; a pending OS device command or filesystem sync still runs until the OS returns.

## Scanner and Archive Transfer Acceptance — 19 December 2026

The real MyMediaScanner scanner at PRD-pinned commit
`10991ed209b0abf40804d31b7effdb494b87a44d` passed a synthetic two-disc compilation
import and rescan with and without per-file CUE. This ran its actual scanner,
FLAC reader and CUE planner against an in-memory repository, using Dart 3.14.0
and the locally resolved parser packages reported by the harness. It verified
four distinct playable paths, physical numbering, disc numbers, Unicode titles,
album/per-track artist tags and six-second FLAC durations. The CUE writer now
includes `REM DISCNUMBER` and `REM TOTALDISCS`, preventing disc-two tracks from
being assigned to disc one. See `scripts/check-scanner-interop.py` and
[scope limits](RELEASE.md#real-mymediascanner-acceptance).

Local macOS archive-export regression tests cover full and partial FLAC archives,
WAV, original-manifest preservation, independent decoded PCM checks, cancellation
during copy/validation/commit, modified copies, corrupt/missing/retagged sources,
symlinks, invalid manifests, CUE references, and destination collisions including
a directory created immediately before commit. These tests exercise the native
exclusive-directory-rename path without hard links. Windows/Linux native rename,
removable filesystems, SMB/NFS shares, and forced-power-loss durability remain
unqualified; local tests do not establish their guarantees.

Desktop acceptance also exercises the rendered History export button, native
destination-dialog cancellation, background export completion, existing-folder
refusal, Cancel Export and Escape. Controller tests verify that exports work
without an active drive, preserve history/extraction evidence, clean staging
after cancellation, use a fresh cancellation control on retry, and request
cancellation when the window controller is dropped. These are GPUI headless
tests; they do not replace native clean-machine GUI/install qualification.

## Single-image Hardening — 20 December 2026

The pinned real scanner also passed two-disc single-image FLAC/CUE import and
rescan. Both physical tracks reference the same FLAC with separate 0–6 second
and 6 seconds–EOF spans; disc-two numbering, Unicode titles and CUE performers
are preserved. Image generation now checks source container/PCM hashes and
TOC coverage before assembly, checks per-track PCM during assembly, and publishes
the verified image/CUE/coverage directory exclusively. Regression cases cover
swapped valid FLACs, altered tags, corrupt/missing files, forged completeness,
incorrect ordering/boundaries/frame counts, symlinks and existing destinations.

Single-image cancellation is tested during source validation, encoding, FLAC
finalization, output verification and immediately before commit. Each case
removes private staging, leaves the source manifest intact, and permits retry.
A real CLI child process receives SIGINT during validation of a synthetic
three-minute WAV archive and exits `6` without a published destination. GPUI
headless tests exercise Cancel Image, Escape after navigating to History, actual
Review-button completion/error handling, job exclusion, retry and controller-drop
cancellation. The shared archive/image background runner remains bounded to one
pending progress update. Windows console handling is implemented but has not
been tested on a native Windows console.
