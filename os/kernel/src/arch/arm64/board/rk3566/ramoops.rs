//! The console copy in the `ramoops` area of the MicroDuck's device tree,
//! rk3566.microduck-face-board-v1 "Memory". It is in Linux's `persistent_ram` layout, a signature,
//! the next write offset, the byte count and a ring, so after a reset the stock system shows it as
//! `/sys/fs/pstore/console-ramoops-0`.
#![forbid(unsafe_code)]

use makepad_os_core::dtb::{DtbMemRegion as Region, DtbView};

/// The whole area: one dump record, the console, then pmsg.
pub const AREA: Region = Region { base: 0x0011_0000, size: 0xf_0000 };
const RECORD_SIZE: u32 = 0x2_0000;
const CONSOLE_SIZE: u32 = 0x8_0000;
const PMSG_SIZE: u32 = 0x5_0000;
/// What this kernel uses of the console: its start.
pub const ZONE: Region = Region { base: AREA.base + RECORD_SIZE as u64, size: 64 << 10 };
const _: () = assert!(RECORD_SIZE as u64 + CONSOLE_SIZE as u64 + PMSG_SIZE as u64 == AREA.size && ZONE.size <= CONSOLE_SIZE as u64);

/// "DBGC", little-endian.
pub const SIGNATURE: u32 = 0x4347_4244;
pub const HEADER: usize = 12;

/// [`ZONE`], if the tree reserves the area exactly as specified, for nothing else besides, and none
/// of `held` lies in it: a loader may have moved the kernel there. The depth is the one
/// `DtbView::reserved_regions` takes, so what is accepted here is also kept from the allocator.
pub fn console_zone(dtb: &DtbView, held: &[Region]) -> Option<Region> {
    let node = dtb.find_node(|n| n.depth == 2 && n.parent_name() == "reserved-memory" && n.is_enabled() && n.is_compatible("ramoops"))?;
    let size = |name| node.prop(name).map_or(Some(0), |p| p.as_u32());
    let as_specified = node.reg(0) == Some((AREA.base, AREA.size))
        && [size("record-size"), size("console-size"), size("ftrace-size"), size("pmsg-size"), size("ecc-size")]
            == [Some(RECORD_SIZE), Some(CONSOLE_SIZE), Some(0), Some(PMSG_SIZE), Some(0)];
    let clear = |r: &Region| r.size == 0 || r.base >= AREA.base + AREA.size || r.base.saturating_add(r.size) <= AREA.base;
    let reserved = dtb.reserved_regions();
    let sole = reserved.dropped == 0 && reserved.as_slice().iter().filter(|r| !clear(r)).count() == 1;
    (as_specified && sole && held.iter().all(clear)).then_some(ZONE)
}

/// The newest bytes of the console in ordinary memory, for a reader that may come at any time.
pub struct Recent {
    bytes: [u8; Self::SIZE],
    /// Every byte since the boot. Byte n is at n modulo the size.
    total: u64,
}

impl Recent {
    pub const SIZE: usize = 32 << 10;

    pub const fn new() -> Self { Self { bytes: [0; Self::SIZE], total: 0 } }

    pub fn append(&mut self, mut text: &[u8]) {
        while !text.is_empty() {
            let at = (self.total % Self::SIZE as u64) as usize;
            let (now, later) = text.split_at(text.len().min(Self::SIZE - at));
            self.bytes[at..at + now.len()].copy_from_slice(now);
            self.total += now.len() as u64;
            text = later;
        }
    }

    /// Copies from byte `offset` of the boot on, or from the oldest that is left if that one is gone. Returns
    /// how many there were so far, and how many were copied.
    pub fn copy(&self, offset: u64, out: &mut [u8]) -> (u64, usize) {
        let start = offset.max(self.total.saturating_sub(Self::SIZE as u64));
        let len = usize::try_from(self.total.saturating_sub(start)).unwrap_or(0).min(out.len());
        for (to, at) in out[..len].iter_mut().zip(start..) { *to = self.bytes[(at % Self::SIZE as u64) as usize]; }
        (self.total, len)
    }
}

impl Default for Recent {
    fn default() -> Self { Self::new() }
}

/// The mapped zone. Every write is handed to `clean`, which brings it out to DRAM: a watchdog
/// reset gives no warning.
pub struct Zone<'a> {
    bytes: &'a mut [u8],
    next: usize,
    wrapped: bool,
}

impl<'a> Zone<'a> {
    /// Starts an empty log. `None` if `bytes` has no room for text.
    pub fn open(bytes: &'a mut [u8], clean: impl Fn(&[u8])) -> Option<Self> {
        if bytes.len() <= HEADER || u32::try_from(bytes.len()).is_err() { return None; }
        let mut zone = Self { bytes, next: 0, wrapped: false };
        zone.write_header(&clean);
        Some(zone)
    }

    /// Adds `text`, over the oldest once the ring is full.
    pub fn append(&mut self, mut text: &[u8], clean: impl Fn(&[u8])) {
        while !text.is_empty() {
            let ring = &mut self.bytes[HEADER..];
            let n = text.len().min(ring.len() - self.next);
            let (now, later) = text.split_at(n);
            let into = &mut ring[self.next..self.next + n];
            into.copy_from_slice(now);
            clean(into);
            self.next += n;
            if self.next == ring.len() { (self.next, self.wrapped) = (0, true); }
            text = later;
        }
        // After the text it speaks of.
        self.write_header(&clean);
    }

    /// Cleans the whole zone once more, before a reset.
    pub fn flush(&self, clean: impl Fn(&[u8])) { clean(self.bytes); }

    fn write_header(&mut self, clean: &impl Fn(&[u8])) {
        let used = if self.wrapped { self.bytes.len() - HEADER } else { self.next };
        let words = [SIGNATURE, self.next as u32, used as u32];
        for (to, word) in self.bytes.chunks_exact_mut(4).zip(words) { to.copy_from_slice(&word.to_le_bytes()); }
        clean(&self.bytes[..HEADER]);
    }
}
