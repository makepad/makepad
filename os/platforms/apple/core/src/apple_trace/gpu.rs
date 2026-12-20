// SPDX-License-Identifier: MIT OR Apache-2.0
//! Fixed-size GPU records. USB reads stopped captures in pages with explicit loss.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering::{Acquire, Relaxed, Release, SeqCst}};

pub type GpuRow = [u64; 20];
pub type GpuSink = extern "C" fn(u64, &GpuRow) -> u64;

pub(super) struct Ring<const N: usize> {
    epoch: AtomicU64,
    writing: AtomicU64,
    count: AtomicU64,
    rows: [[AtomicU64; 20]; N],
}

impl<const N: usize> Ring<N> {
    pub const fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0), writing: AtomicU64::new(0), count: AtomicU64::new(0),
            rows: [const { [const { AtomicU64::new(0) }; 20] }; N],
        }
    }

    pub fn push(&self, active: &AtomicU64, epoch: u64, row: &GpuRow) {
        if N == 0 { return; }
        // Pair with the USB owner's stop and page check. An in-progress write
        // makes that snapshot busy. A later write sees the stopped epoch.
        self.writing.store(1, SeqCst);
        if active.load(SeqCst) == epoch {
            let count = if self.epoch.load(Relaxed) == epoch { self.count.load(Relaxed) } else { 0 };
            for (dst, &word) in self.rows[count as usize % N].iter().zip(row) {
                dst.store(word, Relaxed);
            }
            self.count.store(count + 1, Relaxed);
            self.epoch.store(epoch, Release);
        }
        self.writing.store(0, Release);
    }

    pub fn page(&self, seq: u64, start: u64, elapsed: u64, running: bool, out: &mut [u8]) -> usize {
        let busy = running || self.writing.load(SeqCst) != 0;
        let count = if !busy && self.epoch.load(Acquire) == start { self.count.load(Relaxed) } else { 0 };
        let oldest = count.saturating_sub(N as u64) + 1;
        let first = if seq == 0 { oldest } else { seq };
        if first < oldest || first > count + 1 { return 0; }
        out[..8].copy_from_slice(b"mkgpu001");
        for (dst, word) in out[8..48].chunks_exact_mut(8).zip([start, elapsed, oldest, count + 1, busy as u64]) {
            dst.copy_from_slice(&word.to_le_bytes());
        }
        let mut len = 48;
        for (dst, index) in out[48..].chunks_exact_mut(size_of::<GpuRow>()).zip(first - 1..count) {
            for (dst, src) in dst.chunks_exact_mut(8).zip(&self.rows[index as usize % N]) {
                dst.copy_from_slice(&src.load(Relaxed).to_le_bytes());
            }
            len += size_of::<GpuRow>();
        }
        len
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn snapshot_pages_preserve_order_report_wrap_and_reject_old_writers() {
        let trace = Trace::<0, 14>::new();
        let ack = OtaAck::new(OtaStatus::Ok, 1, 2, 0);
        let mut frame = [0; FRAME_MAX];
        let word = |bytes: &[u8], i: usize| u64::from_le_bytes(bytes[OTA_ACK_LEN + i*8..][..8].try_into().unwrap());
        assert_eq!(Command::parse(b"mkgpu1\x0f\0\0\0\0\0\0\0"), Ok(Command::Gpu(15)));
        assert!(Command::parse(b"mkgpu1\0").is_err());
        trace.reply(Command::On, 10, ack, 64, &mut frame);
        let epoch = trace.gpu_row(0, &[0;20]);
        for i in 1..=16 { trace.gpu_row(epoch, &[i;20]); }
        assert_eq!(trace.reply(Command::Gpu(0), 12, ack, 64, &mut frame), OTA_ACK_LEN + 48);
        assert_eq!(word(&frame,5), 1);
        trace.reply(Command::Off, 20, ack, 64, &mut frame);
        trace.gpu_row(epoch, &[17;20]);
        assert_eq!(trace.reply(Command::Gpu(0), 23, ack, 512, &mut frame), OTA_ACK_LEN + 48 + 12*160);
        assert_eq!(&frame[OTA_ACK_LEN..][..8], b"mkgpu001");
        assert_eq!([1,2,3,4,5,6,226].map(|i| word(&frame,i)), [10,10,3,17,0,3,14]);
        assert_eq!(trace.reply(Command::Gpu(15), 24, ack, 64, &mut frame), OTA_ACK_LEN + 48 + 2*160);
        assert_eq!(word(&frame,26), 16);
        assert_eq!(trace.reply(Command::Gpu(2), 25, ack, 64, &mut frame), OTA_ACK_LEN);
        trace.reply(Command::On, 30, ack, 64, &mut frame);
        trace.gpu_row(epoch, &[18;20]);
        trace.reply(Command::Off, 40, ack, 64, &mut frame);
        assert_eq!(trace.reply(Command::Gpu(0), 50, ack, 64, &mut frame), OTA_ACK_LEN + 48);
        assert_eq!(word(&frame,4), 1);
    }
}
