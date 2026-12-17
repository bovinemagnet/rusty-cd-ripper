# Rusty CD Ripper
## Architecture decisions and implementation specification · 0.1 · 17 December 2026

Companion to the [product requirements](Rusty-CD-Ripper-PRD.md). Decisions are proposed engineering defaults. Dependencies below are research candidates. No hardware, crate build or provider integration is certified by this document. A passing fixture proves a specific behaviour. A real-drive claim requires the hardware matrix in §7.

## 1. Engineering direction

Build an offline, deterministic extraction engine behind a small drive interface. Both the GPUI desktop and a diagnostic CLI use one application service. First demonstrate that the engine rejects bad evidence. Then bring up physical drives and qualify capabilities separately. Keep the ability to replace one missing component in Rust without changing the rest of the application.

**The key risk is false confidence.** A drive can return the same corrupted buffer twice. A healthy FLAC can faithfully store that corruption. Conversely, network failure says nothing about the disc. Never collapse these observations into a single boolean.

### Research and component register

Links point to technical references. Record actual resolved versions, licence files, maintenance, supported targets, transitive native requirements and audit date in the repository during M0. Pin a tested Rust toolchain, Cargo.lock and immutable Git revisions for dependencies outside crates.io. Do not guess version compatibility.

| Component | Initial choice and evidence | Qualification and fallback |
|---|---|---|
| Desktop | [GPUI versioning](https://gpui.rs/docs/reference/versioning/) and gpui_platform from a compatible source | Build a table, editable field, focus navigation and progress on three OSes. Check cargo tree for duplicate GPUI types. Evaluate a component kit only against the same revision. Build missing controls locally |
| Disc I/O | [cd-da-reader](https://docs.rs/cd-da-reader/latest/cd_da_reader/) describes Windows/Linux SCSI and macOS platform access, streaming and retry controls. [AudioSectorReader](https://docs.rs/cd-da-reader/latest/cd_da_reader/trait.AudioSectorReader.html) is an abstraction for sources | Confirm the physical implementation actually exposes arbitrary repeated LBA ranges, short reads and attempt control. A source trait alone proves none of these. Keep it for burst or discovery if secure requirements fail. Implement missing native calls in Rust |
| Secure extraction | Compare [EAC extraction](https://www.exactaudiocopy.de/extraction-technology/), [feature detection](https://www.exactaudiocopy.de/automatic-feature-detection-technology/), [Rip Rip](https://github.com/Blobfolio/riprip) and [cdrip](https://docs.rs/crate/cdrip/0.1.2) | Own the evidence policy. cdrip documents silence substitution on exhausted retries. Never use such output as a secure observation. [libcdio-sys](https://docs.rs/libcdio-sys/latest/libcdio_sys/) is a possible lab comparator with native dependencies |
| Disc IDs | [cdtoc](https://docs.rs/cdtoc/latest/cdtoc/), including [AccurateRip helpers](https://docs.rs/cdtoc/latest/cdtoc/struct.AccurateRip.html) | Validate offsets and mixed sessions against [MusicBrainz disc ID rules](https://musicbrainz.org/doc/Disc_ID_Calculation). Disc IDs and response parsing are separate from PCM checksum calculation |
| PCM verification | Small streaming Rust implementation if no compatible crate passes the vectors. Compare [libarcstk](https://crf8472.github.io/libarcstk/current/group__calc.html) and [dart_accuraterip](https://github.com/bovinemagnet/dart_accuraterip) | Check v1 and v2 separately, including boundaries. Use sha2 for full PCM and file SHA-256. No external service needed |
| WAV | [hound](https://docs.rs/hound/latest/hound/struct.WavWriter.html) | Explicitly finalise, propagate errors and reopen. If necessary implement the narrow PCM RIFF writer in Rust with checked sizes |
| FLAC | Try [flacenc](https://docs.rs/flacenc/latest/flacenc/) first. The [fixed-block helper](https://docs.rs/flacenc/latest/flacenc/fn.encode_with_fixed_block_size.html) returns a Stream object | Measure peak memory on long tracks. Require incremental emission, correct final STREAMINFO and interoperability. Use a Rust streaming adapter or qualified libFLAC backend if needed. Never concatenate complete FLAC streams |
| MP3 | Optional [mp3lame-encoder](https://docs.rs/crate/mp3lame-encoder/latest/source/README.md) binds native LAME. Evaluate [sori-mp3](https://docs.rs/crate/sori-mp3/latest) as a Rust candidate | Require encoder feature, preset fidelity, gapless metadata, independent decoding, quality review and distribution checks. Decoder conformance alone cannot qualify an encoder. Keep native feature optional |
| Tags and readback | [Lofty](https://docs.rs/lofty/latest/lofty/) for tags, [Symphonia](https://docs.rs/symphonia/latest/symphonia/) for independent decode | Enable only required formats. Test exact integer conversion, final block length, tag preservation and pictures. Cross-check with reference flac and a second player in release tests |
| Metadata | reqwest with rustls, serde, serde_json, [MusicBrainz API](https://musicbrainz.org/doc/MusicBrainz_API), [Cover Art Archive](https://musicbrainz.org/doc/Cover_Art_Archive/API) | A small typed client supports explicit backoff and raw fixtures. Evaluate typed clients against disc ID, fuzzy response and missing credits before expanding custom code |
| CUE and reports | [cue_lib](https://docs.rs/cue_lib/latest/cue_lib/) describes parsing. Start with a narrow Rust writer and serde manifests | Round-trip through [dart_cue](https://github.com/bovinemagnet/dart_cue). Avoid a general parser until import is required |
| Persistence and tests | rusqlite, directories, tempfile, tracing, thiserror, clap, proptest, a mock HTTP server | Check packaged SQLite, paths, atomic operations, tracing redaction and dependency notices on every target |

### Rust replacement rule

For each dependency gap, open a small decision record with a failing fixture, measured impact, supported targets, alternative crates and licence review. Prefer a fix upstream when practical. Implement the smallest missing behaviour behind the same interface in Rust. Run both implementations against identical fixtures before switching. Keep unsafe OS calls inside platform modules with documented invariants. Do not rewrite a working codec simply to remove a native dependency. If a native fallback is needed, retain a tracked Rust replacement task and acceptance suite.

## 2. Decision records

### ADR-01 · Workspace and ownership — FR-01 through FR-17

Use a Cargo workspace, stable Rust edition 2024 once validated. Begin with modules inside the crates below. Split reusable libraries only after a second consumer or independent release need emerges.

| Package | Owns | May depend on |
|---|---|---|
| rcr-core | Units, layout, profiles, read requests, evidence reducer, local checksums, events and ports | Pure data and algorithm dependencies |
| rcr-drive | Simulator and platform adapters, capability probes | core, platform libraries |
| rcr-audio | Staging PCM, encoding, tags, decode comparison, CUE | core, codecs |
| rcr-providers | Metadata, artwork, external verification adapters | core, HTTP |
| rcr-app | Session lifecycle, journal, output planning, scheduler and recovery | core and adapters via composition root |
| rcr-cli / rcr-desktop | Diagnostics and GPUI respectively | app and public core DTOs |

Keep GPUI, database handles, provider DTOs and drive-specific errors outside domain state. Use a dedicated blocking owner thread per active drive, bounded worker queues for codecs and a shared async runtime for HTTP. No hardware I/O, compression or synchronous database access on the GPUI thread. Send immutable events with job ID, media generation, sequence and track. Coalesce progress to 10 Hz. Never drop terminal events. Ignore stale generations.

Proposed interface sketch, with domain types to define during M0

```rust
pub trait Drive {
    fn capabilities(&self) -> DriveCaps;
    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError>;
    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError>;
    fn eject(&mut self) -> Result<(), DriveError>;
}

pub trait SectorPolicy {
    fn next(&mut self, state: &Evidence) -> NextAction;
}

pub trait Encoder {
    fn write_frames(&mut self, frames: &[[i16; 2]]) -> Result<(), AudioError>;
    fn finish(self: Box<Self>) -> Result<StagedFile, AudioError>;
}
```

A ReadRequest contains signed start LBA, positive sector count, expected generation, deadline and optional flags. An Observation includes actual range, bytes, status, C2 availability/map, request ID, I/O provenance and timing. Record whether retries were hidden. The scheduler assigns evidence independence, never the caller. Errors distinguish unsupported, no media, media changed, denied, timeout, short transfer, uncorrectable, disconnected and fatal device failure.

### ADR-02 · Canonical PCM and addressing — FR-02, FR-06, FR-07

Use distinct types for signed LBA, absolute MSF sector count, stereo frame index, byte count and physical track number. Use checked arithmetic, exclusive ends and integer conversions. One audio sector contains 2,352 bytes or 588 stereo frames. One second is 75 sectors or 44,100 frames. Canonical bytes are interleaved signed 16-bit little-endian left then right. Verify the backend's byte order with a known asymmetric signal. Preserve raw TOC and a normalised session map.

- For ordinary audio, absolute MSF sectors equal LBA + 150. Convert once at each boundary. CUE time is file-relative. Never add 150 to file positions.
- The track interval is [index01, next index01), ending at the audio lead-out for the final audio track. Retain audio before the next index 01 in the preceding track. No invented index 00. If a later data session exists, determine the true audio end independently. Reject ambiguous layouts before reading.
- Define internal correction k so output frame i uses raw frame i + k. A positive six-frame correction for [0, 588) requests raw [6, 594). Convert vendor conventions explicitly. For any interval [a,b), read sectors from floor((a+k)/588) through ceil((b+k)/588) exclusive, then trim exactly. Use Euclidean division for negative values.
- Adjacent audio is valid guard material. Never cross into data or unsupported lead-in/out. If required samples are inaccessible, mark the affected edge unresolved. Unknown correction uses zero displacement only for an explicitly unconfirmed output. An explicit measured zero is different.
- Preserve control flags, known pre-emphasis, ISRC and catalogue information with provenance. Unknown is distinct from false. Reject unsupported four-channel layouts. Defer subchannel reconstruction and hidden audio extraction.

### ADR-03 · Capability-driven hardware access — FR-01, FR-03

Probe discovery, TOC/session reads, arbitrary raw audio reads, timeouts, media change, error reporting and eject first. Track accurate stream behaviour, cache, C2, speed control, subchannel and overread independently as unknown, unsupported, reported or tested. Never infer cache safety from a single timing measurement or C2 reliability from a feature bit.

| Target | Fallback research path | Proof required |
|---|---|---|
| Linux including Garuda | Enumerate optical devices, use [Linux SCSI interfaces](https://docs.kernel.org/6.12/driver-api/scsi.html) and SG_IO with MMC READ CD if needed | Normal user permissions, sense data, residual length, USB bridge restrictions, unplug and permission recovery |
| Windows | Device enumeration plus [IOCTL_CDROM_RAW_READ](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddcdrm/ni-ntddcdrm-ioctl_cdrom_raw_read) or supported SCSI pass-through | Explicitly test driver addressing units, transfer limits, shared access, standard account and removal |
| macOS | Start with cd-da-reader. Inspect installed SDK IOKit optical media interfaces and disk ownership requirements if incomplete | Apple Silicon, external USB drive, mounted audio media, sandbox/distribution constraints, cancellation and eject |

Restrict adapters to required optical operations. Never require a permanently elevated GUI. A drive profile key includes vendor, model, firmware, interface and bridge identity when observable. Missing discriminators require reconfirmation. Keep offset source, correction, cache test method, evidence date and engine version. Manual declarations alone cannot qualify secure rereads.

### ADR-04 · Secure extraction policy v1 — FR-04, FR-05

These are proposed conservative defaults for tuning against the corpus. They describe this product's own algorithm.

1. Freeze media fingerprint, selected ranges, settings and profile. Plan 16-sector payload windows with two sectors of overlap where possible. Respect backend limits. Read pass A sequentially to a private raw spool. Compare available overlap exactly. Use a separate read schedule for pass B.
2. Count a repeat as independent only with a validated non-caching path or a tested eviction procedure. For eviction, read disjoint permitted audio greater than the measured cache bound plus a tested margin, then reacquire the target. Log the procedure. If the disc is too short or policy uncertain, downgrade. Changing chunk size or waiting is insufficient. Failed commands, internal retries and overlap do not create votes.
3. Reject short or malformed transfers. Split a failing window down to individual sectors with guard reads. A C2 indication makes the affected observation suspect and triggers rereading. Unknown C2 is allowed. A clear flag never replaces comparison. If boundaries shift, invalidate neighbouring windows and reread with wider overlap. Do not align by guessing on silence or repeating patterns. Require a validated stable stream for local secure status.
4. For clean ranges require two independent, byte-identical aligned observations. After any conflict, C2 alert or read failure require at least three clean independent votes for one exact candidate, leading every competing clean candidate by at least two. Compare bytes, using hashes only as an index. Recheck neighbour continuity. Retain disagreements in the evidence.
5. Default budget per disputed sector is 12 target acquisitions including original attempts, or 60 seconds from entering recovery, whichever comes first. Bound each device command separately. Exclude inter-pass idle time. Stop on media change. At exhaustion mark unresolved. No voting across sessions, no interpolation and no substitution.
6. When independence is unavailable, track repeated observations separately under the same count and conflict rules. At best report repeated, unconfirmed. Persistent conflict remains unresolved. Burst uses one pass and refuses missing data.
7. Test & Copy runs two fresh complete Secure cycles with separate spools and fresh read provenance, then compares corrected PCM hashes and lengths. Disagreement blocks publication even if one pass matches a provider. Save both cycle summaries. Check cancellation between commands.

A persistent drive error can be repeatable. Document the limitation. Confidence is scoped to observed behaviour, never an absolute proof of the pressing.

### ADR-05 · Reference checks and provider access — FR-15

Compute local AccurateRip v1/v2 over corrected track PCM before encoding. Use one-based positions within the physical track, stereo words formed from little-endian channel bits, a widened product and explicit modular arithmetic. V1 accumulates low 32 bits and v2 accumulates low and high halves modulo 2^32. Verify the exact first/last inclusion rules against independent vectors before enabling comparison. Do not assume equal trimming at both ends or renumber after exclusion. Test positions immediately around both cutoffs, a single-track disc, short input, wraparound and non-first selections. Never apply the exclusions to the archival SHA-256.

Separate local arithmetic, parsing a permitted response and making a network request. [AccurateRip's third-party access rules](https://www.accuraterip.com/3rdparty-access.htm) require prior agreement. Keep the network adapter disabled in public builds until documented access applies to this application. Treat drive-offset downloads separately and confirm terms before use. Do not reuse another program's identity or assume a Dart integration transfers access. Use synthetic responses in CI. Ship manual or independently calibrated offsets.

Match the full disc identity and physical track across eligible pressing records. Retain algorithm, matching value and confidence per record. Do not sum unrelated matches. Distinguish malformed response from absence. A different pressing or unknown correction can prevent comparison. [CTDB](https://cue.tools/wiki/CUETools_Database) is a later disc-level adapter with its own coverage, checksum and access review. Never submit results implicitly.

### ADR-06 · Metadata and editions — FR-10 through FR-12

Compute IDs from the whole layout, regardless of selected tracks. For MusicBrainz use GET /ws/2/discid/{id}?fmt=json with supported includes, then fetch the selected release by MBID for full credits, media and recordings. If absent, try a correctly encoded toc parameter and parse fuzzy results separately. Provide barcode or artist/title search. Display exact disc association, medium position, country, catalogue number, date, duration differences and missing tracks. A Disc ID is not a unique release key. Store release MBID, medium position, release-track MBID and recording MBID separately.

Use a shared serial queue for [MusicBrainz rate limits](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting) with at least one second between starts, an identifying application/version/contact User-Agent and no burst after idle. Honour Retry-After, bounded backoff with jitter on 429/503, at most three retries, then return editable local results. Cache by provider, request parameters and schema version. Proposed TTL is seven days for successful metadata and one hour for absence. Never cache a timeout as absence. Mark stale results offline.

Fetch artwork only for a selected edition using /release/{mbid}/front or an appropriate thumbnail. Bound redirect count, validate destinations, restrict schemes to HTTPS, cap downloads at 10 MiB and decoded image area at 25 megapixels. Validate type and dimensions before decoding. Keep original credits, join phrases and manual overrides separate. Never send local file paths or PCM to metadata providers.

### ADR-07 · Encode once per target and validate — FR-08, FR-09, FR-13, FR-14

Freeze a metadata snapshot before encoding. Stream the same accepted PCM spool to each requested encoder, sequentially by default. Set FLAC compression by the selected backend's tested default. Expose only settings actually supported. Always finish and close the encoder, write tags and art, reopen from disk, decode in integer form, then compare sample rate, channel order, sample count and complete PCM SHA-256. Compute final file SHA-256 after tags. For MP3, validate decodability, channels, rate, intended duration including delay/padding and expected metadata. Never label MP3 bit-exact.

| Domain value | FLAC | MP3 |
|---|---|---|
| Album, track, artists | ALBUM, TITLE, ARTIST, ALBUMARTIST | TALB, TIT2, TPE1, TPE2 |
| Track and disc positions | TRACKNUMBER, TRACKTOTAL, DISCNUMBER, DISCTOTAL | TRCK, TPOS with totals |
| Date, genre, composer, ISRC | DATE, GENRE, COMPOSER, ISRC | TDRC, TCON, TCOM, TSRC using ID3v2.4 |
| MusicBrainz release / recording | MUSICBRAINZ_ALBUMID, MUSICBRAINZ_TRACKID | MusicBrainz Album Id TXXX and recording UFID per [Picard mapping](https://picard-docs.musicbrainz.org/en/appendices/tag_mapping.html) |
| Front image | Native FLAC PICTURE | APIC front cover |

Verify reader compatibility before fixing tag defaults. WAV relies on sidecars for rich metadata. Emit UTF-8 per-file CUE with relative FILE entries, physical TRACK nn AUDIO and INDEX 01 00:00:00 per file for the initial complete ordinary audio layout. Test WAVE file-type token with WAV and FLAC consumers. Omit unsupported CUE layouts with a reason. Never infer gap positions from silence. Keep album.rip.txt clearly branded and album.rip.json authoritative.

### ADR-08 · Crash safety and publication — FR-13, FR-16, FR-17

Use a local versioned SQLite journal with one writer. Tables include jobs, drive_profiles, track_runs, evidence_ranges, artifacts, provider_cache and events. Key track runs by job, physical number and cycle. Store hashes, counts and exceptional ranges in the database, bulk PCM in bounded-access spool files. Persist a profile snapshot with the job. Apply migrations transactionally with backup and downgrade protection.

Normal path is planned → reading → comparing → accepted → encoding → validating → publishing → saved. Recovery may return comparing to reading. Terminal exceptions are unresolved, cancelled, interrupted and failed. Derive album state from track and target results. A derivative failure must not invalidate a successful primary.

1. Canonicalise roots, reject path escapes, symlink redirection, conflicting names and existing targets. Plan scratch and destination capacity. Allow for two PCM spools under Test & Copy. Recheck free space during writes.
2. Create unique temporary files on the destination filesystem. Persist intent and expected hashes, flush and sync completed files, commit via a no-clobber operation, sync parent directories where supported, then acknowledge in the journal. Never assume cross-volume rename is atomic.
3. Publish a versioned manifest snapshot last with explicit completeness. Replace only a verified job-owned previous snapshot. A crash between steps requires reconciliation by hash, never blind overwrite. On network shares without safe commit semantics, stage locally and offer verified export with a distinct status.
4. On restart check committed files, snapshot and settings. Discard incomplete observations. Reinspect disc generation, raw TOC, profile and distributed PCM anchors on reinsertion. TOC alone cannot distinguish pressings. If uncertain, start a new job. Resume only at track boundaries. Never combine partial votes from different drives.
5. Retain failed spools for user-directed retry within a configurable quota. Remove successful spools after all requested outputs are safe or reproducible from rechecked lossless audio. Do not delete user files when clearing history.

## 3. Interchange and MyMediaScanner

The [Dart app dependencies](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/pubspec.yaml) include dart_accuraterip, dart_cue, dart_rip_log and audio_defect_detector. Reuse their behaviour as comparison tests wherever possible. Review source licences before copying or translating code. No Flutter or Dart runtime dependency in production.

| Existing implementation | Reuse decision |
|---|---|
| [MusicBrainz mapper](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/data/mappers/musicbrainz_mapper.dart) and [rate limiter](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/core/utils/rate_limiter.dart) | Verify credit ordering, IDs and concurrent request spacing. Extend barcode workflows with physical TOC lookup |
| [CUE planner](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/domain/services/cue_track_planner.dart) | Validate relative paths, file counts and exact start/end frames before projecting milliseconds |
| [Quality use case](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/domain/usecases/analyse_rip_quality_usecase.dart) | Existing tiers use logs, AccurateRip and defect analysis. Add an optional manifest reader downstream. Never promote a local match to AccurateRip verified |
| [Rip track table](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/data/local/database/tables/rip_tracks_table.dart) and [dart_rip_log](https://github.com/bovinemagnet/dart_rip_log) | Export physical numbers, CRCs, provider confidence, peak and source. Leave unavailable quality percentages and defect counts null. Preserve richer evidence in JSON |

### Manifest v1

Commit docs/schema/rip-v1.schema.json and valid/invalid samples before the first physical drive adapter. Required top-level fields are schemaVersion, jobId, createdUtc, application, drive, disc, settings, selection, complete, tracks and warnings. Include raw TOC, normalised audio end, offsets with units and source, release identifiers, backend versions, policy version and requested targets. Use UTC RFC 3339, integer frame counts, lowercase SHA-256 hex and eight-digit uppercase AR hex. Null means unavailable. Require unique physical numbers and safe relative paths. Reject unknown major versions. Tolerate additional minor fields.

Example track fragment for the synthetic first track, with optional provider calculation disabled

```json
{
  "number": 1,
  "startLba": 0,
  "endLbaExclusive": 450,
  "frames": 264600,
  "pcmSha256": "c189a8728a078ad668885460b82986cd7d631e3e7a76334e1fe4302d6bbca09a",
  "extraction": {
    "mode": "secure",
    "result": "secure_local",
    "minIndependentReads": 2,
    "retries": 0,
    "unresolved": [],
    "recovered": []
  },
  "accurateRip": {
    "status": "not_checked",
    "reason": "disabled",
    "v1": null,
    "v2": null,
    "confidence": null
  },
  "artifacts": []
}
```

An accepted track with empty artifacts is pending publication. A saved artifact requires relative path, codec, byte length, file SHA-256, validation outcome and, if lossless, decoded PCM SHA-256. Each problem range carries start LBA, exclusive end, cause, attempts and outcome. Map reference match to verified, comparable mismatch to mismatch, absent to not_found, other statuses to not_checked for legacy consumers while retaining the detailed reason. Recompute file identity before trusting a sidecar. Preserve historical evidence separately if the file changed.

## 4. CLI and automation contract

Proposed binary name is rcr. Require explicit drive selection if ambiguous. Diagnostics write to stderr. With --json emit one final object on stdout, or newline-delimited events with --events. Never print secrets.

```sh
rcr drives --json
rcr inspect --drive DRIVE_ID --offline --json
rcr simulate --fixture fixtures/two-track.json --offline --json
rcr rip --drive DRIVE_ID --mode secure --format flac --output ./archive --offline
rcr verify ./archive/album.rip.json --offline --json
```

Exit 0 means the requested operation passed under its declared policy. Exit 2 means invalid arguments or unsupported capability, 3 incomplete or unconfirmed secure extraction, 4 integrity or reference conflict, 5 I/O failure, 6 cancellation. A disabled optional provider does not fail offline extraction. Prioritise integrity failure over lesser warnings. Never use an all-success exit for an unresolved track.

## 5. Golden offline fixture

Generate synthetic stereo data with no copyrighted audio. Ordinary two-track TOC with index 01 starts at LBAs 0 and 450, lead-out 900. Use correction zero and a simulated non-caching stable drive. For each absolute stereo frame i from 0 through 529199 inclusive, append low 16 bits of i and low 16 bits of 17i + 3 as two little-endian words. Interpret bit patterns as signed PCM. Do not reset i at the track boundary.

| Scope | Bytes | SHA-256 of canonical PCM |
|---|---:|---|
| Track 1 | 1,058,400 | c189a8728a078ad668885460b82986cd7d631e3e7a76334e1fe4302d6bbca09a |
| Track 2 | 1,058,400 | 43fdd78252fa2b926c9d99125ed1b65e3b55c310bddfd3471f45181a6e5aed28 |
| Both | 2,116,800 | 1c346d94ac19833ffabd0403ff2edb42af214fcf1a90377b8888f496f4bc9249 |

Add independent generated guard frames for offset tests. A mock drive with raw[j] = reference[j − k] must yield the original hashes when corrected by k. Test ±1, ±6, ±587, ±588 and ±589 with and without available guards. Include a second nonperiodic fixture for alignment tests, silence and repeating patterns for ambiguity.

## 6. Implementation queue for the coding agent

Work in order. Each row is a reviewable change. Record the requirement IDs, commands run, observed outcomes and unresolved hardware limitations in each change. Keep CI independent of real media and live databases.

| Task | Depends on | Definition of done |
|---|---|---|
| A01 · Bootstrap | — | Workspace, pinned dependencies, CI, GPUI smoke test, dependency register and schema examples. Probe real API availability on each target early |
| A02 · Domain | A01 | Validated TOC, newtypes, range planning, profile and deterministic fixture produce §5 hashes. Reject malformed or overflowing layouts |
| A03 · Evidence | A02 | Fake drive, cache simulator, scripted errors, overlap, reducer and CLI simulate. Fault tests pass before any secure label appears |
| A04 · Audio | A02 | WAV and FLAC round-trip through independent decode, memory test and corrupted artifact rejection |
| A05 · Jobs | A03, A04 | Journal, cancellation, no-clobber commit, recovery and offline verify. Crash injection at each publication step |
| A06 · Linux | A05 | Physical drive adapter, inspect and rip commands, calibration evidence, controlled downgrade and hardware report |
| A07 · Desktop | A05 | GPUI workspace, history, edits, progress and recovery parity with CLI. Connect A06 to deliver M1 |
| A08 · Metadata | A07 | Disc ID lookup, local fallback, cached candidates, manual edits, covers, tagging, naming and CUE scanner fixtures |
| A09 · Verification | A03 | Local AR known answers, mock provider, Test & Copy and conflict reports. Keep online feature gated |
| A10 · Portability | A06 | Independently qualify Windows and macOS adapters. Record device and permission limits |
| A11 · Portable copies | A04, A05, A08 | MP3 preset, tags, delay/padding and retry tests. Verify no additional disc reads |
| A12 · Release | A01–A11 | Reproducible build instructions, platform packages, notices, hardware evidence, troubleshooting, privacy and all FR checks |

For every change run cargo fmt --all -- --check, cargo clippy --workspace --all-targets --locked -- -D warnings and cargo test --workspace --locked. Run explicit backend feature combinations separately. Add dependency advisories and licence checks, parser fuzz tests and property tests. A missing hardware runner must be reported as untested.

## 7. Qualification matrix and stop conditions

| Test | Expected result |
|---|---|
| Cached wrong data repeats indefinitely | Cannot earn independent votes. Unqualified path stays unconfirmed |
| One wrong sector then three matching independent correct reads | Recovered range logged and canonical digest restored |
| Alternating bytes, short reads, C2-only alerts, stale media events | No false success, bounded attempts, no silent fill, no stale progress |
| Systematic corruption on a qualified simulated drive | Demonstrate possible local agreement and external mismatch simultaneously. Display review required |
| Index transitions, contiguous live album, mixed mode, negative correction and unreadable edges | No duplicate or dropped samples, no data reads, missing edges explicitly blocked |
| MusicBrainz 404, ambiguous medium, 503, invalid artwork and offline mode | Editable metadata remains usable, bounded requests, zero offline connections |
| Crash after sync or rename, storage full, destination collision and changed disc | Idempotent reconciliation, no overwritten files or mixed jobs |
| Bit flip after encoding, retag, deleted file, failed MP3 encoder | Distinct file diagnosis. Correct lossless output remains available |
| MyMediaScanner fixture with compilation, two discs and one CUE per directory | Correct file and track counts, distinct artists and no duplicate scanner records. Document any downstream changes required |

For each OS record version, architecture, backend revision, drive model and firmware, connection and permissions. Include at least two physical drives for Linux preview, one external USB, and at least one tested physical configuration per additional target before claiming support. Test clean pressed media, a known PCM audio CD-R, a continuous mix, damaged media, mixed sessions where available, and mid-read removal. Compare corrected PCM with an independent ripper on a second drive using the same boundaries. Explain every differing range. Never redistribute commercial audio in the test repository.

**Stop shipment of a secure claim** for any affected profile if a cached retry is counted as independent, missing audio is silently filled, alignment or byte order is uncertain, a known bad file passes validation, or hardware evidence is unavailable. Keep diagnostic capabilities usable. Record a new decision when evidence changes the policy.
