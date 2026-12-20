use rcr_audio::hash_file_sha256;
use rcr_core::{RipManifestV1, validate_safe_relative_path};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum PublishError {
    #[error("operation cancelled")]
    Cancelled,
    #[error(
        "destination does not support atomic no-clobber publication; choose a local filesystem with hard-link support"
    )]
    AtomicCommitUnsupported,
    #[error("destination already exists (no-clobber refused overwrite): {0}")]
    TargetAlreadyExists(PathBuf),
    #[error("path escape or symlink redirection rejected: {0}")]
    UnsafePath(String),
    #[error("insufficient storage capacity: need {required} bytes, available {available} bytes")]
    InsufficientSpace { required: u64, available: u64 },
    #[error(
        "manifest snapshot belongs to another job ({existing_job_id}); refused blind overwrite"
    )]
    ManifestOwnedByAnotherJob { existing_job_id: String },
    #[error("injected crash fault at {0:?}")]
    InjectedCrash(FailPoint),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("audio error: {0}")]
    Audio(#[from] rcr_audio::AudioError),
}

/// Deterministic crash injection points for verifying ADR-08 crash safety & reconciliation!
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailPoint {
    #[default]
    None,
    AfterTempWrite,
    AfterTempSync,
    AfterFileCommit,
    BeforeManifestPublish,
    AfterManifestPublish,
    /// Simulate a filesystem that cannot commit with atomic no-clobber semantics.
    UnsupportedAtomicCommit,
}

/// Canonicalize root and ensure the target relative path stays strictly inside root without traversing symlinks (ADR-08 §1).
pub fn resolve_safe_destination(
    root: &Path,
    rel_dir: &Path,
    rel_file: &Path,
) -> Result<PathBuf, PublishError> {
    validate_safe_relative_path(rel_dir).map_err(|e| PublishError::UnsafePath(e.to_string()))?;
    validate_safe_relative_path(rel_file).map_err(|e| PublishError::UnsafePath(e.to_string()))?;

    std::fs::create_dir_all(root)?;
    let canon_root = std::fs::canonicalize(root)?;

    // Walk every existing component under canon_root to reject any symlink redirection!
    let mut cur = canon_root.clone();
    for comp in rel_dir.components() {
        cur.push(comp);
        if cur.exists() {
            let meta = std::fs::symlink_metadata(&cur)?;
            if meta.file_type().is_symlink() {
                return Err(PublishError::UnsafePath(format!(
                    "symlink redirection rejected at {}",
                    cur.display()
                )));
            }
        }
    }
    let final_path = cur.join(rel_file);
    if final_path.exists() {
        let meta = std::fs::symlink_metadata(&final_path)?;
        if meta.file_type().is_symlink() {
            return Err(PublishError::UnsafePath(format!(
                "symlink target rejected at {}",
                final_path.display()
            )));
        }
    }
    Ok(final_path)
}

/// Query available unprivileged disk space in bytes on the filesystem containing `path`
/// (walking up to the nearest existing ancestor directory when `path` does not exist yet).
pub fn query_available_space_bytes(path: &Path) -> Option<u64> {
    let mut cur = path;
    while !cur.exists() {
        cur = cur.parent()?;
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(cur.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc == 0 {
            let block_size = if stat.f_frsize > 0 {
                stat.f_frsize as u64
            } else {
                stat.f_bsize as u64
            };
            Some((stat.f_bavail as u64).saturating_mul(block_size))
        } else {
            None
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = cur
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut total_free = 0u64;
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut total_free) };
        if ok != 0 { Some(avail) } else { None }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = cur;
        None
    }
}

/// Preflight storage capacity check (PRD §7: never assumes FLAC compression savings; accounts for Test & Copy 2x spools).
pub fn preflight_capacity(
    required_bytes: u64,
    simulated_available_bytes: Option<u64>,
) -> Result<(), PublishError> {
    if let Some(avail) = simulated_available_bytes
        && avail < required_bytes
    {
        return Err(PublishError::InsufficientSpace {
            required: required_bytes,
            available: avail,
        });
    }
    Ok(())
}

/// Real OS preflight capacity check across one or more target/scratch paths (PRD FR-13, §7 Resources; ADR-08 §1).
pub fn preflight_capacity_for_paths(
    paths: &[&Path],
    required_bytes: u64,
    simulated_available_bytes: Option<u64>,
) -> Result<(), PublishError> {
    if let Some(avail) = simulated_available_bytes {
        if avail < required_bytes {
            return Err(PublishError::InsufficientSpace {
                required: required_bytes,
                available: avail,
            });
        }
        return Ok(());
    }
    for path in paths {
        if let Some(avail) = query_available_space_bytes(path)
            && avail < required_bytes
        {
            return Err(PublishError::InsufficientSpace {
                required: required_bytes,
                available: avail,
            });
        }
    }
    Ok(())
}

/// Verify whether an existing `album.rip.json` in `dir` belongs to `job_id`.
/// - Returns `Ok(true)` if `album.rip.json` exists AND belongs to `job_id` (safe to replace job-owned sidecars),
///   OR if `album.rip.json` does not exist yet AND `is_resuming_same_job_dir` is true (e.g., recovering from a crash
///   at `BeforeManifestPublish` after this job already wrote sidecars).
/// - Returns `Ok(false)` if `album.rip.json` does not exist yet on a fresh job (strict no-clobber required!).
/// - Returns `Err(PublishError::TargetAlreadyExists)` if `album.rip.json` exists and belongs to a different job or is unreadable!
pub fn verify_job_owns_directory(
    dir: &Path,
    job_id: &str,
    is_resuming_same_job_dir: bool,
) -> Result<bool, PublishError> {
    let mp = dir.join("album.rip.json");
    if !mp.exists() {
        return Ok(is_resuming_same_job_dir);
    }
    let raw =
        std::fs::read_to_string(&mp).map_err(|_| PublishError::TargetAlreadyExists(mp.clone()))?;
    let existing: RipManifestV1 =
        serde_json::from_str(&raw).map_err(|_| PublishError::TargetAlreadyExists(mp.clone()))?;
    if existing.job_id == job_id {
        Ok(true)
    } else {
        Err(PublishError::TargetAlreadyExists(mp))
    }
}

/// Atomic no-clobber publication of a staged file onto the destination filesystem (ADR-08 §2).
///
/// Steps:
/// 1. Check destination does not already exist (or if `reconcile_expected_sha` matches existing file, return idempotently!).
/// 2. Write unique temp file in destination directory -> flush -> `sync_all`.
/// 3. Commit via `hard_link(temp, dest)` (strict OS-level no-clobber!) and remove temp file.
/// 4. Sync parent directory where supported.
pub fn publish_file_no_clobber(
    staged_src: &Path,
    dest: &Path,
    expected_sha256: &str,
    allow_reconcile_same_hash: bool,
    fail_point: FailPoint,
) -> Result<(), PublishError> {
    publish_file_no_clobber_cancellable(
        staged_src,
        dest,
        expected_sha256,
        allow_reconcile_same_hash,
        fail_point,
        &|| false,
    )
}

pub(crate) fn publish_file_no_clobber_cancellable(
    staged_src: &Path,
    dest: &Path,
    expected_sha256: &str,
    allow_reconcile_same_hash: bool,
    fail_point: FailPoint,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), PublishError> {
    if cancelled() {
        return Err(PublishError::Cancelled);
    }
    if dest.exists() {
        if allow_reconcile_same_hash
            && let Ok((existing_sha, _)) = hash_file_sha256(dest)
            && existing_sha == expected_sha256
        {
            // Crash-recovery idempotent reconciliation by verified hash (ADR-08 §3)!
            return Ok(());
        }
        return Err(PublishError::TargetAlreadyExists(dest.to_path_buf()));
    }

    let parent = dest
        .parent()
        .ok_or_else(|| PublishError::UnsafePath("destination has no parent directory".into()))?;
    std::fs::create_dir_all(parent)?;

    let tmp_name = format!(
        ".rcr-tmp-{}-{}",
        Uuid::new_v4().simple(),
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("file")
    );
    let tmp_path = parent.join(tmp_name);

    {
        let mut src = File::open(staged_src)?;
        let mut tmp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut buf = [0u8; 64 * 1024];
        let mut copied_hash = rcr_core::StreamingSha256::new();
        loop {
            if cancelled() {
                drop(tmp);
                let _ = std::fs::remove_file(&tmp_path);
                return Err(PublishError::Cancelled);
            }
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            tmp.write_all(&buf[..n])?;
            copied_hash.update(&buf[..n]);
        }
        if copied_hash.finalize_hex() != expected_sha256 {
            drop(tmp);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PublishError::UnsafePath(
                "staged file changed before publication".into(),
            ));
        }
        tmp.flush()?;
        if fail_point == FailPoint::AfterTempWrite {
            return Err(PublishError::InjectedCrash(FailPoint::AfterTempWrite));
        }
        tmp.sync_all()?;
        if fail_point == FailPoint::AfterTempSync {
            return Err(PublishError::InjectedCrash(FailPoint::AfterTempSync));
        }
    }

    // Strict OS-level no-clobber commit via hard_link! Fails atomically if dest appeared concurrently.
    if cancelled() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(PublishError::Cancelled);
    }
    let link_res = if fail_point == FailPoint::UnsupportedAtomicCommit {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    } else {
        std::fs::hard_link(&tmp_path, dest)
    };
    match link_res {
        Ok(()) => {
            let _ = std::fs::remove_file(&tmp_path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PublishError::TargetAlreadyExists(dest.to_path_buf()));
        }
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PublishError::AtomicCommitUnsupported);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(PublishError::Io(e));
        }
    }

    sync_dir_best_effort(parent);

    if fail_point == FailPoint::AfterFileCommit {
        return Err(PublishError::InjectedCrash(FailPoint::AfterFileCommit));
    }

    Ok(())
}

/// Publish raw bytes (such as `cover.jpg` or `album.cue` or `album.rip.txt`) using atomic no-clobber.
pub fn publish_bytes_no_clobber(
    bytes: &[u8],
    dest: &Path,
    allow_replace_if_job_owned: bool,
) -> Result<(), PublishError> {
    if dest.exists() && !allow_replace_if_job_owned {
        return Err(PublishError::TargetAlreadyExists(dest.to_path_buf()));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| PublishError::UnsafePath("destination has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let tmp_path = parent.join(format!(".rcr-tmp-{}", Uuid::new_v4().simple()));
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.flush()?;
        f.sync_all()?;
    }
    if allow_replace_if_job_owned {
        std::fs::rename(&tmp_path, dest)?;
    } else {
        let res = std::fs::hard_link(&tmp_path, dest);
        let _ = std::fs::remove_file(&tmp_path);
        match res {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(PublishError::TargetAlreadyExists(dest.to_path_buf()));
            }
            Err(e) => return Err(PublishError::Io(e)),
        }
    }
    sync_dir_best_effort(parent);
    Ok(())
}

/// Publish `album.rip.json` LAST (ADR-08 §3).
/// Only replaces an existing manifest if it is verified to belong to the SAME `job_id`!
pub fn publish_manifest_snapshot(
    manifest: &RipManifestV1,
    dest: &Path,
    fail_point: FailPoint,
) -> Result<(), PublishError> {
    if fail_point == FailPoint::BeforeManifestPublish {
        return Err(PublishError::InjectedCrash(
            FailPoint::BeforeManifestPublish,
        ));
    }

    let replace_owned = dest.exists();
    if replace_owned {
        let existing_raw = std::fs::read_to_string(dest)?;
        let existing: RipManifestV1 = serde_json::from_str(&existing_raw).map_err(|_| {
            PublishError::ManifestOwnedByAnotherJob {
                existing_job_id: "unparseable-existing-file".into(),
            }
        })?;
        if existing.job_id != manifest.job_id {
            return Err(PublishError::ManifestOwnedByAnotherJob {
                existing_job_id: existing.job_id,
            });
        }
    }

    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| PublishError::UnsafePath(e.to_string()))?;
    publish_bytes_no_clobber(json.as_bytes(), dest, replace_owned)?;

    if fail_point == FailPoint::AfterManifestPublish {
        return Err(PublishError::InjectedCrash(FailPoint::AfterManifestPublish));
    }
    Ok(())
}

/// Remove any orphaned `.rcr-tmp-*` files left behind by an interrupted publication crash.
pub fn cleanup_stale_temp_files(dir: &Path) -> usize {
    let mut removed = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(".rcr-tmp-")
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    removed
}

fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn cancelled_copy_and_unsupported_commit_never_expose_final_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("source");
        let dest = dir.path().join("archive.flac");
        std::fs::write(&src, vec![42; 256 * 1024]).unwrap();
        let (sha, _) = hash_file_sha256(&src).unwrap();
        let checks = Cell::new(0);
        let cancelled = || {
            checks.set(checks.get() + 1);
            checks.get() >= 4
        };
        assert!(matches!(
            publish_file_no_clobber_cancellable(
                &src,
                &dest,
                &sha,
                false,
                FailPoint::None,
                &cancelled
            ),
            Err(PublishError::Cancelled)
        ));
        assert!(!dest.exists());
        assert!(matches!(
            publish_file_no_clobber(&src, &dest, &sha, false, FailPoint::UnsupportedAtomicCommit),
            Err(PublishError::AtomicCommitUnsupported)
        ));
        assert!(!dest.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        publish_file_no_clobber(&src, &dest, &sha, false, FailPoint::None).unwrap();
        assert_eq!(hash_file_sha256(&dest).unwrap().0, sha);
    }
}
