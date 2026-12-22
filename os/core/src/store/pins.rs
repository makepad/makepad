//! In-memory ownership of store blocks retained by handles and mappings.
#![forbid(unsafe_code)]

use super::KvSnapshot;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinStats {
    pub faults: u64,
    pub pages: u64,
    pub read_bytes: u64,
    pub clusters: u64,
    pub zero_pages: u64,
    pub raced: u64,
    pub refused: u64,
    pub io_err: u64,
    pub fill_ns_total: u64,
    pub fill_ns_max: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RaStream {
    pub next: u64,
    pub win: u32,
    pub age: u32,
}

#[derive(Clone, Debug)]
pub struct Pin {
    pub id: u64,
    pub snap: KvSnapshot,
    pub mount: u64,
    pub handles: u32,
    pub maps: u32,
    pub readers: u32,
    pub key: [u8; 48],
    pub key_len: u8,
    pub stats: PinStats,
    ra: [RaStream; 16],
    ra_clock: u32,
}

impl Pin {
    /// Plan in file offsets so readers of different regions of the pin can retain their streams.
    pub fn ra_plan(&mut self, off: u64, page_size: u64, init: u32, max: u32) -> (u64, u32) {
        assert!(page_size.is_power_of_two() && page_size <= u64::from(max));
        let max = (u64::from(max) & !(page_size - 1)) as u32;
        let init = u64::from(init).clamp(page_size, u64::from(max)).next_multiple_of(page_size) as u32;
        let fault_page = off & !(page_size - 1);
        self.ra_clock = self.ra_clock.wrapping_add(1);
        for s in &mut self.ra {
            if s.win != 0 && (s.next..s.next.saturating_add(u64::from(s.win))).contains(&fault_page) {
                s.win = s.win.saturating_mul(2).min(max);
                s.next = fault_page.saturating_add(u64::from(s.win));
                s.age = self.ra_clock;
                return (fault_page, s.win);
            }
        }
        let slot = self.ra.iter().position(|s| s.win == 0).unwrap_or_else(|| {
            self.ra.iter().enumerate().max_by_key(|(_, s)| self.ra_clock.wrapping_sub(s.age)).unwrap().0
        });
        let start = if init.is_power_of_two() { fault_page & !(u64::from(init) - 1) } else { fault_page };
        self.ra[slot] = RaStream { next: start.saturating_add(u64::from(init)), win: init, age: self.ra_clock };
        (start, init)
    }

    pub fn key_str(&self) -> &str {
        self.key.get(..usize::from(self.key_len))
            .and_then(|bytes| core::str::from_utf8(bytes).ok())
            .unwrap_or("?")
    }
}

/// Pins in ID order: IDs only grow and a removal keeps the order, so a lookup is a binary
/// search. The table grows with the open records (memory is its only bound): a refused open
/// costs the caller a whole-record copy.
pub struct PinTable {
    next_id: u64,
    pins: Vec<Pin>,
    peak: usize,
}

impl PinTable {
    pub const fn new() -> Self {
        Self { next_id: 1, pins: Vec::new(), peak: 0 }
    }

    /// Each open owns a distinct ID, even when two handles protect the same blocks.
    pub fn open(&mut self, snap: KvSnapshot, mount: u64, key: &[u8]) -> Option<u64> {
        let id = self.next_id;
        let next = id.checked_add(1)?;
        self.pins.try_reserve(1).ok()?;
        let mut name = [0; 48];
        let n = name.len().min(key.len());
        name[..n].copy_from_slice(&key[..n]);
        self.pins.push(Pin {
            id, snap, mount, handles: 1, maps: 0, readers: 0, key: name, key_len: n as u8,
            stats: PinStats::default(), ra: [RaStream::default(); 16], ra_clock: 0,
        });
        self.next_id = next;
        self.peak = self.peak.max(self.pins.len());
        Some(id)
    }

    fn index(&self, id: u64) -> Option<usize> { self.pins.binary_search_by_key(&id, |p| p.id).ok() }
    pub fn get(&self, id: u64) -> Option<&Pin> { self.index(id).map(|i| &self.pins[i]) }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut Pin> { self.index(id).map(|i| &mut self.pins[i]) }
    pub fn iter(&self) -> core::slice::Iter<'_, Pin> { self.pins.iter() }
    pub fn len(&self) -> usize { self.pins.len() }
    pub fn is_empty(&self) -> bool { self.pins.is_empty() }
    /// The most pins open at once since this table was made.
    pub fn peak(&self) -> usize { self.peak }

    /// Create a mapping from an open handle. A closed ID can only serve existing mappings.
    pub fn inc_map(&mut self, id: u64) -> Option<(KvSnapshot, u64)> {
        let pin = self.get_mut(id)?;
        if pin.handles == 0 { return None; }
        pin.maps = pin.maps.checked_add(1)?;
        Some((pin.snap, pin.mount))
    }

    /// A range read outlives close and mapping reconciliation between its chunks.
    pub fn inc_reader(&mut self, id: u64) -> Option<(KvSnapshot, u64)> {
        let pin = self.get_mut(id)?;
        if pin.handles == 0 { return None; }
        pin.readers = pin.readers.checked_add(1)?;
        Some((pin.snap, pin.mount))
    }

    /// As [`Self::inc_reader`], also for a pin that only a mapping or another reader still holds:
    /// a page fault outlives the handle its mapping was made from.
    pub fn hold(&mut self, id: u64) -> Option<(KvSnapshot, u64)> {
        let pin = self.get_mut(id)?;
        pin.readers = pin.readers.checked_add(1)?;
        Some((pin.snap, pin.mount))
    }

    pub fn dec_reader(&mut self, id: u64) {
        if let Some(i) = self.index(id).filter(|&i| self.pins[i].readers != 0) {
            self.pins[i].readers -= 1;
            self.remove_if_unused(i);
        }
    }

    /// Whether a mapped page of this pin can be dropped and read again: not once another store is
    /// mounted, whose blocks are not the pin's.
    pub fn evictable(&self, id: u64, mount: u64) -> bool {
        self.get(id).is_some_and(|p| p.mount == mount)
    }

    fn remove_if_unused(&mut self, i: usize) {
        let pin = &self.pins[i];
        // Short-lived pins are the newest, at the end: their removal moves little.
        if pin.handles == 0 && pin.maps == 0 && pin.readers == 0 { self.pins.remove(i); }
    }

    pub fn close(&mut self, id: u64) -> bool {
        let Some(i) = self.index(id).filter(|&i| self.pins[i].handles != 0) else { return false };
        self.pins[i].handles -= 1;
        self.remove_if_unused(i);
        true
    }

    pub fn dec_map(&mut self, id: u64) {
        if let Some(i) = self.index(id).filter(|&i| self.pins[i].maps != 0) {
            self.pins[i].maps -= 1;
            self.remove_if_unused(i);
        }
    }

    /// Reconcile with the region table after an unmap that may have split a region.
    pub fn gc(&mut self, id: u64, still_mapped: bool) {
        if still_mapped { return; }
        if let Some(i) = self.index(id) {
            self.pins[i].maps = 0;
            self.remove_if_unused(i);
        }
    }

    /// Full range of the earliest pin intersecting the candidate on this mount.
    /// Prefer the longest pin at the same start so a forward scan skips its siblings.
    pub fn first_pinned(&self, mount: u64, start: u64, count: u64) -> Option<core::ops::Range<u64>> {
        if count == 0 { return None; }
        let end = start.saturating_add(count);
        self.pins.iter()
            .filter(|p| p.mount == mount && p.snap.block_count != 0 && p.snap.start_block < end)
            .map(|p| p.snap.start_block..p.snap.start_block.saturating_add(u64::from(p.snap.block_count)))
            .filter(|pin| pin.end > start)
            .min_by_key(|pin| (pin.start, core::cmp::Reverse(pin.end)))
    }
}

impl Default for PinTable {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_pin() -> Pin {
        let mut table = PinTable::new();
        let id = table.open(KvSnapshot::default(), 0, b"ra").unwrap();
        table.get(id).unwrap().clone()
    }

    #[test]
    fn ra_plan_doubles_on_sequential_and_caps() {
        for page in [4096, 16384] {
            let mut pin = test_pin();
            let init = 16384;
            assert_eq!(pin.ra_plan(page - 1, page, init, 262144), (0, init));
            let mut off = u64::from(init);
            for win in [32768, 65536, 131072, 262144, 262144] {
                assert_eq!(pin.ra_plan(off + 1, page, init, 262144), (off, win));
                off += u64::from(win);
            }
        }
        assert_eq!(test_pin().ra_plan(20481, 4096, 8193, 65536), (20480, 12288));
    }

    #[test]
    fn ra_plan_evicts_oldest_stream() {
        let mut pin = test_pin();
        let streams = pin.ra.len() as u64;
        pin.ra_clock = u32::MAX - 2;
        let spacing = 1 << 20;
        let mut plan = |off| pin.ra_plan(off, 4096, 16384, 262144).1;
        for i in 0..streams { assert_eq!(plan(i * spacing), 16384); }
        assert_eq!(plan(16384), 32768); // Refresh stream zero across clock wrap.
        assert_eq!(plan(streams * spacing), 16384);
        assert_eq!(plan(2 * spacing + 16384), 32768);
        assert_eq!(plan(spacing + 16384), 16384);
    }

    #[test]
    fn ra_plan_retains_sixteen_sequential_streams() {
        let mut pin = test_pin();
        let mut offset = 0;
        for win in [16384, 32768, 65536, 131072, 262144, 262144] {
            for i in 0..16 {
                let at = (i << 20) + offset;
                assert_eq!(pin.ra_plan(at, 4096, 16384, 262144), (at, win));
            }
            offset += u64::from(win);
        }
    }

    #[test]
    fn ra_plan_handles_concurrent_strided_readers() {
        let mut pin = test_pin();
        for i in 0..4 { assert_eq!(pin.ra_plan(i << 20, 4096, 16384, 65536).1, 16384); }
        for (off, win) in [(20480, 32768), (61440, 65536), (135168, 65536)] {
            for i in (0..4).rev() {
                let fault = (i << 20) + off;
                assert_eq!(pin.ra_plan(fault + 7, 4096, 16384, 65536), (fault, win));
            }
        }
    }

    #[test]
    fn pins_grow_past_every_open_store_and_stay_ordered() {
        // A warm JIT boot maps hundreds of cache stores and their code runs at once, and reads
        // headers of more: a full table would turn each further open into a whole-record copy.
        let mut pins = PinTable::new();
        let snap = |i: u64| KvSnapshot { start_block: 100 + 2 * i, block_count: 1, ..Default::default() };
        let ids: Vec<u64> = (0..2048).map(|i| pins.open(snap(i), 1, b"/cache/relax/cache/store.rcs").unwrap()).collect();
        assert_eq!((pins.len(), pins.peak()), (2048, 2048));
        for (i, &id) in ids.iter().enumerate() {
            assert_eq!(pins.inc_map(id), Some((snap(i as u64), 1)));
            if i % 3 == 0 { assert!(pins.close(id)); }
        }
        // Unmapping every other store removes pins from the middle of the table.
        for &id in ids.iter().step_by(2) { pins.dec_map(id); }
        assert!(pins.iter().zip(pins.iter().skip(1)).all(|(a, b)| a.id < b.id));
        for (i, &id) in ids.iter().enumerate() {
            let gone = i % 2 == 0 && i % 3 == 0;
            assert_eq!(pins.get(id).map(|p| p.snap), (!gone).then(|| snap(i as u64)), "pin {i}");
        }
        let header_read = pins.open(snap(9999), 1, b"/cache/relax/cache/header.rcs").unwrap();
        assert!(pins.close(header_read));
        assert!(pins.get(header_read).is_none());
        assert_eq!(pins.peak(), 2048, "the peak survives the pins it counted");
    }

    #[test]
    fn pins_first_pinned_returns_earliest_intersecting_range() {
        let mut pins = PinTable::new();
        for (mount, start_block, block_count) in [(1, 31, 2), (1, 13, 7), (1, 10, 2), (1, 10, 4), (2, 10, 100), (1, 21, 0)] {
            pins.open(KvSnapshot { start_block, block_count, ..Default::default() }, mount, b"k").unwrap();
        }
        assert_eq!(pins.first_pinned(1, 9, 1), None);
        assert_eq!(pins.first_pinned(1, 12, 0), None);
        assert_eq!(pins.first_pinned(1, 9, 2), Some(10..14));
        assert_eq!(pins.first_pinned(1, 12, 2), Some(10..14));
        assert_eq!(pins.first_pinned(1, 13, 30), Some(10..14));
        assert_eq!(pins.first_pinned(1, 14, 30), Some(13..20));
        assert_eq!(pins.first_pinned(1, 20, 11), None);
        assert_eq!(pins.first_pinned(1, 20, 12), Some(31..33));
        assert_eq!(pins.first_pinned(2, 50, u64::MAX), Some(10..110));
    }

    #[test]
    fn range_read_survives_close_and_last_unmap() {
        let mut pins = PinTable::new();
        let snap = KvSnapshot { start_block: 10, block_count: 2, ..Default::default() };
        let id = pins.open(snap, 1, b"record").unwrap();
        pins.inc_map(id).unwrap();
        assert_eq!(pins.inc_reader(id), Some((snap, 1)));
        assert_eq!(pins.inc_reader(id), Some((snap, 1)));
        assert!(pins.close(id));
        assert_eq!(pins.inc_reader(id), None);
        assert_eq!(pins.hold(id), Some((snap, 1)), "a fault on the mapping still reads");
        pins.dec_reader(id);
        pins.gc(id, false);
        pins.dec_reader(id);
        assert_eq!(pins.first_pinned(1, 10, 1), Some(10..12));
        pins.dec_reader(id);
        assert!(pins.is_empty());
        assert_eq!(pins.hold(id), None);
    }

    #[test]
    fn pages_of_a_stale_mount_stay_resident() {
        let mut pins = PinTable::new();
        let id = pins.open(KvSnapshot::default(), 4, b"font").unwrap();
        pins.inc_map(id).unwrap();
        pins.close(id);
        assert!(pins.evictable(id, 4), "the mapping alone keeps its pages readable");
        assert!(!pins.evictable(id, 5) && !pins.evictable(id + 1, 4));
    }

    #[test]
    fn pins_handle_and_map_refcounts() {
        let mut pins = PinTable::new();
        let snap = KvSnapshot { start_block: 10, block_count: 1, ..Default::default() };
        let a = pins.open(snap, 2, &[b'a'; 49]).unwrap();
        let b = pins.open(snap, 2, &[0xff]).unwrap();
        assert!(a != 0 && b > a);
        assert_eq!(pins.get(a).unwrap().key_str().as_bytes(), &[b'a'; 48]);
        assert_eq!(pins.get(b).unwrap().key_str(), "?");
        assert_eq!(pins.inc_map(a), Some((snap, 2)));
        assert_eq!(pins.inc_map(a), Some((snap, 2)));
        assert!(pins.close(a));
        assert!(!pins.close(a));
        assert_eq!(pins.inc_map(a), None);
        pins.dec_map(a);
        pins.gc(a, true);
        assert_eq!(pins.get(a).unwrap().maps, 1);
        pins.dec_map(a);
        assert!(pins.get(a).is_none());
        assert_eq!(pins.first_pinned(2, 10, 1), Some(10..11));
        assert_eq!(pins.inc_map(b), Some((snap, 2)));
        pins.gc(b, false);
        assert_eq!(pins.get(b).unwrap().maps, 0);
        assert!(pins.close(b));
        let c = pins.open(snap, 2, b"again").unwrap();
        assert!(c > b);
        pins.inc_map(c).unwrap();
        assert!(pins.close(c));
        pins.gc(c, false);
        assert!(pins.is_empty());
    }
}
