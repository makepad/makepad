//! Reusable Ethernet buffers. Vec ownership crosses the legacy take_tx boundary.
//! The resident service returns completed buffers, including failed sends.
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

const FRAME_BYTES: usize = 1536;
/// Buffers kept however idle the stack is.
const KEEP_FRAMES: usize = 64;
const TRIM_NS: u64 = 1_000_000_000;

pub(super) struct FrameBuf(pub Vec<u8>);

#[derive(Default)]
struct Free {
    frames: Vec<FrameBuf>,
    /// The fewest there were since the last trim: so many nobody needed.
    unused: usize,
    trim_at: Option<u64>,
}

#[derive(Default)]
pub(super) struct PacketPool {
    free: Mutex<Free>,
    #[cfg(test)]
    pub allocations: std::sync::atomic::AtomicUsize,
}

impl PacketPool {
    /// Ranked with the stack's other locks (`tcp.rs`): held for one push or pop.
    #[cfg_attr(relax, relax::lock_rank(60))]
    fn free(&self) -> MutexGuard<'_, Free> {
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn frame(&self, header: usize) -> FrameBuf {
        let kept = {
            let mut free = self.free();
            let frame = free.frames.pop();
            free.unused = free.unused.min(free.frames.len());
            frame
        };
        let mut frame = kept.unwrap_or_else(|| {
            #[cfg(test)]
            self.allocations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            FrameBuf(Vec::with_capacity(FRAME_BYTES))
        });
        frame.0.resize(header, 0);
        frame
    }

    pub fn recycle(&self, mut bytes: Vec<u8>) {
        bytes.clear();
        self.free().frames.push(FrameBuf(bytes));
    }

    /// Once a second, gives back the buffers of a burst that nobody needed since. When it wants
    /// its next turn, `None` with nothing to give back.
    pub fn trim(&self, now: u64) -> Option<u64> {
        let mut free = self.free();
        if free.frames.len() <= KEEP_FRAMES {
            free.trim_at = None;
            return None;
        }
        let mut surplus = Vec::new();
        match free.trim_at {
            Some(at) if now < at => {}
            due => {
                if due.is_some() {
                    let keep = (free.frames.len() - free.unused).max(KEEP_FRAMES);
                    surplus = free.frames.split_off(keep);
                }
                free.unused = free.frames.len();
                free.trim_at = (free.frames.len() > KEEP_FRAMES).then_some(now + TRIM_NS);
            }
        }
        let next = free.trim_at;
        drop(free);
        drop(surplus);
        next
    }
}

/// The requested bytes in wire order, split only where the ring wraps.
#[cfg_attr(relax, relax::no_panic, relax::no_alloc, relax::no_lock)]
#[cfg_attr(relax, relax::requires(offset + len <= ring.len()))]
pub(super) fn ring_slices(ring: &VecDeque<u8>, offset: usize, len: usize) -> (&[u8], &[u8]) {
    let (a, b) = ring.as_slices();
    if offset >= a.len() {
        let start = offset - a.len();
        return (&b[start..start + len], &[]);
    }
    let first = &a[offset..];
    if len <= first.len() {
        return (&first[..len], &[]);
    }
    (first, &b[..len - first.len()])
}

#[cfg_attr(relax, relax::no_panic, relax::no_alloc, relax::no_lock)]
pub(super) fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u64;
    let mut odd = None;
    for &bytes in parts {
        let mut part = bytes;
        if part.is_empty() {
            continue;
        }
        if let Some(hi) = odd.take() {
            sum = sum.wrapping_add(u64::from(u16::from_be_bytes([hi, part[0]])));
            part = &part[1..];
        }
        // Two 32-bit lanes each accumulate two 16-bit words per load.
        // Even a maximum-size IP packet cannot carry between the lanes,
        // so no sum here ever wraps.
        let (words, rest) = part.as_chunks::<8>();
        let mut lanes = 0u64;
        for word in words {
            let word = u64::from_be_bytes(*word);
            const MASK: u64 = 0x0000_ffff_0000_ffff;
            lanes = lanes.wrapping_add((word & MASK) + ((word >> 16) & MASK));
        }
        sum = sum.wrapping_add((lanes >> 32) + (lanes & 0xffff_ffff));
        let (pairs, rest) = rest.as_chunks::<2>();
        for pair in pairs {
            sum = sum.wrapping_add(u64::from(u16::from_be_bytes(*pair)));
        }
        odd = rest.first().copied();
    }
    sum = sum.wrapping_add(u64::from(odd.unwrap_or(0)) << 8);
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
