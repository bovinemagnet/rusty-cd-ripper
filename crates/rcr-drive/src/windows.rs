//! Windows `IOCTL_CDROM_RAW_READ` / `IOCTL_CDROM_READ_TOC` structures, cross-platform parsers,
//! and Win32 optical drive adapter (A10, ADR-03).
//!
//! All `unsafe` Win32 calls are isolated inside `#[cfg(target_os = "windows")]` with documented invariants.
//! The `CDROM_TOC` parser and `RAW_READ_INFO` builder are compiled and tested on all platforms.

use rcr_core::{
    AudioFlags, DriveError, Lba, RawToc, RawTocTrack, ReadRequest, TrackKind, TrackNumber, TriState,
};

pub const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
pub const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403E;
pub const IOCTL_CDROM_READ_TOC_EX: u32 = 0x0002_4054;
pub const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
pub const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;
pub const CDROM_TRACK_MODE_CDDA: u32 = 2; // CDDA track mode in Windows RAW_READ_INFO

/// Cross-platform parser for Windows `STORAGE_DEVICE_DESCRIPTOR` (from `IOCTL_STORAGE_QUERY_PROPERTY`).
/// Extracts VendorId, ProductId, ProductRevision, and BusType (deliberately ignoring SerialNumberOffset, FR-03 & PRD §7 Privacy!).
pub fn parse_windows_storage_device_descriptor(
    buf: &[u8],
) -> Option<(String, String, String, rcr_core::Transport)> {
    // STORAGE_DEVICE_DESCRIPTOR fixed header is 36 bytes:
    // 0..4 Version, 4..8 Size, 8 DeviceType, 9 DeviceTypeModifier, 10 RemovableMedia, 11 CommandQueueing,
    // 12..16 VendorIdOffset, 16..20 ProductIdOffset, 20..24 ProductRevisionOffset, 24..28 SerialNumberOffset,
    // 28..32 BusType (u32 LE)
    if buf.len() < 32 {
        return None;
    }
    let read_cstr = |off_bytes: [u8; 4]| -> String {
        let off = u32::from_le_bytes(off_bytes) as usize;
        if off == 0 || off >= buf.len() {
            return String::new();
        }
        let slice = &buf[off..];
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        String::from_utf8_lossy(&slice[..end]).trim().to_string()
    };
    let vendor = read_cstr([buf[12], buf[13], buf[14], buf[15]]);
    let model = read_cstr([buf[16], buf[17], buf[18], buf[19]]);
    let firmware = read_cstr([buf[20], buf[21], buf[22], buf[23]]);
    let bus_type = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
    let transport = match bus_type {
        0x01 => rcr_core::Transport::Scsi,
        0x02 => rcr_core::Transport::Atapi,
        0x03 => rcr_core::Transport::Atapi, // ATA
        0x07 => rcr_core::Transport::Usb,
        0x0B => rcr_core::Transport::Sata,
        _ => rcr_core::Transport::Unknown,
    };
    Some((
        if vendor.is_empty() {
            "Unknown".into()
        } else {
            vendor
        },
        if model.is_empty() {
            "Optical".into()
        } else {
            model
        },
        if firmware.is_empty() {
            "unknown".into()
        } else {
            firmware
        },
        transport,
    ))
}

/// Windows `RAW_READ_INFO` layout for `IOCTL_CDROM_RAW_READ` (2048-byte DiskOffset addressing!).
/// Note ADR-03: Windows `RAW_READ_INFO.DiskOffset` uses **2048-byte** sector units (`lba * 2048`),
/// NOT 2352-byte CD-DA bytes, even though each returned sector is 2352 bytes!
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinRawReadInfo {
    pub disk_offset: i64,
    pub sector_count: u32,
    pub track_mode: u32,
}

impl WinRawReadInfo {
    pub fn for_cdda(start_lba: Lba, sector_count: u32) -> Result<Self, DriveError> {
        if start_lba.0 < 0 {
            return Err(DriveError::Uncorrectable {
                lba: start_lba.0,
                detail: "Windows IOCTL_CDROM_RAW_READ requires non-negative LBA".into(),
            });
        }
        Ok(Self {
            // Windows DiskOffset = LBA * 2048 (cooked sector unit) per Microsoft DDI docs!
            disk_offset: (start_lba.0 as i64) * 2048,
            sector_count,
            track_mode: CDROM_TRACK_MODE_CDDA,
        })
    }
}

/// Map a failed `IOCTL_CDROM_RAW_READ` to the domain error that decides whether reads continue (FR-01).
/// Codes: <https://learn.microsoft.com/en-us/windows/win32/debug/system-error-codes>.
/// Not yet confirmed by unplugging a physical Windows drive.
pub fn map_win32_read_error(err: u32, req: &ReadRequest) -> DriveError {
    match err {
        // ERROR_NOT_READY, ERROR_NO_MEDIA_IN_DRIVE
        21 | 1112 => DriveError::NoMedia,
        // ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED
        55 | 1167 => DriveError::Disconnected,
        // ERROR_MEDIA_CHANGED
        1110 => DriveError::MediaChanged {
            expected: req.expected_generation,
            actual: req.expected_generation + 1,
        },
        // ERROR_CRC, ERROR_IO_DEVICE
        23 | 1117 => DriveError::Uncorrectable {
            lba: req.start_lba.0,
            detail: format!("Win32 CRC/I/O error {err}"),
        },
        _ => DriveError::Fatal(format!("IOCTL_CDROM_RAW_READ failed (Win32 error {err})")),
    }
}

/// Cross-platform parser for Windows `CDROM_TOC` (returned by `IOCTL_CDROM_READ_TOC`).
/// Header: `Length: [u8; 2]` (BE), `FirstTrack: u8`, `LastTrack: u8`.
/// TrackData[100]: each 8 bytes: `Reserved`, `Control(low 4)|Adr(high 4)`, `TrackNumber`, `Reserved1`, `Address: [u8; 4]` (0, M, S, F).
pub fn parse_windows_cdrom_toc(buf: &[u8]) -> Result<RawToc, DriveError> {
    if buf.len() < 4 {
        return Err(DriveError::Fatal(
            "Windows CDROM_TOC shorter than 4-byte header".into(),
        ));
    }
    let declared = u16::from_be_bytes([buf[0], buf[1]]) as usize + 2;
    let usable = declared.min(buf.len());
    if usable < 4 {
        return Err(DriveError::Fatal("Windows CDROM_TOC length invalid".into()));
    }
    let first_raw = buf[2];
    let last_raw = buf[3];
    let entries = &buf[4..usable];
    let count = entries.len() / 8;

    let mut tracks = Vec::new();
    let mut lead_out: Option<Lba> = None;

    for i in 0..count {
        let d = &entries[i * 8..(i + 1) * 8];
        let control = d[1] & 0x0F;
        let track_num = d[2];
        // Address[0..4] = [0, M, S, F]
        let abs_sectors = ((d[5] as i32) * 60 + (d[6] as i32)) * 75 + (d[7] as i32);
        let lba = Lba(abs_sectors - 150);

        if track_num == 0xAA {
            lead_out = Some(lba);
            continue;
        }
        if let Ok(tn) = TrackNumber::new(track_num) {
            let is_data = (control & 0x04) != 0;
            tracks.push(RawTocTrack {
                number: tn,
                start_lba: lba,
                kind: if is_data {
                    TrackKind::Data
                } else {
                    TrackKind::Audio
                },
                session: 1,
                flags: AudioFlags {
                    pre_emphasis: if is_data {
                        TriState::Unknown
                    } else if (control & 0x01) != 0 {
                        TriState::True
                    } else {
                        TriState::False
                    },
                    four_channel: if is_data {
                        TriState::Unknown
                    } else if (control & 0x08) != 0 {
                        TriState::True
                    } else {
                        TriState::False
                    },
                    copy_permitted: if (control & 0x02) != 0 {
                        TriState::True
                    } else {
                        TriState::False
                    },
                    provenance: "windows-ioctl-cdrom-read-toc".into(),
                },
                isrc: None,
            });
        }
    }

    if tracks.is_empty() {
        return Err(DriveError::NoMedia);
    }
    let lead_out_lba = lead_out
        .ok_or_else(|| DriveError::Fatal("Windows CDROM_TOC missing 0xAA lead-out".into()))?;
    let first_track =
        TrackNumber::new(first_raw).unwrap_or_else(|_| tracks.first().expect("non-empty").number);
    let last_track =
        TrackNumber::new(last_raw).unwrap_or_else(|_| tracks.last().expect("non-empty").number);

    Ok(RawToc {
        first_track,
        last_track,
        lead_out_lba,
        audio_session_lead_out_lba: None,
        tracks,
        media_catalog_number: None,
    })
}

#[cfg(target_os = "windows")]
pub mod win32 {
    use super::*;
    use crate::platform::{DiscoveredDrive, unqualified_physical_profile};
    use rcr_core::{
        BYTES_PER_SECTOR, C2Availability, DiscLayout, DiscSnapshot, Drive, DriveProfile,
        GuardAvailability, IoProvenance, Observation, ObservationStatus, Transport,
    };
    use std::ffi::c_void;
    use std::time::Instant;

    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const DRIVE_CDROM: u32 = 5;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;
        fn DeviceIoControl(
            h_device: Handle,
            dw_io_control_code: u32,
            lp_in_buffer: *const c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn GetLastError() -> u32;
    }

    pub fn discover_windows_optical_drives() -> Vec<DiscoveredDrive> {
        let mut out = Vec::new();
        for letter in b'A'..=b'Z' {
            let root: Vec<u16> = vec![letter as u16, b':' as u16, b'\\' as u16, 0];
            // SAFETY: `root` is a valid NUL-terminated UTF-16 Windows root path.
            let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
            if dtype == DRIVE_CDROM {
                let ch = letter as char;
                let dev_path = format!(r"\\.\{ch}:");
                let (vendor, model, firmware, transport) = query_windows_device_identity(&dev_path)
                    .unwrap_or_else(|| {
                        (
                            "Windows".into(),
                            format!("Optical-{ch}"),
                            "unknown".into(),
                            Transport::Unknown,
                        )
                    });
                let mut profile = unqualified_physical_profile(vendor, model, firmware, transport);
                profile.caps.max_sectors_per_read = 16;
                out.push(DiscoveredDrive {
                    id: format!("windows:{ch}"),
                    device_path: dev_path,
                    platform: "windows".into(),
                    profile,
                    hardware_qualified: false,
                    notes: "Windows IOCTL_CDROM_RAW_READ optical device; starts unqualified until hardware-tested".into(),
                });
            }
        }
        out
    }

    #[repr(C)]
    struct StoragePropertyQuery {
        property_id: u32,
        query_type: u32,
        additional_parameters: [u8; 4],
    }

    fn query_windows_device_identity(
        dev_path: &str,
    ) -> Option<(String, String, String, Transport)> {
        let wide: Vec<u16> = dev_path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: Valid NUL-terminated UTF-16 path; metadata-only handle (access = 0) closed before return.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        let query = StoragePropertyQuery {
            property_id: 0, // StorageDeviceProperty
            query_type: 0,  // PropertyStandardQuery
            additional_parameters: [0; 4],
        };
        let mut out_buf = vec![0u8; 1024];
        let mut returned = 0u32;
        // SAFETY: `query` and `out_buf` are valid buffers across `DeviceIoControl`.
        let ok = unsafe {
            DeviceIoControl(
                handle,
                IOCTL_STORAGE_QUERY_PROPERTY,
                &query as *const StoragePropertyQuery as *const c_void,
                std::mem::size_of::<StoragePropertyQuery>() as u32,
                out_buf.as_mut_ptr() as *mut c_void,
                out_buf.len() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        // SAFETY: Closing valid handle opened above.
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        parse_windows_storage_device_descriptor(&out_buf[..(returned as usize).min(out_buf.len())])
    }

    pub struct Win32OpticalDrive {
        id: String,
        device_path: String,
        profile: DriveProfile,
        handle: Handle,
        media_generation: u64,
        last_toc_fp: Option<String>,
    }

    // SAFETY: Win32 file handle is owned exclusively by one blocking drive thread (ADR-01).
    unsafe impl Send for Win32OpticalDrive {}

    impl Drop for Win32OpticalDrive {
        fn drop(&mut self) {
            if self.handle != INVALID_HANDLE_VALUE && !self.handle.is_null() {
                // SAFETY: Handle opened by `CreateFileW` and owned exclusively by `self`.
                unsafe {
                    CloseHandle(self.handle);
                }
            }
        }
    }

    impl Win32OpticalDrive {
        pub fn open(info: DiscoveredDrive) -> Result<Self, DriveError> {
            let mut wide: Vec<u16> = info.device_path.encode_utf16().collect();
            wide.push(0);
            // SAFETY: `wide` is a valid NUL-terminated UTF-16 device path (`\\.\D:`).
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null_mut(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                // SAFETY: Reading thread-local Win32 error code immediately after failed call.
                let err = unsafe { GetLastError() };
                return match err {
                    5 => Err(DriveError::PermissionDenied(format!(
                        "access denied opening {} (Win32 error {err})",
                        info.device_path
                    ))),
                    2 | 21 => Err(DriveError::NoMedia),
                    _ => Err(DriveError::Fatal(format!(
                        "CreateFileW({}) failed with Win32 error {err}",
                        info.device_path
                    ))),
                };
            }
            Ok(Self {
                id: info.id,
                device_path: info.device_path,
                profile: info.profile,
                handle,
                media_generation: 1,
                last_toc_fp: None,
            })
        }
    }

    impl Drive for Win32OpticalDrive {
        fn id(&self) -> &str {
            &self.id
        }

        fn profile(&self) -> DriveProfile {
            self.profile.clone()
        }

        fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
            let mut buf = vec![0u8; 804];
            let mut returned: u32 = 0;
            // SAFETY: Valid `DeviceIoControl` call for `IOCTL_CDROM_READ_TOC` with output buffer.
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    IOCTL_CDROM_READ_TOC,
                    std::ptr::null(),
                    0,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return match err {
                    21 | 1112 => Err(DriveError::NoMedia),
                    55 | 1167 => Err(DriveError::Disconnected),
                    5 => Err(DriveError::PermissionDenied(format!("Win32 error {err}"))),
                    _ => Err(DriveError::Fatal(format!(
                        "IOCTL_CDROM_READ_TOC failed (Win32 error {err})"
                    ))),
                };
            }
            let mut raw_toc = parse_windows_cdrom_toc(&buf[..returned as usize])?;
            // FR-02: Query Full TOC via IOCTL_CDROM_READ_TOC_EX (Format 2, MSF=1) for CD-Extra audio lead-out!
            #[repr(C)]
            struct CdromReadTocEx {
                format_and_msf: u8, // low 4 bits = Format (2 = FULL_TOC), bit 7 = Msf (1)
                session_track: u8,
                reserved2: u8,
                reserved3: u8,
            }
            let toc_ex_req = CdromReadTocEx {
                format_and_msf: 0x82,
                session_track: 1,
                reserved2: 0,
                reserved3: 0,
            };
            let mut full_buf = vec![0u8; 4096];
            let mut full_ret: u32 = 0;
            // SAFETY: Valid IOCTL_CDROM_READ_TOC_EX buffers across DeviceIoControl.
            let ok_ex = unsafe {
                DeviceIoControl(
                    self.handle,
                    IOCTL_CDROM_READ_TOC_EX,
                    &toc_ex_req as *const CdromReadTocEx as *const c_void,
                    std::mem::size_of::<CdromReadTocEx>() as u32,
                    full_buf.as_mut_ptr() as *mut c_void,
                    full_buf.len() as u32,
                    &mut full_ret,
                    std::ptr::null_mut(),
                )
            };
            if ok_ex != 0 {
                raw_toc.audio_session_lead_out_lba = crate::linux::parse_mmc_full_toc_audio_leadout(
                    &full_buf[..(full_ret as usize).min(full_buf.len())],
                );
            }
            let layout = DiscLayout::from_raw_toc(raw_toc.clone())
                .map_err(|e| DriveError::Unsupported(format!("invalid disc layout: {e}")))?;
            if let Some(ref prev) = self.last_toc_fp
                && prev != &layout.toc_fingerprint
            {
                self.media_generation += 1;
            }
            self.last_toc_fp = Some(layout.toc_fingerprint.clone());
            Ok(DiscSnapshot {
                media_generation: self.media_generation,
                raw_toc,
                layout,
                guards: GuardAvailability::default(),
            })
        }

        fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
            if req.expected_generation != self.media_generation {
                return Err(DriveError::MediaChanged {
                    expected: req.expected_generation,
                    actual: self.media_generation,
                });
            }
            let started = Instant::now();
            let raw_info = WinRawReadInfo::for_cdda(req.start_lba, req.sector_count)?;
            let expected = (req.sector_count as usize) * BYTES_PER_SECTOR;
            let mut out = vec![0u8; expected];
            let mut returned: u32 = 0;
            // SAFETY: `raw_info` matches `RAW_READ_INFO` and `out` is sized for `sector_count * 2352` bytes.
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    IOCTL_CDROM_RAW_READ,
                    (&raw_info as *const WinRawReadInfo) as *const c_void,
                    std::mem::size_of::<WinRawReadInfo>() as u32,
                    out.as_mut_ptr() as *mut c_void,
                    out.len() as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(map_win32_read_error(err, &req));
            }
            if returned as usize != expected {
                return Err(DriveError::ShortTransfer {
                    expected,
                    actual: returned as usize,
                });
            }
            Ok(Observation {
                request_id: req.request_id,
                media_generation: self.media_generation,
                actual_start_lba: req.start_lba,
                sector_count: req.sector_count,
                data: out,
                status: ObservationStatus::Ok,
                c2_availability: C2Availability::Unavailable,
                c2_sector_alerts: Vec::new(),
                provenance: IoProvenance {
                    backend_name: format!("windows-cdrom-raw-read:{}", self.device_path),
                    hidden_retries_possible: false,
                    served_from_cache_suspected: false,
                },
                elapsed_ms,
            })
        }

        fn eject(&mut self) -> Result<(), DriveError> {
            let mut returned: u32 = 0;
            // SAFETY: Valid `IOCTL_STORAGE_EJECT_MEDIA` call on owned optical handle.
            let ok = unsafe {
                DeviceIoControl(
                    self.handle,
                    IOCTL_STORAGE_EJECT_MEDIA,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(DriveError::Fatal(format!(
                    "IOCTL_STORAGE_EJECT_MEDIA failed (Win32 error {err})"
                )));
            }
            self.media_generation += 1;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unplugged_or_empty_windows_drive_stops_reads_but_bad_sectors_do_not() {
        let req = ReadRequest {
            request_id: 1,
            start_lba: Lba(100),
            sector_count: 1,
            expected_generation: 3,
            deadline_ms: 10_000,
            flags: rcr_core::ReadFlags::default(),
        };
        for err in [55, 1167] {
            assert_eq!(map_win32_read_error(err, &req), DriveError::Disconnected);
        }
        for err in [21, 1112] {
            assert_eq!(map_win32_read_error(err, &req), DriveError::NoMedia);
        }
        assert_eq!(
            map_win32_read_error(1110, &req),
            DriveError::MediaChanged {
                expected: 3,
                actual: 4
            }
        );
        for err in [23, 1117] {
            assert!(matches!(
                map_win32_read_error(err, &req),
                DriveError::Uncorrectable { lba: 100, .. }
            ));
        }
        assert!(matches!(
            map_win32_read_error(9999, &req),
            DriveError::Fatal(_)
        ));
    }

    #[test]
    fn windows_raw_read_info_uses_2048_byte_disk_offset() {
        assert_eq!(std::mem::size_of::<WinRawReadInfo>(), 16);
        let info = WinRawReadInfo::for_cdda(Lba(450), 16).unwrap();
        assert_eq!(info.disk_offset, 450 * 2048);
        assert_eq!(info.sector_count, 16);
        assert_eq!(info.track_mode, CDROM_TRACK_MODE_CDDA);
        assert!(WinRawReadInfo::for_cdda(Lba(-1), 1).is_err());
    }

    #[test]
    fn parses_windows_cdrom_toc_msf_entries() {
        let mut buf = Vec::new();
        let len: u16 = 2 + 3 * 8;
        buf.extend_from_slice(&len.to_be_bytes());
        buf.push(1);
        buf.push(2);

        let push_entry = |out: &mut Vec<u8>, ctrl: u8, num: u8, m: u8, s: u8, f: u8| {
            out.push(0);
            out.push((1 << 4) | (ctrl & 0x0F));
            out.push(num);
            out.push(0);
            out.extend_from_slice(&[0, m, s, f]);
        };
        push_entry(&mut buf, 0x00, 1, 0, 2, 0); // LBA 0
        push_entry(&mut buf, 0x01, 2, 0, 8, 0); // LBA 450, pre-emph
        push_entry(&mut buf, 0x00, 0xAA, 0, 14, 0); // Lead-out LBA 900

        let toc = parse_windows_cdrom_toc(&buf).unwrap();
        assert_eq!(toc.lead_out_lba, Lba(900));
        assert_eq!(toc.tracks.len(), 2);
        assert_eq!(toc.tracks[0].start_lba, Lba(0));
        assert_eq!(toc.tracks[1].start_lba, Lba(450));
        assert_eq!(toc.tracks[1].flags.pre_emphasis, TriState::True);
    }

    #[test]
    fn parses_windows_storage_device_descriptor_without_serial() {
        let mut buf = vec![0u8; 128];
        let v_off: u32 = 40;
        let p_off: u32 = 56;
        let r_off: u32 = 80;
        let s_off: u32 = 96;
        buf[12..16].copy_from_slice(&v_off.to_le_bytes());
        buf[16..20].copy_from_slice(&p_off.to_le_bytes());
        buf[20..24].copy_from_slice(&r_off.to_le_bytes());
        buf[24..28].copy_from_slice(&s_off.to_le_bytes());
        buf[28..32].copy_from_slice(&0x07u32.to_le_bytes()); // BusTypeUsb
        buf[40..45].copy_from_slice(b"ASUS\0");
        buf[56..66].copy_from_slice(b"BW-16D1HT\0");
        buf[80..85].copy_from_slice(b"1.01\0");
        buf[96..110].copy_from_slice(b"SECRET-SN-999\0");

        let (v, m, fw, tr) = parse_windows_storage_device_descriptor(&buf).unwrap();
        assert_eq!(v, "ASUS");
        assert_eq!(m, "BW-16D1HT");
        assert_eq!(fw, "1.01");
        assert_eq!(tr, rcr_core::Transport::Usb);
    }
}
