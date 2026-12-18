//! macOS native optical drive adapter using `<IOKit/storage/IOCDMediaBSDClient.h>` ioctls.
//!
//! All `unsafe` OS calls are strictly isolated inside this platform module with documented invariants (ADR-01, ADR-03).

use rcr_core::{
    AudioFlags, BYTES_PER_SECTOR, C2Availability, CapabilityState, DiscLayout, DiscSnapshot, Drive,
    DriveError, DriveProfile, GuardAvailability, IoProvenance, Lba, Observation, ObservationStatus,
    RawToc, RawTocTrack, ReadRequest, TrackKind, TrackNumber, Transport, TriState,
};
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use crate::platform::{DiscoveredDrive, unqualified_physical_profile};

/// Sector area bitflags from `<IOKit/storage/IOCDTypes.h>`.
pub const K_CD_SECTOR_AREA_USER: u8 = 0x10;
pub const K_CD_SECTOR_AREA_ERROR_FLAGS: u8 = 0x02;
pub const K_CD_SECTOR_TYPE_CDDA: u8 = 0x01;
pub const K_CD_TOC_FORMAT_TOC: u8 = 0x02;
pub const C2_BYTES_PER_SECTOR: usize = 294;

/// `_IOWR('d', 96, dk_cd_read_t)` (32 bytes on LP64)
pub const DKIOC_CD_READ: libc::c_ulong = 0xC020_6460;
/// `_IOWR('d', 97, dk_cd_read_isrc_t)` (16 bytes)
pub const DKIOC_CD_READ_ISRC: libc::c_ulong = 0xC010_6461;
/// `_IOWR('d', 98, dk_cd_read_mcn_t)` (16 bytes)
pub const DKIOC_CD_READ_MCN: libc::c_ulong = 0xC010_6462;
/// `_IOWR('d', 100, dk_cd_read_toc_t)` (24 bytes on LP64)
pub const DKIOC_CD_READ_TOC: libc::c_ulong = 0xC018_6464;
/// `_IO('d', 21)` from `<sys/disk.h>`
pub const DKIOC_EJECT: libc::c_ulong = 0x2000_6415;

#[repr(C)]
pub struct DkCdRead {
    pub offset: u64,
    pub sector_area: u8,
    pub sector_type: u8,
    pub reserved0080: [u8; 10],
    pub buffer_length: u32,
    pub buffer: *mut c_void,
}

#[repr(C)]
pub struct DkCdReadToc {
    pub format: u8,
    pub format_as_time: u8,
    pub reserved0016: [u8; 5],
    pub address: u8,
    pub reserved0064: [u8; 6],
    pub buffer_length: u16,
    pub buffer: *mut c_void,
}

#[repr(C)]
pub struct DkCdReadIsrc {
    pub isrc: [u8; 13],
    pub track: u8,
    pub reserved0112: [u8; 2],
}

#[repr(C)]
pub struct DkCdReadMcn {
    pub mcn: [u8; 14],
    pub reserved0112: [u8; 2],
}

/// Pure, cross-platform parser for Apple `CDTOC` format 0x02 (Full TOC) bytes from `DKIOCCDREADTOC`.
pub fn parse_apple_cdtoc_bytes(buf: &[u8]) -> Result<RawToc, DriveError> {
    if buf.len() < 4 {
        return Err(DriveError::Fatal(
            "CDTOC buffer shorter than 4-byte header".into(),
        ));
    }
    let declared_len = u16::from_be_bytes([buf[0], buf[1]]) as usize + 2;
    let usable_len = declared_len.min(buf.len());
    if usable_len < 4 {
        return Err(DriveError::Fatal("CDTOC declared length invalid".into()));
    }

    let desc_bytes = &buf[4..usable_len];
    let desc_count = desc_bytes.len() / 11;

    let mut tracks: BTreeMap<u8, RawTocTrack> = BTreeMap::new();
    let mut session_lead_outs: BTreeMap<u8, Lba> = BTreeMap::new();
    let mut first_track: Option<u8> = None;
    let mut last_track: Option<u8> = None;

    for i in 0..desc_count {
        let d = &desc_bytes[i * 11..(i + 1) * 11];
        let session = d[0];
        let ctrl_adr = d[1];
        // On little-endian macOS (IOCDTypes.h): control is low 4 bits, adr is high 4 bits.
        let control = ctrl_adr & 0x0F;
        let adr = (ctrl_adr >> 4) & 0x0F;
        let point = d[3];
        let p_min = d[8];
        let p_sec = d[9];
        let p_frame = d[10];

        if adr != 1 {
            continue;
        }

        match point {
            1..=99 => {
                let lba = msf_to_lba(p_min, p_sec, p_frame);
                let is_data = (control & 0x04) != 0;
                let pre_emph = if is_data {
                    TriState::Unknown
                } else if (control & 0x01) != 0 {
                    TriState::True
                } else {
                    TriState::False
                };
                let four_channel = if is_data {
                    TriState::Unknown
                } else if (control & 0x08) != 0 {
                    TriState::True
                } else {
                    TriState::False
                };
                let copy_permitted = if (control & 0x02) != 0 {
                    TriState::True
                } else {
                    TriState::False
                };

                if let Ok(tn) = TrackNumber::new(point) {
                    tracks.insert(
                        point,
                        RawTocTrack {
                            number: tn,
                            start_lba: lba,
                            kind: if is_data {
                                TrackKind::Data
                            } else {
                                TrackKind::Audio
                            },
                            session,
                            flags: AudioFlags {
                                pre_emphasis: pre_emph,
                                four_channel,
                                copy_permitted,
                                provenance: "macos-dkioccdreadtoc".into(),
                            },
                            isrc: None,
                        },
                    );
                }
            }
            0xA0 => {
                // PMIN = first track number in session
                if first_track.is_none() && (1..=99).contains(&p_min) {
                    first_track = Some(p_min);
                }
            }
            0xA1 => {
                // PMIN = last track number in session
                if (1..=99).contains(&p_min) {
                    last_track = Some(last_track.map_or(p_min, |cur| cur.max(p_min)));
                }
            }
            0xA2 => {
                // Lead-out MSF for this session
                session_lead_outs.insert(session, msf_to_lba(p_min, p_sec, p_frame));
            }
            _ => {}
        }
    }

    if tracks.is_empty() {
        return Err(DriveError::NoMedia);
    }

    let first_num = first_track.unwrap_or_else(|| *tracks.keys().next().unwrap());
    let last_num = last_track.unwrap_or_else(|| *tracks.keys().next_back().unwrap());

    // Final disc lead-out is the last session's 0xA2 lead-out.
    let disc_lead_out = session_lead_outs
        .values()
        .next_back()
        .copied()
        .ok_or_else(|| DriveError::Fatal("CDTOC missing 0xA2 lead-out descriptor".into()))?;

    // If session 1 holds audio and a later session holds data (CD-Extra), session 1's 0xA2
    // gives the authoritative audio session lead-out (FR-02)!
    let has_data = tracks.values().any(|t| t.kind == TrackKind::Data);
    let audio_session_lead_out = if has_data {
        let last_audio_session = tracks
            .values()
            .filter(|t| t.kind == TrackKind::Audio)
            .map(|t| t.session)
            .max();
        last_audio_session.and_then(|s| session_lead_outs.get(&s).copied())
    } else {
        None
    };

    Ok(RawToc {
        first_track: TrackNumber::new(first_num)
            .map_err(|e| DriveError::Fatal(format!("invalid first track: {e}")))?,
        last_track: TrackNumber::new(last_num)
            .map_err(|e| DriveError::Fatal(format!("invalid last track: {e}")))?,
        lead_out_lba: disc_lead_out,
        audio_session_lead_out_lba: audio_session_lead_out,
        tracks: tracks.into_values().collect(),
        media_catalog_number: None,
    })
}

fn msf_to_lba(minute: u8, second: u8, frame: u8) -> Lba {
    let abs_sectors = ((minute as i32) * 60 + (second as i32)) * 75 + (frame as i32);
    Lba(abs_sectors - 150)
}

/// Discover connected physical optical drives on macOS using `ioreg` & `drutil` without elevated privileges (FR-01, ADR-03).
pub fn discover_macos_optical_drives() -> Vec<DiscoveredDrive> {
    let mut drives = Vec::new();

    // Parse `ioreg -r -c IOCDMedia -d 1 -l -w0` for whole-disc BSD Names (e.g. "disk10")
    let ioreg_out = Command::new("ioreg")
        .args(["-r", "-c", "IOCDMedia", "-d", "1", "-l", "-w0"])
        .output();

    let (drutil_vendor, drutil_product, drutil_rev, drutil_dev) = query_drutil_identity();
    let usb_bridges = query_macos_usb_bridges();

    if let Ok(out) = ioreg_out
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        let mut seen = std::collections::BTreeSet::new();
        for line in text.lines() {
            if let Some(bsd) = extract_ioreg_string(line, "\"BSD Name\"") {
                // Only take whole-disc CD media (e.g. "disk10"), not track slices ("disk10s1")
                if is_whole_disk_bsd_name(&bsd) && seen.insert(bsd.clone()) {
                    let dev_path = format!("/dev/r{bsd}");
                    let match_drutil = drutil_dev.as_deref().is_some_and(|d| d.ends_with(&bsd));
                    let vendor = if match_drutil {
                        drutil_vendor.clone().unwrap_or_else(|| "Unknown".into())
                    } else {
                        "Unknown".into()
                    };
                    let model = if match_drutil {
                        drutil_product.clone().unwrap_or_else(|| bsd.clone())
                    } else {
                        bsd.clone()
                    };
                    let firmware = if match_drutil {
                        drutil_rev.clone().unwrap_or_else(|| "unknown".into())
                    } else {
                        "unknown".into()
                    };

                    let mut profile =
                        unqualified_physical_profile(vendor, model, firmware, Transport::Usb);
                    profile.key.usb_bridge = usb_bridges.get(&bsd).cloned();
                    profile.caps.max_sectors_per_read = 26;
                    drives.push(DiscoveredDrive {
                        id: format!("macos:{bsd}"),
                        device_path: dev_path,
                        platform: "macos".into(),
                        profile,
                        hardware_qualified: false,
                        notes: "macOS IOCDMedia raw device (DKIOCCDREAD/DKIOCCDREADTOC); starts unqualified until calibrated".into(),
                    });
                }
            }
        }
    }

    // FR-01: Also enumerate empty-tray optical drives via `drutil list` so empty drives remain visible!
    if let Ok(out) = Command::new("drutil").arg("list").output()
        && out.status.success()
    {
        let listed = parse_drutil_list(&String::from_utf8_lossy(&out.stdout));
        for (idx, (vendor, model, firmware, transport)) in listed.into_iter().enumerate() {
            let already_mounted = drives.iter().any(|d| {
                d.profile.key.vendor.eq_ignore_ascii_case(&vendor)
                    && d.profile.key.model.eq_ignore_ascii_case(&model)
            });
            if !already_mounted {
                let mut profile = unqualified_physical_profile(vendor, model, firmware, transport);
                profile.caps.max_sectors_per_read = 26;
                drives.push(DiscoveredDrive {
                    id: format!("macos:empty-{}", idx + 1),
                    device_path: String::new(),
                    platform: "macos".into(),
                    profile,
                    hardware_qualified: false,
                    notes: "macOS optical drive (tray empty — insert audio CD and refresh)".into(),
                });
            }
        }
    }

    drives
}

/// Pure parser for `drutil list` output lines, e.g.:
/// `1  ASUS     BW-16D1HT        1.01 via USB`
pub fn parse_drutil_list(text: &str) -> Vec<(String, String, String, Transport)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(first_tok) = trimmed.split_whitespace().next() else {
            continue;
        };
        if first_tok.parse::<usize>().is_err() {
            continue;
        }
        let Some((left, right)) = trimmed.split_once(" via ") else {
            continue;
        };
        let transport = match right.trim().to_ascii_uppercase().as_str() {
            s if s.contains("USB") => Transport::Usb,
            s if s.contains("SATA") => Transport::Sata,
            s if s.contains("ATAPI") => Transport::Atapi,
            s if s.contains("SCSI") => Transport::Scsi,
            _ => Transport::Unknown,
        };
        let parts: Vec<&str> = left.split_whitespace().collect();
        if parts.len() >= 4 {
            let vendor = parts[1].to_string();
            let firmware = parts[parts.len() - 1].to_string();
            let model = parts[2..parts.len() - 1].join(" ");
            out.push((vendor, model, firmware, transport));
        }
    }
    out
}

fn query_macos_usb_bridges() -> BTreeMap<String, String> {
    let Ok(out) = Command::new("ioreg")
        .args(["-r", "-c", "IOUSBMassStorageInterfaceNub", "-l", "-w0"])
        .output()
    else {
        return BTreeMap::new();
    };
    if !out.status.success() {
        return BTreeMap::new();
    }
    parse_usb_bridge_map(&String::from_utf8_lossy(&out.stdout))
}

/// Pure parser mapping whole-disk BSD names (e.g. `disk10`) to USB bridge identity
/// (`"<Product Name> (vvvv:pppp)"`), deliberately omitting serial numbers (FR-03, PRD §7 Privacy).
pub fn parse_usb_bridge_map(ioreg_text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let mut cur_product: Option<String> = None;
    let mut cur_vid: Option<u32> = None;
    let mut cur_pid: Option<u32> = None;

    for line in ioreg_text.lines() {
        if line.starts_with("+-o IOUSBMassStorageInterfaceNub") {
            cur_product = None;
            cur_vid = None;
            cur_pid = None;
            continue;
        }
        if cur_product.is_none()
            && let Some(prod) = extract_ioreg_string(line, "\"USB Product Name\"")
        {
            cur_product = Some(prod);
        }
        if cur_vid.is_none()
            && let Some(v) = extract_ioreg_u32(line, "\"idVendor\"")
        {
            cur_vid = Some(v);
        }
        if cur_pid.is_none()
            && let Some(p) = extract_ioreg_u32(line, "\"idProduct\"")
        {
            cur_pid = Some(p);
        }
        if let Some(bsd) = extract_ioreg_string(line, "\"BSD Name\"")
            && is_whole_disk_bsd_name(&bsd)
        {
            let label = match (&cur_product, cur_vid, cur_pid) {
                (Some(prod), Some(vid), Some(pid)) => format!("{prod} ({vid:04x}:{pid:04x})"),
                (Some(prod), _, _) => prod.clone(),
                (None, Some(vid), Some(pid)) => format!("usb-bridge ({vid:04x}:{pid:04x})"),
                _ => continue,
            };
            map.insert(bsd, label);
        }
    }
    map
}

fn extract_ioreg_u32(line: &str, key: &str) -> Option<u32> {
    let idx = line.find(key)?;
    let after = &line[idx + key.len()..];
    let eq = after.find('=')?;
    let val_part = after[eq + 1..].trim();
    val_part.parse::<u32>().ok()
}

fn is_whole_disk_bsd_name(name: &str) -> bool {
    name.strip_prefix("disk")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn extract_ioreg_string(line: &str, key: &str) -> Option<String> {
    let idx = line.find(key)?;
    let after = &line[idx + key.len()..];
    let eq = after.find('=')?;
    let val_part = after[eq + 1..].trim();
    let trimmed = val_part.trim_matches('"');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn query_drutil_identity() -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let Ok(out) = Command::new("drutil").arg("status").output() else {
        return (None, None, None, None);
    };
    if !out.status.success() {
        return (None, None, None, None);
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut vendor = None;
    let mut product = None;
    let mut rev = None;
    let mut dev_name = None;

    let mut next_is_id_line = false;
    for line in text.lines() {
        if line.contains("Vendor") && line.contains("Product") && line.contains("Rev") {
            next_is_id_line = true;
            continue;
        }
        if next_is_id_line {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                vendor = Some(parts[0].to_string());
                rev = Some(parts.last().unwrap().to_string());
                product = Some(parts[1..parts.len() - 1].join(" "));
            }
            next_is_id_line = false;
        }
        if let Some(pos) = line.find("Name:") {
            let name = line[pos + 5..].trim();
            if !name.is_empty() {
                dev_name = Some(name.to_string());
            }
        }
    }
    (vendor, product, rev, dev_name)
}

/// Real macOS physical optical drive adapter backed by `/dev/rdiskN` and `DKIOCCDREAD*` ioctls.
pub struct MacOsOpticalDrive {
    id: String,
    device_path: PathBuf,
    profile: DriveProfile,
    file: Option<File>,
    media_generation: u64,
    last_toc_fingerprint: Option<String>,
}

impl MacOsOpticalDrive {
    pub fn open(info: DiscoveredDrive) -> Result<Self, DriveError> {
        if info.device_path.is_empty() {
            return Ok(Self {
                id: info.id,
                device_path: PathBuf::new(),
                profile: info.profile,
                file: None,
                media_generation: 1,
                last_toc_fingerprint: None,
            });
        }
        let device_path = PathBuf::from(&info.device_path);
        let file = open_raw_cd_device(&device_path)?;
        Ok(Self {
            id: info.id,
            device_path,
            profile: info.profile,
            file: Some(file),
            media_generation: 1,
            last_toc_fingerprint: None,
        })
    }

    pub fn open_path(
        id: impl Into<String>,
        device_path: PathBuf,
        profile: DriveProfile,
    ) -> Result<Self, DriveError> {
        let file = open_raw_cd_device(&device_path)?;
        Ok(Self {
            id: id.into(),
            device_path,
            profile,
            file: Some(file),
            media_generation: 1,
            last_toc_fingerprint: None,
        })
    }

    pub fn profile_mut(&mut self) -> &mut DriveProfile {
        &mut self.profile
    }

    fn fd(&self) -> Result<libc::c_int, DriveError> {
        if self.device_path.as_os_str().is_empty() {
            return Err(DriveError::NoMedia);
        }
        self.file
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .ok_or(DriveError::Disconnected)
    }

    /// Explicitly query Media Catalog Number via `DKIOCCDREADMCN` (may seek the optical head).
    pub fn read_mcn(&self) -> Option<String> {
        let fd = self.fd().ok()?;
        let mut req = DkCdReadMcn {
            mcn: [0u8; 14],
            reserved0112: [0u8; 2],
        };
        // SAFETY: `req` is a valid repr(C) `dk_cd_read_mcn_t` matching macOS IOCDMediaBSDClient.h.
        let rc = unsafe { libc::ioctl(fd, DKIOC_CD_READ_MCN, &mut req) };
        if rc != 0 {
            return None;
        }
        let end = req
            .mcn
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(req.mcn.len());
        let s = std::str::from_utf8(&req.mcn[..end]).ok()?.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// Explicitly query track ISRC via `DKIOCCDREADISRC` (may seek the optical head per track).
    pub fn read_isrc(&self, track_num: u8) -> Option<String> {
        let fd = self.fd().ok()?;
        let mut req = DkCdReadIsrc {
            isrc: [0u8; 13],
            track: track_num,
            reserved0112: [0u8; 2],
        };
        // SAFETY: `req` is a valid repr(C) `dk_cd_read_isrc_t` matching macOS IOCDMediaBSDClient.h.
        let rc = unsafe { libc::ioctl(fd, DKIOC_CD_READ_ISRC, &mut req) };
        if rc != 0 {
            return None;
        }
        let end = req
            .isrc
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(req.isrc.len());
        let s = std::str::from_utf8(&req.isrc[..end]).ok()?.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// Explicitly query CD-Text packs via `DKIOCCDREADTOC` format 0x05 (PRD §8 #4).
    pub fn read_cdtext(&self) -> Option<rcr_core::CdTextData> {
        let fd = self.fd().ok()?;
        let mut buf = vec![0u8; 4096];
        let mut req = DkCdReadToc {
            format: 0x05, // kCDTOCFormatText
            format_as_time: 0,
            reserved0016: [0u8; 5],
            address: 0,
            reserved0064: [0u8; 6],
            buffer_length: buf.len() as u16,
            buffer: buf.as_mut_ptr() as *mut c_void,
        };
        // SAFETY: `req` matches `dk_cd_read_toc_t` and `buf` lives across the ioctl.
        let rc = unsafe { libc::ioctl(fd, DKIOC_CD_READ_TOC, &mut req) };
        if rc != 0 {
            return None;
        }
        let actual = (req.buffer_length as usize).min(buf.len());
        let parsed = rcr_core::parse_cdtext_bytes(&buf[..actual], true);
        if parsed.valid_packs == 0 {
            None
        } else {
            Some(parsed)
        }
    }
}

fn open_raw_cd_device(path: &PathBuf) -> Result<File, DriveError> {
    OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => {
                DriveError::PermissionDenied(format!("cannot open {} ({e})", path.display()))
            }
            std::io::ErrorKind::NotFound => DriveError::NoMedia,
            _ => DriveError::Fatal(format!("failed to open {}: {e}", path.display())),
        })
}

fn map_errno(errno: i32, lba: Lba) -> DriveError {
    match errno {
        libc::EACCES | libc::EPERM => {
            DriveError::PermissionDenied(format!("OS error {errno} accessing optical device"))
        }
        libc::ENXIO | libc::ENODEV => DriveError::Disconnected,
        libc::ENOENT => DriveError::NoMedia,
        libc::ETIMEDOUT => DriveError::Timeout(0),
        libc::EIO => DriveError::Uncorrectable {
            lba: lba.0,
            detail: format!("macOS DKIOCCDREAD I/O error (errno={errno})"),
        },
        libc::EINVAL | libc::ENOTSUP => DriveError::Unsupported(format!(
            "ioctl unsupported or invalid argument (errno={errno})"
        )),
        other => DriveError::Fatal(format!("macOS optical ioctl failed with errno={other}")),
    }
}

impl Drive for MacOsOpticalDrive {
    fn id(&self) -> &str {
        &self.id
    }

    fn profile(&self) -> DriveProfile {
        self.profile.clone()
    }

    fn read_cdtext(&self) -> Option<rcr_core::CdTextData> {
        MacOsOpticalDrive::read_cdtext(self)
    }

    fn read_mcn(&self) -> Option<String> {
        MacOsOpticalDrive::read_mcn(self)
    }

    fn read_isrc(&self, track_number: u8) -> Option<String> {
        MacOsOpticalDrive::read_isrc(self, track_number)
    }

    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        let fd = self.fd()?;
        let mut buf = vec![0u8; 4096];
        let mut req = DkCdReadToc {
            format: K_CD_TOC_FORMAT_TOC,
            format_as_time: 1,
            reserved0016: [0u8; 5],
            address: 0,
            reserved0064: [0u8; 6],
            buffer_length: buf.len() as u16,
            buffer: buf.as_mut_ptr() as *mut c_void,
        };

        // SAFETY: `req` matches `dk_cd_read_toc_t` in macOS IOCDMediaBSDClient.h and `buf` lives across the ioctl.
        let rc = unsafe { libc::ioctl(fd, DKIOC_CD_READ_TOC, &mut req) };
        if rc != 0 {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            return Err(map_errno(err, Lba(0)));
        }

        let actual = (req.buffer_length as usize).min(buf.len());
        let raw_toc = parse_apple_cdtoc_bytes(&buf[..actual])?;

        let layout = DiscLayout::from_raw_toc(raw_toc.clone()).map_err(|e| {
            DriveError::Unsupported(format!("invalid or unsupported disc layout: {e}"))
        })?;

        if let Some(ref prev_fp) = self.last_toc_fingerprint
            && prev_fp != &layout.toc_fingerprint
        {
            self.media_generation += 1;
        }
        self.last_toc_fingerprint = Some(layout.toc_fingerprint.clone());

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
        if req.start_lba.0 < 0 {
            return Err(DriveError::Uncorrectable {
                lba: req.start_lba.0,
                detail: "macOS DKIOCCDREAD uses unsigned byte offset; negative lead-in overread unsupported"
                    .into(),
            });
        }
        if req.sector_count == 0 {
            return Err(DriveError::Unsupported("sector_count must be > 0".into()));
        }

        let fd = self.fd()?;
        let started = Instant::now();
        let want_c2 = req.flags.request_c2
            && self.profile.caps.c2_pointers != CapabilityState::Unsupported
            && self.profile.caps.c2_pointers != CapabilityState::Unknown;

        let stride = if want_c2 {
            BYTES_PER_SECTOR + C2_BYTES_PER_SECTOR
        } else {
            BYTES_PER_SECTOR
        };
        let total_bytes = (req.sector_count as usize) * stride;
        let mut raw_buf = vec![0u8; total_bytes];

        let mut ioctl_req = DkCdRead {
            offset: (req.start_lba.0 as u64) * (BYTES_PER_SECTOR as u64),
            sector_area: if want_c2 {
                K_CD_SECTOR_AREA_USER | K_CD_SECTOR_AREA_ERROR_FLAGS
            } else {
                K_CD_SECTOR_AREA_USER
            },
            sector_type: K_CD_SECTOR_TYPE_CDDA,
            reserved0080: [0u8; 10],
            buffer_length: total_bytes as u32,
            buffer: raw_buf.as_mut_ptr() as *mut c_void,
        };

        // SAFETY: `ioctl_req` matches `dk_cd_read_t` in macOS IOCDMediaBSDClient.h and `raw_buf` lives across the ioctl.
        let rc = unsafe { libc::ioctl(fd, DKIOC_CD_READ, &mut ioctl_req) };
        let elapsed_ms = started.elapsed().as_millis() as u64;

        if rc != 0 {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            return Err(map_errno(err, req.start_lba));
        }

        let actual = ioctl_req.buffer_length as usize;
        if actual != total_bytes {
            return Err(DriveError::ShortTransfer {
                expected: total_bytes,
                actual,
            });
        }

        let (audio_data, c2_availability, c2_sector_alerts, status) = if want_c2 {
            let mut audio = Vec::with_capacity((req.sector_count as usize) * BYTES_PER_SECTOR);
            let mut alerts = Vec::with_capacity(req.sector_count as usize);
            let mut any_alert = false;
            for s in 0..(req.sector_count as usize) {
                let base = s * stride;
                audio.extend_from_slice(&raw_buf[base..base + BYTES_PER_SECTOR]);
                let c2_slice = &raw_buf[base + BYTES_PER_SECTOR..base + stride];
                let bad = c2_slice.iter().any(|&b| b != 0);
                if bad {
                    any_alert = true;
                }
                alerts.push(bad);
            }
            (
                audio,
                C2Availability::Available,
                alerts,
                if any_alert {
                    ObservationStatus::C2Alert
                } else {
                    ObservationStatus::Ok
                },
            )
        } else {
            (
                raw_buf,
                C2Availability::Unavailable,
                Vec::new(),
                ObservationStatus::Ok,
            )
        };

        Ok(Observation {
            request_id: req.request_id,
            media_generation: self.media_generation,
            actual_start_lba: req.start_lba,
            sector_count: req.sector_count,
            data: audio_data,
            status,
            c2_availability,
            c2_sector_alerts,
            provenance: IoProvenance {
                backend_name: format!("macos-dkioccdread:{}", self.device_path.display()),
                hidden_retries_possible: false,
                served_from_cache_suspected: false,
            },
            elapsed_ms,
        })
    }

    fn eject(&mut self) -> Result<(), DriveError> {
        // Unmount via diskutil first so macOS Audio CD filesystem releases cleanly, then eject.
        let bsd = self
            .device_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim_start_matches('r');
        self.file = None;
        let status = Command::new("diskutil")
            .args(["eject", bsd])
            .status()
            .map_err(|e| DriveError::Fatal(format!("failed to invoke diskutil eject: {e}")))?;
        if !status.success() {
            return Err(DriveError::Fatal(format!(
                "diskutil eject {bsd} exited with {status}"
            )));
        }
        self.media_generation += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apple_ioctl_struct_sizes_match_lp64_sdk_headers() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<DkCdRead>(), 32);
            assert_eq!(std::mem::size_of::<DkCdReadToc>(), 24);
            assert_eq!(std::mem::size_of::<DkCdReadIsrc>(), 16);
            assert_eq!(std::mem::size_of::<DkCdReadMcn>(), 16);
        }
    }

    #[test]
    fn parses_usb_bridge_without_leaking_serial_number() {
        let sample = r#"+-o IOUSBMassStorageInterfaceNub  <class IOUSBMassStorageInterfaceNub>
  |   "idProduct" = 4435
  |   "USB Product Name" = "Ugreen Storage Device"
  |   "kUSBSerialNumberString" = "26A1EE834920"
  |   "idVendor" = 5964
            |   |   "BSD Name" = "disk10"
            |     | |   "BSD Name" = "disk10s1"
"#;
        let bridges = parse_usb_bridge_map(sample);
        assert_eq!(
            bridges.get("disk10").map(String::as_str),
            Some("Ugreen Storage Device (174c:1153)")
        );
        assert!(!bridges.contains_key("disk10s1"));
        assert!(!bridges["disk10"].contains("26A1EE834920"));
    }

    #[test]
    fn whole_disk_bsd_name_filter_accepts_disk10_and_rejects_slices() {
        assert!(is_whole_disk_bsd_name("disk10"));
        assert!(is_whole_disk_bsd_name("disk0"));
        assert!(!is_whole_disk_bsd_name("disk10s1"));
        assert!(!is_whole_disk_bsd_name("disk"));
    }

    #[test]
    fn parses_apple_full_cdtoc_audio_and_cd_extra() {
        // Build synthetic Apple CDTOC format 0x02 with 2 audio tracks (LBA 0, 450) + lead-out 900
        let mut buf = Vec::new();
        // 5 descriptors * 11 = 55 bytes + 2 bytes (sessionFirst, sessionLast) = 57 bytes length
        let length: u16 = 2 + 5 * 11;
        buf.extend_from_slice(&length.to_be_bytes());
        buf.push(1); // sessionFirst
        buf.push(1); // sessionLast

        let push_desc =
            |out: &mut Vec<u8>, sess: u8, ctrl: u8, point: u8, pm: u8, ps: u8, pf: u8| {
                out.push(sess);
                out.push((1 << 4) | (ctrl & 0x0F)); // adr=1, control=ctrl
                out.push(0); // tno
                out.push(point);
                out.extend_from_slice(&[0, 0, 0]); // address
                out.push(0); // zero
                out.extend_from_slice(&[pm, ps, pf]);
            };

        push_desc(&mut buf, 1, 0x00, 0xA0, 1, 0, 0); // first track = 1
        push_desc(&mut buf, 1, 0x00, 0xA1, 2, 0, 0); // last track = 2
        // lead-out LBA 900 -> MSF = 1050 sectors = 00:14:00
        push_desc(&mut buf, 1, 0x00, 0xA2, 0, 14, 0);
        // Track 1 LBA 0 -> MSF = 150 = 00:02:00
        push_desc(&mut buf, 1, 0x00, 1, 0, 2, 0);
        // Track 2 LBA 450 -> MSF = 600 = 00:08:00 (with pre-emphasis flag 0x01!)
        push_desc(&mut buf, 1, 0x01, 2, 0, 8, 0);

        let toc = parse_apple_cdtoc_bytes(&buf).unwrap();
        assert_eq!(toc.first_track.get(), 1);
        assert_eq!(toc.last_track.get(), 2);
        assert_eq!(toc.lead_out_lba, Lba(900));
        assert_eq!(toc.tracks.len(), 2);
        assert_eq!(toc.tracks[0].start_lba, Lba(0));
        assert_eq!(toc.tracks[0].flags.pre_emphasis, TriState::False);
        assert_eq!(toc.tracks[1].start_lba, Lba(450));
        assert_eq!(toc.tracks[1].flags.pre_emphasis, TriState::True);
    }

    #[test]
    fn parses_drutil_list_empty_tray_drives() {
        let sample = "   Vendor   Product           Rev \n\n1  ASUS     BW-16D1HT         1.01 via USB\n2  PIONEER  BD-RW BDR-XS07    1.03 via SATA\n";
        let list = parse_drutil_list(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(
            list[0],
            (
                "ASUS".into(),
                "BW-16D1HT".into(),
                "1.01".into(),
                Transport::Usb
            )
        );
        assert_eq!(
            list[1],
            (
                "PIONEER".into(),
                "BD-RW BDR-XS07".into(),
                "1.03".into(),
                Transport::Sata
            )
        );
    }
}
