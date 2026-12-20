//! Reusable Ethernet buffers. Vec ownership crosses the legacy take_tx boundary.
//! The resident service returns completed buffers, including failed sends.
use std::collections::VecDeque;
use std::sync::Mutex;

const FRAME_BYTES: usize = 1536;

pub(super) struct FrameBuf(pub Vec<u8>);

#[derive(Default)]
pub(super) struct PacketPool {
    free: Mutex<Vec<FrameBuf>>,
    #[cfg(test)]
    pub allocations: std::sync::atomic::AtomicUsize,
}

impl PacketPool {
    pub fn frame(&self, header: usize) -> FrameBuf {
        let mut frame = self.free.lock().unwrap().pop().unwrap_or_else(|| {
            #[cfg(test)]
            self.allocations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            FrameBuf(Vec::with_capacity(FRAME_BYTES))
        });
        frame.0.resize(header, 0);
        frame
    }

    pub fn recycle(&self, mut bytes: Vec<u8>) {
        bytes.clear();
        self.free.lock().unwrap().push(FrameBuf(bytes));
    }
}

/// Copy directly across a ring wrap, without making the ring contiguous.
pub(super) fn copy_ring(ring: &VecDeque<u8>, offset: usize, out: &mut [u8]) {
    let (a, b) = ring.as_slices();
    let n = out.len().min(a.len().saturating_sub(offset));
    if n > 0 {
        out[..n].copy_from_slice(&a[offset..offset + n]);
    }
    let start = offset.saturating_sub(a.len());
    let remaining = out.len() - n;
    out[n..].copy_from_slice(&b[start..start + remaining]);
}

pub(super) fn checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u64;
    let mut odd = None;
    for &bytes in parts {
        let mut part = bytes;
        if part.is_empty() {
            continue;
        }
        if let Some(hi) = odd.take() {
            sum += u64::from(u16::from_be_bytes([hi, part[0]]));
            part = &part[1..];
        }
        // Two 32-bit lanes each accumulate two 16-bit words per load.
        // Even a maximum-size IP packet cannot carry between the lanes.
        let mut words = part.chunks_exact(8);
        let mut lanes = 0u64;
        for chunk in &mut words {
            let word = u64::from_be_bytes(chunk.try_into().unwrap());
            const MASK: u64 = 0x0000_ffff_0000_ffff;
            lanes += (word & MASK) + ((word >> 16) & MASK);
        }
        sum += (lanes >> 32) + (lanes & 0xffff_ffff);
        let mut pairs = words.remainder().chunks_exact(2);
        for pair in &mut pairs {
            sum += u64::from(u16::from_be_bytes([pair[0], pair[1]]));
        }
        odd = pairs.remainder().first().copied();
    }
    sum += u64::from(odd.unwrap_or(0)) << 8;
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}
