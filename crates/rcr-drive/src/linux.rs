//! Linux `SG_IO` optical drive adapter and cross-platform MMC TOC/C2 parsers (A06, ADR-03).
//!
//! All `unsafe` ioctl calls are isolated inside `#[cfg(target_os = "linux")]` with documented invariants.
//! The MMC TOC and C2 parsing logic is compiled and unit-tested on ALL platforms.

use rcr_core::{
    AudioFlags, BYTES_PER_SECTOR, DriveError, Lba, RawToc, RawTocTrack, TrackKind, TrackNumber,
    TriState,
};

pub const MMC_C2_BYTES_PER_SECTOR: usize = 294;

/// Parse an MMC-3 `READ TOC` (opcode 0x43, Format 0x00, LBA addressing) response buffer into `RawToc`.
/// Format 0x00 header (4 bytes): `data_length: u16 BE`, `first_track: u8`, `last_track: u8`.
/// Followed by 8-byte track descriptors: `reserved`, `adr_ctrl`, `track_num`, `reserved`, `lba: i32 BE`.
pub fn parse_mmc_formatted_toc_lba(buf: &[u8]) -> Result<RawToc, DriveError> {
    if buf.len() < 4 {
        return Err(DriveError::Fatal(
            "MMC TOC shorter than 4-byte header".into(),
        ));
    }
    let declared_len = u16::from_be_bytes([buf[0], buf[1]]) as usize + 2;
    let usable_len = declared_len.min(buf.len());
    if usable_len < 4 {
        return Err(DriveError::Fatal("MMC TOC declared length invalid".into()));
    }

    let first_track_raw = buf[2];
    let last_track_raw = buf[3];
    let desc_bytes = &buf[4..usable_len];
    let count = desc_bytes.len() / 8;

    let mut tracks = Vec::new();
    let mut lead_out: Option<Lba> = None;

    for i in 0..count {
        let d = &desc_bytes[i * 8..(i + 1) * 8];
        let adr_ctrl = d[1];
        let control = adr_ctrl & 0x0F;
        let track_num = d[2];
        let lba = Lba(i32::from_be_bytes([d[4], d[5], d[6], d[7]]));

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
                    provenance: "linux-sg-io-read-toc".into(),
                },
                isrc: None,
            });
        }
    }

    if tracks.is_empty() {
        return Err(DriveError::NoMedia);
    }
    let lead_out_lba =
        lead_out.ok_or_else(|| DriveError::Fatal("MMC TOC missing 0xAA lead-out track".into()))?;
    let first_track = TrackNumber::new(first_track_raw)
        .unwrap_or_else(|_| tracks.first().expect("non-empty").number);
    let last_track = TrackNumber::new(last_track_raw)
        .unwrap_or_else(|_| tracks.last().expect("non-empty").number);

    Ok(RawToc {
        first_track,
        last_track,
        lead_out_lba,
        audio_session_lead_out_lba: None,
        tracks,
        media_catalog_number: None,
    })
}

/// Parse an MMC-3 `READ TOC` Format 0x02 (Full TOC, 11-byte descriptors) response to extract
/// session 1's audio lead-out LBA (point 0xA2) when multiple sessions exist (CD-Extra, FR-02).
pub fn parse_mmc_full_toc_audio_leadout(buf: &[u8]) -> Option<Lba> {
    if buf.len() < 4 {
        return None;
    }
    let declared_len = (u16::from_be_bytes([buf[0], buf[1]]) as usize + 2).min(buf.len());
    if declared_len < 4 {
        return None;
    }
    let first_session = buf[2];
    let last_session = buf[3];
    if last_session <= first_session {
        return None;
    }
    let desc = &buf[4..declared_len];
    for chunk in desc.as_chunks::<11>().0 {
        let session = chunk[0];
        let adr_ctrl = chunk[1];
        let adr = (adr_ctrl >> 4) & 0x0F;
        let point = chunk[3];
        if session == first_session && adr == 1 && point == 0xA2 {
            let pmin = chunk[8] as i32;
            let psec = chunk[9] as i32;
            let pframe = chunk[10] as i32;
            let abs_sectors = (pmin * 60 + psec) * 75 + pframe;
            return Some(Lba(abs_sectors - 150));
        }
    }
    None
}

/// Split interleaved MMC `READ CD` audio + 294-byte C2 error flag buffers into separate audio PCM and per-sector alerts.
pub fn split_mmc_audio_and_c2(
    raw: &[u8],
    sector_count: usize,
) -> Result<(Vec<u8>, Vec<bool>), DriveError> {
    let stride = BYTES_PER_SECTOR + MMC_C2_BYTES_PER_SECTOR;
    let expected = sector_count * stride;
    if raw.len() != expected {
        return Err(DriveError::ShortTransfer {
            expected,
            actual: raw.len(),
        });
    }
    let mut audio = Vec::with_capacity(sector_count * BYTES_PER_SECTOR);
    let mut alerts = Vec::with_capacity(sector_count);
    for s in 0..sector_count {
        let base = s * stride;
        audio.extend_from_slice(&raw[base..base + BYTES_PER_SECTOR]);
        let c2 = &raw[base + BYTES_PER_SECTOR..base + stride];
        alerts.push(c2.iter().any(|&b| b != 0));
    }
    Ok((audio, alerts))
}

#[cfg(target_os = "linux")]
pub mod sg_io {
    use super::*;
    use crate::platform::{
        DiscoveredDrive, ScsiSense, build_mmc_read_cd_cdb, build_mmc_read_cdtext_cdb,
        build_mmc_read_full_toc_cdb, build_mmc_read_toc_cdb,
    };
    use rcr_core::{
        C2Availability, CapabilityState, DiscLayout, DiscSnapshot, Drive, DriveProfile,
        GuardAvailability, IoProvenance, Observation, ObservationStatus, ReadRequest,
    };
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::fd::AsRawFd;
    use std::path::PathBuf;
    use std::time::Instant;

    const SG_IO_IOCTL: libc::c_ulong = 0x2285;
    const SG_DXFER_FROM_DEV: libc::c_int = -3;
    const SG_DXFER_NONE: libc::c_int = -1;

    #[repr(C)]
    struct SgIoHdr {
        interface_id: libc::c_int,
        dxfer_direction: libc::c_int,
        cmd_len: u8,
        mx_sb_len: u8,
        iovec_count: u16,
        dxfer_len: u32,
        dxferp: *mut c_void,
        cmdp: *const u8,
        sbp: *mut u8,
        timeout: u32,
        flags: u32,
        pack_id: libc::c_int,
        usr_ptr: *mut c_void,
        status: u8,
        masked_status: u8,
        msg_status: u8,
        sb_len_wr: u8,
        host_status: u16,
        driver_status: u16,
        resid: libc::c_int,
        duration: u32,
        info: u32,
    }

    pub struct LinuxSgIoDrive {
        id: String,
        device_path: PathBuf,
        profile: DriveProfile,
        file: File,
        media_generation: u64,
        last_toc_fp: Option<String>,
    }

    impl LinuxSgIoDrive {
        pub fn open(info: DiscoveredDrive) -> Result<Self, DriveError> {
            let path = PathBuf::from(&info.device_path);
            let file = OpenOptions::new()
                .read(true)
                .open(&path)
                .map_err(|e| match e.kind() {
                    std::io::ErrorKind::PermissionDenied => DriveError::PermissionDenied(format!(
                        "cannot open {} ({e}); ensure user belongs to optical/cdrom group",
                        path.display()
                    )),
                    std::io::ErrorKind::NotFound => DriveError::Disconnected,
                    _ => DriveError::Fatal(format!("failed to open {}: {e}", path.display())),
                })?;
            Ok(Self {
                id: info.id,
                device_path: path,
                profile: info.profile,
                file,
                media_generation: 1,
                last_toc_fp: None,
            })
        }

        fn exec_sg_io(
            &self,
            cdb: &[u8],
            data_buf: &mut [u8],
            timeout_ms: u32,
            lba: Lba,
        ) -> Result<usize, DriveError> {
            let mut sense = [0u8; 32];
            let mut hdr = SgIoHdr {
                interface_id: b'S' as libc::c_int,
                dxfer_direction: if data_buf.is_empty() {
                    SG_DXFER_NONE
                } else {
                    SG_DXFER_FROM_DEV
                },
                cmd_len: cdb.len() as u8,
                mx_sb_len: sense.len() as u8,
                iovec_count: 0,
                dxfer_len: data_buf.len() as u32,
                dxferp: if data_buf.is_empty() {
                    std::ptr::null_mut()
                } else {
                    data_buf.as_mut_ptr() as *mut c_void
                },
                cmdp: cdb.as_ptr(),
                sbp: sense.as_mut_ptr(),
                timeout: timeout_ms,
                flags: 0,
                pack_id: 0,
                usr_ptr: std::ptr::null_mut(),
                status: 0,
                masked_status: 0,
                msg_status: 0,
                sb_len_wr: 0,
                host_status: 0,
                driver_status: 0,
                resid: 0,
                duration: 0,
                info: 0,
            };

            // SAFETY: `hdr` matches Linux `<scsi/sg.h>` `sg_io_hdr_t`; all pointers remain valid across the ioctl.
            let rc = unsafe { libc::ioctl(self.file.as_raw_fd(), SG_IO_IOCTL, &mut hdr) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                return match err.raw_os_error() {
                    Some(libc::EACCES | libc::EPERM) => {
                        Err(DriveError::PermissionDenied(err.to_string()))
                    }
                    Some(libc::ENODEV | libc::ENXIO) => Err(DriveError::Disconnected),
                    Some(libc::ETIMEDOUT) => Err(DriveError::Timeout(timeout_ms as u64)),
                    _ => Err(DriveError::Fatal(format!("SG_IO ioctl failed: {err}"))),
                };
            }

            if hdr.status != 0 || hdr.host_status != 0 || hdr.driver_status != 0 {
                if hdr.sb_len_wr >= 14
                    && let Some(parsed) = ScsiSense::parse_fixed(&sense[..hdr.sb_len_wr as usize])
                {
                    return Err(parsed.to_drive_error(lba));
                }
                return Err(DriveError::Fatal(format!(
                    "SG_IO failed: status={} host={} driver={}",
                    hdr.status, hdr.host_status, hdr.driver_status
                )));
            }

            let transferred = data_buf.len().saturating_sub(hdr.resid.max(0) as usize);
            Ok(transferred)
        }
    }

    impl Drive for LinuxSgIoDrive {
        fn id(&self) -> &str {
            &self.id
        }

        fn profile(&self) -> DriveProfile {
            self.profile.clone()
        }

        fn read_cdtext(&self) -> Option<rcr_core::CdTextData> {
            let mut buf = vec![0u8; 4096];
            let cdb = build_mmc_read_cdtext_cdb(buf.len() as u16);
            let n = self.exec_sg_io(&cdb, &mut buf, 10_000, Lba(0)).ok()?;
            if n < 4 {
                return None;
            }
            let declared = (u16::from_be_bytes([buf[0], buf[1]]) as usize + 2).min(n);
            if declared <= 4 {
                return None;
            }
            let parsed = rcr_core::parse_cdtext_bytes(&buf[..declared], true);
            if parsed.valid_packs == 0 {
                None
            } else {
                Some(parsed)
            }
        }

        fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
            let mut buf = vec![0u8; 804];
            let cdb = build_mmc_read_toc_cdb(buf.len() as u16);
            let n = self.exec_sg_io(&cdb, &mut buf, 10_000, Lba(0))?;
            let mut raw_toc = parse_mmc_formatted_toc_lba(&buf[..n])?;

            // FR-02: Query Full TOC (Format 0x02) for multi-session audio lead-out on CD-Extra discs!
            let mut full_buf = vec![0u8; 4096];
            let full_cdb = build_mmc_read_full_toc_cdb(full_buf.len() as u16);
            if let Ok(fn_len) = self.exec_sg_io(&full_cdb, &mut full_buf, 10_000, Lba(0)) {
                raw_toc.audio_session_lead_out_lba =
                    parse_mmc_full_toc_audio_leadout(&full_buf[..fn_len]);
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
            let want_c2 = req.flags.request_c2
                && matches!(
                    self.profile.caps.c2_pointers,
                    CapabilityState::Reported | CapabilityState::Tested
                );
            let stride = if want_c2 {
                BYTES_PER_SECTOR + MMC_C2_BYTES_PER_SECTOR
            } else {
                BYTES_PER_SECTOR
            };
            let expected_len = (req.sector_count as usize) * stride;
            let mut raw = vec![0u8; expected_len];
            let cdb = build_mmc_read_cd_cdb(req.start_lba, req.sector_count, want_c2);
            let actual = self.exec_sg_io(
                &cdb,
                &mut raw,
                req.deadline_ms.min(60_000) as u32,
                req.start_lba,
            )?;
            let elapsed_ms = started.elapsed().as_millis() as u64;

            if actual != expected_len {
                return Err(DriveError::ShortTransfer {
                    expected: expected_len,
                    actual,
                });
            }

            let (data, c2_avail, c2_alerts, status) = if want_c2 {
                let (audio, alerts) = split_mmc_audio_and_c2(&raw, req.sector_count as usize)?;
                let any = alerts.iter().any(|&a| a);
                (
                    audio,
                    C2Availability::Available,
                    alerts,
                    if any {
                        ObservationStatus::C2Alert
                    } else {
                        ObservationStatus::Ok
                    },
                )
            } else {
                (
                    raw,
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
                data,
                status,
                c2_availability: c2_avail,
                c2_sector_alerts: c2_alerts,
                provenance: IoProvenance {
                    backend_name: format!("linux-sg-io:{}", self.device_path.display()),
                    hidden_retries_possible: false,
                    served_from_cache_suspected: false,
                },
                elapsed_ms,
            })
        }

        fn eject(&mut self) -> Result<(), DriveError> {
            // SCSI START STOP UNIT (0x1B) with LoEj=1, Start=0
            let cdb = [0x1B, 0x00, 0x00, 0x00, 0x02, 0x00];
            self.exec_sg_io(&cdb, &mut [], 10_000, Lba(0))?;
            self.media_generation += 1;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mmc_formatted_lba_toc_with_audio_and_flags() {
        // 3 descriptors (Track 1 @ 0, Track 2 @ 450 pre-emph, Lead-out 0xAA @ 900)
        let mut buf = Vec::new();
        let len: u16 = 2 + 3 * 8;
        buf.extend_from_slice(&len.to_be_bytes());
        buf.push(1); // first
        buf.push(2); // last

        let push_track = |out: &mut Vec<u8>, ctrl: u8, num: u8, lba: i32| {
            out.push(0);
            out.push((1 << 4) | (ctrl & 0x0F));
            out.push(num);
            out.push(0);
            out.extend_from_slice(&lba.to_be_bytes());
        };
        push_track(&mut buf, 0x00, 1, 0);
        push_track(&mut buf, 0x01, 2, 450);
        push_track(&mut buf, 0x00, 0xAA, 900);

        let toc = parse_mmc_formatted_toc_lba(&buf).unwrap();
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
    fn splits_mmc_audio_and_c2_buffers_accurately() {
        let stride = BYTES_PER_SECTOR + MMC_C2_BYTES_PER_SECTOR;
        let mut raw = vec![0u8; stride * 2];
        raw[0] = 0xAA;
        raw[stride] = 0xBB;
        // Set one C2 error bit in sector 1 only
        raw[stride + BYTES_PER_SECTOR + 10] = 0x04;

        let (audio, alerts) = split_mmc_audio_and_c2(&raw, 2).unwrap();
        assert_eq!(audio.len(), BYTES_PER_SECTOR * 2);
        assert_eq!(audio[0], 0xAA);
        assert_eq!(audio[BYTES_PER_SECTOR], 0xBB);
        assert_eq!(alerts, vec![false, true]);
    }

    #[test]
    fn parses_mmc_full_toc_multi_session_audio_leadout() {
        let mut buf = Vec::new();
        let len: u16 = 2 + 2 * 11;
        buf.extend_from_slice(&len.to_be_bytes());
        buf.push(1); // first_session = 1
        buf.push(2); // last_session = 2 (CD-Extra!)
        // Session 1 point 0xA2 lead-out at 00:14:00 (MSF 1050 => LBA 900)
        buf.extend_from_slice(&[1, 0x10, 0, 0xA2, 0, 0, 0, 0, 0, 14, 0]);
        // Session 2 point 0xA2 lead-out at 01:00:00
        buf.extend_from_slice(&[2, 0x14, 0, 0xA2, 0, 0, 0, 0, 1, 0, 0]);
        assert_eq!(parse_mmc_full_toc_audio_leadout(&buf), Some(Lba(900)));

        // Single-session disc returns None
        buf[3] = 1;
        assert_eq!(parse_mmc_full_toc_audio_leadout(&buf), None);
    }
}
