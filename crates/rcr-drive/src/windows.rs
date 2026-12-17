//! Windows `IOCTL_CDROM_RAW_READ` / `IOCTL_CDROM_READ_TOC` structures, cross-platform parsers,
//! and Win32 optical drive adapter (A10, ADR-03).
//!
//! All `unsafe` Win32 calls are isolated inside `#[cfg(target_os = "windows")]` with documented invariants.
//! The `CDROM_TOC` parser and `RAW_READ_INFO` builder are compiled and tested on all platforms.

use rcr_core::{
    AudioFlags, DriveError, Lba, RawToc, RawTocTrack, TrackKind, TrackNumber, TriState,
};

pub const IOCTL_CDROM_READ_TOC: u32 = 0x0002_4000;
pub const IOCTL_CDROM_RAW_READ: u32 = 0x0002_403E;
pub const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;
pub const CDROM_TRACK_MODE_CDDA: u32 = 2; // CDDA track mode in Windows RAW_READ_INFO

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
