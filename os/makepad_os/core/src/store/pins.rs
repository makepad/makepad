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
    ra: [RaStream; 4],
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

pub struct PinTable {
    next_id: u64,
    pins: Vec<Pin>,
    max_pins: usize,
}

impl PinTable {
    pub const fn new() -> Self {
        Self { next_id: 1, pins: Vec::new(), max_pins: 512 }
    }

    /// Each open owns a distinct ID, even when two handles protect the same blocks.
    pub fn open(&mut self, snap: KvSnapshot, mount: u64, key: &[u8]) -> Option<u64> {
        if self.pins.len() >= self.max_pins { return None; }
        let id = self.next_id;
        let next = id.checked_add(1)?;
        self.pins.try_reserve(1).ok()?;
        let mut name = [0; 48];
        let n = name.len().min(key.len());
        name[..n].copy_from_slice(&key[..n]);
        self.pins.push(Pin {
            id, snap, mount, handles: 1, maps: 0, readers: 0, key: name, key_len: n as u8,
            stats: PinStats::default(), ra: [RaStream::default(); 4], ra_clock: 0,
        });
        self.next_id = next;
        Some(id)
    }

    pub fn get(&self, id: u64) -> Option<&Pin> { self.pins.iter().find(|p| p.id == id) }
    pub fn get_mut(&mut self, id: u64) -> Option<&mut Pin> { self.pins.iter_mut().find(|p| p.id == id) }
    pub fn iter(&self) -> core::slice::Iter<'_, Pin> { self.pins.iter() }
    pub fn len(&self) -> usize { self.pins.len() }
    pub fn is_empty(&self) -> bool { self.pins.is_empty() }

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

    pub fn dec_reader(&mut self, id: u64) {
        if let Some(i) = self.pins.iter().position(|p| p.id == id && p.readers != 0) {
            self.pins[i].readers -= 1;
            self.remove_if_unused(i);
        }
    }

    fn remove_if_unused(&mut self, i: usize) {
        let pin = &self.pins[i];
        if pin.handles == 0 && pin.maps == 0 && pin.readers == 0 { self.pins.swap_remove(i); }
    }

    pub fn close(&mut self, id: u64) -> bool {
        let Some(i) = self.pins.iter().position(|p| p.id == id && p.handles != 0) else { return false };
        self.pins[i].handles -= 1;
        self.remove_if_unused(i);
        true
    }

    pub fn dec_map(&mut self, id: u64) {
        if let Some(i) = self.pins.iter().position(|p| p.id == id && p.maps != 0) {
            self.pins[i].maps -= 1;
            self.remove_if_unused(i);
        }
    }

    /// Reconcile with the region table after an unmap that may have split a region.
    pub fn gc(&mut self, id: u64, still_mapped: bool) {
        if still_mapped { return; }
        if let Some(i) = self.pins.iter().position(|p| p.id == id) {
            self.pins[i].maps = 0;
            self.remove_if_unused(i);
        }
    }

    /// Furthest exclusive end of a pin intersecting the candidate run on this mount.
    pub fn first_pinned(&self, mount: u64, start: u64, count: u64) -> Option<u64> {
        if count == 0 { return None; }
        let end = start.saturating_add(count);
        self.pins.iter()
            .filter(|p| p.mount == mount && p.snap.block_count != 0 && p.snap.start_block < end)
            .map(|p| p.snap.start_block.saturating_add(u64::from(p.snap.block_count)))
            .filter(|&pin_end| pin_end > start)
            .max()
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
    fn ra_plan_evicts_oldest_of_four_streams() {
        let mut pin = test_pin();
        pin.ra_clock = u32::MAX - 2;
        let spacing = 1 << 20;
        let mut plan = |off| pin.ra_plan(off, 4096, 16384, 262144).1;
        for i in 0..4 { assert_eq!(plan(i * spacing), 16384); }
        assert_eq!(plan(16384), 32768); // Refresh stream zero across clock wrap.
        assert_eq!(plan(4 * spacing), 16384);
        assert_eq!(plan(2 * spacing + 16384), 32768);
        assert_eq!(plan(spacing + 16384), 16384);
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
    fn pins_first_pinned_returns_overlap_end() {
        let mut pins = PinTable::new();
        for (mount, start_block, block_count) in [(1, 10, 4), (1, 13, 7), (2, 10, 100), (1, 21, 0)] {
            pins.open(KvSnapshot { start_block, block_count, ..Default::default() }, mount, b"k").unwrap();
        }
        assert_eq!(pins.first_pinned(1, 9, 1), None);
        assert_eq!(pins.first_pinned(1, 12, 0), None);
        assert_eq!(pins.first_pinned(1, 9, 2), Some(14));
        assert_eq!(pins.first_pinned(1, 12, 2), Some(20));
        assert_eq!(pins.first_pinned(1, 20, 2), None);
        assert_eq!(pins.first_pinned(2, 50, u64::MAX), Some(110));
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
        pins.gc(id, false);
        pins.dec_reader(id);
        assert_eq!(pins.first_pinned(1, 10, 1), Some(12));
        pins.dec_reader(id);
        assert!(pins.is_empty());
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
        assert_eq!(pins.first_pinned(2, 10, 1), Some(11));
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
