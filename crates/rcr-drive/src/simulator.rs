use chrono::Utc;
use rcr_core::{
    BYTES_PER_FRAME, BYTES_PER_SECTOR, C2Availability, CachePolicy, CapabilityState, DiscLayout,
    DiscSnapshot, Drive, DriveCaps, DriveError, DriveProfile, DriveProfileKey, FRAMES_PER_SECTOR,
    GuardAvailability, IoProvenance, Lba, Observation, ObservationStatus, OffsetCorrection,
    OffsetSource, RawToc, ReadRequest, Transport, golden_frame_at, golden_two_track_toc,
    nonperiodic_frame_at, repeating_pattern_frame_at,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeneratorKind {
    #[default]
    GoldenTwoTrack,
    NonPeriodic,
    Silence,
    RepeatingPattern,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultKind {
    /// Flip one byte on a specific 1-based attempt (or every attempt if `attempt` is None).
    CorruptByte {
        attempt: Option<u32>,
        byte_offset: usize,
        xor_mask: u8,
    },
    /// Alternates between two distinct byte patterns on every media read (never converges).
    AlternatingBytes { xor_a: u8, xor_b: u8 },
    /// Sets C2 alert flag without changing audio bytes (on specific attempt or always).
    C2OnlyAlert { attempt: Option<u32> },
    /// Sets C2 alert and corrupts audio bytes.
    C2WithCorruption {
        attempt: Option<u32>,
        byte_offset: usize,
        xor_mask: u8,
    },
    /// Returns fewer bytes than requested.
    ShortTransfer {
        attempt: Option<u32>,
        truncate_bytes: usize,
    },
    /// Fails with uncorrectable read error.
    Uncorrectable { attempt: Option<u32> },
    /// Fails with timeout error.
    Timeout { attempt: Option<u32> },
    /// Bumps media generation on read attempt, simulating disc swap.
    MediaChange { on_attempt: u32 },
    /// Simulates USB unplug / disconnect on read attempt.
    Disconnect { on_attempt: u32 },
    /// Simulates the disc leaving the tray on read attempt.
    MediaRemoved { on_attempt: u32 },
    /// Marks provenance as having hidden internal retries.
    HiddenRetries,
    /// Systematic repeatable corruption on every read (for local-agree + external-mismatch test).
    SystematicCorruption { byte_offset: usize, xor_mask: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScriptedFault {
    pub lba: Lba,
    pub fault: FaultKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuardConfig {
    pub lead_in_readable: bool,
    pub lead_out_readable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FixtureConfig {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub generator: GeneratorKind,
    #[serde(default)]
    pub offset_frames: i32,
    #[serde(default)]
    pub offset_unknown: bool,
    #[serde(default)]
    pub cache_sectors: u32,
    #[serde(default = "default_true")]
    pub accurate_stream: bool,
    #[serde(default)]
    pub c2_supported: bool,
    #[serde(default)]
    pub guards: GuardConfig,
    #[serde(default)]
    pub faults: Vec<ScriptedFault>,
    #[serde(default)]
    pub custom_toc: Option<RawToc>,
    /// Reported time of a read that reaches the disc. Cached reads always report 1 ms.
    #[serde(default = "default_disc_read_ms")]
    pub disc_read_ms: u64,
    /// Frames by which every other seek misplaces the audio (0 = accurate stream).
    #[serde(default)]
    pub seek_jitter_frames: i32,
}

fn default_disc_read_ms() -> u64 {
    1
}

fn default_true() -> bool {
    true
}

impl Default for FixtureConfig {
    fn default() -> Self {
        Self {
            name: "golden-two-track".into(),
            description: "Synthetic golden two-track fixture".into(),
            generator: GeneratorKind::GoldenTwoTrack,
            offset_frames: 0,
            offset_unknown: false,
            cache_sectors: 0,
            accurate_stream: true,
            c2_supported: false,
            guards: GuardConfig::default(),
            faults: Vec::new(),
            custom_toc: None,
            disc_read_ms: default_disc_read_ms(),
            seek_jitter_frames: 0,
        }
    }
}

/// Deterministic fault-injecting optical drive simulator (A03, PRD §5 & §7).
pub struct SimulatedDrive {
    drive_id: String,
    profile: DriveProfile,
    raw_toc: RawToc,
    layout: DiscLayout,
    guards: GuardAvailability,
    generator: GeneratorKind,
    /// Simulated drive physical offset: raw[j] = reference[j - offset_frames] (§5).
    physical_offset_frames: i32,
    /// Simulated drive sector cache capacity (0 = non-caching).
    cache_capacity_sectors: usize,
    cache_order: VecDeque<Lba>,
    cache_data: BTreeMap<Lba, (Vec<u8>, bool)>,
    faults: Vec<ScriptedFault>,
    media_generation: u64,
    media_present: bool,
    disconnected: bool,
    /// Tracks how many times each LBA has been physically read from the disc (bypassing cache).
    physical_read_counts: BTreeMap<Lba, u32>,
    /// Tracks total read commands issued.
    total_commands: u64,
    disc_read_ms: u64,
    seek_jitter_frames: i32,
    /// Sector after the last one read from the disc; reading any other one is a seek.
    head_lba: Lba,
    seeks: u64,
}

impl SimulatedDrive {
    pub fn from_fixture(drive_id: impl Into<String>, cfg: FixtureConfig) -> Self {
        let raw_toc = cfg.custom_toc.clone().unwrap_or_else(golden_two_track_toc);
        let layout = DiscLayout::from_raw_toc(raw_toc.clone())
            .expect("fixture TOC must be valid for SimulatedDrive");

        let guards = GuardAvailability {
            lead_in_readable: cfg.guards.lead_in_readable,
            lead_out_readable: cfg.guards.lead_out_readable,
            min_lead_in_lba: if cfg.guards.lead_in_readable {
                Lba(-150)
            } else {
                layout.audio_start_lba
            },
            max_lead_out_overread_sectors: if cfg.guards.lead_out_readable { 150 } else { 0 },
        };

        let cache_policy = if cfg.cache_sectors == 0 {
            CachePolicy::NonCachingTested
        } else {
            CachePolicy::Unknown
        };

        let offset = if cfg.offset_unknown {
            OffsetCorrection::Unknown
        } else if cfg.offset_frames == 0 {
            OffsetCorrection::Known {
                frames: 0,
                source: OffsetSource::MeasuredZero,
                calibrated_utc: Some(Utc::now()),
            }
        } else {
            OffsetCorrection::Known {
                frames: cfg.offset_frames,
                source: OffsetSource::Calibrated,
                calibrated_utc: Some(Utc::now()),
            }
        };

        let profile = DriveProfile {
            key: DriveProfileKey {
                vendor: "RCR".into(),
                model: format!("SimDrive-{}", cfg.name),
                firmware: "1.00".into(),
                transport: Transport::Virtual,
                usb_bridge: None,
            },
            caps: DriveCaps {
                accurate_stream: if cfg.accurate_stream {
                    CapabilityState::Tested
                } else {
                    CapabilityState::Unknown
                },
                cache_policy,
                c2_pointers: if cfg.c2_supported {
                    CapabilityState::Tested
                } else {
                    CapabilityState::Unsupported
                },
                speed_control: CapabilityState::Unsupported,
                subchannel: CapabilityState::Unsupported,
                overread_lead_in: if cfg.guards.lead_in_readable {
                    CapabilityState::Tested
                } else {
                    CapabilityState::Unsupported
                },
                overread_lead_out: if cfg.guards.lead_out_readable {
                    CapabilityState::Tested
                } else {
                    CapabilityState::Unsupported
                },
                max_sectors_per_read: 26,
            },
            offset,
            cache_test_method: if cfg.cache_sectors == 0 {
                Some("synthetic-non-caching".into())
            } else {
                None
            },
            evidence_date_utc: Some(Utc::now()),
            engine_version: env!("CARGO_PKG_VERSION").into(),
        };

        let layout_start = layout.audio_start_lba;
        Self {
            drive_id: drive_id.into(),
            profile,
            raw_toc,
            layout,
            guards,
            generator: cfg.generator,
            physical_offset_frames: cfg.offset_frames,
            cache_capacity_sectors: cfg.cache_sectors as usize,
            cache_order: VecDeque::new(),
            cache_data: BTreeMap::new(),
            faults: cfg.faults,
            media_generation: 1,
            media_present: true,
            disconnected: false,
            physical_read_counts: BTreeMap::new(),
            total_commands: 0,
            disc_read_ms: cfg.disc_read_ms,
            seek_jitter_frames: cfg.seek_jitter_frames,
            head_lba: layout_start,
            seeks: 0,
        }
    }

    pub fn profile_mut(&mut self) -> &mut DriveProfile {
        &mut self.profile
    }

    pub fn bump_media_generation(&mut self) {
        self.media_generation += 1;
        self.cache_order.clear();
        self.cache_data.clear();
    }

    pub fn set_media_present(&mut self, present: bool) {
        self.media_present = present;
        if present {
            self.bump_media_generation();
        }
    }

    pub fn set_disconnected(&mut self, disconnected: bool) {
        self.disconnected = disconnected;
    }

    pub fn total_commands(&self) -> u64 {
        self.total_commands
    }

    pub fn physical_reads_for(&self, lba: Lba) -> u32 {
        *self.physical_read_counts.get(&lba).unwrap_or(&0)
    }

    fn synthesize_sector(&self, raw_lba: Lba) -> Vec<u8> {
        let jitter = (self.seeks % 2) as i64 * self.seek_jitter_frames as i64;
        let raw_start_frame = (raw_lba.0 as i64) * (FRAMES_PER_SECTOR as i64) + jitter;
        let mut buf = Vec::with_capacity(BYTES_PER_SECTOR);
        for offset in 0..(FRAMES_PER_SECTOR as i64) {
            // PRD §5: raw[j] = reference[j - k] so correcting by k (output[i] = raw[i + k]) recovers reference[i]!
            let ref_frame_idx = (raw_start_frame + offset) - (self.physical_offset_frames as i64);
            let [l, r] = match self.generator {
                GeneratorKind::GoldenTwoTrack => golden_frame_at(ref_frame_idx),
                GeneratorKind::NonPeriodic => nonperiodic_frame_at(ref_frame_idx),
                GeneratorKind::Silence => [0, 0],
                GeneratorKind::RepeatingPattern => repeating_pattern_frame_at(ref_frame_idx),
            };
            buf.extend_from_slice(&l.to_le_bytes());
            buf.extend_from_slice(&r.to_le_bytes());
        }
        debug_assert_eq!(buf.len(), BYTES_PER_SECTOR);
        debug_assert_eq!(BYTES_PER_SECTOR, FRAMES_PER_SECTOR * BYTES_PER_FRAME);
        buf
    }

    fn insert_cache(&mut self, lba: Lba, sector_bytes: Vec<u8>, c2: bool) {
        if self.cache_capacity_sectors == 0 {
            return;
        }
        if !self.cache_data.contains_key(&lba) {
            while self.cache_order.len() >= self.cache_capacity_sectors {
                if let Some(evicted) = self.cache_order.pop_front() {
                    self.cache_data.remove(&evicted);
                }
            }
            self.cache_order.push_back(lba);
        }
        self.cache_data.insert(lba, (sector_bytes, c2));
    }
}

impl Drive for SimulatedDrive {
    fn id(&self) -> &str {
        &self.drive_id
    }

    fn profile(&self) -> DriveProfile {
        self.profile.clone()
    }

    fn inspect(&mut self) -> Result<DiscSnapshot, DriveError> {
        if self.disconnected {
            return Err(DriveError::Disconnected);
        }
        if !self.media_present {
            return Err(DriveError::NoMedia);
        }
        Ok(DiscSnapshot {
            media_generation: self.media_generation,
            raw_toc: self.raw_toc.clone(),
            layout: self.layout.clone(),
            guards: self.guards,
        })
    }

    fn read_once(&mut self, req: ReadRequest) -> Result<Observation, DriveError> {
        self.total_commands += 1;

        if self.disconnected {
            return Err(DriveError::Disconnected);
        }
        if !self.media_present {
            return Err(DriveError::NoMedia);
        }
        if req.expected_generation != self.media_generation {
            return Err(DriveError::MediaChanged {
                expected: req.expected_generation,
                actual: self.media_generation,
            });
        }
        if req.sector_count == 0 {
            return Err(DriveError::Unsupported("sector_count must be > 0".into()));
        }
        if req.sector_count > self.profile.caps.max_sectors_per_read {
            return Err(DriveError::Unsupported(format!(
                "requested {} sectors exceeds drive limit {}",
                req.sector_count, self.profile.caps.max_sectors_per_read
            )));
        }

        let (min_lba, max_lba_excl) = self.layout.permitted_raw_lba_bounds(self.guards);
        let mut out_bytes = Vec::with_capacity((req.sector_count as usize) * BYTES_PER_SECTOR);
        let mut c2_alerts = Vec::with_capacity(req.sector_count as usize);
        let mut any_c2 = false;
        let mut hidden_retries = false;
        let mut cache_hit_any = false;
        let mut truncate_total_by: usize = 0;
        let mut elapsed_ms = 1;

        for idx in 0..req.sector_count {
            let lba = Lba(req.start_lba.0 + idx as i32);
            if lba < min_lba || lba >= max_lba_excl {
                return Err(DriveError::Uncorrectable {
                    lba: lba.0,
                    detail: format!(
                        "LBA {} outside permitted audio bounds [{}..{})",
                        lba.0, min_lba.0, max_lba_excl.0
                    ),
                });
            }

            // Check simulated drive cache first!
            if self.cache_capacity_sectors > 0
                && let Some((cached_bytes, cached_c2)) = self.cache_data.get(&lba).cloned()
            {
                cache_hit_any = true;
                if cached_c2 {
                    any_c2 = true;
                }
                c2_alerts.push(cached_c2);
                out_bytes.extend_from_slice(&cached_bytes);
                continue;
            }

            // Physical media read
            if lba != self.head_lba {
                self.seeks += 1;
            }
            self.head_lba = Lba(lba.0 + 1);
            elapsed_ms = self.disc_read_ms;
            let attempt = {
                let entry = self.physical_read_counts.entry(lba).or_insert(0);
                *entry += 1;
                *entry
            };

            let mut sector = self.synthesize_sector(lba);
            let mut sector_c2 = false;

            let matching_faults: Vec<FaultKind> = self
                .faults
                .iter()
                .filter(|f| f.lba == lba)
                .map(|f| f.fault.clone())
                .collect();

            for fault in matching_faults {
                match fault {
                    FaultKind::CorruptByte {
                        attempt: target,
                        byte_offset,
                        xor_mask,
                    } => {
                        if target.is_none() || target == Some(attempt) {
                            let pos = byte_offset % BYTES_PER_SECTOR;
                            sector[pos] ^= xor_mask;
                        }
                    }
                    FaultKind::AlternatingBytes { xor_a, xor_b } => {
                        let mask = if attempt % 2 == 1 { xor_a } else { xor_b };
                        sector[0] ^= mask;
                    }
                    FaultKind::C2OnlyAlert { attempt: target } => {
                        if target.is_none() || target == Some(attempt) {
                            sector_c2 = true;
                        }
                    }
                    FaultKind::C2WithCorruption {
                        attempt: target,
                        byte_offset,
                        xor_mask,
                    } => {
                        if target.is_none() || target == Some(attempt) {
                            sector_c2 = true;
                            let pos = byte_offset % BYTES_PER_SECTOR;
                            sector[pos] ^= xor_mask;
                        }
                    }
                    FaultKind::ShortTransfer {
                        attempt: target,
                        truncate_bytes,
                    } => {
                        if target.is_none() || target == Some(attempt) {
                            truncate_total_by = truncate_total_by.max(truncate_bytes);
                        }
                    }
                    FaultKind::Uncorrectable { attempt: target } => {
                        if target.is_none() || target == Some(attempt) {
                            return Err(DriveError::Uncorrectable {
                                lba: lba.0,
                                detail: format!(
                                    "scripted uncorrectable error on attempt {attempt}"
                                ),
                            });
                        }
                    }
                    FaultKind::Timeout { attempt: target } => {
                        if target.is_none() || target == Some(attempt) {
                            return Err(DriveError::Timeout(req.deadline_ms));
                        }
                    }
                    FaultKind::MediaChange { on_attempt } => {
                        if attempt == on_attempt {
                            self.bump_media_generation();
                            return Err(DriveError::MediaChanged {
                                expected: req.expected_generation,
                                actual: self.media_generation,
                            });
                        }
                    }
                    FaultKind::Disconnect { on_attempt } => {
                        if attempt == on_attempt {
                            self.disconnected = true;
                            return Err(DriveError::Disconnected);
                        }
                    }
                    FaultKind::MediaRemoved { on_attempt } => {
                        if attempt == on_attempt {
                            self.media_present = false;
                            return Err(DriveError::NoMedia);
                        }
                    }
                    FaultKind::HiddenRetries => {
                        hidden_retries = true;
                    }
                    FaultKind::SystematicCorruption {
                        byte_offset,
                        xor_mask,
                    } => {
                        let pos = byte_offset % BYTES_PER_SECTOR;
                        sector[pos] ^= xor_mask;
                    }
                }
            }

            let c2_reported =
                sector_c2 && self.profile.caps.c2_pointers != CapabilityState::Unsupported;
            if c2_reported {
                any_c2 = true;
            }
            c2_alerts.push(c2_reported);
            self.insert_cache(lba, sector.clone(), c2_reported);
            out_bytes.extend_from_slice(&sector);
        }

        if truncate_total_by > 0 {
            let new_len = out_bytes.len().saturating_sub(truncate_total_by);
            out_bytes.truncate(new_len);
        }

        let c2_availability = if self.profile.caps.c2_pointers != CapabilityState::Unsupported {
            C2Availability::Available
        } else {
            C2Availability::Unavailable
        };

        Ok(Observation {
            request_id: req.request_id,
            media_generation: self.media_generation,
            actual_start_lba: req.start_lba,
            sector_count: req.sector_count,
            data: out_bytes,
            status: if any_c2 {
                ObservationStatus::C2Alert
            } else {
                ObservationStatus::Ok
            },
            c2_availability,
            c2_sector_alerts: if c2_availability == C2Availability::Available {
                c2_alerts
            } else {
                Vec::new()
            },
            provenance: IoProvenance {
                backend_name: "rcr-simulated".into(),
                hidden_retries_possible: hidden_retries,
                served_from_cache_suspected: cache_hit_any,
            },
            elapsed_ms,
        })
    }

    fn eject(&mut self) -> Result<(), DriveError> {
        if self.disconnected {
            return Err(DriveError::Disconnected);
        }
        self.media_present = false;
        self.cache_order.clear();
        self.cache_data.clear();
        Ok(())
    }
}
