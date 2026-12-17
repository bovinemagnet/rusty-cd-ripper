# Troubleshooting Guide

## Unqualified Drive / "Repeated, unconfirmed" Result
- **Why**: Rusty CD Ripper only awards **Secure locally** when accurate stream behaviour, cache policy (non-caching or validated eviction), and signed sample offset are proven with dated evidence. Changing firmware or a USB bridge invalidates previous qualification.
- **Action**: Run a guided read-only probe, calibrate drive offset against a known pressing, or try a qualified drive.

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
- **Desktop**: Use **Clear Metadata Cache (Keep Audio)** on the **Setup** screen, or **Clear History (Keep Audio)** on the **History** screen.
- **CLI**: Run `rcr clear-cache --cache-db <PATH>` or `rcr clear-history --db <PATH>`. Neither command modifies archived audio files.
