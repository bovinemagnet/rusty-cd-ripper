use rcr_core::{BYTES_PER_SECTOR, Lba, SectorEvidence};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};

const CACHED_SECTORS: usize = 64;

/// Only sector addresses and disk offsets grow with the disc. Candidate PCM stays on disk,
/// with at most 64 sectors cached during acquisition and one active sector during recovery.
pub(crate) struct EvidenceStore {
    file: File,
    offsets: BTreeMap<Lba, u64>,
    cache: BTreeMap<Lba, SectorEvidence>,
}

impl EvidenceStore {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            file: tempfile::tempfile()?,
            offsets: BTreeMap::new(),
            cache: BTreeMap::new(),
        })
    }

    pub fn contains_key(&self, lba: &Lba) -> bool {
        self.cache.contains_key(lba) || self.offsets.contains_key(lba)
    }

    fn make_room(&mut self) -> io::Result<()> {
        if self.cache.len() < CACHED_SECTORS {
            return Ok(());
        }
        // Retain recent neighbouring sectors for overlap checks.
        let (&lba, ev) = self.cache.first_key_value().expect("full cache");
        let mut metadata = ev.clone();
        for candidate in &mut metadata.candidates {
            candidate.bytes.clear();
        }
        let header = serde_json::to_vec(&metadata)?;
        let offset = self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(&(header.len() as u32).to_le_bytes())?;
        self.file.write_all(&header)?;
        for candidate in &ev.candidates {
            if candidate.bytes.len() != BYTES_PER_SECTOR {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid candidate length",
                ));
            }
            self.file.write_all(&candidate.bytes)?;
        }
        self.offsets.insert(lba, offset);
        self.cache.remove(&lba);
        Ok(())
    }

    pub fn insert(&mut self, lba: Lba, ev: SectorEvidence) -> io::Result<()> {
        self.make_room()?;
        self.offsets.remove(&lba);
        self.cache.insert(lba, ev);
        Ok(())
    }

    pub fn take(&mut self, lba: &Lba) -> io::Result<SectorEvidence> {
        if let Some(ev) = self.cache.remove(lba) {
            return Ok(ev);
        }
        let offset =
            self.offsets.get(lba).copied().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "sector evidence missing")
            })?;
        self.file.seek(SeekFrom::Start(offset))?;
        let mut length = [0; 4];
        self.file.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length) as usize;
        if length > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid evidence header",
            ));
        }
        let mut header = vec![0; length];
        self.file.read_exact(&mut header)?;
        let mut ev: SectorEvidence = serde_json::from_slice(&header)?;
        for candidate in &mut ev.candidates {
            candidate.bytes.resize(BYTES_PER_SECTOR, 0);
            self.file.read_exact(&mut candidate.bytes)?;
        }
        self.offsets.remove(lba);
        Ok(ev)
    }

    pub fn get_mut(&mut self, lba: &Lba) -> io::Result<&mut SectorEvidence> {
        if !self.cache.contains_key(lba) {
            let ev = self.take(lba)?;
            self.insert(*lba, ev)?;
        }
        Ok(self.cache.get_mut(lba).expect("loaded evidence"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcr_core::EvidenceIndependence;

    #[test]
    fn spills_and_restores_conflicting_candidates_without_losing_votes() {
        let mut store = EvidenceStore::new().unwrap();
        for n in 0..2048 {
            let lba = Lba(n);
            let mut ev = SectorEvidence::new(lba);
            ev.record_observation(
                &vec![n as u8; BYTES_PER_SECTOR],
                false,
                EvidenceIndependence::Independent,
                3,
            );
            ev.record_observation(
                &vec![(n + 1) as u8; BYTES_PER_SECTOR],
                true,
                EvidenceIndependence::RepeatedUnqualified,
                5,
            );
            ev.mark_overlap_mismatch();
            store.insert(lba, ev).unwrap();
            assert!(store.cache.len() <= CACHED_SECTORS);
        }
        for n in (0..2048).rev() {
            let ev = store.take(&Lba(n)).unwrap();
            assert!(ev.had_conflict && ev.had_c2_alert && ev.had_overlap_mismatch);
            assert_eq!(ev.attempts, 2);
            assert_eq!(ev.candidates[0].bytes, vec![n as u8; BYTES_PER_SECTOR]);
            assert_eq!(ev.candidates[0].independent_clean_votes, 1);
            assert_eq!(
                ev.candidates[1].bytes,
                vec![(n + 1) as u8; BYTES_PER_SECTOR]
            );
            assert_eq!(ev.candidates[1].suspect_votes, 1);
        }
        assert!(store.cache.is_empty() && store.offsets.is_empty());
    }
}
