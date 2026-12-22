//! Exclusive filesystem commit shared by archive copies and image generation.
use std::path::Path;

/// Standard rename can overwrite an empty directory on Unix. Use exclusive OS
/// primitives, never an exists-check followed by an ordinary rename.
pub fn rename_directory_exclusive(source: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let source = CString::new(source.as_os_str().as_bytes())?;
        let dest = CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: both NUL-terminated paths live through this call. Flags request
        // same-filesystem atomic rename that fails if the destination exists.
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(source.as_ptr(), dest.as_ptr(), libc::RENAME_EXCL) };
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                dest.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
        let dest: Vec<u16> = dest.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: paths are live NUL-terminated UTF-16. No replace or cross-volume
        // copy flags: collision or unsupported directory rename must fail.
        if unsafe { MoveFileExW(source.as_ptr(), dest.as_ptr(), 0) } != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = (source, dest);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "exclusive directory rename unavailable",
        ))
    }
}
