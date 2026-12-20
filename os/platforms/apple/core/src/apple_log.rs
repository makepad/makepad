//! A suspended writer, including one interrupted by a fatal fault, cannot lock out another.
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

pub struct LogRing<const N: usize> {
    reserved: AtomicUsize,
    bytes: [AtomicU64; N],
}

impl<const N: usize> LogRing<N> {
    pub const fn new() -> Self {
        Self { reserved: AtomicUsize::new(0), bytes: [const { AtomicU64::new(0) }; N] }
    }

    /// The upper 56 bits identify the absolute byte position, starting at one. Publish the
    /// leading byte last. A delayed writer must never replace a newer lap of the ring.
    pub fn append(&self, bytes: &[u8]) -> usize {
        let start = self.reserved.fetch_add(bytes.len(), Ordering::Relaxed);
        for i in (bytes.len().saturating_sub(N)..bytes.len()).rev() {
            let at = start + i;
            let tagged = ((at as u64 + 1) << 8) | u64::from(bytes[i]);
            self.bytes[at % N].fetch_max(tagged, Ordering::Release);
        }
        start
    }

    /// Return only the contiguous published prefix, stopping at an in-flight write or overrun.
    /// A short final USB packet completes the host read.
    pub fn copy_from(&self, pos: usize, out: &mut [u8], mps: usize) -> (usize, usize) {
        let end = self.reserved.load(Ordering::Acquire);
        let start = pos.clamp(end.saturating_sub(N), end);
        let mut n = 0;
        for (i, dst) in out.iter_mut().take(end - start).enumerate() {
            let at = start + i;
            let tagged = self.bytes[at % N].load(Ordering::Acquire);
            if tagged >> 8 != at as u64 + 1 { break; }
            *dst = tagged as u8;
            n += 1;
        }
        if n != 0 && mps > 1 && n % mps == 0 { n -= 1; }
        (n, start + n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn log_ring_concurrent_no_torn_reads() {
        let ring = LogRing::<256>::new();
        let mut out = [0; 31];
        // An interrupted writer has reserved a byte, but has not published it yet.
        ring.reserved.store(1, Ordering::Relaxed);
        let fatal = ring.append(b"fault");
        assert_eq!(ring.copy_from(0, &mut out, 1), (0, 0));
        assert_eq!(ring.copy_from(fatal, &mut out, 1), (5, 6));
        assert_eq!(&out[..5], b"fault");

        let ring = LogRing::<256>::new();
        thread::scope(|scope| {
            for id in 1..=3 {
                let ring = &ring;
                scope.spawn(move || {
                    for seq in 0..128 {
                        ring.append(&[id, seq, !id, !seq]);
                    }
                });
            }
            let mut cursor = 0;
            let mut record = [0; 4];
            for _ in 0..2048 {
                let (n, next) = ring.copy_from(cursor, &mut record, 1);
                if n == 4 {
                    assert_eq!(record[0], !record[2]);
                    assert_eq!(record[1], !record[3]);
                    cursor = next;
                }
            }
        });
        let mut tail = [0; 256];
        assert_eq!(ring.copy_from(0, &mut tail, 1), (256, 3 * 128 * 4));
        for record in tail.chunks_exact(4) {
            assert!((1..=3).contains(&record[0]));
            assert_eq!(record[0], !record[2]);
            assert_eq!(record[1], !record[3]);
        }
    }
}
