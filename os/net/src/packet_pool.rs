//! Reusable Ethernet buffers. Vec ownership crosses the legacy take_tx boundary.
//! The resident service returns completed buffers, including failed sends.
use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

const FRAME_BYTES: usize = 1536;

pub(super) struct FrameBuf(pub Vec<u8>);

#[derive(Default)]
pub(super) struct PacketPool {
    free: Mutex<Vec<FrameBuf>>,
    #[cfg(test)]
    pub allocations: std::sync::atomic::AtomicUsize,
}

impl PacketPool {
    /// Ranked with the stack's other locks (`tcp.rs`): held for one push or pop.
    #[cfg_attr(relax, relax::lock_rank(60))]
    fn free(&self) -> MutexGuard<'_, Vec<FrameBuf>> {
        self.free.lock().unwrap()
    }

    pub fn frame(&self, header: usize) -> FrameBuf {
        let mut frame = self.free().pop().unwrap_or_else(|| {
            #[cfg(test)]
            self.allocations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            FrameBuf(Vec::with_capacity(FRAME_BYTES))
        });
        frame.0.resize(header, 0);
        frame
    }

    pub fn recycle(&self, mut bytes: Vec<u8>) {
        bytes.clear();
        self.free().push(FrameBuf(bytes));
    }
}

/// Copy directly across a ring wrap, without making the ring contiguous.
#[cfg_attr(relax, relax::no_panic, relax::no_alloc, relax::no_lock)]
#[cfg_attr(relax, relax::requires(offset + out.len() <= ring.len()))]
pub(super) fn copy_ring(ring: &VecDeque<u8>, offset: usize, out: &mut [u8]) {
    let (a, b) = ring.as_slices();
    if offset >= a.len() {
        let start = offset - a.len();
        out.copy_from_slice(&b[start..start + out.len()]);
        return;
    }
    let first = &a[offset..];
    if out.len() <= first.len() {
        out.copy_from_slice(&first[..out.len()]);
        return;
    }
    let (head, tail) = out.split_at_mut(first.len());
    head.copy_from_slice(first);
    tail.copy_from_slice(&b[..tail.len()]);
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
