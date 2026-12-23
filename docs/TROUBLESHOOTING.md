# Troubleshooting Guide

For archive transfer and package-specific limitations, see [Release and export
instructions](RELEASE.md). `rcr export-archive` provides verified offline transfer
to a new directory without hard links; it still requires exclusive directory
rename support from the destination filesystem.

## Unqualified Drive / "Repeated, unconfirmed" Result
- **Why**: Rusty CD Ripper only awards **Secure locally** when accurate stream behaviour, cache policy (non-caching or validated eviction), and signed sample offset are proven with dated evidence. Changing firmware or a USB bridge invalidates previous qualification.
- **Action**: Complete both steps below, or try a qualified drive. They can be done in either order.
  1. **Test the drive.** Insert a clean audio CD with at least 7 minutes of audio, then choose **Test Drive for Secure Mode** on the **Setup** screen or run `rcr probe --drive <ID> --qualify --db <PATH>`. It takes a minute or more and only reads the disc. It measures how much other audio must be read before the drive rereads from the disc, and whether audio stays aligned after a seek. The command exits with `0` if both are proven and `3` if not.
  2. **Calibrate the offset.** Run `rcr calibrate --drive <ID> --reference-pcm <FILE> --db <PATH>` with a lossless rip of the disc's first track that was made on a different drive with its offset corrected. A rip from the same drive matches whatever offset it was made with, and proves nothing. A reference with an `album.rip.json` beside it is refused if it came from the same drive model or from a drive with an unmeasured offset. For any other reference, the command asks you to confirm its origin with `--reference-is-independent`.
- **The drive test did not pass**: A scratched or short disc, or a cancelled test, leaves the saved result unchanged. A drive that never shows a faster cached reread, or whose cache is much larger than 4 MB, may not be provable by this test and then stays unqualified. In simulation a 4 MB cache passes and a 9 MB cache does not.
- **Interrupted sessions**: The drive test changes the saved evidence for the drive, so a session interrupted before the test cannot be resumed after it. Finish or restart such sessions first.

## Unresolved Edge Samples (Unavailable Lead-In / Lead-Out)
- **Why**: Your drive's non-zero sample offset requires reading past LBA 0 (negative offset) or past audio lead-out (positive offset), and the drive cannot overread into lead-in/lead-out. Rusty CD Ripper never inserts silent zero-padding.
- **Action**: Use a drive capable of overreading lead-in/lead-out, or verify whether the missing edge is acceptable before retrying on another drive.

## Reference Mismatch Despite "Secure locally"
- **Why**: A drive can read a damaged disc with repeatable systematic error, or you may have a different pressing/offset. Local agreement and external reference verification are intentionally kept separate.
- **Action**: Verify pressing edition, track boundaries, and drive offset correction, then re-extract or compare on a second drive.

## Offline Verification Diagnoses
- **`verified`**: Both the file SHA-256 and decoded canonical PCM SHA-256 match `album.rip.json`.
- **`retagged`**: Decoded canonical PCM is bit-for-bit identical to the original archive, while container metadata/tags changed.
- **`corrupted`**: File failed decoding or decoded PCM differs from the archived digest.
- **`missing`**: File referenced by `album.rip.json` is missing from disk.

## Portable MP3 Encoding Unavailable
- **Why**: Optional MP3 derivatives require `lame` on `PATH`.
- **Action**: Install LAME (`brew install lame` on macOS, `apt install lame` / `pacman -S lame` on Linux). MP3 failure never affects or invalidates your lossless FLAC/WAV archive.

## Optical Drive Permissions (Linux & macOS)
- **Linux**: Ensure your user belongs to the `cdrom` or `optical` group (e.g. `sudo usermod -aG optical $USER` on Arch/Garuda, then re-login). Never run the GPUI desktop app permanently as `root`.
- **macOS**: Raw optical devices (`/dev/rdiskN`) are owned by the logged-in console user (`operator` group) when an audio CD is mounted. If access is denied, ensure no other disc ripper holds an exclusive lock on the drive.

## Clearing Metadata Cache or Session History Without Deleting Audio
- **Desktop**: Use **Clear Metadata Cache (Keep Audio)** on the **Setup** screen, or **Clear History (Keep Archived Files)** on the **History** screen.
- **CLI**: Run `rcr clear-cache --cache-db <PATH>` or `rcr clear-history --db <PATH>`. Neither modifies archived audio files. Clearing history also deletes audio kept for a retry (see below).

## A Track Was Read but Could Not Be Saved
- If saving fails, is cancelled or is cut short because the application crashes or is force-quit after a track has been read, its audio is kept. Fix the problem, then resume the job: the disc is checked, the kept audio is compared with its recorded SHA-256, and the track is saved without being read again. The manifest carries a warning that says so.
- Kept audio is in a folder beside the journal, named after it with the extension `failed-tracks`. It is limited to 512 MiB, and the oldest is removed first. The track being saved may briefly take it over that limit; if the folder is already over it, that track is kept only if saving fails, not if the application is killed. It is deleted once the track is saved, or when session history is cleared.
- A track with unresolved sectors keeps a report but no audio, and a retry reads the whole track. A track that was still being read when the application stopped is also read again from the start. Nothing is kept if the session has no journal file. If temporary files are on a different disk from the journal, nothing is kept when that would leave less than 64 MiB free on the journal's disk.

## Resume Settings Changed or Legacy Session
- Resume freezes the original track selection, metadata, output formats and roots, naming, extraction policy, and drive correction/capabilities. Restore those settings before retrying. Desktop History restores the saved request automatically; changing extraction settings requires a new job.
- Journals migrate to schema v3 with a backup that includes committed WAL data. Older jobs without frozen settings, or jobs without an original disc PCM anchor, cannot be safely resumed. Existing archives remain available for offline verification and portable re-encoding.
- Manual disc metadata is saved locally and survives refresh and restart. Discard restores the saved baseline; clearing session history does not delete these metadata drafts or audio.

## Destination Does Not Support Atomic Publication
- Audio publication requires atomic no-clobber hard links on the destination filesystem. Unsupported filesystems fail without writing a partial file at its final filename; the same rule applies to ALAC/Opus derivatives.
- Choose a supported local archive destination. A separate verified-export workflow for network shares and filesystems without these guarantees remains future work.
