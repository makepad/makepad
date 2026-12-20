//! Clean-room `AVD v4` (`t8132`, H.264 / HEVC / AV1) hardware bring-up, Cortex-M3 96-byte job queue,
//! and `SID 1` (`0xdeadcafe`) picture command-list builder.
//!
//! Strictly implements the factual hardware specification documented in
//! `docs/hw-specs/apple-m4-ave-avd.md` §10 (verified on owned `t8132` hardware across H.264, HEVC, and AV1).
#![forbid(unsafe_code)]

use crate::decoder::{AvdCodec, AvdDecodeJob, AvdSurface};
use crate::regs::AvdError;
use makepad_os_core::drv::{Clock, DmaMem, Mmio};

/// `AVD v4` unified `reg[0]` sub-block register offsets (`§10.1`, `§10.2`).
pub const AVD_PIODMA_CTRL: u32 = 0x0107_0000;
pub const AVD_PIODMA_FIFO_CFG0: u32 = 0x0107_0010;
pub const AVD_PIODMA_WIN0_LO: u32 = 0x0107_0024;
pub const AVD_PIODMA_WIN0_HI: u32 = 0x0107_00f0;

pub const AVD_M3_DMEM_QUEUE_BASE: u32 = 0x0109_6cf8;
pub const AVD_M3_JOB_SLOT_STRIDE: u32 = 0x60;
pub const AVD_M3_TELEMETRY_BASE: u32 = 0x0109_7120;
pub const AVD_M3_TELEMETRY_STRIDE: u32 = 0x188c;

pub const AVD_M3_CPU_CTRL: u32 = 0x010a_8008;
pub const AVD_M3_CTRL_10: u32 = 0x010a_8010;
pub const AVD_M3_IRQ_MASK: u32 = 0x010a_8048;
pub const AVD_M3_IRQ_ACK: u32 = 0x010a_804c;
pub const AVD_M3_WAKE_50: u32 = 0x010a_8050;
pub const AVD_M3_DOORBELL: u32 = 0x010a_8054;
pub const AVD_M3_WAKE_5C: u32 = 0x010a_805c;
pub const AVD_M3_WAKE_68: u32 = 0x010a_8068;
pub const AVD_M3_WAKE_74: u32 = 0x010a_8074;
pub const AVD_M3_CTRL_98: u32 = 0x010a_8098;

pub const AVD_WRAP_IDLE_GATE: u32 = 0x0140_0014;
pub const AVD_WRAP_CLK_EN: u32 = 0x0140_0018;
pub const AVD_WRAP_RST_REL: u32 = 0x0140_004c;

/// `AVD v4` `SID 1` command-list header magic (`§10.3`).
pub const AVD_CMDLIST_MAGIC: u32 = 0xdead_cafe;
pub const AVD_M3_IRQ_DONE_BIT: u32 = 0x8;

/// Hardware codec identifier shared between `SID 1 +0x0004` and M3 DMEM `slot +0x00 = (id << 10) | 1` (`§10.2`, `§10.3`).
#[inline]
pub const fn avd_hw_codec_id(codec: AvdCodec) -> u32 {
    match codec {
        AvdCodec::Hevc => 0,
        AvdCodec::H264 => 1,
        AvdCodec::Av1 => 3,
    }
}

/// Encodes Cortex-M3 DMEM `slot +0x00` command word `((codec_id) << 10) | 1` (`§10.2`).
#[inline]
pub const fn avd_m3_job_cmd(codec: AvdCodec) -> u32 {
    (avd_hw_codec_id(codec) << 10) | 1
}

/// Initializes `AVD v4` wrapper clocks, `APIODMA 5.0` FIFO/window (`+0x1070000`), and releases
/// the Cortex-M3 command coprocessor (`+0x10a8008 = 1`) per the live-verified `§10.1` sequence.
pub fn init_avd_v4_hw(avd_base_pa: u64, avd_mmio: &impl Mmio) {
    avd_mmio.w32(AVD_WRAP_CLK_EN, 1);
    avd_mmio.w32(AVD_WRAP_RST_REL, 1);

    // `APIODMA 5.0` identical FIFO watermarks to `SCALER0` (`§8.2`, `§10.1`).
    avd_mmio.w32(AVD_PIODMA_CTRL, 0);
    for (i, v) in [0xfff2u32, 0xfff2, 0xfff3, 0xfff0, 0xfff0].into_iter().enumerate() {
        avd_mmio.w32(AVD_PIODMA_FIFO_CFG0 + (i as u32) * 4, v);
    }

    // Hold M3 in reset, configure IRQ & wakeup gates, then release M3 CPU (`+0x10a8008 = 1`).
    avd_mmio.w32(AVD_M3_CPU_CTRL, 0xe);
    avd_mmio.w32(AVD_M3_CTRL_98, 1);
    avd_mmio.w32(AVD_M3_CTRL_10, 0);
    avd_mmio.w32(AVD_M3_IRQ_MASK, 0);
    avd_mmio.w32(AVD_M3_WAKE_50, 1);
    avd_mmio.w32(AVD_M3_WAKE_68, 1);
    avd_mmio.w32(AVD_M3_WAKE_5C, 1);
    avd_mmio.w32(AVD_M3_WAKE_74, 1);
    avd_mmio.w32(AVD_M3_IRQ_MASK, AVD_M3_IRQ_DONE_BIT);
    avd_mmio.w32(AVD_M3_CPU_CTRL, 1);

    let piodma_pa = avd_base_pa.wrapping_add(u64::from(AVD_PIODMA_CTRL));
    avd_mmio.w32(AVD_PIODMA_WIN0_LO, (piodma_pa >> 4) as u32);
    avd_mmio.w32(AVD_PIODMA_WIN0_HI, (piodma_pa >> 36) as u32);
}

/// Writes one `AVD v4` `SID 1` (`0xdeadcafe`) picture command list directly into `DmaMem`
/// with zero heap allocations (`§10.3`).
pub fn write_avd_cmdlist(
    sid1: &impl DmaMem,
    job: &AvdDecodeJob,
    dst: &AvdSurface,
    dpb_pools: &[u64; 14],
) -> Result<(), AvdError> {
    dst.validate()?;
    if sid1.len() < 0x1000 || job.bitstream_iova == 0 || job.bitstream_len == 0 {
        return Err(AvdError::InvalidSurface);
    }
    let aligned_w = dst.width.next_multiple_of(16);
    let aligned_h = dst.height.next_multiple_of(16);
    let dim_packed = ((aligned_h - 1) << 16) | (aligned_w - 1);

    sid1.w32(0x0004, avd_hw_codec_id(job.codec));
    sid1.w32(0x0008, 0x10);
    sid1.w32(0x0014, AVD_CMDLIST_MAGIC);
    sid1.w32(0x0018, 0x0001_0101);
    sid1.w32(0x003c, dim_packed);

    match job.codec {
        AvdCodec::H264 => {
            sid1.w32(0x0010, 3);
            sid1.w32(0x001c, 1);
            sid1.w32(0x0054, dim_packed);
            for (i, &pool) in dpb_pools.iter().enumerate() {
                sid1.w32(0x0060 + i * 4, pool as u32);
                sid1.w32(0x0098 + i * 4, 0x0010_0000);
                sid1.w32(0x0268 + i * 4, (pool >> 32) as u32);
            }
            sid1.w32(0x0258, dst.y_iova as u32);
            sid1.w32(0x025c, dst.uv_iova as u32);
            sid1.w32(0x0260, dst.y_stride);
            sid1.w32(0x0264, dst.uv_stride);
            sid1.w32(0x03e8, (dst.y_iova >> 32) as u32);
            sid1.w32(0x03ec, (dst.uv_iova >> 32) as u32);
            // Bitstream slice pointer & byte length (`§10.3`).
            sid1.w32(0x0c4c, 0x2d80_0000 | (((job.bitstream_iova >> 32) as u32) & 0xfff));
            sid1.w32(0x0c54, job.bitstream_iova as u32);
            sid1.w32(0x0c58, job.bitstream_len);
        }
        AvdCodec::Hevc => {
            sid1.w32(0x0010, 3);
            sid1.w32(0x001c, 1);
            for (i, &pool) in dpb_pools.iter().enumerate() {
                sid1.w32(0x0060 + i * 4, pool as u32);
                sid1.w32(0x00e4 + i * 4, 0x0010_0000);
                sid1.w32(0x0210 + i * 4, (pool >> 32) as u32);
            }
            sid1.w32(0x0200, dst.y_iova as u32);
            sid1.w32(0x0204, dst.uv_iova as u32);
            sid1.w32(0x0208, dst.y_stride);
            sid1.w32(0x020c, dst.uv_stride);
            sid1.w32(0x030c, (dst.y_iova >> 32) as u32);
            sid1.w32(0x0310, (dst.uv_iova >> 32) as u32);
            sid1.w32(0x0d28, (job.bitstream_iova >> 32) as u32);
            sid1.w32(0x0d2c, job.bitstream_iova as u32);
            sid1.w32(0x0d30, job.bitstream_len);
        }
        AvdCodec::Av1 => {
            sid1.w32(0x0010, 2);
            sid1.w32(0x002c, dim_packed);
            sid1.w32(0x00e4, dim_packed);
            for (i, &pool) in dpb_pools.iter().enumerate() {
                sid1.w32(0x01d8 + i * 4, pool as u32);
                sid1.w32(0x0210 + i * 4, (pool >> 32) as u32);
                sid1.w32(0x024c + i * 4, 0x0010_0000);
            }
            sid1.w64(0x0360, dst.y_iova);
            sid1.w32(0x0368, dst.y_stride);
            sid1.w64(0x036c, dst.uv_iova);
            sid1.w32(0x0374, dst.uv_stride);
            sid1.w64(0x0288, job.bitstream_iova);
        }
    }
    Ok(())
}

/// Populates one 96-byte Cortex-M3 DMEM job slot (`0x1096cf8 + slot_idx * 0x60`), rings the M3
/// doorbell (`+0x10a8054`), and waits for completion IRQ ack (`+0x10a804c = 8`) (`§10.2`).
pub fn submit_avd_m3_job(
    avd_mmio: &impl Mmio,
    codec: AvdCodec,
    slot_idx: u32,
    frame_idx: u32,
    seq: u32,
    clock: &impl Clock,
    timeout_ns: u64,
) -> Result<(), AvdError> {
    let slot_off = AVD_M3_DMEM_QUEUE_BASE + slot_idx * AVD_M3_JOB_SLOT_STRIDE;
    let telem = AVD_M3_TELEMETRY_BASE + frame_idx * AVD_M3_TELEMETRY_STRIDE;

    avd_mmio.w32(AVD_M3_IRQ_MASK, 0x9);
    avd_mmio.w32(AVD_WRAP_IDLE_GATE, 0);

    avd_mmio.w32(slot_off + 0x00, avd_m3_job_cmd(codec));
    avd_mmio.w32(slot_off + 0x04, 0x4000_0000 | ((frame_idx & 0x3fff) << 16));
    avd_mmio.w32(slot_off + 0x0c, seq);
    avd_mmio.w32(slot_off + 0x10, if codec == AvdCodec::Av1 { 0x0000_0103 } else { 0x0001_0003 });
    avd_mmio.w32(slot_off + 0x14, 1);

    match codec {
        AvdCodec::H264 => {
            avd_mmio.w32(slot_off + 0x1c, telem);
            avd_mmio.w32(slot_off + 0x20, 0x0454);
            avd_mmio.w32(slot_off + 0x24, telem + 0x0c);
            avd_mmio.w32(slot_off + 0x28, 0x0638);
            avd_mmio.w32(slot_off + 0x2c, 0x08b0);
            avd_mmio.w32(slot_off + 0x44, 0x081c);
            avd_mmio.w32(slot_off + 0x48, 0x0898);
            avd_mmio.w32(slot_off + 0x4c, 0x0004_0000);
        }
        AvdCodec::Hevc => {
            avd_mmio.w32(slot_off + 0x1c, telem + 0x0c);
            avd_mmio.w32(slot_off + 0x20, 0x0378);
            avd_mmio.w32(slot_off + 0x24, telem + 0x30);
            avd_mmio.w32(slot_off + 0x28, 0x075c);
            avd_mmio.w32(slot_off + 0x2c, 0x0bd4);
            avd_mmio.w32(slot_off + 0x44, 0x0b40);
            avd_mmio.w32(slot_off + 0x48, 0x0bbc);
            avd_mmio.w32(slot_off + 0x4c, 0x0004_0000);
        }
        AvdCodec::Av1 => {
            avd_mmio.w32(slot_off + 0x1c, telem + 0x04);
            avd_mmio.w32(slot_off + 0x24, telem + 0x0c);
            avd_mmio.w32(slot_off + 0x40, 0x060c);
            avd_mmio.w32(slot_off + 0x44, 0x0578);
            avd_mmio.w32(slot_off + 0x48, 0x05f4);
            avd_mmio.w32(slot_off + 0x54, 0x1000_0000);
        }
    }
    avd_mmio.w32(slot_off + 0x50, 0x1004_0100);
    avd_mmio.w32(slot_off + 0x58, 0x0004_0100);

    // Ring M3 doorbell and wait for completion IRQ bit 3.
    avd_mmio.w32(AVD_M3_DOORBELL, slot_off);
    avd_mmio.w32(AVD_M3_IRQ_MASK, AVD_M3_IRQ_DONE_BIT);

    let start = clock.now_ns();
    while (avd_mmio.r32(AVD_M3_IRQ_ACK) & AVD_M3_IRQ_DONE_BIT) == 0 {
        if clock.now_ns().saturating_sub(start) >= timeout_ns {
            return Err(AvdError::Timeout);
        }
        clock.wait(25_000);
    }
    avd_mmio.w32(AVD_M3_IRQ_ACK, AVD_M3_IRQ_DONE_BIT);
    avd_mmio.w32(AVD_WRAP_IDLE_GATE, 1);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::AvdPixelFormat;
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::{Cell, RefCell};

    struct SimClock(Cell<u64>);
    impl Clock for SimClock {
        fn now_ns(&self) -> u64 { self.0.get() }
        fn wait(&self, ns: u64) { self.0.set(self.0.get() + ns); }
    }

    struct SimMem(RefCell<Vec<u8>>);
    impl DmaMem for SimMem {
        fn bus(&self) -> u64 { 0x100_0000_0000 }
        fn len(&self) -> usize { self.0.borrow().len() }
        fn read(&self, off: usize, dst: &mut [u8]) { dst.copy_from_slice(&self.0.borrow()[off..off + dst.len()]); }
        fn write(&self, off: usize, src: &[u8]) { self.0.borrow_mut()[off..off + src.len()].copy_from_slice(src); }
        fn r32(&self, off: usize) -> u32 { let mut b = [0u8; 4]; self.read(off, &mut b); u32::from_le_bytes(b) }
        fn w32(&self, off: usize, v: u32) { self.write(off, &v.to_le_bytes()); }
        fn r64(&self, off: usize) -> u64 { let mut b = [0u8; 8]; self.read(off, &mut b); u64::from_le_bytes(b) }
        fn w64(&self, off: usize, v: u64) { self.write(off, &v.to_le_bytes()); }
    }

    struct SimAvdMmio {
        writes: RefCell<Vec<(u32, u32)>>,
        irq_ack: Cell<u32>,
    }
    impl SimAvdMmio {
        fn new() -> Self { Self { writes: RefCell::new(Vec::new()), irq_ack: Cell::new(0) } }
    }
    impl Mmio for SimAvdMmio {
        fn r8(&self, off: u32) -> u8 { self.r32(off) as u8 }
        fn r16(&self, off: u32) -> u16 { self.r32(off) as u16 }
        fn r32(&self, off: u32) -> u32 { if off == AVD_M3_IRQ_ACK { self.irq_ack.get() } else { 0 } }
        fn r64(&self, _off: u32) -> u64 { 0 }
        fn w8(&self, _off: u32, _v: u8) {}
        fn w16(&self, _off: u32, _v: u16) {}
        fn w32(&self, off: u32, v: u32) {
            self.writes.borrow_mut().push((off, v));
            if off == AVD_M3_DOORBELL {
                self.irq_ack.set(AVD_M3_IRQ_DONE_BIT);
            } else if off == AVD_M3_IRQ_ACK {
                self.irq_ack.set(self.irq_ack.get() & !v);
            }
        }
        fn w64(&self, _off: u32, _v: u64) {}
    }

    fn sample_pools() -> [u64; 14] {
        let mut p = [0u64; 14];
        for (i, slot) in p.iter_mut().enumerate() {
            *slot = 0x100_0010_4000 + (i as u64) * 0x10_4000;
        }
        p
    }

    #[test]
    fn avd_v4_m3_cmds_and_sid1_cmdlists_match_live_h264_hevc_av1_captures() {
        assert_eq!(avd_m3_job_cmd(AvdCodec::Hevc), 0x0000_0001);
        assert_eq!(avd_m3_job_cmd(AvdCodec::H264), 0x0000_0401);
        assert_eq!(avd_m3_job_cmd(AvdCodec::Av1), 0x0000_0c01);

        let mmio = SimAvdMmio::new();
        let clk = SimClock(Cell::new(0));
        init_avd_v4_hw(0x3_a000_0000, &mmio);
        assert!(mmio.writes.borrow().contains(&(AVD_PIODMA_WIN0_LO, 0x3a10_7000)));
        assert!(mmio.writes.borrow().contains(&(AVD_M3_CPU_CTRL, 1)));

        let pools = sample_pools();
        // 1. H.264 (`640x360` -> `640x368`)
        let sid1 = SimMem(RefCell::new(vec![0u8; 0x1000]));
        let dst = AvdSurface {
            format: AvdPixelFormat::Nv12,
            width: 640,
            height: 360,
            y_iova: 0x100_0108_c200,
            y_stride: 640,
            uv_iova: 0x100_010c_5a00,
            uv_stride: 640,
        };
        let h264_job = AvdDecodeJob {
            codec: AvdCodec::H264,
            bitstream_iova: 0x100_010e_8008,
            bitstream_len: 0x1b,
            target_dpb_slot: 0,
            ref_slots: [None; 8],
            pts_100ns: 0,
        };
        write_avd_cmdlist(&sid1, &h264_job, &dst, &pools).unwrap();
        assert_eq!(sid1.r32(0x0004), 1);
        assert_eq!(sid1.r32(0x0014), AVD_CMDLIST_MAGIC);
        assert_eq!(sid1.r32(0x003c), 0x016f_027f);
        assert_eq!(sid1.r32(0x0258), 0x0108_c200);
        assert_eq!(sid1.r32(0x0c4c), 0x2d80_0100);
        assert_eq!(sid1.r32(0x0c54), 0x010e_8008);
        assert_eq!(sid1.r32(0x0c58), 0x1b);
        submit_avd_m3_job(&mmio, AvdCodec::H264, 2, 0, 1, &clk, 1_000_000_000).unwrap();
        assert!(mmio.writes.borrow().contains(&(AVD_M3_DOORBELL, 0x0109_6db8)));

        // 2. HEVC (`640x360` -> `640x368`)
        let sid1_hevc = SimMem(RefCell::new(vec![0u8; 0x1000]));
        let hevc_job = AvdDecodeJob { codec: AvdCodec::Hevc, bitstream_iova: 0x100_0109_4015, bitstream_len: 0x13b, ..h264_job };
        write_avd_cmdlist(&sid1_hevc, &hevc_job, &dst, &pools).unwrap();
        assert_eq!(sid1_hevc.r32(0x0004), 0);
        assert_eq!(sid1_hevc.r32(0x0d28), 0x100);
        assert_eq!(sid1_hevc.r32(0x0d2c), 0x0109_4015);
        assert_eq!(sid1_hevc.r32(0x0d30), 0x13b);

        // 3. AV1 (`64x64`)
        let sid1_av1 = SimMem(RefCell::new(vec![0u8; 0x1000]));
        let dst_av1 = AvdSurface {
            format: AvdPixelFormat::Nv12,
            width: 64,
            height: 64,
            y_iova: 0x100_0117_8200,
            y_stride: 64,
            uv_iova: 0x100_0117_9200,
            uv_stride: 64,
        };
        let av1_job = AvdDecodeJob { codec: AvdCodec::Av1, bitstream_iova: 0x100_00fa_8000, bitstream_len: 25, ..h264_job };
        write_avd_cmdlist(&sid1_av1, &av1_job, &dst_av1, &pools).unwrap();
        assert_eq!(sid1_av1.r32(0x0004), 3);
        assert_eq!(sid1_av1.r32(0x003c), 0x003f_003f);
        assert_eq!(sid1_av1.r64(0x0360), 0x100_0117_8200);
        assert_eq!(sid1_av1.r32(0x0368), 64);
        assert_eq!(sid1_av1.r64(0x036c), 0x100_0117_9200);
        submit_avd_m3_job(&mmio, AvdCodec::Av1, 3, 1, 2, &clk, 1_000_000_000).unwrap();
        assert!(mmio.writes.borrow().contains(&(AVD_M3_DOORBELL, 0x0109_6e18)));
    }
}
