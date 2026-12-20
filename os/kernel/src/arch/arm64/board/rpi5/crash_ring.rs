//! Reserved warm-reset RAM, independent of both allocators and filesystems.
//!
//! Probe format: 512 consecutive 128-byte records. Each has the ASCII magic
//! MPCRING1, a little-endian u64 sequence, a little-endian u32 byte count,
//! 104 bytes of data (zero padded), and a little-endian IEEE CRC32 over the
//! first 124 bytes. Sequence n lives in slot n % 512. Replay the last 512
//! sequence numbers in order, skipping invalid records. No shared header is
//! needed: a reset during write can tear only the record in progress.
#![forbid(unsafe_code)]

use makepad_os_core::lz4_boot::crc32_ieee;

pub const BYTES: usize = 64 * 1024;
const MAGIC: &[u8; 8] = b"MPCRING1";
const RECORD: usize = 128;
const COUNT: usize = BYTES / RECORD;
const DATA: usize = 20;
const CRC: usize = RECORD - 4;
const CAPACITY: usize = CRC - DATA;

fn slot(seq: u64) -> usize { seq as usize % COUNT }

fn decode(record: &[u8], index: usize) -> Option<(u64, &[u8])> {
    if &record[..8] != MAGIC { return None; }
    let seq = u64::from_le_bytes(record[8..16].try_into().ok()?);
    let len = u32::from_le_bytes(record[16..DATA].try_into().ok()?) as usize;
    if slot(seq) != index || !(1..=CAPACITY).contains(&len) { return None; }
    if crc32_ieee(&record[..CRC]).to_le_bytes() != record[CRC..] { return None; }
    Some((seq, &record[DATA..DATA + len]))
}

pub struct CrashRing<'a> {
    memory: &'a mut [u8],
    next: u64,
}

impl<'a> CrashRing<'a> {
    /// Recover from retained RAM, or start empty if no records check out.
    pub fn open(memory: &'a mut [u8]) -> Option<Self> {
        let memory = memory.get_mut(..BYTES)?;
        let mut latest = None;
        for (index, record) in memory.chunks_exact(RECORD).enumerate() {
            if let Some((seq, _)) = decode(record, index) {
                if latest.is_none_or(|old| seq.wrapping_sub(old) < (1 << 63)) {
                    latest = Some(seq);
                }
            }
        }
        Some(Self { memory, next: latest.map_or(0, |seq| seq.wrapping_add(1)) })
    }

    /// The caller serializes writers. Commit each fragment independently so
    /// even a panic without a final newline reaches RAM.
    pub fn append(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(CAPACITY) {
            let at = slot(self.next) * RECORD;
            let record = &mut self.memory[at..at + RECORD];
            record[..8].copy_from_slice(MAGIC);
            record[8..16].copy_from_slice(&self.next.to_le_bytes());
            record[16..DATA].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            record[DATA..DATA + chunk.len()].copy_from_slice(chunk);
            record[DATA + chunk.len()..CRC].fill(0);
            let crc = crc32_ieee(&record[..CRC]);
            record[CRC..].copy_from_slice(&crc.to_le_bytes());
            #[cfg(target_os = "none")]
            crate::arch::arm64::mmu::dcache_clean_range(record.as_ptr() as u64, RECORD);
            self.next = self.next.wrapping_add(1);
        }
    }

    pub fn replay(&self, mut write: impl FnMut(&[u8])) {
        for age in (1..=COUNT as u64).rev() {
            let expected = self.next.wrapping_sub(age);
            let index = slot(expected);
            let start = index * RECORD;
            if let Some((seq, data)) = decode(&self.memory[start..start + RECORD], index) {
                if seq == expected { write(data); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn replay(memory: &mut [u8]) -> Vec<u8> {
        let mut log = Vec::new();
        CrashRing::open(memory).unwrap().replay(|chunk| log.extend_from_slice(chunk));
        log
    }

    #[test]
    fn rejects_short_region_and_keeps_neighbors_intact() {
        let mut region = vec![0x5a; BYTES + 8];
        assert!(CrashRing::open(&mut region[..BYTES - 1]).is_none());
        assert!(replay(&mut region).is_empty());
        let message = vec![b'X'; 3 * CAPACITY + 1];
        CrashRing::open(&mut region).unwrap().append(&message);
        assert_eq!(&region[..8], MAGIC);
        assert_eq!(replay(&mut region), message);
        assert_eq!(&region[BYTES..], &[0x5a; 8]);
    }

    #[test]
    fn preserves_records_across_boot_and_ignores_torn_last_write() {
        let mut region = vec![0; BYTES];
        let mut log = CrashRing::open(&mut region).unwrap();
        log.append(b"boot\n");
        log.append(b"panic PC ");
        log.append(b"0x");
        region[2 * RECORD + CRC] ^= 0x80;
        assert_eq!(replay(&mut region), b"boot\npanic PC ");
        CrashRing::open(&mut region).unwrap().append(b"unavailable");
        assert_eq!(replay(&mut region), b"boot\npanic PC unavailable");
    }

    #[test]
    fn corrupt_metadata_payload_and_displaced_records_are_skipped() {
        let mut region = vec![0; BYTES];
        let mut log = CrashRing::open(&mut region).unwrap();
        for byte in b"abcdef" { log.append(&[*byte]); }
        region[0] ^= 1;
        region[RECORD + 16..RECORD + DATA].fill(0xff);
        region[2 * RECORD + DATA] ^= 1;
        region.copy_within(4 * RECORD..5 * RECORD, 3 * RECORD);
        assert_eq!(replay(&mut region), b"ef");
    }

    #[test]
    fn wraps_at_ring_end_and_u64_sequence_rollover() {
        let mut region = vec![0; BYTES];
        let mut log = CrashRing::open(&mut region).unwrap();
        log.next = u64::MAX - 2;
        for i in 0u32..6 { log.append(&i.to_le_bytes()); }
        let head: Vec<u8> = (0u32..6).flat_map(u32::to_le_bytes).collect();
        assert_eq!(replay(&mut region), head);
        let mut log = CrashRing::open(&mut region).unwrap();
        for i in 6..COUNT + 6 { log.append(&(i as u32).to_le_bytes()); }
        let expected: Vec<u8> = (6..COUNT + 6).flat_map(|i| (i as u32).to_le_bytes()).collect();
        assert_eq!(replay(&mut region), expected);
    }
}
