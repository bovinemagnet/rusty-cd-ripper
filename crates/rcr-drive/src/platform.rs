use rcr_core::{
    CachePolicy, CapabilityState, DiscSnapshot, Drive, DriveCaps, DriveError, DriveProfile,
    DriveProfileKey, Lba, Observation, OffsetCorrection, ReadRequest, Transport,
};
use serde::{Deserialize, Serialize};

/// Cross-platform MMC-3 SCSI `READ CD` (opcode 0xBE) CDB builder (12 bytes).
/// Used on Linux (`SG_IO`), Windows (`IOCTL_SCSI_PASS_THROUGH_DIRECT`), and tested on all targets (A06, A10).
pub fn build_mmc_read_cd_cdb(lba: Lba, sector_count: u32, include_c2: bool) -> [u8; 12] {
    let lba_be = lba.0.to_be_bytes();
    let len_be = sector_count.to_be_bytes();
    // Byte 1: Expected Sector Type = 0x04 (CD-DA = 001 << 2)
    // Byte 9: Flags: User Data = 0x10; C2 error info (294 bytes) = 0x02 (bits 2..1 = 01 -> 0x02)
    let flags = if include_c2 { 0x10 | 0x02 } else { 0x10 };
    [
        0xBE,      // READ CD
        0x04,      // Expected Sector Type: CD-DA
        lba_be[0], // LBA MSB
        lba_be[1], lba_be[2], lba_be[3], // LBA LSB
        len_be[1], // Transfer length (24-bit) MSB
        len_be[2], len_be[3], // Transfer length LSB
        flags,     // User Data (+ optional C2)
        0x00,      // Sub-channel selection: none
        0x00,      // Control
    ]
}

/// Cross-platform MMC-3 SCSI `READ TOC/PMA/ATIP` (opcode 0x43) CDB builder (10 bytes, LBA format).
pub fn build_mmc_read_toc_cdb(allocation_length: u16) -> [u8; 10] {
    let alloc = allocation_length.to_be_bytes();
    [
        0x43, // READ TOC
        0x00, // LBA format (MSF bit = 0)
        0x00, // Format 0000b: Formatted TOC
        0x00, 0x00, 0x00, 0x01,     // Starting track 1
        alloc[0], // Allocation length MSB
        alloc[1], // Allocation length LSB
        0x00,
    ]
}

/// Cross-platform MMC-3 SCSI `READ TOC` format 0x02 (Full TOC / multi-session) CDB builder (10 bytes, FR-02).
pub fn build_mmc_read_full_toc_cdb(allocation_length: u16) -> [u8; 10] {
    let alloc = allocation_length.to_be_bytes();
    [
        0x43, // READ TOC
        0x02, // MSF = 1
        0x02, // Format 0010b: Full TOC (all sessions)
        0x00, 0x00, 0x00, 0x01,     // Starting session 1
        alloc[0], // Allocation length MSB
        alloc[1], // Allocation length LSB
        0x00,
    ]
}

/// Cross-platform MMC-3 SCSI `READ TOC` format 0x05 (CD-Text) CDB builder (10 bytes, PRD §8 #4).
pub fn build_mmc_read_cdtext_cdb(allocation_length: u16) -> [u8; 10] {
    let alloc = allocation_length.to_be_bytes();
    [
        0x43, // READ TOC
        0x00, // MSF = 0
        0x05, // Format 0101b: CD-TEXT
        0x00, 0x00, 0x00, 0x00,     // Track/Session 0
        alloc[0], // Allocation length MSB
        alloc[1], // Allocation length LSB
        0x00,
    ]
}

/// Decoded SCSI fixed-format sense data for mapping to domain `DriveError` (ADR-03).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScsiSense {
    pub sense_key: u8,
    pub asc: u8,
    pub ascq: u8,
}

impl ScsiSense {
    pub fn parse_fixed(buf: &[u8]) -> Option<Self> {
        if buf.len() < 14 {
            return None;
        }
        let resp_code = buf[0] & 0x7F;
        if resp_code != 0x70 && resp_code != 0x71 {
            return None;
        }
        Some(Self {
            sense_key: buf[2] & 0x0F,
            asc: buf[12],
            ascq: buf[13],
        })
    }

    pub fn to_drive_error(self, lba: Lba) -> DriveError {
        match (self.sense_key, self.asc, self.ascq) {
            (0x02, 0x3A, _) => DriveError::NoMedia,
            (0x06, 0x28, _) => DriveError::MediaChanged {
                expected: 0,
                actual: 1,
            },
            (0x03, _, _) => DriveError::Uncorrectable {
                lba: lba.0,
                detail: format!(
                    "SCSI MEDIUM ERROR (SK={:#04x}, ASC={:#04x}, ASCQ={:#04x})",
                    self.sense_key, self.asc, self.ascq
                ),
            },
            (0x05, _, _) => DriveError::Unsupported(format!(
                "SCSI ILLEGAL REQUEST (ASC={:#04x}, ASCQ={:#04x})",
                self.asc, self.ascq
            )),
            _ => DriveError::Fatal(format!(
                "SCSI error SK={:#04x}, ASC={:#04x}, ASCQ={:#04x}",
                self.sense_key, self.asc, self.ascq
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredDrive {
    pub id: String,
    pub device_path: String,
    pub platform: String,
    pub profile: DriveProfile,
    pub hardware_qualified: bool,
    pub notes: String,
}

/// Enumerate optical drives visible on the host OS without requiring elevated privileges (FR-01, ADR-03).
/// Any discovered physical drive starts explicitly UNQUALIFIED until calibrated & hardware-tested.
pub fn discover_system_drives() -> Vec<DiscoveredDrive> {
    #[cfg(target_os = "linux")]
    {
        discover_linux_drives()
    }
    #[cfg(target_os = "macos")]
    {
        discover_macos_drives()
    }
    #[cfg(target_os = "windows")]
    {
        discover_windows_drives()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Walk a Linux sysfs SCSI device path upwards to detect USB transport and USB bridge identity
/// (`"<product> (vvvv:pppp)"`), deliberately ignoring `serial` (FR-03, PRD §7 Privacy).
pub fn detect_linux_sysfs_transport(sys_dev: &std::path::Path) -> (Transport, Option<String>) {
    let canonical = std::fs::canonicalize(sys_dev).unwrap_or_else(|_| sys_dev.to_path_buf());
    let mut cur = Some(canonical.as_path());
    while let Some(dir) = cur {
        let vid_p = dir.join("idVendor");
        let pid_p = dir.join("idProduct");
        if vid_p.exists() && pid_p.exists() {
            let vid = std::fs::read_to_string(&vid_p)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let pid = std::fs::read_to_string(&pid_p)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let prod = std::fs::read_to_string(dir.join("product"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let bridge = match prod {
                Some(p) => format!("{p} ({vid}:{pid})"),
                None => format!("{vid}:{pid}"),
            };
            return (Transport::Usb, Some(bridge));
        }
        cur = dir.parent();
    }
    (Transport::Scsi, None)
}

#[cfg(target_os = "linux")]
fn discover_linux_drives() -> Vec<DiscoveredDrive> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/sys/class/block") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("sr") {
                let sys_dev = entry.path().join("device");
                let vendor = std::fs::read_to_string(sys_dev.join("vendor"))
                    .unwrap_or_else(|_| "Unknown".into())
                    .trim()
                    .to_string();
                let model = std::fs::read_to_string(sys_dev.join("model"))
                    .unwrap_or_else(|_| name.clone())
                    .trim()
                    .to_string();
                let firmware = std::fs::read_to_string(sys_dev.join("rev"))
                    .unwrap_or_else(|_| "unknown".into())
                    .trim()
                    .to_string();
                let (transport, usb_bridge) = detect_linux_sysfs_transport(&sys_dev);
                let mut profile = unqualified_physical_profile(vendor, model, firmware, transport);
                profile.key.usb_bridge = usb_bridge;
                let dev_path = format!("/dev/{name}");
                out.push(DiscoveredDrive {
                    id: format!("linux:{name}"),
                    device_path: dev_path,
                    platform: "linux".into(),
                    profile,
                    hardware_qualified: false,
                    notes: "Linux SG_IO optical device; requires hardware calibration before secure badge".into(),
                });
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn discover_macos_drives() -> Vec<DiscoveredDrive> {
    crate::macos::discover_macos_optical_drives()
}

/// Open a discovered system optical drive using the native platform backend when available.
pub fn open_system_drive(info: DiscoveredDrive) -> Result<Box<dyn Drive>, DriveError> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(crate::macos::MacOsOpticalDrive::open(info)?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(crate::linux::sg_io::LinuxSgIoDrive::open(info)?))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(crate::windows::win32::Win32OpticalDrive::open(
            info,
        )?))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Ok(Box::new(UnqualifiedSystemDrive { info }))
    }
}

#[cfg(target_os = "windows")]
fn discover_windows_drives() -> Vec<DiscoveredDrive> {
    crate::windows::win32::discover_windows_optical_drives()
}

pub fn unqualified_physical_profile(
    vendor: String,
    model: String,
    firmware: String,
    transport: Transport,
) -> DriveProfile {
    DriveProfile {
        key: DriveProfileKey {
            vendor,
            model,
            firmware,
            transport,
            usb_bridge: None,
        },
        caps: DriveCaps {
            accurate_stream: CapabilityState::Unknown,
            cache_policy: CachePolicy::Unknown,
            c2_pointers: CapabilityState::Unknown,
            speed_control: CapabilityState::Unknown,
            subchannel: CapabilityState::Unknown,
            overread_lead_in: CapabilityState::Unknown,
            overread_lead_out: CapabilityState::Unknown,
            max_sectors_per_read: 16,
        },
        offset: OffsetCorrection::Unknown,
        cache_test_method: None,
        evidence_date_utc: None,
        engine_version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// Safe fallback physical drive adapter that refuses unsupported raw reads with explicit `DriveError::Unsupported`
/// rather than ever fabricating or silently substituting audio (ADR-03, PRD §7 stop condition).
pub struct UnqualifiedSystemDrive {
    pub info: DiscoveredDrive,
}

impl Drive for UnqualifiedSystemDrive {
    fn id(&self) -> &str {
        &self.info.id
    }

    fn profile(&self) -> DriveProfile {
        self.info.profile.clone()
    }

    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        Err(DriveError::Unsupported(format!(
            "Physical optical I/O on {} ({}) requires hardware-qualified platform driver access",
            self.info.platform, self.info.device_path
        )))
    }

    fn read_once(&mut self, _req: ReadRequest) -> Result<Observation, DriveError> {
        Err(DriveError::Unsupported(format!(
            "Raw CD-DA extraction on {} ({}) is not hardware-qualified on this runner",
            self.info.platform, self.info.device_path
        )))
    }

    fn eject(&mut self) -> Result<(), DriveError> {
        Err(DriveError::Unsupported(format!(
            "Eject not available for unqualified device {}",
            self.info.device_path
        )))
    }
}

// Sysfs names contain colons, which Windows cannot represent as files.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn detects_linux_sysfs_usb_bridge_without_reading_serial() {
        let dir = tempfile::tempdir().unwrap();
        let usb_root = dir.path().join("usb1/1-2");
        let scsi_dev = usb_root.join("1-2:1.0/host0/target0:0:0/0:0:0:0");
        std::fs::create_dir_all(&scsi_dev).unwrap();
        std::fs::write(usb_root.join("idVendor"), "174c\n").unwrap();
        std::fs::write(usb_root.join("idProduct"), "1153\n").unwrap();
        std::fs::write(usb_root.join("product"), "Ugreen Storage Device\n").unwrap();
        std::fs::write(usb_root.join("serial"), "SECRET-SERIAL-123\n").unwrap();

        let (tr, bridge) = detect_linux_sysfs_transport(&scsi_dev);
        assert_eq!(tr, Transport::Usb);
        assert_eq!(bridge.as_deref(), Some("Ugreen Storage Device (174c:1153)"));
        assert!(!bridge.unwrap().contains("SECRET"));
    }
}
