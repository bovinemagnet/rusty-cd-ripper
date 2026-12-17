# Rusty CD Ripper
## Product requirements · 0.1 · 17 December 2026

**Proposed release contract for engineering.** Read alongside [Architecture decisions](Rusty-CD-Ripper-Architecture.md). Requirement IDs are stable. The architecture defines how to implement and test the evidence behind the user-visible results.

### 1. Product promise

A collector can insert an audio CD, select the right pressing or edit the information, and produce a gapless lossless archive with a report that explains precisely what was read, what was checked and what is still uncertain. A second portable copy can be generated without putting the disc back in the drive.

Build an independent Rust desktop application with a GPUI interface. Use Exact Audio Copy as the reference for drive setup, secure reads, Test & Copy, logs and CUE workflows. Use the collector's existing MyMediaScanner library as a concrete interoperability target. Do not copy EAC assets, present output as an EAC log or promise identical algorithms.

**Release choices.** Target Linux, Windows and macOS. Prove Linux first, then qualify each platform independently. Ship FLAC and WAV in the first usable release. Include MP3 as an optional derivative by 1.0. Use a local-first, single-user design without an account. These are proposed defaults, including scope and thresholds, subject to hardware testing.

### 2. Release boundaries

| Milestone | What the user can do | Exit condition |
|---|---|---|
| M0 · Evidence | Run synthetic discs through a headless harness and open a GPUI disc view | Known PCM and failure cases pass on three OS runners. Record real drive API feasibility before committing to a backend |
| M1 · Linux preview | Select a drive and tracks, rip offline to WAV or FLAC, inspect errors, retry and verify saved audio | Two qualified physical drives, including USB, pass the hardware protocol. Unqualified paths visibly downgrade |
| M2 · Collector beta | Look up and edit metadata, embed artwork, export CUE, run Test & Copy and recover interrupted work | Scanner fixture passes, ambiguous releases require a choice, recovery survives fault injection |
| M3 · 1.0 | Use qualified Windows and macOS builds plus Linux, produce optional MP3, recheck archived files | Published support matrix, installers, notices and all mandatory tests below pass |
| Conditional | Compare local checksums against an external database | Provider agreement and service-specific tests. No dependency on live access for M0–M3 |
| Later | Image plus CUE, hidden audio, index scanning, CTDB, multiple drives in parallel, optional quality analysis | Separate decisions and fixtures for each |

Excluded from 1.0 are burning, DVD/SACD extraction, bypassing protection, streaming, a media server, editing waveforms and reconstructing damaged samples. Keep archive PCM unprocessed. No normalisation, EQ, resampling, dither or automatic silence removal.

### 3. Desktop experience

**First run.** Choose archive root and optional portable root. Explain what a network lookup sends. Allow offline setup. Show the detected drive model, firmware, transport, correction and evidence for the cache policy. Offer a guided read-only check. A user can proceed with unqualified hardware after seeing the resulting limit on confidence.

**Disc workspace.** A top bar holds drive selection, refresh, eject and profile. Place album art and editable album fields beside a central track table. Keep the output preview and primary action visible. Columns include selection, physical number, artist, title, duration, progress, attempts and result. Expand a row to see failing times and verification details. Keep edits when looking at another release. Provide keyboard selection, inline editing, undo, shortcuts for lookup and rip, and confirmation for discarding edits.

**During extraction.** Display phase, track and album progress, effective speed, elapsed time and an ETA only when stable. A compact timeline identifies recovered and unresolved regions by symbol and colour, with a text list in track time and sector addresses. Distinguish reading, retrying, checking and encoding. Allow cancellation throughout and pausing between safe chunks. Prevent app-initiated ejection while reading.

**Review.** Show count by result and actionable explanations. Offer retry affected tracks, open folder, save diagnostic report, re-encode portable copy, and verify saved files. Keep session history with drive, date, disc, output paths and results. Reverification appends evidence without changing the original extraction record.

Example for a scratched ten-track disc, with external checks disabled

> 9 tracks saved and checked. Track 7 has inconsistent reads at 02:14.320–02:14.360. No archive file was published for track 7. Retry this track or retain the incomplete session.

### 4. Functional requirements

All requirements through FR-17 are mandatory by 1.0 except explicitly conditional features. Each row supplies an observable acceptance test.

| ID | Behaviour | Acceptance |
|---|---|---|
| FR-01 | Enumerate optical drives, handle empty tray, refresh, insertion, permission denial, ejection and disconnect. Lock one job per drive. | Unplug during a read. Stop issuing reads, preserve completed tracks, record interruption and reject stale completions |
| FR-02 | Read physical TOC, lead-out, audio/data flags and session boundaries where available. Keep physical track numbers. | A data-only disc cannot start. For CD Extra, refuse ambiguous boundaries and never read a data sector as audio |
| FR-03 | Persist per-drive capability profiles with evidence, dated calibration, firmware, transport and signed correction in stereo sample frames. Distinguish unknown from zero. | Changing USB bridge or firmware invalidates qualification. Manual correction is visible in the log |
| FR-04 | Default to Secure. Offer Burst for speed and Test & Copy for two complete comparisons. Show unsupported capability limits before starting. | A single read has no local secure badge. A cached repeat cannot count as independent evidence |
| FR-05 | Compare overlapping reads, bound retries and isolate suspect sectors. Treat available C2 flags as warnings. Record corrected conflicts and unresolved ranges. | An injected wrong sector followed by sufficient independent agreement recovers with history. Alternating results exhaust the budget and block publication |
| FR-06 | Preserve 44,100 Hz, 16-bit stereo. Use index 01 to next index 01, including intervening audio. Read across track boundaries for correction even when selecting one track. | Concatenated tracks equal the reference stream. Selecting only track 2 yields identical bytes to track 2 from a full rip |
| FR-07 | Identify unavailable edges, unknown pre-emphasis and possible hidden audio. Preserve flags where available and explain scope. | No automatic padding. Missing required samples block that track. A pre-emphasised track retains original PCM and a warning |
| FR-08 | Offer lossless FLAC by default, PCM WAV, or both. Always decode final staged output and compare complete PCM with the accepted source. | A changed sample, swapped channel, truncated file or incorrect sample rate prevents publication. A tag change is separately identifiable |
| FR-09 | Optional MP3 from accepted PCM or a rechecked lossless file. Offer LAME V0, V2 and 320 kbps CBR when supported. | No extra optical reads. Validate playback length with encoder delay/padding, tags and decode. MP3 failure leaves the archive intact |
| FR-10 | Calculate MusicBrainz Disc ID locally. Offer exact lookup, then TOC candidates, barcode or manual search. Allow manual entry and offline use. | For two releases with identical TOCs, show country, date, catalogue number, barcode, label, medium and duration differences. Never silently choose between candidates |
| FR-11 | Support compilation artists, track artists, multi-disc sets, Unicode, separate release and original dates, credits, IDs, genre, composer, ISRC when available and manual overrides. | A two-disc compilation retains per-track artist credits and track numbering after reload. Refresh cannot overwrite locked edits |
| FR-12 | Offer Cover Art Archive front artwork by release, local image and no artwork. Preview, replace and remove. | Missing or invalid images leave audio unaffected. Embed selected cover in FLAC/MP3 and optionally save a matching sidecar |
| FR-13 | Preview editable naming templates. Sanitise paths per OS, detect duplicate destinations, reserve space and never silently overwrite. | Duplicate titles, reserved names, traversal, case collisions and a full target produce recoverable errors without modifying existing files |
| FR-14 | Output a human-readable report, structured manifest and optional per-disc CUE for a complete lossless set. Preserve original numbering for partial rips. | A parser resolves every CUE file and index. Partial output lists omitted tracks and cannot claim a full disc |
| FR-15 | Record local checksums, external provider status and output integrity separately. Live AccurateRip is conditional. | Offline and absent entries never become mismatches. A database match cannot hide unresolved reads or a corrupt output |
| FR-16 | Resume at completed track boundaries after restart. Allow retry of failed tracks and new derivatives without re-reading successful tracks when identity is confirmed. | Changed media or settings cannot silently mix sessions. Restart after a crash during finalisation reconciles files and manifest |
| FR-17 | Provide a headless diagnostic interface and GPUI using the same policies. Recheck archived files offline against the saved manifest. | Same synthetic input produces identical evidence in both clients after removing run-specific fields. Missing, retagged and corrupted files have distinct results |

### 5. What a result means

Show separate columns for extraction, reference comparison and file check. The summary prioritises problems. Avoid a single quality percentage.

| Display | Required evidence | Next action |
|---|---|---|
| Secure locally | Complete, aligned coverage under qualified reread policy with known correction, no unresolved ranges | Inspect report or optionally compare externally |
| Recovered locally | Same local criteria, with prior discrepancies resolved | Review recorded ranges |
| Repeated, unconfirmed | Reads agree but cache, alignment capability or correction is unqualified | Calibrate, try a qualified drive or review external evidence |
| Burst | One pass, with no local consensus claim | Repeat in Secure mode |
| Unresolved / interrupted | Missing samples, unresolved conflict, media change or cancellation | Retry. Keep suspect data in private staging only |
| Reference match | Specific provider, algorithm, checksum, applicable track and reported confidence | Retain evidence. A match covers the provider's comparison range |
| Reference mismatch | Valid comparable entries exist, none match | Check pressing, boundaries and drive correction, then retry |
| Not checked / unavailable / absent / incomparable | Disabled, service failure, no entry or unsupported layout respectively | Preserve the actual reason and allow later comparison |
| File checked | Reopened lossless file decodes exactly to accepted PCM | Retain manifest for future checks |
| File failed | Encoding, decoding, format or hash failed | Re-encode from retained source or re-extract |

Only show **complete lossless archive** when all physical audio tracks in the declared supported range have locally secure or recovered results and every requested lossless output passed. Label partial selection, uncertain reads, unsupported regions and reference conflicts prominently. A reference mismatch requires review even if local and file checks pass. Do not imply a complete subchannel or hidden-audio backup. A portable copy has its own success state.

### 6. Output contract and MyMediaScanner

Example for disc two of a compilation with FLAC and portable MP3 enabled

```text
Archive/Various Artists/1998 - Night Sessions/Disc 02/
    01 - Artist A - Opening.flac
    02 - Artist B - Continuum.flac
    cover.jpg
    album.cue
    album.rip.txt
    album.rip.json
Portable/Various Artists/1998 - Night Sessions/Disc 02/
    01 - Artist A - Opening.mp3
    02 - Artist B - Continuum.mp3
```

Use a sibling WAV root when both lossless formats are requested. Keep one CUE per directory. Put the archive root in MyMediaScanner to avoid indexing duplicate portable copies. Use an album or release suffix for distinct editions. For unknown metadata, fall back to a stable disc identifier and physical track number. Keep paths relative inside each archive manifest. Store derivative links in session history or a separate manifest under the portable root.

The current [audio reader](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/core/utils/audio_metadata_reader.dart) recognises FLAC and MP3. The [scanner](https://github.com/bovinemagnet/MyMediaScanner/blob/10991ed209b0abf40804d31b7effdb494b87a44d/lib/domain/usecases/scan_rip_library_usecase.dart) groups CUE sheets by directory. Test a tagged FLAC folder with and without CUE against that revision. Treat WAV recognition and direct JSON evidence import as separate downstream work. Never write to its database directly.

### 7. Quality and release checks

- **Integrity** — zero silent sample alterations in the reference corpus, zero false local secure results in fault fixtures. Record observed failures and limitations per drive. Repeated systematic errors can evade local comparison.
- **Responsiveness** — target p95 under 100 ms for UI interaction under load on a documented reference machine. Acknowledge cancel within 250 ms, show pending device I/O until the command finishes or times out. Report actual timings.
- **Resources** — target under 256 MiB incremental worker memory during an 80-minute single-track test. Stream data, bound queues and preflight temporary plus final space. An 80-minute PCM stream is 846,720,000 bytes. Do not assume FLAC compression savings.
- **Privacy** — no network when offline, no default telemetry, no audio uploads, no serial numbers or absolute home paths in exported diagnostics. Explain identifier lookups. Allow clearing metadata cache and history separately from audio.
- **Accessibility** — test keyboard-only completion, focus order, scaled UI, light and dark themes, screen-reader labels where supported and text alternatives to colour. Record platform gaps.
- **Delivery** — run the architecture test matrix, publish supported OS/drive combinations, package checksums, third-party notices and a troubleshooting guide. Do not claim tested support from compilation alone.

### 8. Backlog after 1.0

1. Full-disc FLAC plus CUE with real index 00/01 detection, hidden track one audio where physically readable and explicit coverage maps.
2. MyMediaScanner import adapter and optional historical EAC/XLD log reader. Add click, pop, clipping and dropout analysis as listening advice. A mastering defect can exist on a perfect rip.
3. Independently qualify CTDB verification before considering repair. Preserve original evidence and write repaired audio to a new location only.
4. Add drive-to-drive comparisons, parallel queues, CD-Text, optional ReplayGain tags, ALAC and Opus through tested adapters. Review demand before adding playback or a library browser.

**Owner decisions still open** — project licence, distribution/signing identities, available test drives, provider agreements and whether to publish reusable Rust crates. These decisions do not block offline fixture work.
