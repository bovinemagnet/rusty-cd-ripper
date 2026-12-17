use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    #[default]
    Unknown,
    Unsupported,
    Reported,
    Tested,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CachePolicy {
    #[default]
    Unknown,
    Unsupported,
    /// Drive verified not to serve cached audio sectors on re-read.
    NonCachingTested,
    /// Drive caches audio, but reading disjoint permitted audio > cache_bound + margin evicts it.
    EvictionValidated {
        cache_bound_sectors: u32,
        margin_sectors: u32,
    },
}

impl CachePolicy {
    pub fn supports_independent_reread(&self) -> bool {
        matches!(
            self,
            Self::NonCachingTested | Self::EvictionValidated { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Unsupported => "unsupported",
            Self::NonCachingTested => "non_caching_tested",
            Self::EvictionValidated { .. } => "eviction_validated",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Sata,
    Atapi,
    Usb,
    Scsi,
    Virtual,
    Unknown,
}

/// Profile key including vendor, model, firmware, transport, and USB bridge when observable (FR-03, ADR-03).
/// Changing USB bridge or firmware produces a different key, invalidating qualification.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveProfileKey {
    pub vendor: String,
    pub model: String,
    pub firmware: String,
    pub transport: Transport,
    pub usb_bridge: Option<String>,
}

impl DriveProfileKey {
    pub fn canonical_id(&self) -> String {
        let bridge = self.usb_bridge.as_deref().unwrap_or("none");
        format!(
            "{}|{}|{}|{:?}|{}",
            self.vendor.trim(),
            self.model.trim(),
            self.firmware.trim(),
            self.transport,
            bridge.trim()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OffsetSource {
    /// Explicitly unknown (distinct from measured zero).
    Unknown,
    /// Calibrated against a known reference disc/fixture with zero displacement.
    MeasuredZero,
    /// Calibrated against reference pressings / fixture.
    Calibrated,
    /// Manually declared by user (visible in log; cannot alone qualify secure rereads per ADR-03).
    ManualDeclaration,
}

impl OffsetSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::MeasuredZero => "measured_zero",
            Self::Calibrated => "calibrated",
            Self::ManualDeclaration => "manual_declaration",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OffsetCorrection {
    /// Offset has not been measured; uses zero displacement only for unconfirmed output.
    #[default]
    Unknown,
    /// Explicitly known signed correction in stereo sample frames (ADR-02).
    Known {
        frames: i32,
        source: OffsetSource,
        calibrated_utc: Option<DateTime<Utc>>,
    },
}

impl OffsetCorrection {
    pub fn effective_frames(&self) -> i32 {
        match self {
            Self::Unknown => 0,
            Self::Known { frames, .. } => *frames,
        }
    }

    pub fn is_known(&self) -> bool {
        matches!(self, Self::Known { .. })
    }

    pub fn is_qualified_for_secure(&self) -> bool {
        matches!(
            self,
            Self::Known {
                source: OffsetSource::MeasuredZero | OffsetSource::Calibrated,
                ..
            }
        )
    }

    pub fn source(&self) -> OffsetSource {
        match self {
            Self::Unknown => OffsetSource::Unknown,
            Self::Known { source, .. } => source.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveCaps {
    pub accurate_stream: CapabilityState,
    pub cache_policy: CachePolicy,
    pub c2_pointers: CapabilityState,
    pub speed_control: CapabilityState,
    pub subchannel: CapabilityState,
    pub overread_lead_in: CapabilityState,
    pub overread_lead_out: CapabilityState,
    pub max_sectors_per_read: u32,
}

impl Default for DriveCaps {
    fn default() -> Self {
        Self {
            accurate_stream: CapabilityState::Unknown,
            cache_policy: CachePolicy::Unknown,
            c2_pointers: CapabilityState::Unknown,
            speed_control: CapabilityState::Unknown,
            subchannel: CapabilityState::Unknown,
            overread_lead_in: CapabilityState::Unknown,
            overread_lead_out: CapabilityState::Unknown,
            max_sectors_per_read: 16,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriveProfile {
    pub key: DriveProfileKey,
    pub caps: DriveCaps,
    pub offset: OffsetCorrection,
    pub cache_test_method: Option<String>,
    pub evidence_date_utc: Option<DateTime<Utc>>,
    pub engine_version: String,
}

impl DriveProfile {
    /// Local secure status requires:
    /// 1. Tested accurate stream (stable alignment)
    /// 2. Tested non-caching or validated eviction cache policy
    /// 3. Qualified known offset (calibrated or measured zero; manual alone or unknown cannot qualify)
    pub fn qualified_for_secure(&self) -> bool {
        self.caps.accurate_stream == CapabilityState::Tested
            && self.caps.cache_policy.supports_independent_reread()
            && self.offset.is_qualified_for_secure()
    }

    pub fn qualification_gaps(&self) -> Vec<String> {
        let mut gaps = Vec::new();
        if self.caps.accurate_stream != CapabilityState::Tested {
            gaps.push(format!(
                "accurate_stream is {:?} (requires Tested)",
                self.caps.accurate_stream
            ));
        }
        if !self.caps.cache_policy.supports_independent_reread() {
            gaps.push(format!(
                "cache_policy is {} (independent reread not proven)",
                self.caps.cache_policy.label()
            ));
        }
        if !self.offset.is_qualified_for_secure() {
            gaps.push(format!(
                "offset correction is {:?} (calibrated or measured zero required)",
                self.offset.source()
            ));
        }
        gaps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_profile() -> DriveProfile {
        DriveProfile {
            key: DriveProfileKey {
                vendor: "RCR".into(),
                model: "SimDrive".into(),
                firmware: "1.00".into(),
                transport: Transport::Usb,
                usb_bridge: Some("ASMedia-ASM1153".into()),
            },
            caps: DriveCaps {
                accurate_stream: CapabilityState::Tested,
                cache_policy: CachePolicy::NonCachingTested,
                c2_pointers: CapabilityState::Unsupported,
                max_sectors_per_read: 26,
                ..DriveCaps::default()
            },
            offset: OffsetCorrection::Known {
                frames: 0,
                source: OffsetSource::MeasuredZero,
                calibrated_utc: Some(Utc::now()),
            },
            cache_test_method: Some("synthetic-non-caching".into()),
            evidence_date_utc: Some(Utc::now()),
            engine_version: "0.1.0".into(),
        }
    }

    #[test]
    fn distinguishes_unknown_offset_from_measured_zero_and_manual() {
        let mut p = sample_profile();
        assert!(p.qualified_for_secure());

        p.offset = OffsetCorrection::Unknown;
        assert!(!p.qualified_for_secure());
        assert_eq!(p.offset.effective_frames(), 0);

        p.offset = OffsetCorrection::Known {
            frames: 6,
            source: OffsetSource::ManualDeclaration,
            calibrated_utc: None,
        };
        assert!(!p.qualified_for_secure());
        assert_eq!(p.offset.effective_frames(), 6);
    }

    #[test]
    fn bridge_or_firmware_change_changes_profile_key() {
        let p1 = sample_profile();
        let mut p2 = p1.clone();
        p2.key.firmware = "1.01".into();
        assert_ne!(p1.key, p2.key);
        assert_ne!(p1.key.canonical_id(), p2.key.canonical_id());

        let mut p3 = p1.clone();
        p3.key.usb_bridge = Some("JMicron-JMS578".into());
        assert_ne!(p1.key, p3.key);
    }
}
