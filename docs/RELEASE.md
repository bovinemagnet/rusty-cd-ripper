# Development packages and release gates

Run `scripts/release-check.sh` (Python 3.11+). This runs the Rust and packaging
tests, builds a native development package, verifies it and smoke-tests the
packaged CLI. Pass a new output parent as its optional argument for repeat runs,
for example `scripts/release-check.sh target/packages/check-2`.

To package an already-tested workspace directly, run
`python3 scripts/package-release.py`. The package script builds the pinned Rust workspace in release mode for
the native host with default features. It produces a ZIP, `SHA256SUMS`, and an
unpacked tree under `target/packages`. Existing packages are never overwritten;
use `--output <new-parent>` for another build.

On macOS the tree contains `Rusty CD Ripper.app`, with the desktop and `rcr` CLI
under `Contents/MacOS`. Linux and Windows use `bin/` and `share/` directories.
The package includes the application licence, locked dependencies, third-party
notices, troubleshooting and these instructions. `BUILD-INFO.json` records the
toolchain, target, default features, Git revision, dirty status, working-source
fingerprint and hashes of every payload file. It deliberately identifies a dirty
development build instead of attributing local changes to the last commit.

The resources directory preserves `docs/` and includes a generated
`third-party/inventory.json`, a readable `third-party/README.md`, notice files and
exact `.crate` source archives for every external crate reported in the build's
Cargo artifact stream. Build scripts and proc macros are included. This is a
conservative compiled-dependency inventory, not a claim about which code survives
linking. Each archive must match its Cargo.lock checksum, and every cached source
file must match the archive byte-for-byte; modified or extra build inputs fail
packaging. Missing cached archives and unsupported source types also fail instead
of producing an incomplete source bundle. Packaging reads the local Cargo registry;
the inventory does not download supplemental evidence at build time.

`third-party/upstream-notices.json` in the repository records supplemental upstream
notice provenance at the VCS revisions embedded in published crates. These files
are copied unchanged. A missing standalone notice in a published crate remains a
review item, even when an upstream document is supplied: some upstream documents
link to licence terms rather than reproducing them. Review items and source/notice
hashes appear per crate in the generated inventory. Source archives preserve
additional embedded notices and headers that a filename scan cannot classify.

Verify a package independently, without a Rust installation:

```sh
python3 scripts/verify-package.py /path/to/package.zip
python3 scripts/verify-package.py /path/to/package.zip --smoke
python3 -m unittest discover -s scripts/tests -v
```

Keep `SHA256SUMS` beside the ZIP. Verification checks the ZIP checksum, rejects
unsafe paths and links before extraction, validates the exact payload file set,
checks executable permissions/app metadata, and verifies dependency evidence
against the bundled lockfile. `--smoke` executes the packaged native CLI using a
temporary synthetic disc and journal; it tests rip, verified export, offline
verification and single-image generation, including exact PCM and disc-two CUE
metadata. It never accesses an optical drive or the user's journal. Only run
`--smoke` on a package you trust: checksums establish integrity, not publisher
authenticity. macOS CI builds and smoke-tests a development package; packaging
regression tests run on all three CI operating systems.

macOS packaging rejects dependencies on non-system dynamic libraries and derives
the minimum OS version from the built executables. That linker minimum is not a
tested support claim. No Developer ID signing or notarization is performed;
the compiler may apply its normal ad-hoc binary signature. External LAME and
FFmpeg executables are not bundled. AccurateRip network lookup remains disabled.
New desktop installations default to `~/Music/Rusty CD Ripper/Archive`; saved
output settings continue to take precedence.

These are development packages. Public distribution still requires clean-machine
desktop launch/install/uninstall checks on each OS, physical-drive qualification,
filesystem/network-share export testing, a complete transitive licence/source
obligation review, and platform signing/notarization decisions. The generated
dependency/source evidence supports that review but does not complete it. No
release is uploaded by these scripts.

# Verified archive transfer

In the desktop, open **History**, choose **Export Verified Copy…** for a saved
session, and select a new destination folder in the native save dialog. Choose
an existing parent and enter a new folder name; do not create that final folder
first. The History panel shows copy/validation progress and the final result.
**Cancel Export** or Escape cancels between file-operation chunks; closing the
window also requests cancellation. **Open Export** reveals a successful copy.
Export works without a disc or drive connected. Only one export runs at a time,
and extraction cannot start while it is active. Cancelling the dialog writes
nothing; an existing destination is refused even if the OS dialog offers to
replace it.

```sh
rcr export-archive /local/album/album.rip.json --output /destination/new-album --json
rcr verify /destination/new-album/album.rip.json --offline --json
```

The destination parent must exist and `new-album` must not exist. This operation
is offline and does not use the optical drive or alter the journal. It copies
all declared FLAC/WAV artifacts, checks their original file hashes and lengths,
then independently decodes the copies against the original PCM hashes and frame
counts. Retagged files must be reconciled separately; their unchanged PCM does
not make them an exact copy of the original archive.

Recognised sidecars (`album.cue`, `album.rip.txt`, `cover.jpg`, `cover.png`,
`cover.webp`) are copied with byte checks; CUE paths must resolve to declared
tracks. Cover/report bytes have no original manifest anchor: their receipt hashes
describe this export's snapshot. Undeclared files and portable derivative trees
are not copied. Export sibling WAV manifests separately. Partial archives are
supported, preserving their partial selection and original extraction confidence.

Everything is staged under a private `.rcr-export-*.partial` sibling directory.
The final directory appears only after verification, using an OS exclusive rename
that cannot replace an existing destination. This requires no hard-link support.
Unsupported filesystem operations fail rather than falling back to a visible
partial copy. Each successful export contains the byte-identical `album.rip.json`
and a separate `export.json` receipt with `status: verified_export`. This status
describes the copy, not a new secure extraction or reference-database match.

Normal cancellation/errors remove staging directories. A forced process kill or
power loss may leave a hidden staging directory; it is not a completed export.
After a directory-sync error at final commit, a complete destination may already
exist: run offline verification before deciding what to do with it. Network-share
durability and exclusive-rename behaviour still require destination-specific
qualification. The receipt is an integrity record, not a signed authenticity
certificate. Keep the original archive until the destination is independently
checked. Desktop and CLI use the same export service and preserve identical
original manifest bytes.

# Single-image FLAC/CUE

`rcr image <album.rip.json> --output <new-directory>` requires a complete lossless
archive whose tracks match the physical TOC. It checks each source file's original
container hash, PCM hash and frame count before assembly, then checks the PCM
again while concatenating and independently decodes the finished image. Changed
or missing sources fail; the original archive is not modified. Output is staged
privately and committed as a complete directory with the same exclusive rename
primitive as archive export. Existing output directories are refused, including
empty folders. A forced interruption can leave a hidden `.rcr-image-*.partial`
directory, but never a completed-looking image directory from that attempt.

The image FLAC and CUE retain disc number/total; the CUE retains per-track titles
and performers. INDEX 01 positions are file-relative, with no 150-sector shift.
HTOA and data sessions remain explicitly described in `coverage.json` rather
than being silently included or padded.

In the desktop, **Review → Export Single-Image FLAC+CUE** runs in the background
with source-checking, encoding, finalizing and validation status. **Cancel Image**
or Escape requests cancellation from any screen; closing the window also cancels.
The app prevents simultaneous image, archive-copy and extraction jobs. Cancellation
uses a separate control from the optical drive, and retry starts with a fresh
control. A failed or cancelled retry does not erase an earlier successful image.

For the CLI, Ctrl-C requests cancellation and exits with code `6` after cleanup.
Human-readable phase updates go to stderr; `--json` keeps stdout reserved for the
final result. SIGINT is tested on macOS; a Win32 Ctrl-C/Ctrl-Break handler is also
implemented, but Windows console behaviour still needs native qualification.
Cancellation is checked between hash/decode/encode chunks and before the exclusive
directory commit. Pending OS file operations and syncs must return first. If the
commit wins a race with cancellation, the operation reports success and preserves
the complete verified image. Forced termination or power loss bypasses this
cooperative cleanup.

# Real MyMediaScanner acceptance

```sh
python3 scripts/check-scanner-interop.py /path/to/MyMediaScanner --dart /path/to/dart
```

This requires a local checkout containing PRD-pinned commit
`10991ed209b0abf40804d31b7effdb494b87a44d`, an existing resolved
`.dart_tool/package_config.json`, and Python 3.12+ for safe tar extraction. It
uses the local dependency cache without fetching packages. Scanner source and
synthetic audio are staged in temporary directories; the checkout and the user's
database are untouched. The check executes the upstream scanner, FLAC reader and
CUE planner, replacing only the repository persistence boundary with an in-memory
capture. It checks initial import and rescan of a two-disc compilation, with and
without CUE, including numbering, Unicode titles, per-track and album artists,
duration, playable paths and absence of duplicate tracks. It also builds and
scans two single-image discs, checking import/rescan, matching FLAC/CUE disc
numbers, per-track performers and exact 0–6 second / 6 seconds–EOF playback spans.

The pinned scanner stores each disc directory as a separate album row. It has no
per-track artist field, so artist preservation is checked at its metadata-reader
boundary. Per-file CUE end times remain null (play to EOF). This acceptance does
not claim support for importing the optional `export-scanner` JSON projection,
quality fields, MP3 or a live database migration.
